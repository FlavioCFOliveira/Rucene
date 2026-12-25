//! Port of `org.apache.lucene.replicator.nrt.ReplicaNode`.
//!
//! # Lock order
//!
//! The monitors each `synchronized` block and method of `ReplicaNode.java`,
//! `CopyJob.java` and `CopyOneFile.java` takes, in order. A monitor on the
//! right is taken while those on its left are held. `deleter` is the monitor
//! of the [`ReplicaFileDeleter`], taken by each call on it; `mergeCopyJobs`
//! and `pendingMergeFiles` are `Collections.synchronizedSet`s, which lock
//! themselves for each call.
//!
//! | Java | Monitors |
//! |---|---|
//! | `ReplicaNode.java:125` `start` | replica → `deleter`; through `runBlocking`, `finish` and `cancel`: job; through `commit` (`:331`): `commitLock` |
//! | `ReplicaNode.java:352` `commit` | `commitLock` → `deleter` (`:395-397`) |
//! | `ReplicaNode.java:356` in `commit` | `commitLock` → replica → `deleter` |
//! | `ReplicaNode.java:418` in `finishNRTCopy` | replica → `deleter`; replica → `pendingMergeFiles` |
//! | `ReplicaNode.java:536` `newNRTPoint` | replica → `pendingMergeFiles`, `deleter` (`maybeNewPrimary`); replica → new job → previous job → `deleter` (`transferAndCancel`) |
//! | `ReplicaNode.java:629` in `newNRTPoint` | replica → `mergeCopyJobs` → merge job → `deleter` (`cancel`) |
//! | `ReplicaNode.java:664` `isCopying` | replica |
//! | `ReplicaNode.java:680` in `close` | replica → current job → `deleter` (`cancel`) |
//! | `ReplicaNode.java:687` in `close` | replica → `pendingMergeFiles`; replica → `deleter` |
//! | `ReplicaNode.java:712` `maybeNewPrimary` | replica → `pendingMergeFiles`; replica → `deleter` |
//! | `ReplicaNode.java:736` `launchPreCopyMerge` | replica → `pendingMergeFiles`; replica → job (`start`); replica → `mergeCopyJobs` |
//! | `ReplicaNode.java:767` in `OnceDone.run` | the callback object, **not** the replica → job → `deleter` (`cancel`); callback → `pendingMergeFiles` |
//! | `CopyJob.java:101` `transferAndCancel` | job → previous job (`:102`) → job again (`:114`, reentrant) → `deleter` |
//!
//! `CopyJob.cancel` (`CopyJob.java:225`) and `CopyOneFile` lock nothing
//! themselves. `start` holds the replica and enters `commitLock`, while
//! `commit` holds `commitLock` and enters the replica: Lucene's own order,
//! which cannot deadlock as long as nobody commits a node before `start` has
//! returned, as its contract asks.
//!
//! The locks of the port that Java does not have add no order of their own.
//! Those of [`Field`], of the wrapped collections and of the `FileDeleter`'s
//! counts last for one access.
//! Those of a `CopyOneFile`'s buffer, input and output are taken in that
//! order, over calls to the input and the output only. Those of two shared
//! `SegmentInfos` are never held at once.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use rucene::error::{LuceneError, Result};
use rucene::index::index_file_names::PENDING_SEGMENTS;
use rucene::index::{SegmentInfos, SharedSegmentInfos, Term, WRITE_LOCK_NAME};
use rucene::search::{SearcherFactory, TermQuery};
use rucene::store::{
    BufferedChecksumIndexInput, ByteBuffersDataInput, ByteBuffersIndexInput, Directory, IOContext,
    IndexOutput, Lock, DEFAULT_IO_CONTEXT,
};
use rucene::util::extra::{java_parse_long, java_parse_long_radix};
use rucene::util::java_collections::{JavaHashMap, JavaHashSet, JavaStringMap};
use rucene::util::java_fmt::format_fixed;
use rucene::util::print_stream::PrintStream;
use rucene::util::{nano_time, BytesRef, IOUtils, Version};

use super::copy_job::{replica, CopyJob, OnceDone};
use super::copy_state::CopyState;
use super::file_meta_data::{FileMetaData, FileMetaDataMap};
use super::monitor::{Monitor, Synchronized};
use super::node::{bytes_to_string, Node, NodeCore, PRIMARY_GEN_KEY, VERSION_KEY};
use super::node_communication_exception::NodeCommunicationException;
use super::replica_file_deleter::ReplicaFileDeleter;
use super::segment_infos_searcher_manager::SegmentInfosSearcherManager;
use crate::jdk::{
    catch_throwable, collection_to_string, java_assert, java_message, java_to_string,
    print_stack_trace, rethrow_always, runtime_exception, throw_shared, try_finally, Field,
};

/// One of the closeables `IOUtils.close(Closeable...)` closes.
type Close<'a> = Box<dyn FnOnce() -> Result<()> + 'a>;

/// The fields of the abstract class `ReplicaNode` (`ReplicaNode.java:63-86`,
/// `:347`, `:881`).
pub struct ReplicaNodeCore {
    node: NodeCore,
    /// Java's `this`, set by [`init`].
    this: OnceLock<Weak<dyn ReplicaNode>>,
    deleter: OnceLock<ReplicaFileDeleter>,
    /// IncRef'd files in the current commit point.
    last_commit_files: Field<JavaHashSet>,
    /// IncRef'd files in the current NRT point (`ReplicaNode.java:71`).
    pub last_nrt_files: Field<JavaHashSet>,
    /// Currently running merge pre-copy jobs (`ReplicaNode.java:74`): a set
    /// by identity, whose iteration order Java leaves unspecified.
    pub merge_copy_jobs: Synchronized<Vec<Arc<dyn CopyJob>>>,
    /// Non-null when we are currently copying files from a new NRT point
    /// (`ReplicaNode.java:77`).
    pub cur_nrt_copy: Field<Option<Arc<dyn CopyJob>>>,
    /// We hold this to ensure an external IndexWriter cannot also open on our
    /// directory.
    write_file_lock: OnceLock<Box<dyn Lock>>,
    /// Merged segment files that we pre-copied, but have not yet made visible
    /// in a new NRT point; package-private in Java (`ReplicaNode.java:83`).
    pub pending_merge_files: Synchronized<JavaHashSet>,
    /// Primary gen last time we successfully replicated
    /// (`ReplicaNode.java:86`).
    pub last_primary_gen: Field<i64>,
    /// The package-private `commitLock` (`ReplicaNode.java:347`).
    pub commit_lock: Monitor,
    /// `(SegmentInfosSearcherManager) mgr`: the object `NodeCore.mgr` holds
    /// the `ReferenceManager` of.
    segment_infos_mgr: Field<Option<Arc<SegmentInfosSearcherManager>>>,
    /// The keys of `copying` (`ReplicaNode.java:881`).
    copying: Field<HashSet<String>>,
}

impl ReplicaNodeCore {
    /// The assignments of `ReplicaNode(int, Directory, SearcherFactory,
    /// PrintStream)` and of its superclass (`ReplicaNode.java:91`). The node
    /// is built when [`init`] has run the rest of the constructor.
    pub fn new(
        id: i32,
        dir: Arc<dyn Directory>,
        searcher_factory: Option<Arc<dyn SearcherFactory>>,
        print_stream: Option<Arc<dyn PrintStream>>,
    ) -> Self {
        Self {
            node: NodeCore::new(id, dir, searcher_factory, print_stream, false),
            this: OnceLock::new(),
            deleter: OnceLock::new(),
            last_commit_files: Field::default(),
            last_nrt_files: Field::default(),
            merge_copy_jobs: Synchronized::default(),
            cur_nrt_copy: Field::new(None),
            write_file_lock: OnceLock::new(),
            pending_merge_files: Synchronized::default(),
            last_primary_gen: Field::new(0),
            commit_lock: Monitor::new(),
            segment_infos_mgr: Field::new(None),
            copying: Field::default(),
        }
    }

    /// The fields of the superclass `Node`: what a subclass returns from
    /// [`Node::node_core`].
    pub fn node(&self) -> &NodeCore {
        &self.node
    }

    /// The package-private `ReplicaNode.deleter` (`ReplicaNode.java:65`), to
    /// call a method on it.
    ///
    /// # Errors
    ///
    /// Java's `NullPointerException` while it is `null`.
    pub fn deleter(&self) -> Result<&ReplicaFileDeleter> {
        self.deleter.get().ok_or_else(LuceneError::null_pointer)
    }

    /// Java's `this`, for the objects that refer to the node: what a
    /// subclass's [`ReplicaNode::new_copy_job`] hands to its job.
    ///
    /// # Errors
    ///
    /// `IllegalStateException` before [`init`] ran, which Java's constructor
    /// rules out; `AlreadyClosedException` once the node is being dropped.
    pub fn this(&self) -> Result<Arc<dyn ReplicaNode>> {
        replica(
            self.this
                .get()
                .ok_or_else(|| LuceneError::illegal_state("replica_node::init has not run"))?,
        )
    }

    /// `((SegmentInfosSearcherManager) mgr)`, to call a method on it.
    fn segment_infos_mgr(&self) -> Result<Arc<SegmentInfosSearcherManager>> {
        self.segment_infos_mgr
            .get()
            .ok_or_else(LuceneError::null_pointer)
    }

    /// `lastNRTFiles.toString()`.
    fn last_nrt_files_text(&self) -> String {
        self.last_nrt_files
            .with(|files| collection_to_string(files.iter()))
    }

    /// `lastCommitFiles.toString()`.
    fn last_commit_files_text(&self) -> String {
        self.last_commit_files
            .with(|files| collection_to_string(files.iter()))
    }

    /// `pendingMergeFiles.toString()`.
    fn pending_merge_files_text(&self) -> String {
        self.pending_merge_files
            .with(|files| collection_to_string(files.iter()))
    }
}

/// Replica node, that pulls index changes from the primary node by copying
/// newly flushed or merged index files.
///
/// Equivalent to the abstract class `ReplicaNode` (`ReplicaNode.java:63`). A
/// subclass's constructor builds the [`ReplicaNodeCore`] and the node, then
/// calls [`init`] and [`ReplicaNode::start`]; its [`Node`] implementation
/// calls [`commit`], [`is_closed`] and [`close`].
pub trait ReplicaNode: Node {
    /// The fields of the class.
    fn replica_core(&self) -> &ReplicaNodeCore;

    /// Start up this replica, which possibly requires heavy copying of files
    /// from the primary node, if we were down for a long time.
    ///
    /// Equivalent to `start(long)` (`ReplicaNode.java:125`).
    ///
    /// # Errors
    ///
    /// Java's `IllegalStateException` when the node was started before;
    /// otherwise propagates any failure, after printing its stack trace or,
    /// when the message starts with `replica cannot start`, closing the
    /// directory. A checked exception that is not an `IOException` is wrapped
    /// in a `RuntimeException`.
    fn start(&self, cur_primary_gen: i64) -> Result<()> {
        start(self, cur_primary_gen)
    }

    /// Switches to the new NRT point once `job` finished copying its files, or
    /// forgets the job when it failed.
    ///
    /// Equivalent to `finishNRTCopy(CopyJob, long)` (`ReplicaNode.java:405`).
    ///
    /// # Errors
    ///
    /// Propagates what renaming the files, opening the reader and deleting the
    /// old files raise.
    fn finish_nrt_copy(&self, job: &Arc<dyn CopyJob>, start_ns: i64) -> Result<()> {
        finish_nrt_copy(self, job, start_ns)
    }

    /// Start a background copying job, to copy the specified files from the
    /// current primary node. If files is null then the latest copy state
    /// should be copied. If prevJob is not null, then the new copy job is
    /// replacing it and should 1) cancel the previous one, and 2) optionally
    /// salvage e.g. partially copied and, shared with the new copy job, files.
    ///
    /// Equivalent to the abstract `newCopyJob(String, Map, Map, boolean,
    /// OnceDone)` (`ReplicaNode.java:514`).
    ///
    /// # Errors
    ///
    /// A [`NodeCommunicationException`] when the primary cannot be reached;
    /// otherwise propagates what building the job raises.
    fn new_copy_job(
        &self,
        reason: &str,
        files: Option<FileMetaDataMap>,
        prev_files: Option<FileMetaDataMap>,
        high_priority: bool,
        once_done: Option<Arc<dyn OnceDone>>,
    ) -> Result<Arc<dyn CopyJob>>;

    /// Runs this job async'd.
    ///
    /// Equivalent to the abstract `launch(CopyJob)` (`ReplicaNode.java:523`).
    ///
    /// # Errors
    ///
    /// Raises the unchecked exceptions Java's method may throw.
    fn launch(&self, job: Arc<dyn CopyJob>) -> Result<()>;

    /// Tell primary we (replica) just started, so primary can tell us to warm
    /// any already warming merges. This lets us keep low nrt refresh time for
    /// the first nrt sync after we started.
    ///
    /// Equivalent to the abstract `sendNewReplica()` (`ReplicaNode.java:529`).
    ///
    /// # Errors
    ///
    /// Propagates what sending the message raises: the start fails.
    fn send_new_replica(&self) -> Result<()>;

    /// Call this to notify this replica node that a new NRT infos is available
    /// on the primary. We kick off a job (runs in the background) to copy
    /// files across, and open a new reader once that's done. `None` when there
    /// is nothing to copy or the primary cannot be reached.
    ///
    /// Equivalent to `newNRTPoint(long, long)` (`ReplicaNode.java:536`).
    ///
    /// # Errors
    ///
    /// Java's `AlreadyClosedException` once the node is closing; otherwise
    /// propagates what building and starting the job raise.
    fn new_nrt_point(
        &self,
        new_primary_gen: i64,
        version: i64,
    ) -> Result<Option<Arc<dyn CopyJob>>> {
        new_nrt_point(self, new_primary_gen, version)
    }

    /// Equivalent to `isCopying()` (`ReplicaNode.java:664`).
    fn is_copying(&self) -> bool {
        let _guard = self.synchronized();
        self.replica_core().cur_nrt_copy.with(|job| job.is_some())
    }

    /// Called when the primary changed.
    ///
    /// Equivalent to `maybeNewPrimary(long)` (`ReplicaNode.java:712`).
    ///
    /// # Errors
    ///
    /// Propagates what deleting the pre-copied files raises.
    fn maybe_new_primary(&self, new_primary_gen: i64) -> Result<()> {
        maybe_new_primary(self, new_primary_gen)
    }

    /// Starts a job that copies the files of a merged segment before the
    /// primary publishes it; `finished` is set when the job is done.
    ///
    /// Equivalent to `launchPreCopyMerge(AtomicBoolean, long, Map)`
    /// (`ReplicaNode.java:736`).
    ///
    /// # Errors
    ///
    /// Propagates what building and starting the job raise.
    fn launch_pre_copy_merge(
        &self,
        finished: Arc<AtomicBool>,
        new_primary_gen: i64,
        files: FileMetaDataMap,
    ) -> Result<Arc<dyn CopyJob>> {
        launch_pre_copy_merge(self, finished, new_primary_gen, files)
    }

    /// Creates the temporary file a copy writes to. As in Lucene, the
    /// `io_context` argument is ignored: the directory gets
    /// `IOContext.DEFAULT`.
    ///
    /// Equivalent to `createTempOutput(String, String, IOContext)`
    /// (`ReplicaNode.java:831`); an override calls [`create_temp_output`] for
    /// `super`.
    ///
    /// # Errors
    ///
    /// Propagates what the directory raises.
    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        io_context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        create_temp_output(self, prefix, suffix, io_context)
    }

    /// Compares incoming per-file identity (id, checksum, header, footer)
    /// versus what we have locally and returns the subset of the incoming
    /// files that need copying. `files` is `None` for `null`, and so is the
    /// metadata of a file the primary could not read.
    ///
    /// Equivalent to `getFilesToCopy(Map)` (`ReplicaNode.java:840`).
    ///
    /// # Errors
    ///
    /// Java's `NullPointerException` when `files`, or the metadata of a file
    /// that exists locally, is `null`; propagates what reading the local files
    /// raises.
    fn get_files_to_copy(
        &self,
        files: Option<&JavaHashMap<Option<Arc<FileMetaData>>>>,
    ) -> Result<Vec<(String, Option<Arc<FileMetaData>>)>> {
        let files = files.ok_or_else(LuceneError::null_pointer)?;
        let mut to_copy = Vec::new();
        for (file_name, file_meta_data) in files.iter() {
            if !file_is_identical(self, file_name, file_meta_data.as_deref())? {
                to_copy.push((file_name.clone(), file_meta_data.clone()));
            }
        }

        Ok(to_copy)
    }

    // Used only to catch bugs, ensuring a given file name is only ever being
    // copied bye one job:

    /// Records that a job copies the file `name`.
    ///
    /// Equivalent to `startCopyFile(String)` (`ReplicaNode.java:884`).
    ///
    /// # Errors
    ///
    /// Java's `IllegalStateException` when another copy of the file runs.
    fn start_copy_file(&self, name: &str) -> Result<()> {
        if !self
            .replica_core()
            .copying
            .with(|copying| copying.insert(name.to_string()))
        {
            return Err(LuceneError::illegal_state(format!(
                "file {name} is being copied in two places!"
            )));
        }
        Ok(())
    }

    /// Records that the copy of the file `name` ended.
    ///
    /// Equivalent to `finishCopyFile(String)` (`ReplicaNode.java:890`).
    ///
    /// # Errors
    ///
    /// Java's `IllegalStateException` when no copy of the file runs.
    fn finish_copy_file(&self, name: &str) -> Result<()> {
        if !self
            .replica_core()
            .copying
            .with(|copying| copying.remove(name))
        {
            return Err(LuceneError::illegal_state(format!(
                "file {name} was not actually being copied?"
            )));
        }
        Ok(())
    }
}

/// Runs the body of the constructor `ReplicaNode(int, Directory,
/// SearcherFactory, PrintStream)` (`ReplicaNode.java:93-118`): takes the write
/// lock of the directory and builds the file deleter.
///
/// # Errors
///
/// Java's `IllegalArgumentException` when the directory still has files to
/// delete; nothing is then logged or closed. Any later failure prints its
/// stack trace and closes `this` through the overridden [`Node::close`]. As in
/// Lucene, that close stops at the `NullPointerException` of the searcher
/// manager that does not exist yet, which is swallowed: the write lock, when
/// it was taken, is not released, and the directory is not closed.
pub fn init(this: &Arc<dyn ReplicaNode>) -> Result<()> {
    let core = this.replica_core();
    let _ = core.this.set(Arc::downgrade(this));
    let dir = &core.node.dir;

    if !dir.get_pending_deletions()?.is_empty() {
        return Err(LuceneError::illegal_argument(format!(
            "Directory {} still has pending deleted files; cannot initialize IndexWriter",
            dir.directory_to_string()
        )));
    }

    let outcome = catch_throwable(|| {
        this.message(&format!(
            "top: init replica dir={}",
            dir.directory_to_string()
        ));

        // Obtain a write lock on this index since we "act like" an
        // IndexWriter, to prevent any other IndexWriter or ReplicaNode from
        // using it:
        let _ = core.write_file_lock.set(dir.obtain_lock(WRITE_LOCK_NAME)?);

        core.node.state.set("init");
        let node: Weak<dyn Node> = Arc::<dyn ReplicaNode>::downgrade(this);
        let _ = core
            .deleter
            .set(ReplicaFileDeleter::new(node, Arc::clone(dir)));
        Ok(())
    });
    let Err(t) = outcome else {
        return Ok(());
    };
    try_finally(
        || {
            this.message("exc on init:");
            print_stack_trace(core.node.print_stream.as_ref(), &t)?;
            Err(t)
        },
        || IOUtils::close_while_handling_exception([Some(|| this.close())]),
    )
}

/// The body of `ReplicaNode.start` (`ReplicaNode.java:125-345`), which an
/// override calls as `super.start(curPrimaryGen)`.
///
/// # Errors
///
/// See [`ReplicaNode::start`].
pub fn start<N: ReplicaNode + ?Sized>(this: &N, cur_primary_gen: i64) -> Result<()> {
    let _guard = this.synchronized();
    let core = this.replica_core();

    if core.node.state.get() != "init" {
        return Err(LuceneError::illegal_state("already started"));
    }

    this.message("top: now start");
    if let Err(t) = catch_throwable(|| start_locked(this, cur_primary_gen)) {
        // `Objects.toString(t.getMessage())`.
        let message = java_message(&t).unwrap_or_else(|| "null".to_string());
        if !message.starts_with("replica cannot start") {
            this.message("exc on start:");
            print_stack_trace(core.node.print_stream.as_ref(), &t)?;
        } else {
            core.node.dir.close()?;
        }
        return Err(rethrow_always(Arc::new(t)));
    }
    Ok(())
}

/// The `try` block of `start` (`ReplicaNode.java:132-335`).
fn start_locked<N: ReplicaNode + ?Sized>(this: &N, cur_primary_gen: i64) -> Result<()> {
    let core = this.replica_core();
    let dir = &core.node.dir;
    let deleter = core.deleter()?;

    // Figure out what state our local index is in now:
    let segments_file_name = SegmentInfos::get_last_commit_segments_file_name_dir(&**dir)?;

    // Also look for any pending_segments_N, in case we crashed mid-commit.  We
    // must "inflate" our infos gen to at least this, since otherwise we may
    // wind up re-using the pending_segments_N file name on commit, and then
    // our deleter can get angry because it still wants to delete this file:
    let mut max_pending_gen = -1i64;
    for file_name in dir.list_all()? {
        if let Some(rest) = file_name.strip_prefix(PENDING_SEGMENTS) {
            let gen = parse_pending_generation(&file_name, rest)?;
            if gen > max_pending_gen {
                max_pending_gen = gen;
            }
        }
    }

    let mut infos;
    match &segments_file_name {
        None => {
            // No index here yet:
            infos = SegmentInfos::new(i32::from(Version::LATEST.major))?;
            this.message("top: init: no segments in index");
        }
        Some(segments_file_name) => {
            this.message(&format!(
                "top: init: read existing segments commit {segments_file_name}"
            ));
            infos = SegmentInfos::read_commit(Arc::clone(dir), segments_file_name)?;
            this.message(&format!(
                "top: init: segments: {infos} version={}",
                infos.version()
            ));
            let index_files = infos.files_ordered(false)?;

            core.last_commit_files.with(|files| {
                files.insert(segments_file_name.clone());
                files.extend(index_files.iter().map(|name| name.to_string()));
            });

            // Always protect the last commit:
            deleter.inc_ref(core.last_commit_files.get());

            core.last_nrt_files
                .with(|files| files.extend(index_files.iter().map(|name| name.to_string())));
            deleter.inc_ref(core.last_nrt_files.get());
            this.message(&format!(
                "top: commitFiles={}",
                core.last_commit_files_text()
            ));
            this.message(&format!("top: nrtFiles={}", core.last_nrt_files_text()));
        }
    }

    this.message(&format!(
        "top: delete unknown files on init: all files={}",
        collection_to_string(dir.list_all()?)
    ));
    deleter.delete_unknown_files(segments_file_name.as_deref())?;
    this.message(&format!(
        "top: done delete unknown files on init: all files={}",
        collection_to_string(dir.list_all()?)
    ));

    let my_primary_gen = match infos.user_data().get(PRIMARY_GEN_KEY) {
        None => {
            java_assert!(infos.size() == 0);
            -1
        }
        Some(s) => {
            java_parse_long(s).ok_or_else(|| LuceneError::number_format_for_input_string(s, 10))?
        }
    };
    this.message(&format!("top: myPrimaryGen={my_primary_gen}"));

    let do_commit;

    if infos.size() > 0 && my_primary_gen != -1 && my_primary_gen != cur_primary_gen {
        java_assert!(my_primary_gen < cur_primary_gen);

        // Primary changed while we were down.  In this case, we must sync from
        // primary before opening a reader, because it's possible current files
        // we have will need to be overwritten with different ones (if index
        // rolled back and "forked"), and we can't overwrite open files on
        // Windows:

        let init_sync_start_ns = nano_time();

        this.message(&format!(
            "top: init: primary changed while we were down myPrimaryGen={my_primary_gen} vs \
             curPrimaryGen={cur_primary_gen}; sync now before mgr init"
        ));

        // We may need to overwrite files referenced by our latest commit,
        // either right now on initial sync, or on a later sync.  To make sure
        // the index is never even in an "apparently" corrupt state (where an
        // old segments_N references invalid files) we forcefully remove the
        // commit now, and refuse to start the replica if this delete fails:
        let segments_file_name = segments_file_name
            .as_deref()
            .ok_or_else(LuceneError::null_pointer)?;
        this.message(&format!(
            "top: now delete starting commit point {segments_file_name}"
        ));

        // If this throws exc (e.g. due to virus checker), we cannot start this
        // replica:
        java_assert!(deleter.get_ref_count(segments_file_name) == 1);
        deleter.dec_ref([segments_file_name])?;

        if !dir.get_pending_deletions()?.is_empty() {
            // If e.g. virus checker blocks us from deleting, we absolutely
            // cannot start this node else there is a definite window during
            // which if we carsh, we cause corruption:
            return Err(LuceneError::unchecked(
                "java.lang.RuntimeException",
                format!(
                    "replica cannot start: existing segments file={segments_file_name} must be \
                     removed in order to start, but the file delete failed"
                ),
            ));
        }

        // So we don't later try to decRef it (illegally) again:
        let did_remove = core
            .last_commit_files
            .with(|files| files.remove(segments_file_name));
        java_assert!(did_remove);

        // Try until we succeed in copying over the latest NRT point:
        let job = loop {
            let job = this.new_copy_job(
                &format!(
                    "sync on startup replica={} myVersion={}",
                    this.name(),
                    infos.version()
                ),
                None,
                None,
                true,
                None,
            )?;
            job.start()?;

            this.message(&format!(
                "top: init: sync sis.version={}",
                copy_state_of(&job)?.version()
            ));

            // Force this copy job to finish while we wait, now.  Note that
            // this can be very time consuming!
            // NOTE: newNRTPoint detects we are still in init (mgr is null) and
            // does not cancel our copy if a flush happens
            match job.run_blocking().and_then(|()| job.finish()) {
                // Success!
                Ok(()) => break job,
                Err(ioe) if ioe.is_io_exception() => {
                    let ioe = Arc::new(ioe);
                    job.cancel("startup failed", Some(Arc::clone(&ioe)))?;
                    if java_message(&ioe)
                        .ok_or_else(LuceneError::null_pointer)?
                        .contains("checksum mismatch after file copy")
                    {
                        // OK-ish
                        this.message(&format!(
                            "top: failed to copy: {}; retrying",
                            java_to_string(&ioe)
                        ));
                    } else {
                        return Err(throw_shared(ioe));
                    }
                }
                Err(e) => return Err(e),
            }
        };

        let copy_state = copy_state_of(&job)?;
        core.last_primary_gen.set(copy_state.primary_gen());

        let mut sync_infos = read_copied_infos(dir, &copy_state)?;

        // Must always commit to a larger generation than what's currently in
        // the index:
        sync_infos.update_generation(&infos);
        infos = sync_infos;

        java_assert!(infos.version() == copy_state.version());
        this.message(&format!("  version={} segments={infos}", infos.version()));
        this.message(&format!(
            "top: init: incRef nrtFiles={}",
            collection_to_string(job.get_file_names())
        ));
        deleter.inc_ref(job.get_file_names());
        this.message(&format!(
            "top: init: decRef lastNRTFiles={}",
            core.last_nrt_files_text()
        ));
        deleter.dec_ref(core.last_nrt_files.get())?;

        core.last_nrt_files.with(|files| {
            files.clear();
            files.extend(job.get_file_names());
        });

        this.message(&format!(
            "top: init: set lastNRTFiles={}",
            core.last_nrt_files_text()
        ));
        core.node
            .last_file_meta_data
            .set(Some(Arc::clone(copy_state.files())));
        this.message(&format!(
            "top: {}: start: done sync: took {}s for {}, opened NRT reader version={}",
            core.node.id,
            seconds_since(init_sync_start_ns),
            bytes_to_string(job.get_total_bytes_copied()),
            copy_state.version()
        ));

        do_commit = true;
    } else {
        do_commit = false;
        core.last_primary_gen.set(cur_primary_gen);
        this.message("top: same primary as before");
    }

    if infos.generation() < max_pending_gen {
        this.message(&format!(
            "top: move infos generation from {} to {max_pending_gen}",
            infos.generation()
        ));
        infos.set_next_write_generation(max_pending_gen)?;
    }

    // Notify primary we started, to give it a chance to send any warming
    // merges our way to reduce NRT latency of first sync:
    this.send_new_replica()?;

    // Finally, we are open for business, since our index now "agrees" with the
    // primary:
    let mgr = Arc::new(SegmentInfosSearcherManager::new(
        Arc::clone(dir),
        Arc::<dyn ReplicaNode>::downgrade(&core.this()?),
        SharedSegmentInfos::new(infos),
        core.node.searcher_factory.clone(),
    )?);
    core.segment_infos_mgr.set(Some(Arc::clone(&mgr)));
    core.node.mgr.set(Some(Arc::clone(mgr.manager())));

    // Must commit after init mgr:
    if do_commit {
        // Very important to commit what we just sync'd over, because we
        // removed the pre-existing commit point above if we had to overwrite
        // any files it referenced:
        this.commit()?;
    }

    this.message("top: done start");
    core.node.state.set("idle");
    Ok(())
}

/// `Long.parseLong(fileName.substring(PENDING_SEGMENTS.length() + 1),
/// Character.MAX_RADIX)` (`ReplicaNode.java:146-148`), where `rest` is the
/// name after `pending_segments`.
fn parse_pending_generation(file_name: &str, rest: &str) -> Result<i64> {
    let mut chars = rest.chars();
    let Some(skipped) = chars.next() else {
        return Err(
            rucene::error::LuceneErrorKind::StringIndexOutOfBounds(format!(
                "Range [{}, {len}) out of bounds for length {len}",
                PENDING_SEGMENTS.len() + 1,
                len = file_name.len()
            ))
            .into(),
        );
    };
    let mut digits = chars.as_str().to_string();
    if skipped.len_utf16() == 2 {
        // Java skips half of the character: the other half is not a digit.
        digits.insert(0, char::REPLACEMENT_CHARACTER);
    }
    java_parse_long_radix(&digits, 36)
        .ok_or_else(|| LuceneError::number_format_for_input_string(&digits, 36))
}

/// `job.getCopyState()`, to call a method on it.
fn copy_state_of(job: &Arc<dyn CopyJob>) -> Result<Arc<CopyState>> {
    job.get_copy_state().ok_or_else(LuceneError::null_pointer)
}

/// `String.format("%.3f", (System.nanoTime() - startNS) / (double)
/// TimeUnit.SECONDS.toNanos(1))`.
fn seconds_since(start_ns: i64) -> String {
    format_fixed(
        nano_time().wrapping_sub(start_ns) as f64 / 1_000_000_000f64,
        3,
    )
}

/// `SegmentInfos.readCommit(dir, toIndexInput(copyState.infosBytes()),
/// copyState.gen())`: turns the bytes back to a `SegmentInfos`.
///
/// Includes the private `toIndexInput(byte[])` (`ReplicaNode.java:502`).
fn read_copied_infos(dir: &Arc<dyn Directory>, copy_state: &CopyState) -> Result<SegmentInfos> {
    let mut input = BufferedChecksumIndexInput::new(Box::new(ByteBuffersIndexInput::new(
        ByteBuffersDataInput::new(vec![copy_state.infos_bytes().to_vec()])?,
        "SegmentInfos",
    )));
    SegmentInfos::read_commit_input(
        Arc::clone(dir),
        &mut input,
        copy_state.gen(),
        Version::MIN_SUPPORTED_MAJOR,
    )
}

/// The body of `ReplicaNode.commit()` (`ReplicaNode.java:350`): what a
/// subclass's [`Node::commit`] calls.
///
/// # Errors
///
/// Java's `NullPointerException` before the node was started; otherwise
/// propagates what syncing the files and writing the commit raise.
pub fn commit<N: ReplicaNode + ?Sized>(this: &N) -> Result<()> {
    let core = this.replica_core();
    let dir = &core.node.dir;
    let deleter = core.deleter()?;

    let _commit_lock = core.commit_lock.synchronized();
    let infos;
    let index_files;

    {
        let _guard = this.synchronized();
        infos = core.segment_infos_mgr()?.get_current_infos();
        index_files = infos.lock().files_ordered(false)?;
        deleter.inc_ref(&index_files);
    }

    this.message(&format!(
        "top: commit primaryGen={} infos={infos} files={}",
        core.last_primary_gen.get(),
        collection_to_string(index_files.iter().map(|name| name.as_str()))
    ));

    // fsync all index files we are now referencing
    let names: Vec<&str> = index_files.iter().map(|name| name.as_str()).collect();
    dir.sync(&names)?;

    let mut commit_data: JavaHashMap<String> = JavaHashMap::new();
    commit_data.insert(
        PRIMARY_GEN_KEY.to_string(),
        core.last_primary_gen.get().to_string(),
    );
    commit_data.insert(
        VERSION_KEY.to_string(),
        this.get_current_searching_version()?.to_string(),
    );
    infos.set_user_data(JavaStringMap::from(commit_data.clone()), false);

    // write and fsync a new segments_N
    infos.commit(&**dir)?;

    // Notify current infos (which may have changed while we were doing
    // dir.sync above) what generation we are up to; this way future commits
    // are guaranteed to go to the next (unwritten) generations:
    core.segment_infos_mgr()?
        .get_current_infos()
        .update_generation(&infos);
    let segments_file_name = infos
        .segments_file_name()
        .ok_or_else(LuceneError::null_pointer)?;
    this.message(&format!(
        "top: commit wrote segments file {segments_file_name} version={} sis={infos} \
         commitData={commit_data}",
        infos.version()
    ));
    deleter.inc_ref([&segments_file_name]);
    this.message(&format!(
        "top: commit decRef lastCommitFiles={}",
        core.last_commit_files_text()
    ));
    deleter.dec_ref(core.last_commit_files.get())?;
    core.last_commit_files.with(|files| {
        files.clear();
        files.extend(names.iter().map(|name| name.to_string()));
        files.insert(segments_file_name);
    });
    this.message(&format!(
        "top: commit version={} files now {}",
        infos.version(),
        core.last_commit_files_text()
    ));
    Ok(())
}

/// The body of `ReplicaNode.finishNRTCopy` (`ReplicaNode.java:405-500`), which
/// an override calls as `super.finishNRTCopy(job, startNS)`.
///
/// # Errors
///
/// See [`ReplicaNode::finish_nrt_copy`].
pub fn finish_nrt_copy<N: ReplicaNode + ?Sized>(
    this: &N,
    job: &Arc<dyn CopyJob>,
    start_ns: i64,
) -> Result<()> {
    let core = this.replica_core();
    let copy_state = copy_state_of(job)?;
    this.message(&format!(
        "top: finishNRTCopy: version={}{} job={}",
        copy_state.version(),
        if job.get_failed() { " FAILED" } else { "" },
        job.to_java_string()
    ));

    // NOTE: if primary crashed while we were still copying then the job will
    // hit an exc trying to read bytes for the files from the primary node, and
    // the job will be marked as failed here:

    {
        let _guard = this.synchronized();
        if core.node.state.get() == "syncing" {
            core.node.state.set("idle");
        }

        if core
            .cur_nrt_copy
            .get()
            .is_some_and(|current| Arc::ptr_eq(&current, job))
        {
            this.message(&format!(
                "top: now clear curNRTCopy; job={}",
                job.to_java_string()
            ));
            core.cur_nrt_copy.set(None);
        } else {
            java_assert!(job.get_failed());
            this.message(&format!(
                "top: skip clear curNRTCopy: we were cancelled; job={}",
                job.to_java_string()
            ));
        }

        if job.get_failed() {
            return Ok(());
        }

        // Does final file renames:
        job.finish()?;

        // Turn byte[] back to SegmentInfos:
        let infos = SharedSegmentInfos::new(read_copied_infos(&core.node.dir, &copy_state)?);
        java_assert!(infos.version() == copy_state.version());

        this.message(&format!("  version={} segments={infos}", infos.version()));

        // Cutover to new searcher:
        core.segment_infos_mgr()?.set_current_infos(infos)?;

        // Must first incRef new NRT files, then decRef old ones, to make sure
        // we don't remove an NRT file that's in common to both:
        let deleter = core.deleter()?;
        let new_files = copy_state.files();
        this.message(&format!(
            "top: incRef newNRTFiles={}",
            collection_to_string(new_files.keys())
        ));
        deleter.inc_ref(new_files.keys());

        // If any of our new files were previously copied merges, we clear them
        // now, so we don't try to later delete a non-existent file:
        core.pending_merge_files.with(|files| {
            for file_name in new_files.keys() {
                files.remove(file_name);
            }
        });
        this.message(&format!(
            "top: after remove from pending merges pendingMergeFiles={}",
            core.pending_merge_files_text()
        ));

        this.message(&format!(
            "top: decRef lastNRTFiles={}",
            core.last_nrt_files_text()
        ));
        deleter.dec_ref(core.last_nrt_files.get())?;
        core.last_nrt_files.with(|files| {
            files.clear();
            files.extend(new_files.keys().cloned());
        });
        this.message(&format!(
            "top: set lastNRTFiles={}",
            core.last_nrt_files_text()
        ));

        // At this point we can remove any completed merge segment files that
        // we still do not reference.  This can happen when a merge finishes,
        // copies its files out to us, but is then merged away (or dropped due
        // to 100% deletions) before we ever cutover to it in an NRT point:
        let completed_merge_files = copy_state.completed_merge_files();
        if !completed_merge_files.is_empty() {
            this.message(&format!(
                "now remove-if-not-ref'd completed merge files: {}",
                collection_to_string(completed_merge_files.iter())
            ));
            for file_name in completed_merge_files.iter() {
                if core
                    .pending_merge_files
                    .with(|files| files.contains(file_name))
                {
                    core.pending_merge_files
                        .with(|files| files.remove(file_name));
                    deleter.delete_if_no_ref(file_name)?;
                }
            }
        }

        core.node
            .last_file_meta_data
            .set(Some(Arc::clone(copy_state.files())));
    }

    let mgr = core.node.mgr()?;
    let s = mgr.acquire()?;
    let marker_count = try_finally(
        || {
            s.searcher().count(Arc::new(TermQuery::new(Term::new(
                "marker",
                BytesRef::new(b"marker".to_vec()),
            ))))
        },
        || mgr.release(Arc::clone(&s)),
    )?;

    this.message(&format!(
        "top: done sync: took {}s for {}, opened NRT reader version={} markerCount={marker_count}",
        seconds_since(start_ns),
        bytes_to_string(job.get_total_bytes_copied()),
        copy_state.version()
    ));
    Ok(())
}

/// The anonymous `OnceDone` of `newNRTPoint` (`ReplicaNode.java:593-602`).
struct FinishNrtCopy {
    replica: Weak<dyn ReplicaNode>,
    start_ns: i64,
}

impl OnceDone for FinishNrtCopy {
    fn run(&self, job: &Arc<dyn CopyJob>) -> Result<()> {
        match replica(&self.replica)?.finish_nrt_copy(job, self.start_ns) {
            Err(ioe) if ioe.is_io_exception() => Err(runtime_exception(Arc::new(ioe))),
            outcome => outcome,
        }
    }
}

/// The body of `ReplicaNode.newNRTPoint` (`ReplicaNode.java:536-662`), which an
/// override calls as `super.newNRTPoint(newPrimaryGen, version)`.
///
/// **Divergence from Lucene 10.6.1.** Java ends with `launch(curNRTCopy)`, and
/// an override of `launch` meets a `null` there when the field was cleared in
/// between. [`ReplicaNode::launch`] takes a job that exists, so the
/// `NullPointerException` is raised here, before `launch` is called.
///
/// # Errors
///
/// See [`ReplicaNode::new_nrt_point`].
pub fn new_nrt_point<N: ReplicaNode + ?Sized>(
    this: &N,
    new_primary_gen: i64,
    version: i64,
) -> Result<Option<Arc<dyn CopyJob>>> {
    let _guard = this.synchronized();
    let core = this.replica_core();
    let state = &core.node.state;

    if this.is_closed() {
        return Err(LuceneError::already_closed(format!(
            "this replica is closed: state={}",
            state.get()
        )));
    }

    // Cutover (possibly) to new primary first, so we discard any pre-copied
    // merged segments up front, before checking for which files need copying.
    // While it's possible the pre-copied merged segments could still be useful
    // to us, in the case that the new primary is either the same primary (just
    // e.g. rebooted), or a promoted replica that had a newer NRT point than we
    // did that included the pre-copied merged segments, it's still a bit risky
    // to rely solely on checksum/file length to catch the difference, so we
    // defensively discard here and re-copy in that case:
    this.maybe_new_primary(new_primary_gen)?;

    // Caller should not "publish" us until we have finished .start():
    java_assert!(core.node.mgr.get().is_some());

    if state.get() == "idle" {
        state.set("syncing");
    }

    let cur_version = this.get_current_searching_version()?;

    this.message(&format!("top: start sync sis.version={version}"));

    if version == cur_version {
        // Caller releases the CopyState:
        this.message("top: new NRT point has same version as current; skipping");
        return Ok(None);
    }

    if version < cur_version {
        // This can happen, if two syncs happen close together, and due to
        // thread scheduling, the incoming older version runs after the newer
        // version
        this.message(&format!(
            "top: new NRT point (version={version}) is older than current \
             (version={cur_version}); skipping"
        ));
        return Ok(None);
    }

    let start_ns = nano_time();

    this.message("top: newNRTPoint");
    let job = match this.new_copy_job(
        &format!("NRT point sync version={version}"),
        None,
        core.node.last_file_meta_data.get(),
        true,
        Some(Arc::new(FinishNrtCopy {
            replica: Arc::downgrade(&core.this()?),
            start_ns,
        })),
    ) {
        Err(nce) if NodeCommunicationException::is_instance(&nce) => {
            // E.g. primary could crash/close when we are asking it for the
            // copy state:
            this.message(&format!(
                "top: ignoring communication exception creating CopyJob: {}",
                java_to_string(&nce)
            ));
            if state.get() == "syncing" {
                state.set("idle");
            }
            return Ok(None);
        }
        job => job?,
    };

    java_assert!(new_primary_gen == copy_state_of(&job)?.primary_gen());

    this.message(&format!(
        "top: newNRTPoint: job files={}",
        collection_to_string(job.get_file_names())
    ));

    if let Some(cur_nrt_copy) = core.cur_nrt_copy.get() {
        job.transfer_and_cancel(&*cur_nrt_copy)?;
        java_assert!(cur_nrt_copy.get_failed());
    }

    core.cur_nrt_copy.set(Some(Arc::clone(&job)));

    // From here on Java reads the field, not its local variable. Should it be
    // `null`, the exception Java's `launch(null)` raises is raised here.
    let cur_nrt_copy = || {
        core.cur_nrt_copy
            .get()
            .ok_or_else(LuceneError::null_pointer)
    };
    for file_name in cur_nrt_copy()?.get_file_names_to_copy() {
        java_assert!(
            !core
                .last_commit_files
                .with(|files| files.contains(&file_name)),
            "fileName={file_name} is in lastCommitFiles and is being copied?"
        );
        let _merge_copy_jobs = core.merge_copy_jobs.synchronized();
        for merge_job in core.merge_copy_jobs.with(|jobs| jobs.clone()) {
            if merge_job.get_file_names().contains(&file_name) {
                // TODO: we could maybe transferAndCancel here?  except CopyJob
                // can't transferAndCancel more than one currently
                this.message(&format!(
                    "top: now cancel merge copy job={}: file {file_name} is now being copied via \
                     NRT point",
                    merge_job.to_java_string()
                ));
                merge_job.cancel("newNRTPoint is copying over the same file", None)?;
            }
        }
    }

    match job.start() {
        Err(nce) if NodeCommunicationException::is_instance(&nce) => {
            // E.g. primary could crash/close when we are asking it for the
            // copy state:
            this.message(&format!(
                "top: ignoring exception starting CopyJob: {}",
                java_to_string(&nce)
            ));
            print_stack_trace(core.node.print_stream.as_ref(), &nce)?;
            if state.get() == "syncing" {
                state.set("idle");
            }
            return Ok(None);
        }
        started => started?,
    }

    // Runs in the background jobs thread, maybe slowly/throttled, and calls
    // finishSync once it's done:
    this.launch(cur_nrt_copy()?)?;
    Ok(core.cur_nrt_copy.get())
}

/// The body of `ReplicaNode.isClosed()` (`ReplicaNode.java:669`): what a
/// subclass's [`Node::is_closed`] calls.
pub fn is_closed<N: ReplicaNode + ?Sized>(this: &N) -> bool {
    matches!(
        this.node_core().state.get(),
        "closed" | "closing" | "crashing" | "crashed"
    )
}

/// The body of `ReplicaNode.close()` (`ReplicaNode.java:677`): what a
/// subclass's [`Node::close`] calls, as `super.close()` does.
///
/// # Errors
///
/// Java's `NullPointerException` when the node was not started; otherwise
/// propagates what cancelling the current job, closing the searcher manager,
/// deleting files and closing the directory raise.
pub fn close<N: ReplicaNode + ?Sized>(this: &N) -> Result<()> {
    let core = this.replica_core();
    this.message("top: now close");

    {
        let _guard = this.synchronized();
        core.node.state.set("closing");
        if let Some(cur_nrt_copy) = core.cur_nrt_copy.get() {
            cur_nrt_copy.cancel("closing", None)?;
        }
    }

    {
        let _guard = this.synchronized();
        this.message("top: close mgr");
        core.node.mgr()?.close()?;

        let deleter = core.deleter()?;
        this.message(&format!(
            "top: decRef lastNRTFiles={}",
            core.last_nrt_files_text()
        ));
        deleter.dec_ref(core.last_nrt_files.get())?;
        core.last_nrt_files.with(JavaHashSet::clear);

        // NOTE: do not decRef these!
        core.last_commit_files.with(JavaHashSet::clear);

        this.message(&format!(
            "top: delete if no ref pendingMergeFiles={}",
            core.pending_merge_files_text()
        ));
        for file_name in &core.pending_merge_files.with(|files| files.clone()) {
            deleter.delete_if_no_ref(file_name)?;
        }
        core.pending_merge_files.with(JavaHashSet::clear);

        this.message("top: close dir");
        let write_file_lock = core.write_file_lock.get();
        let closes: [Option<Close<'_>>; 2] = [
            write_file_lock.map(|lock| Box::new(|| lock.close()) as Close<'_>),
            Some(Box::new(|| core.node.dir.close())),
        ];
        IOUtils::close(closes)?;
    }
    this.message("top: done close");
    core.node.state.set("closed");
    Ok(())
}

/// The body of `ReplicaNode.maybeNewPrimary` (`ReplicaNode.java:712-734`),
/// which an override calls as `super.maybeNewPrimary(newPrimaryGen)`.
///
/// # Errors
///
/// See [`ReplicaNode::maybe_new_primary`].
pub fn maybe_new_primary<N: ReplicaNode + ?Sized>(this: &N, new_primary_gen: i64) -> Result<()> {
    let _guard = this.synchronized();
    let core = this.replica_core();
    let last_primary_gen = core.last_primary_gen.get();
    if new_primary_gen != last_primary_gen {
        this.message(&format!(
            "top: now change lastPrimaryGen from {last_primary_gen} to {new_primary_gen} \
             pendingMergeFiles={}",
            core.pending_merge_files_text()
        ));

        this.message(&format!(
            "top: delete if no ref pendingMergeFiles={}",
            core.pending_merge_files_text()
        ));
        for file_name in &core.pending_merge_files.with(|files| files.clone()) {
            core.deleter()?.delete_if_no_ref(file_name)?;
        }

        java_assert!(
            new_primary_gen > last_primary_gen,
            "newPrimaryGen={new_primary_gen} vs lastPrimaryGen={last_primary_gen}"
        );
        core.last_primary_gen.set(new_primary_gen);
        core.pending_merge_files.with(JavaHashSet::clear);
    } else {
        this.message(&format!(
            "top: keep current lastPrimaryGen={last_primary_gen}"
        ));
    }
    Ok(())
}

/// The anonymous `OnceDone` of `launchPreCopyMerge`
/// (`ReplicaNode.java:760-818`).
struct FinishPreCopyMerge {
    replica: Weak<dyn ReplicaNode>,
    finished: Arc<AtomicBool>,
    primary_gen_start: i64,
    /// The keys of this map are Java's captured `fileNames`.
    files: FileMetaDataMap,
    /// The monitor of the callback object itself.
    monitor: Monitor,
}

impl OnceDone for FinishPreCopyMerge {
    /// Equivalent to `run(CopyJob)` (`ReplicaNode.java:763`).
    ///
    /// Its `synchronized (this)` (`:767`) stands inside the anonymous class,
    /// so `this` is the callback object: the block does **not** hold the
    /// replica's monitor. This is Lucene's behaviour, kept as it is.
    fn run(&self, job: &Arc<dyn CopyJob>) -> Result<()> {
        let this = replica(&self.replica)?;
        let core = this.replica_core();
        let file_names = || collection_to_string(self.files.keys());
        // Signals that this replica has finished
        core.merge_copy_jobs
            .with(|jobs| jobs.retain(|other| !Arc::ptr_eq(other, job)));
        this.message(&format!(
            "done warming merge {} failed?={}",
            file_names(),
            job.get_failed()
        ));
        {
            let _guard = self.monitor.synchronized();
            if !job.get_failed() {
                if core.last_primary_gen.get() != self.primary_gen_start {
                    this.message(&format!(
                        "merge pre copy finished but primary has changed; cancelling job files={}",
                        file_names()
                    ));
                    job.cancel("primary changed during merge copy", None)?;
                } else {
                    let mut abort = false;
                    for file_name in self.files.keys() {
                        if core.last_nrt_files.with(|files| files.contains(file_name)) {
                            this.message(&format!(
                                "abort merge finish: file {file_name} is referenced by last NRT \
                                 point"
                            ));
                            abort = true;
                        }
                        if core
                            .last_commit_files
                            .with(|files| files.contains(file_name))
                        {
                            this.message(&format!(
                                "abort merge finish: file {file_name} is referenced by last \
                                 commit point"
                            ));
                            abort = true;
                        }
                    }
                    if abort {
                        // Even though in newNRTPoint we have similar logic,
                        // which cancels any merge copy jobs if an NRT point
                        // shows up referencing the files we are warming
                        // (because primary got impatient and gave up on us),
                        // we also need it here in case replica is way far
                        // behind and fails to even receive the merge pre-copy
                        // request until after the newNRTPoint referenced those
                        // files:
                        job.cancel("merged segment was separately copied via NRT point", None)?;
                    } else {
                        job.finish()?;
                        this.message(&format!("merge pre copy finished files={}", file_names()));
                        for file_name in self.files.keys() {
                            java_assert!(
                                !core
                                    .pending_merge_files
                                    .with(|files| files.contains(file_name)),
                                "file \"{file_name}\" is already in pendingMergeFiles"
                            );
                            this.message(&format!("add file {file_name} to pendingMergeFiles"));
                            core.pending_merge_files
                                .with(|files| files.insert(file_name.clone()));
                        }
                    }
                }
            } else {
                this.message("merge copy finished with failure");
            }
        }
        self.finished.store(true, Ordering::SeqCst);
        Ok(())
    }
}

/// The body of `ReplicaNode.launchPreCopyMerge` (`ReplicaNode.java:736-829`),
/// which an override calls as `super.launchPreCopyMerge(…)`.
///
/// # Errors
///
/// See [`ReplicaNode::launch_pre_copy_merge`].
pub fn launch_pre_copy_merge<N: ReplicaNode + ?Sized>(
    this: &N,
    finished: Arc<AtomicBool>,
    new_primary_gen: i64,
    files: FileMetaDataMap,
) -> Result<Arc<dyn CopyJob>> {
    let _guard = this.synchronized();
    let core = this.replica_core();

    this.maybe_new_primary(new_primary_gen)?;
    let primary_gen_start = core.last_primary_gen.get();
    let file_names = collection_to_string(files.keys());
    this.message(&format!(
        "now pre-copy warm merge files={file_names} primaryGen={new_primary_gen}"
    ));

    for file_name in files.keys() {
        java_assert!(
            !core
                .pending_merge_files
                .with(|files| files.contains(file_name)),
            "file \"{file_name}\" is already being warmed!"
        );
        java_assert!(
            !core.last_nrt_files.with(|files| files.contains(file_name)),
            "file \"{file_name}\" is already NRT visible!"
        );
    }

    let job = this.new_copy_job(
        &format!("warm merge on {} filesNames={file_names}", this.name()),
        Some(Arc::clone(&files)),
        None,
        false,
        Some(Arc::new(FinishPreCopyMerge {
            replica: Arc::downgrade(&core.this()?),
            finished,
            primary_gen_start,
            files: Arc::clone(&files),
            monitor: Monitor::new(),
        })),
    )?;

    job.start()?;

    // When warming a merge we better not already have any of these files
    // copied!
    java_assert!(job.get_file_names_to_copy().len() == files.len());

    core.merge_copy_jobs
        .with(|jobs| jobs.push(Arc::clone(&job)));
    this.launch(Arc::clone(&job))?;

    Ok(job)
}

/// The body of `ReplicaNode.createTempOutput` (`ReplicaNode.java:831`), which
/// an override calls as `super.createTempOutput(prefix, suffix, ioContext)`.
///
/// # Errors
///
/// Propagates what the directory raises.
pub fn create_temp_output<N: ReplicaNode + ?Sized>(
    this: &N,
    prefix: &str,
    suffix: &str,
    _io_context: &dyn IOContext,
) -> Result<Box<dyn IndexOutput>> {
    this.node_core()
        .dir
        .create_temp_output(prefix, suffix, &*DEFAULT_IO_CONTEXT)
}

/// Carefully determine if the file on the primary, identified by its `String
/// fileName` along with the [`FileMetaData`] "summarizing" its contents, is
/// precisely the same file that we have locally. If the file does not exist
/// locally, or if its header (includes the segment id), length, footer
/// (including checksum) differ, then this returns false, else true.
///
/// Equivalent to the private `fileIsIdentical(String, FileMetaData)`
/// (`ReplicaNode.java:861`), which, whatever its documentation says, does not
/// compare the lengths.
fn file_is_identical<N: ReplicaNode + ?Sized>(
    this: &N,
    file_name: &str,
    src_meta_data: Option<&FileMetaData>,
) -> Result<bool> {
    let Some(dest_meta_data) = this.read_local_file_meta_data(file_name)? else {
        // Something went wrong in reading the file (it's corrupt, truncated,
        // does not exist, etc.):
        return Ok(false);
    };
    let src_meta_data = src_meta_data.ok_or_else(LuceneError::null_pointer)?;

    if dest_meta_data.header() != src_meta_data.header()
        || dest_meta_data.footer() != src_meta_data.footer()
    {
        // Segment name was reused!  This is rare but possible and otherwise
        // devastating:
        if this.is_verbose_files() {
            this.message(&format!(
                "file {file_name}: will copy [header/footer is different]"
            ));
        }
        Ok(false)
    } else {
        Ok(true)
    }
}
