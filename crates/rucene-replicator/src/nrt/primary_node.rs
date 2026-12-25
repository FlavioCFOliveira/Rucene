//! Port of `org.apache.lucene.replicator.nrt.PrimaryNode`.
//!
//! This just asks IndexWriter to open new NRT reader, in order to publish a
//! new NRT point.  This could be improved, if we separated out 1) nrt flush
//! (and incRef the SIS) from 2) opening a new reader, but this is tricky with
//! IW's concurrency, and it would also be hard-ish to share IW's reader pool
//! with our searcher manager.  So we do the simpler solution now, but that
//! adds some unnecessary latency to NRT refresh on replicas since step 2)
//! could otherwise be done concurrently with replicas copying files over.

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

use rucene::error::{LuceneError, Result};
use rucene::index::directory_reader::StandardDirectoryReader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::{SegmentCommitInfo, SharedSegmentInfos};
use rucene::search::{SearcherFactory, SearcherManager};
use rucene::store::{ByteBuffersDataOutput, ByteBuffersIndexOutput, IndexOutput};
use rucene::util::extra::java_parse_long;
use rucene::util::java_collections::{JavaHashMap, JavaHashSet};
use rucene::util::nano_time;
use rucene::util::print_stream::PrintStream;

use super::copy_state::CopyState;
use super::file_meta_data::{FileMetaData, FileMetaDataMap};
use super::monitor::Synchronized;
use super::node::{Node, NodeCore, PRIMARY_GEN_KEY, VERSION_KEY};
use super::pre_copy_merged_segment_warmer::PreCopyMergedSegmentWarmer;
use crate::jdk::{
    assertion_error, catch_throwable, collection_to_string, java_assert, print_stack_trace,
    runtime_exception, try_finally, Field,
};

/// The fields of the abstract class `PrimaryNode` (`PrimaryNode.java:52-72`).
pub struct PrimaryNodeCore {
    node: NodeCore,
    /// Current NRT segment infos, incRef'd with `IndexWriter.deleter`
    /// (`PrimaryNode.java:55`).
    cur_infos: Field<Option<SharedSegmentInfos>>,
    /// `PrimaryNode.writer` (`PrimaryNode.java:57`).
    pub writer: Arc<IndexWriter>,
    /// IncRef'd state of the last published NRT point; when a replica comes
    /// asking, we give it this as the current NRT point
    /// (`PrimaryNode.java:61`).
    copy_state: Field<Option<Arc<CopyState>>>,
    /// `PrimaryNode.primaryGen` (`PrimaryNode.java:63`).
    pub primary_gen: i64,
    remote_close_timeout_ms: AtomicI32,
    /// Contains merged segments that have been copied to all running replicas
    /// (as of when that merge started warming); package-private in Java
    /// (`PrimaryNode.java:70`).
    pub finished_merged_files: Synchronized<JavaHashSet>,
    copying_count: AtomicI32,
}

impl PrimaryNodeCore {
    /// The assignments of `PrimaryNode(IndexWriter, int, long, long,
    /// SearcherFactory, PrintStream)` and of its superclass
    /// (`PrimaryNode.java:82-85`). The node is built when [`init`] has run the
    /// rest of the constructor.
    pub fn new(
        writer: Arc<IndexWriter>,
        id: i32,
        primary_gen: i64,
        searcher_factory: Option<Arc<dyn SearcherFactory>>,
        print_stream: Option<Arc<dyn PrintStream>>,
    ) -> Self {
        Self {
            node: NodeCore::new(
                id,
                Arc::clone(writer.get_directory()),
                searcher_factory,
                print_stream,
                true,
            ),
            cur_infos: Field::new(None),
            writer,
            copy_state: Field::new(None),
            primary_gen,
            remote_close_timeout_ms: AtomicI32::new(-1),
            finished_merged_files: Synchronized::default(),
            copying_count: AtomicI32::new(0),
        }
    }

    /// The fields of the superclass `Node`: what a subclass returns from
    /// [`Node::node_core`].
    pub fn node(&self) -> &NodeCore {
        &self.node
    }

    /// Reads `curInfos` to call a method on it.
    fn cur_infos(&self) -> Result<SharedSegmentInfos> {
        self.cur_infos.get().ok_or_else(LuceneError::null_pointer)
    }

    /// Reads `copyState` to call a method on it.
    fn copy_state(&self) -> Result<Arc<CopyState>> {
        self.copy_state.get().ok_or_else(LuceneError::null_pointer)
    }
}

/// Node that holds an IndexWriter, indexing documents into its local index.
///
/// Equivalent to the abstract class `PrimaryNode` (`PrimaryNode.java:52`). A
/// subclass's constructor builds the [`PrimaryNodeCore`] and the node, then
/// calls [`init`]; its [`Node`] implementation calls [`commit`], [`is_closed`]
/// and [`close`].
pub trait PrimaryNode: Node {
    /// The fields of the class.
    fn primary_core(&self) -> &PrimaryNodeCore;

    /// Called when a merge has finished, but before IW switches to the merged
    /// segment.
    ///
    /// Equivalent to the abstract `preCopyMergedSegmentFiles(SegmentCommitInfo,
    /// Map)` (`PrimaryNode.java:383`).
    ///
    /// # Errors
    ///
    /// Propagates what copying the files raises: it fails the merge.
    fn pre_copy_merged_segment_files(
        &self,
        info: &SegmentCommitInfo,
        files: &FileMetaDataMap,
    ) -> Result<()>;

    /// Returns the current primary generation, which is incremented each time
    /// a new primary is started for this index.
    ///
    /// Equivalent to `getPrimaryGen()` (`PrimaryNode.java:140`).
    fn get_primary_gen(&self) -> i64 {
        self.primary_core().primary_gen
    }

    // TODO: in the future, we should separate "flush" (returns an incRef'd
    // SegmentInfos) from "refresh" (open new NRT reader from IndexWriter) so
    // that the latter can be done concurrently while copying files out to
    // replicas, minimizing the refresh time from the replicas.  But fixing
    // this is tricky because e.g. IndexWriter may complete a big merge just
    // after returning the incRef'd SegmentInfos and before we can open a new
    // reader causing us to close the just-merged readers only to then open
    // them again from the (now stale) SegmentInfos.  To fix this "properly" I
    // think IW.inc/decRefDeleter must also incread the ReaderPool entry

    /// Flush all index operations to disk and opens a new near-real-time
    /// reader. new NRT point, to make the changes visible to searching.
    /// Returns true if there were changes.
    ///
    /// Equivalent to `flushAndRefresh()` (`PrimaryNode.java:159`).
    ///
    /// # Errors
    ///
    /// Propagates what the refresh and publishing the new infos raise.
    fn flush_and_refresh(&self) -> Result<bool> {
        let core = self.primary_core();
        self.message("top: now flushAndRefresh");
        // `Set.copyOf(finishedMergedFiles)`: Java leaves the iteration order
        // of the copy unspecified.
        let completed_merge_files =
            Arc::new(core.finished_merged_files.with(|files| files.clone()));
        core.node.mgr()?.maybe_refresh_blocking()?;
        let result = set_current_infos(self, Arc::clone(&completed_merge_files))?;
        if result {
            self.message(&format!(
                "top: opened NRT reader version={}",
                core.cur_infos()?.version()
            ));
            core.finished_merged_files.with(|files| {
                for file_name in completed_merge_files.iter() {
                    files.remove(file_name);
                }
            });
            self.message(&format!(
                "flushAndRefresh: version={} completedMergeFiles={} finishedMergedFiles={}",
                core.cur_infos()?.version(),
                collection_to_string(completed_merge_files.iter()),
                core.finished_merged_files
                    .with(|files| collection_to_string(files.iter()))
            ));
        } else {
            self.message(&format!(
                "top: no changes in flushAndRefresh; still version={}",
                core.cur_infos()?.version()
            ));
        }
        Ok(result)
    }

    /// Equivalent to `getCopyStateVersion()` (`PrimaryNode.java:183`).
    ///
    /// # Errors
    ///
    /// Java's `NullPointerException` before the first NRT point.
    fn get_copy_state_version(&self) -> Result<i64> {
        Ok(self.primary_core().copy_state()?.version())
    }

    /// Equivalent to `getLastCommitVersion()` (`PrimaryNode.java:187`).
    ///
    /// # Errors
    ///
    /// Java's `AssertionError` when the commit data has no version, and its
    /// `NumberFormatException` when the version is not a number.
    fn get_last_commit_version(&self) -> Result<i64> {
        let _guard = self.synchronized();
        for (key, value) in self.primary_core().writer.get_live_commit_data()? {
            if key == VERSION_KEY {
                return java_parse_long(&value)
                    .ok_or_else(|| LuceneError::number_format_for_input_string(&value, 10));
            }
        }

        // In ctor we always install an initial version:
        Err(assertion_error("missing VERSION_KEY"))
    }

    /// The number of milliseconds to wait during shutdown for remote replicas
    /// to close.
    ///
    /// Equivalent to `getRemoteCloseTimeoutMs()` (`PrimaryNode.java:203`).
    fn get_remote_close_timeout_ms(&self) -> i32 {
        self.primary_core()
            .remote_close_timeout_ms
            .load(Ordering::Relaxed)
    }

    /// Set the number of milliseconds to wait during shutdown for remote
    /// replicas to close. `-1` (the default) means forever, and `0` means
    /// don't wait at all.
    ///
    /// Equivalent to `setRemoteCloseTimeoutMs(int)` (`PrimaryNode.java:211`).
    ///
    /// # Errors
    ///
    /// Java's `IllegalArgumentException` for a value below `-1`.
    fn set_remote_close_timeout_ms(&self, remote_close_timeout_ms: i32) -> Result<()> {
        if remote_close_timeout_ms < -1 {
            return Err(LuceneError::illegal_argument(
                "bad timeout + + remoteCloseTimeoutMs",
            ));
        }
        self.primary_core()
            .remote_close_timeout_ms
            .store(remote_close_timeout_ms, Ordering::Relaxed);
        Ok(())
    }

    /// IncRef the current CopyState and return it.
    ///
    /// Equivalent to `getCopyState()` (`PrimaryNode.java:232`).
    ///
    /// # Errors
    ///
    /// Java's `AlreadyClosedException` once the node is closing; otherwise
    /// propagates what the writer raises.
    fn get_copy_state(&self) -> Result<Arc<CopyState>> {
        let _guard = self.synchronized();
        let core = self.primary_core();
        ensure_open(self, false)?;
        let copy_state = core.copy_state()?;
        java_assert!(match (&core.cur_infos.get(), copy_state.infos()) {
            (Some(cur_infos), Some(infos)) => SharedSegmentInfos::ptr_eq(cur_infos, infos),
            (cur_infos, infos) => cur_infos.is_none() && infos.is_none(),
        });
        core.writer
            .inc_ref_deleter(&infos_of(&copy_state)?.snapshot())?;
        let count = core.copying_count.fetch_add(1, Ordering::SeqCst) + 1;
        java_assert!(count > 0);
        Ok(copy_state)
    }

    /// Called once replica is done (or failed) copying an NRT point.
    ///
    /// Equivalent to `releaseCopyState(CopyState)` (`PrimaryNode.java:244`).
    ///
    /// # Errors
    ///
    /// Propagates what the writer raises.
    fn release_copy_state(&self, copy_state: &CopyState) -> Result<()> {
        let core = self.primary_core();
        java_assert!(copy_state.infos().is_some());
        core.writer
            .dec_ref_deleter(&infos_of(copy_state)?.snapshot())?;
        let count = core.copying_count.fetch_sub(1, Ordering::SeqCst) - 1;
        java_assert!(count >= 0);
        Ok(())
    }

    /// Whether the node is closed, or closing unless `allow_closing`.
    ///
    /// Equivalent to the package-private `isClosed(boolean)`
    /// (`PrimaryNode.java:257`).
    fn is_closed_allowing(&self, allow_closing: bool) -> bool {
        let state = self.node_core().state.get();
        state == "closed" || (!allow_closing && state == "closing")
    }
}

/// `copyState.infos()`, to call the writer with it.
fn infos_of(copy_state: &CopyState) -> Result<&SharedSegmentInfos> {
    copy_state.infos().ok_or_else(LuceneError::null_pointer)
}

/// Runs the body of the constructor `PrimaryNode(IndexWriter, int, long, long,
/// SearcherFactory, PrintStream)` (`PrimaryNode.java:83-134`): installs the
/// merge warmer, records the primary generation in the commit data and opens
/// the first NRT point. `force_primary_version` is `-1` to keep the version of
/// the infos.
///
/// # Errors
///
/// Any failure is logged and becomes `new RuntimeException(t)`; as in Java,
/// neither the node nor the writer is closed.
pub fn init(this: &Arc<dyn PrimaryNode>, force_primary_version: i64) -> Result<()> {
    let core = this.primary_core();
    this.message("top: now init primary");

    if let Err(t) = catch_throwable(|| init_writer(this, force_primary_version)) {
        this.message("init: exception");
        print_stack_trace(core.node.print_stream.as_ref(), &t)?;
        return Err(runtime_exception(Arc::new(t)));
    }
    Ok(())
}

/// The `try` block of the constructor (`PrimaryNode.java:87-128`).
fn init_writer(this: &Arc<dyn PrimaryNode>, force_primary_version: i64) -> Result<()> {
    let core = this.primary_core();
    let writer = &core.writer;

    // So that when primary node's IndexWriter finishes a merge, but before it
    // cuts over to the merged segment, it copies it out to the replicas.  This
    // ensures the whole system's NRT latency remains low even when a large
    // merge completes:
    writer
        .get_config()
        .set_merged_segment_warmer(Some(Arc::new(PreCopyMergedSegmentWarmer::new(
            Arc::downgrade(this),
        ))));

    this.message(&format!("IWC:\n{}", writer.get_config()));
    this.message(&format!(
        "dir:\n{}",
        writer.get_directory().directory_to_string()
    ));
    this.message(&format!(
        "commitData: {}",
        collection_to_string(
            writer
                .get_live_commit_data()?
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
        )
    ));

    // Record our primaryGen in the userData, and set initial version to 0:
    let mut commit_data: JavaHashMap<String> = JavaHashMap::new();
    for (key, value) in writer.get_live_commit_data()? {
        commit_data.insert(key, value);
    }
    commit_data.insert(PRIMARY_GEN_KEY.to_string(), core.primary_gen.to_string());
    match commit_data.get(VERSION_KEY) {
        None => {
            commit_data.insert(VERSION_KEY.to_string(), "0".to_string());
            this.message("add initial commitData version=0");
        }
        Some(version) => this.message(&format!("keep current commitData version={version}")),
    }
    writer.set_live_commit_data_with_increment(commit_data, false)?;

    // We forcefully advance the SIS version to an unused future version.  This
    // is necessary if the previous primary crashed and we are starting up on
    // an "older" index, else versions can be illegally reused but show
    // different results:
    if force_primary_version != -1 {
        this.message(&format!(
            "now forcePrimaryVersion to version={force_primary_version}"
        ));
        writer.advance_segment_infos_version(force_primary_version)?;
    }

    core.node
        .mgr
        .set(Some(Arc::new(SearcherManager::from_writer(
            &**writer,
            true,
            true,
            core.node.searcher_factory.clone(),
            None,
        )?)));
    set_current_infos(&**this, Arc::default())?;
    this.message(&format!(
        "init: infos version={}",
        core.cur_infos()?.version()
    ));
    Ok(())
}

/// The body of `PrimaryNode.commit()` (`PrimaryNode.java:219`): what a
/// subclass's [`Node::commit`] calls.
///
/// # Errors
///
/// Propagates what the writer raises.
pub fn commit<N: PrimaryNode + ?Sized>(this: &N) -> Result<()> {
    let core = this.primary_core();
    let mut commit_data: JavaHashMap<String> = JavaHashMap::new();
    commit_data.insert(PRIMARY_GEN_KEY.to_string(), core.primary_gen.to_string());
    // TODO (opto): it's a bit wasteful that we put "last refresh" version
    // here, not the actual version we are committing, because it means on xlog
    // replay we are replaying more ops than necessary.
    commit_data.insert(
        VERSION_KEY.to_string(),
        core.copy_state()?.version().to_string(),
    );
    this.message(&format!("top: commit commitData={commit_data}"));
    core.writer
        .set_live_commit_data_with_increment(commit_data, false)?;
    core.writer.commit()?;
    Ok(())
}

/// The body of `PrimaryNode.isClosed()` (`PrimaryNode.java:253`): what a
/// subclass's [`Node::is_closed`] calls.
pub fn is_closed<N: PrimaryNode + ?Sized>(this: &N) -> bool {
    this.is_closed_allowing(false)
}

/// Equivalent to the private `ensureOpen(boolean)` (`PrimaryNode.java:261`).
fn ensure_open<N: PrimaryNode + ?Sized>(this: &N, allow_closing: bool) -> Result<()> {
    if this.is_closed_allowing(allow_closing) {
        return Err(LuceneError::already_closed(this.node_core().state.get()));
    }
    Ok(())
}

/// Steals incoming infos refCount; returns true if there were changes.
///
/// Equivalent to the private `setCurrentInfos(Set<String>)`
/// (`PrimaryNode.java:268`).
///
/// **Divergence from Lucene 10.6.1.** `assert metaData != null` is checked in
/// every build. With assertions disabled Java puts the `null` in the map; the
/// map here has no `null` value.
fn set_current_infos<N: PrimaryNode + ?Sized>(
    this: &N,
    completed_merge_files: Arc<JavaHashSet>,
) -> Result<bool> {
    let _guard = this.synchronized();
    let core = this.primary_core();
    let writer = &core.writer;

    let mgr = core.node.mgr()?;
    let searcher = mgr.acquire()?;
    let infos = try_finally(
        || {
            // `(StandardDirectoryReader) searcher.getIndexReader()`.
            let reader = searcher.reader();
            reader
                .as_any()
                .downcast_ref::<StandardDirectoryReader>()
                .map(|reader| reader.segment_infos().clone())
                .ok_or_else(|| {
                    LuceneError::unchecked(
                        "java.lang.ClassCastException",
                        format!(
                            "{reader} cannot be cast to class \
                             org.apache.lucene.index.StandardDirectoryReader"
                        ),
                    )
                })
        },
        || mgr.release(Arc::clone(&searcher)),
    )?;
    let old_infos = core.cur_infos.get();
    if old_infos
        .as_ref()
        .is_some_and(|cur_infos| infos.version() == cur_infos.version())
    {
        // no change
        this.message(&format!(
            "top: skip switch to infos: version={} is unchanged: {infos}",
            infos.version()
        ));
        return Ok(false);
    }

    writer.inc_ref_deleter(&infos.snapshot())?;
    core.cur_infos.set(Some(infos.clone()));
    if let Some(old_infos) = old_infos {
        writer.dec_ref_deleter(&old_infos.snapshot())?;
    }

    this.message(&format!(
        "top: switch to infos={infos} version={}",
        infos.version()
    ));

    // Serialize the SegmentInfos.
    let mut tmp_index_output =
        ByteBuffersIndexOutput::new(ByteBuffersDataOutput::new(), "temporary", "temporary");
    let snapshot = infos.snapshot();
    snapshot.write_to_output(&mut tmp_index_output)?;
    let infos_bytes = tmp_index_output.to_array_copy()?;
    tmp_index_output.close()?;

    let mut files_meta_data: JavaHashMap<Arc<FileMetaData>> = JavaHashMap::new();
    for info in snapshot.iter() {
        for file_name in info.files_ordered()?.iter() {
            // NOTE: we hold a refCount on this infos, so this file better
            // exist:
            let meta_data = this.read_local_file_meta_data(file_name)?.ok_or_else(|| {
                assertion_error(format!("file \"{file_name}\" is missing metadata"))
            })?;
            java_assert!(!files_meta_data.contains_key(file_name));
            files_meta_data.insert(file_name.to_string(), meta_data);
        }
    }

    let files_meta_data = Arc::new(files_meta_data);
    core.node
        .last_file_meta_data
        .set(Some(Arc::clone(&files_meta_data)));

    this.message(&format!(
        "top: set copyState primaryGen={} version={} files={}",
        core.primary_gen,
        infos.version(),
        collection_to_string(files_meta_data.keys())
    ));
    core.copy_state.set(Some(Arc::new(CopyState::new(
        files_meta_data,
        infos.version(),
        infos.generation(),
        infos_bytes,
        completed_merge_files,
        core.primary_gen,
        core.cur_infos.get(),
    ))));
    Ok(true)
}

/// Equivalent to the private `waitForAllRemotesToClose()`
/// (`PrimaryNode.java:339`).
fn wait_for_all_remotes_to_close<N: PrimaryNode + ?Sized>(this: &N) -> Result<()> {
    let guard = this.synchronized();
    if this.get_remote_close_timeout_ms() == 0 {
        return Ok(());
    }
    let wait_start_ns = nano_time();
    // Wait for replicas to finish or crash or timeout:
    while this.get_remote_close_timeout_ms() < 0
        || nano_time().wrapping_sub(wait_start_ns) / 1_000_000
            < i64::from(this.get_remote_close_timeout_ms())
    {
        let count = this.primary_core().copying_count.load(Ordering::SeqCst);
        if count == 0 {
            return Ok(());
        }
        this.message(&format!("pendingCopies: {count}"));

        guard
            .wait_millis(10)
            .map_err(LuceneError::thread_interrupted)?;
    }
    Ok(())
}

/// The body of `PrimaryNode.close()` (`PrimaryNode.java:362`): what a
/// subclass's [`Node::close`] calls, as `super.close()` does.
///
/// # Errors
///
/// Propagates what releasing the infos, closing the searcher manager, rolling
/// the writer back and closing the directory raise; the rest is then not done.
pub fn close<N: PrimaryNode + ?Sized>(this: &N) -> Result<()> {
    let core = this.primary_core();
    core.node.state.set("closing");
    this.message("top: close primary");

    {
        let _guard = this.synchronized();
        wait_for_all_remotes_to_close(this)?;
        if let Some(cur_infos) = core.cur_infos.get() {
            core.writer.dec_ref_deleter(&cur_infos.snapshot())?;
            core.cur_infos.set(None);
        }
    }

    core.node.mgr()?.close()?;

    core.writer.rollback()?;
    core.node.dir.close()?;

    core.node.state.set("closed");
    Ok(())
}
