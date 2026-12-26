//! Port of `org.apache.lucene.replicator.nrt.CopyJob`.

use std::any::Any;
use std::cmp::Ordering;
use std::sync::atomic::{AtomicI64, Ordering as AtomicOrdering};
use std::sync::{Arc, Weak};

use rucene::error::{LuceneError, Result};
use rucene::util::{nano_time, IOUtils};

use super::copy_one_file::CopyOneFile;
use super::copy_state::CopyState;
use super::file_meta_data::{FileMetaData, FileMetaDataMap};
use super::monitor::{Monitor, MonitorGuard};
use super::node::bytes_to_string;
use super::replica_node::ReplicaNode;
use crate::jdk::{
    catch_throwable, collection_to_string, java_assert, java_to_string, rethrow_always, throwable,
    ConcurrentHashMap, Field,
};

/// `CopyJob.counter` (`CopyJob.java:38`).
static COUNTER: AtomicI64 = AtomicI64::new(0);

/// The replica a job or a file copy writes to.
///
/// # Errors
///
/// `AlreadyClosedException` once the replica is dropped, where Java's
/// reference keeps it alive (see the [package docs](super#references)).
pub(super) fn replica(dest: &Weak<dyn ReplicaNode>) -> Result<Arc<dyn ReplicaNode>> {
    dest.upgrade()
        .ok_or_else(|| LuceneError::already_closed("the node was dropped"))
}

/// Callback invoked by [`CopyJob`] once all files have (finally) finished
/// copying.
///
/// Equivalent to the interface `CopyJob.OnceDone` (`CopyJob.java:93`).
pub trait OnceDone: Send + Sync {
    /// Equivalent to `run(CopyJob)` (`CopyJob.java:94`).
    ///
    /// # Errors
    ///
    /// Propagates what finishing the job raises.
    fn run(&self, job: &Arc<dyn CopyJob>) -> Result<()>;
}

/// The fields of the abstract class `CopyJob` (`CopyJob.java:37-68`).
pub struct CopyJobCore {
    /// `CopyJob.dest` (`CopyJob.java:39`), held weakly: the replica holds its
    /// jobs.
    dest: Weak<dyn ReplicaNode>,
    /// `CopyJob.files` (`CopyJob.java:41`), which may be `null`.
    pub files: Option<FileMetaDataMap>,
    /// `CopyJob.ord` (`CopyJob.java:43`): unique in the process.
    pub ord: i64,
    /// True for an NRT sync, false for pre-copying a newly merged segment
    /// (`CopyJob.java:46`).
    pub high_priority: bool,
    /// `CopyJob.onceDone` (`CopyJob.java:48`), which may be `null`.
    pub once_done: Option<Arc<dyn OnceDone>>,
    /// `CopyJob.startNS` (`CopyJob.java:50`).
    pub start_ns: i64,
    /// `CopyJob.reason` (`CopyJob.java:52`).
    pub reason: String,
    /// `CopyJob.toCopy` (`CopyJob.java:54`): the files still to copy, in
    /// order; the metadata is `None` for `null`.
    pub to_copy: Field<Vec<(String, Option<Arc<FileMetaData>>)>>,
    /// `CopyJob.totBytes` (`CopyJob.java:56`).
    pub tot_bytes: Field<i64>,
    /// `CopyJob.totBytesCopied` (`CopyJob.java:58`).
    pub tot_bytes_copied: Field<i64>,
    /// The file we are currently copying (`CopyJob.java:61`).
    pub current: Field<Option<Arc<CopyOneFile>>>,
    /// Set when we are cancelled (`CopyJob.java:64`).
    pub exc: Field<Option<Arc<LuceneError>>>,
    /// Set when we are cancelled (`CopyJob.java:65`).
    pub cancel_reason: Field<Option<String>>,
    /// `CopyJob.copiedFiles` (`CopyJob.java:68`): the temporary name of each
    /// copied file. `toString` may concurrently access this.
    pub copied_files: Field<ConcurrentHashMap<String>>,
    /// The monitor of the Java object: what its `synchronized` methods lock.
    pub monitor: Monitor,
}

impl CopyJobCore {
    /// The assignments of `CopyJob(String, Map, ReplicaNode, boolean,
    /// OnceDone)` (`CopyJob.java:76-80`). The job is built when [`init`] has
    /// run the rest of the constructor.
    pub fn new(
        reason: impl Into<String>,
        files: Option<FileMetaDataMap>,
        dest: &Arc<dyn ReplicaNode>,
        high_priority: bool,
        once_done: Option<Arc<dyn OnceDone>>,
    ) -> Self {
        Self {
            dest: Arc::downgrade(dest),
            files,
            ord: COUNTER.fetch_add(1, AtomicOrdering::Relaxed) + 1,
            high_priority,
            once_done,
            start_ns: nano_time(),
            reason: reason.into(),
            to_copy: Field::new(Vec::new()),
            tot_bytes: Field::new(0),
            tot_bytes_copied: Field::new(0),
            current: Field::new(None),
            exc: Field::new(None),
            cancel_reason: Field::new(None),
            copied_files: Field::new(ConcurrentHashMap::new()),
            monitor: Monitor::new(),
        }
    }

    /// `CopyJob.dest` (`CopyJob.java:39`).
    ///
    /// # Errors
    ///
    /// `AlreadyClosedException` once the replica is dropped, where Java's
    /// reference keeps it alive.
    pub fn dest(&self) -> Result<Arc<dyn ReplicaNode>> {
        replica(&self.dest)
    }
}

/// Handles copying one set of files, e.g. all files for a new NRT point, or
/// files for pre-copying a merged segment. This notifies the caller via
/// [`OnceDone`] when the job finishes or failed.
///
/// Equivalent to the abstract class `CopyJob` (`CopyJob.java:37`). A
/// subclass's constructor builds the [`CopyJobCore`] and the job, then calls
/// [`init`].
pub trait CopyJob: Send + Sync + 'static {
    /// The fields of the class.
    fn copy_job_core(&self) -> &CopyJobCore;

    /// This job as `Any`, for the cast to the subclass that `compareTo`,
    /// `transferAndCancel` and `conflicts` make on the other job.
    fn as_any(&self) -> &dyn Any;

    /// Equivalent to `Comparable.compareTo(CopyJob)`.
    fn compare_to(&self, other: &dyn CopyJob) -> Ordering;

    /// Equivalent to `toString()`, which the messages of the package print.
    fn to_java_string(&self) -> String;

    /// Locks the job, as `synchronized (job)` does.
    fn synchronized(&self) -> MonitorGuard<'_> {
        self.copy_job_core().monitor.synchronized()
    }

    /// Transfers whatever tmp files were already copied in this previous job
    /// and cancels the previous job.
    ///
    /// Equivalent to `transferAndCancel(CopyJob)` (`CopyJob.java:101`); an
    /// override calls [`transfer_and_cancel`] for `super`.
    ///
    /// # Errors
    ///
    /// See [`transfer_and_cancel`].
    fn transfer_and_cancel(&self, prev_job: &dyn CopyJob) -> Result<()> {
        transfer_and_cancel(self, prev_job)
    }

    /// Equivalent to the abstract `newCopyOneFile(CopyOneFile)`
    /// (`CopyJob.java:214`).
    fn new_copy_one_file(&self, current: &CopyOneFile) -> Arc<CopyOneFile>;

    /// Begin copying files.
    ///
    /// Equivalent to the abstract `start()` (`CopyJob.java:217`).
    ///
    /// # Errors
    ///
    /// Propagates what starting the copy raises.
    fn start(&self) -> Result<()>;

    /// Use current thread (blocking) to do all copying and then return once
    /// done, or throw exception on failure.
    ///
    /// Equivalent to the abstract `runBlocking()` (`CopyJob.java:223`).
    ///
    /// # Errors
    ///
    /// Raises what made the copy fail.
    fn run_blocking(&self) -> Result<()>;

    /// Cancels the job and deletes its temporary files; does nothing when it
    /// is already cancelled. `exc` is `None` for `null`.
    ///
    /// Equivalent to `cancel(String, Throwable)` (`CopyJob.java:225`), which
    /// is not `synchronized`; an override calls [`cancel`] for `super`.
    ///
    /// # Errors
    ///
    /// See [`cancel`].
    fn cancel(&self, reason: &str, exc: Option<Arc<LuceneError>>) -> Result<()> {
        cancel(self, reason, exc)
    }

    /// Return true if this job is trying to copy any of the same files as the
    /// other job.
    ///
    /// Equivalent to the abstract `conflicts(CopyJob)` (`CopyJob.java:261`).
    fn conflicts(&self, other: &dyn CopyJob) -> bool;

    /// Renames all copied (tmp) files to their true file names.
    ///
    /// Equivalent to the abstract `finish()` (`CopyJob.java:264`).
    ///
    /// # Errors
    ///
    /// Propagates what the renames raise.
    fn finish(&self) -> Result<()>;

    /// Equivalent to the abstract `getFailed()` (`CopyJob.java:266`).
    fn get_failed(&self) -> bool;

    /// Returns only those file names (a subset of
    /// [`get_file_names`](Self::get_file_names)) that need to be copied, in
    /// the iteration order of Java's set.
    ///
    /// Equivalent to the abstract `getFileNamesToCopy()`
    /// (`CopyJob.java:269`).
    fn get_file_names_to_copy(&self) -> Vec<String>;

    /// Returns all file names referenced in this copy job, in the iteration
    /// order of Java's set.
    ///
    /// Equivalent to the abstract `getFileNames()` (`CopyJob.java:272`).
    fn get_file_names(&self) -> Vec<String>;

    /// Equivalent to the abstract `getCopyState()` (`CopyJob.java:274`);
    /// `None` for `null`.
    fn get_copy_state(&self) -> Option<Arc<CopyState>>;

    /// Equivalent to the abstract `getTotalBytesCopied()`
    /// (`CopyJob.java:276`).
    fn get_total_bytes_copied(&self) -> i64;
}

/// Runs the body of the constructor `CopyJob(String, Map, ReplicaNode,
/// boolean, OnceDone)` (`CopyJob.java:70-90`) after its assignments: finds the
/// files to copy.
///
/// Java's `cancel` runs here before the subclass's fields are assigned; here
/// they are.
///
/// # Errors
///
/// Any failure cancels the job through the overridden
/// [`CopyJob::cancel`] and becomes `CorruptIndexException("exception while
/// checking local files", "n/a", t)`.
pub fn init<J: CopyJob + ?Sized>(job: &J) -> Result<()> {
    let core = job.copy_job_core();
    // Exceptions in here are bad:
    let to_copy = catch_throwable(|| core.dest()?.get_files_to_copy(core.files.as_deref()));
    match to_copy {
        Ok(to_copy) => {
            core.to_copy.set(to_copy);
            Ok(())
        }
        Err(t) => {
            let t = Arc::new(t);
            job.cancel("exc during init", Some(Arc::clone(&t)))?;
            Err(LuceneError::corrupt_index_with_cause(
                "exception while checking local files",
                "n/a",
                t,
            ))
        }
    }
}

/// The body of `CopyJob.transferAndCancel` (`CopyJob.java:101-112`), which an
/// override calls as `super.transferAndCancel(prevJob)`.
///
/// # Errors
///
/// What the transfer raises, after this job was cancelled with it; a checked
/// exception that is not an `IOException` is wrapped in a `RuntimeException`.
pub fn transfer_and_cancel<J: CopyJob + ?Sized>(this: &J, prev_job: &dyn CopyJob) -> Result<()> {
    let _this = this.synchronized();
    let _prev_job = prev_job.synchronized();
    let dest = this.copy_job_core().dest()?;
    dest.message(&format!(
        "CopyJob: now transfer prevJob {}",
        prev_job.to_java_string()
    ));
    if let Err(t) = catch_throwable(|| transfer_and_cancel_locked(this, prev_job, &*dest)) {
        dest.message("xfer: exc during transferAndCancel");
        let t = Arc::new(t);
        this.cancel("exc during transferAndCancel", Some(Arc::clone(&t)))?;
        return Err(rethrow_always(t));
    }
    Ok(())
}

/// Equivalent to the private `_transferAndCancel(CopyJob)`
/// (`CopyJob.java:114`).
fn transfer_and_cancel_locked<J: CopyJob + ?Sized>(
    this: &J,
    prev_job: &dyn CopyJob,
    dest: &dyn ReplicaNode,
) -> Result<()> {
    let _this = this.synchronized();
    let core = this.copy_job_core();
    let prev = prev_job.copy_job_core();

    // Caller must already be sync'd on prevJob:
    java_assert!(prev.monitor.holds_lock());

    if prev.exc.get().is_some() {
        // Already cancelled
        dest.message("xfer: prevJob was already cancelled; skip transfer");
        return Ok(());
    }

    // Cancel the previous job
    prev.exc.set(Some(throwable()));

    // Carry over already copied files that we also want to copy
    let mut it = 0;
    let mut bytes_already_copied = 0i64;

    // Iterate over all files we think we need to copy:
    while let Some((file_name, meta_data)) = core.to_copy.with(|files| files.get(it).cloned()) {
        let prev_tmp_file_name = prev
            .copied_files
            .with(|copied| copied.get(&file_name).cloned());
        let prev_current = prev
            .current
            .get()
            .filter(|current| current.name == file_name);
        if let Some(prev_tmp_file_name) = prev_tmp_file_name {
            // This fileName is common to both jobs, and the old job already
            // finished copying it (to a temp file), so we keep it:
            let file_length = meta_data.ok_or_else(LuceneError::null_pointer)?.length();
            bytes_already_copied = bytes_already_copied.wrapping_add(file_length);
            dest.message(&format!(
                "xfer: carry over already-copied file {file_name} ({prev_tmp_file_name}, \
                 {file_length} bytes)"
            ));
            core.copied_files
                .with(|copied| copied.put(file_name.clone(), prev_tmp_file_name));

            // So we don't try to delete it, below:
            prev.copied_files.with(|copied| copied.remove(&file_name));

            // So it's not in our copy list anymore:
            core.to_copy.with(|files| files.remove(it));
        } else if let Some(prev_current) = prev_current {
            // This fileName is common to both jobs, and it's the file that the
            // previous job was in the process of copying.  In this case we
            // continue copying it from the prevoius job.  This is important
            // for cases where we are copying over a large file because
            // otherwise we could keep failing the NRT copy and restarting this
            // file from the beginning and never catch up:
            dest.message(&format!(
                "xfer: carry over in-progress file {file_name} ({}) bytesCopied={} of {}",
                prev_current.tmp_name,
                prev_current.get_bytes_copied(),
                prev_current.bytes_to_copy
            ));
            bytes_already_copied =
                bytes_already_copied.wrapping_add(prev_current.get_bytes_copied());

            java_assert!(core.current.get().is_none());

            // must set current first, before writing/read to c.in/out in case
            // that hits an exception, so that we then close the temp
            // IndexOutput when cancelling ourselves:
            let current = this.new_copy_one_file(&prev_current);
            core.current.set(Some(Arc::clone(&current)));

            // Tell our new (primary) connection we'd like to copy this file
            // first, but resuming from how many bytes we already copied last
            // time: We do this even if bytesToCopy == bytesCopied, because we
            // still need to readLong() the checksum from the primary
            // connection:
            java_assert!(prev_current.get_bytes_copied() <= prev_current.bytes_to_copy);

            prev.current.set(None);

            core.tot_bytes
                .with(|tot_bytes| *tot_bytes = tot_bytes.wrapping_add(current.meta_data.length()));

            // So it's not in our copy list anymore:
            core.to_copy.with(|files| files.remove(it));
        } else {
            dest.message(&format!("xfer: file {file_name} will be fully copied"));
            it += 1;
        }
    }
    dest.message(&format!(
        "xfer: {bytes_already_copied} bytes already copied of {}",
        core.tot_bytes.get()
    ));

    // Delete all temp files the old job wrote but we don't need:
    dest.message(&format!(
        "xfer: now delete old temp files: {}",
        collection_to_string(copied_values(prev))
    ));
    IOUtils::delete_files_ignoring_exceptions_in(&*dest.node_core().dir, copied_values(prev));

    abandon_current(prev, dest)
}

/// A snapshot of `copiedFiles.values()`, in iteration order.
fn copied_values(core: &CopyJobCore) -> Vec<String> {
    core.copied_files
        .with(|copied| copied.values().cloned().collect())
}

/// Closes the file a job is copying and removes its temporary file, the last
/// block of `_transferAndCancel` (`CopyJob.java:204-210`) and of `cancel`
/// (`:250-257`).
fn abandon_current(core: &CopyJobCore, dest: &dyn ReplicaNode) -> Result<()> {
    if let Some(current) = core.current.get() {
        IOUtils::close_while_handling_exception([Some(|| current.close())])?;
        if dest.is_verbose_files() {
            dest.message(&format!("remove partial file {}", current.tmp_name));
        }
        dest.replica_core()
            .deleter()?
            .force_delete_file(&current.tmp_name)?;
        core.current.set(None);
    }
    Ok(())
}

/// The body of `CopyJob.cancel` (`CopyJob.java:225-258`), which an override
/// calls as `super.cancel(reason, exc)`.
///
/// # Errors
///
/// Propagates what deleting the partial file raises.
pub fn cancel<J: CopyJob + ?Sized>(
    this: &J,
    reason: &str,
    exc: Option<Arc<LuceneError>>,
) -> Result<()> {
    let core = this.copy_job_core();
    if core.exc.get().is_some() {
        // Already cancelled
        return Ok(());
    }

    let dest = core.dest()?;
    dest.message(&format!(
        "top: cancel after copying {}; exc={}:\n  files={}\n  copiedFiles={}",
        bytes_to_string(core.tot_bytes_copied.get()),
        exc.as_ref()
            .map_or_else(|| "null".to_string(), |exc| java_to_string(exc)),
        core.files
            .as_ref()
            .map_or_else(|| "null".to_string(), |f| collection_to_string(f.keys())),
        core.copied_files
            .with(|copied| collection_to_string(copied.keys())),
    ));

    core.exc.set(Some(exc.unwrap_or_else(throwable)));
    core.cancel_reason.set(Some(reason.to_string()));

    // Delete all temp files we wrote:
    IOUtils::delete_files_ignoring_exceptions_in(&*dest.node_core().dir, copied_values(core));

    abandon_current(core, &*dest)
}
