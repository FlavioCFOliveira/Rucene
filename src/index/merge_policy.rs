//! Merge policies ported from `org.apache.lucene.index`.
//!
//! Covers `MergeTrigger`, `MergePolicy` with its `OneMerge` and
//! `MergeSpecification`, and the bundled policies `NoMergePolicy`,
//! `FilterMergePolicy`, `OneMergeWrappingMergePolicy`, `LogMergePolicy`,
//! `LogByteSizeMergePolicy` and `LogDocMergePolicy`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::error::Result;
use crate::index::codec_reader::CodecReader;
use crate::index::segment_info::SegmentCommitInfo;
use crate::index::segment_infos::SegmentInfos;
use crate::index::segment_reader::SegmentReader;
use crate::util::java_collections::java_identity_hash_code_stand_in;
use crate::util::java_fmt::{double_to_string, float_to_string, format_fixed};
use crate::util::java_math;
use crate::util::{Bits, IOUtils, InfoStream, Thrown};

/// Why a merge is being considered.
///
/// Equivalent to `org.apache.lucene.index.MergeTrigger`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MergeTrigger {
    /// A segment flush finished.
    SegmentFlush,
    /// A full flush finished.
    FullFlush,
    /// The caller asked explicitly, through `maybeMerge` or `forceMerge`.
    Explicit,
    /// A merge finished, which may enable another.
    MergeFinished,
    /// The writer is closing.
    Closing,
    /// A commit is under way.
    Commit,
    /// An NRT reader is being opened.
    GetReader,
    /// Segments are being added through `addIndexes`.
    AddIndexes,
}

/// What the merge policy needs to know about the writer asking for merges.
///
/// Equivalent to `MergePolicy.MergeContext`.
pub trait MergeContext {
    /// Returns how many documents are deleted in `info` but not yet written.
    ///
    /// Equivalent to `MergeContext.numDeletesToMerge(SegmentCommitInfo)`.
    fn num_deletes_to_merge(&self, info: &SegmentCommitInfo) -> Result<i32>;

    /// Returns how many documents of `info` are deleted.
    ///
    /// Equivalent to `MergeContext.numDeletedDocs(SegmentCommitInfo)`.
    ///
    /// # Errors
    ///
    /// Whatever the implementation raises: `IndexWriter` raises
    /// `AlreadyClosed` (`ensureOpen(false)`) and `IllegalArgument`
    /// (`validate`).
    fn num_deleted_docs(&self, info: &SegmentCommitInfo) -> Result<i32>;

    /// Returns the segments already taking part in a running merge.
    ///
    /// Equivalent to `MergeContext.getMergingSegments()`.
    fn get_merging_segments(&self) -> HashSet<String>;

    /// Returns the info stream messages can be logged to.
    ///
    /// Equivalent to `MergeContext.getInfoStream()`.
    fn get_info_stream(&self) -> Arc<dyn InfoStream>;
}

/// One input segment of a merge, together with the hard deletions it carried
/// when the merge reader was pulled.
///
/// Equivalent to `org.apache.lucene.index.MergePolicy.MergeReader`. Java keeps
/// both a `CodecReader` view and, when the reader really is one, the
/// `SegmentReader` itself; the two handles are the same object, and the port
/// carries the same pair for the same reason — `commitMergedDeletesAndUpdates`
/// needs the segment reader, while the merge itself only needs the codec view.
#[derive(Clone)]
pub struct MergeReader {
    /// The reader as the merge sees it.
    ///
    /// Equivalent to `MergeReader.codecReader`.
    pub codec_reader: Arc<dyn CodecReader>,
    /// The same reader as a `SegmentReader`, when it is one.
    ///
    /// Equivalent to `MergeReader.reader`, which Java leaves null for a reader
    /// handed to `addIndexes(CodecReader...)`.
    pub reader: Option<Arc<SegmentReader>>,
    /// The hard deletions in force when this reader was pulled.
    ///
    /// Equivalent to `MergeReader.hardLiveDocs`.
    pub hard_live_docs: Option<Arc<dyn Bits>>,
}

impl std::fmt::Debug for MergeReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MergeReader")
            .field("has_segment_reader", &self.reader.is_some())
            .field("has_hard_live_docs", &self.hard_live_docs.is_some())
            .finish()
    }
}

impl MergeReader {
    /// Wraps a pooled `SegmentReader`.
    ///
    /// Equivalent to `MergeReader(SegmentReader, Bits)`.
    pub fn from_segment_reader(
        reader: Arc<SegmentReader>,
        hard_live_docs: Option<Arc<dyn Bits>>,
    ) -> Self {
        Self {
            codec_reader: Arc::clone(&reader) as Arc<dyn CodecReader>,
            reader: Some(reader),
            hard_live_docs,
        }
    }

    /// Wraps an arbitrary codec reader, as `addIndexes(CodecReader...)` does.
    ///
    /// Equivalent to `MergeReader(CodecReader, Bits)`, whose `reader` field
    /// stays null when the argument is not a `SegmentReader`. Rust has no
    /// downcast from `Arc<dyn CodecReader>`, so the segment-reader view is
    /// simply absent; every caller that needs it (`commitMergedDeletesAndUpdates`)
    /// builds its readers through
    /// [`from_segment_reader`](Self::from_segment_reader).
    pub fn from_codec_reader(
        codec_reader: Arc<dyn CodecReader>,
        hard_live_docs: Option<Arc<dyn Bits>>,
    ) -> Self {
        Self {
            codec_reader,
            reader: None,
            hard_live_docs,
        }
    }
}

/// Wraps a reader just before it is merged, to add or remove fields or
/// documents.
///
/// Equivalent to overriding `MergePolicy.OneMerge.wrapForMerge(CodecReader)`.
/// It is illegal to reorder doc IDs here.
pub type MergeReaderWrapper =
    Arc<dyn Fn(Arc<dyn CodecReader>) -> Result<Arc<dyn CodecReader>> + Send + Sync>;

/// Renumbers the documents of a merged view before they are written.
///
/// Equivalent to overriding
/// `MergePolicy.OneMerge.reorder(CodecReader, Directory, Executor)`
/// (`MergePolicy.java:317-320`), whose base implementation returns `null`;
/// only a policy such as Lucene's `BPReorderingMergePolicy` installs one. A
/// `None` result means the doc IDs are left alone. The third argument is
/// Java's `executor`, "an executor that can be used to parallelize the
/// reordering logic", which `IndexWriter` takes from
/// `MergeScheduler.getIntraMergeExecutor(merge)` (`IndexWriter.java:3599-3603`,
/// `:5669-5685`); `None` stands for the `null` Java documents for a scheduler
/// that supports no concurrency.
pub type MergeReorderer = Arc<
    dyn Fn(
            Arc<dyn CodecReader>,
            &Arc<dyn crate::store::Directory>,
            Option<&Arc<dyn crate::search::task_executor::Executor>>,
        ) -> Result<Option<Arc<crate::index::index_sorter::SorterDocMap>>>
        + Send
        + Sync,
>;

/// Runs after a merge is done and every reader it held has been closed.
///
/// Equivalent to overriding
/// `MergePolicy.OneMerge.mergeFinished(boolean success, boolean segmentDropped)`,
/// whose base implementation does nothing; only the point-in-time merge
/// `IndexWriter.preparePointInTimeMerge` prepares installs one. The merge is
/// handed to the hook because Java's override reads the fields of the very
/// `OneMerge` it is attached to.
///
/// Java calls `mergeFinished` while holding the writer's monitor, and the
/// commit's override changes the deleter's reference counts through it. The
/// port's writer lock is not reentrant, so the writer hands the hook its
/// deleter, borrowed from the guard it holds; it is `None` when the merge is
/// finished outside the writer.
pub type MergeFinishedHook = Arc<
    dyn Fn(&OneMerge, bool, bool, Option<&mut crate::index::IndexFileDeleter>) -> Result<()>
        + Send
        + Sync,
>;

/// Runs just before a merge is applied to the writer's `SegmentInfos`.
///
/// Equivalent to overriding `MergePolicy.OneMerge.onMergeComplete()`, whose base
/// implementation does nothing; the override of the point-in-time merge
/// `IndexWriter.preparePointInTimeMerge` prepares is a hook of its own. As with
/// [`MergeFinishedHook`], the merge is handed to the hook so it can read the
/// merged segment the writer has just built.
pub type MergeCompleteHook = Arc<dyn Fn(&OneMerge) -> Result<()> + Send + Sync>;

/// The writer's own [`MergeCompleteHook`], of a point-in-time merge.
///
/// It runs under the writer's lock, whose state it receives, so that what it
/// records and the commit of the merge are one step for a thread that stops
/// collecting merges under that lock.
pub(crate) type PointInTimeMergeCompleteHook = Arc<
    dyn Fn(&OneMerge, &mut crate::index::index_writer::WriterState) -> Result<()> + Send + Sync,
>;

/// The lock and condition a merge paused by its rate limiter waits on:
/// `OneMergeProgress.pauseLock` and `pausing`. An
/// [`InterruptHandle`](crate::util::InterruptHandle) notifies the condition
/// too, which is why it is shared.
pub(crate) type PauseSignal = (Mutex<()>, Arc<std::sync::Condvar>);

/// The completion of a [`OneMerge`]: Java's `mergeCompleted`, the
/// `CompletableFuture<Boolean>` that `OneMerge.close(success, ...)` completes
/// once with the merge's success flag (`MergePolicy.java:184, 281`).
///
/// The value is `None` until the merge is completed, then the success flag
/// for ever after: `CompletableFuture.complete` sets a value only once. A
/// waiter blocks on the condition variable until the value is set, as
/// `CompletableFuture.get` blocks until the future is completed; nothing
/// polls.
///
/// The waits are those of `CompletableFuture`: [`join`](Self::join) ignores an
/// interrupt, [`get`](Self::get) and [`get_until`](Self::get_until) end with
/// it, through [`wait_interruptibly`](crate::util::wait_interruptibly).
#[derive(Debug, Default)]
struct MergeCompletion {
    /// `None` while the future is not done; the value it was completed with
    /// afterwards.
    value: Mutex<Option<bool>>,
    /// Signalled, to every waiter, when [`value`](Self::value) is set.
    /// An [`InterruptHandle`](crate::util::InterruptHandle) notifies it too,
    /// which is why it is shared.
    done: Arc<std::sync::Condvar>,
}

/// The longest stretch of a timed wait on
/// [`wait_interruptibly`](crate::util::wait_interruptibly).
///
/// A timed call of that function can miss a notification until its own timeout
/// (see its documentation), so a wait of seconds is made of calls this short,
/// and its condition is checked after each.
pub(crate) const INTERRUPTIBLE_WAIT_STRETCH: std::time::Duration =
    std::time::Duration::from_millis(10);

impl MergeCompletion {
    /// Locks the value. Every critical section only reads or sets an
    /// `Option<bool>`, so a poisoned lock still holds a consistent value.
    fn value(&self) -> std::sync::MutexGuard<'_, Option<bool>> {
        self.value
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `CompletableFuture.complete(value)`: sets the value and wakes every
    /// waiter when the future was not done, and returns whether this call
    /// completed it.
    fn complete(&self, success: bool) -> bool {
        let mut value = self.value();
        if value.is_some() {
            return false;
        }
        *value = Some(success);
        self.done.notify_all();
        true
    }

    /// `CompletableFuture.getNow(null)`: the value, or `None` while the future
    /// is not done.
    fn get_now(&self) -> Option<bool> {
        *self.value()
    }

    /// `CompletableFuture.join()`: blocks until the future is done, whether or
    /// not the thread is interrupted.
    fn join(&self) {
        let value = self.value();
        let _done = self
            .done
            .wait_while(value, |value| value.is_none())
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }

    /// `CompletableFuture.get()`: blocks until the future is done or the
    /// thread is interrupted. A future already done is returned without a look
    /// at the interrupt status.
    ///
    /// # Errors
    ///
    /// `ThreadInterruptedException`, in which Lucene's callers wrap the
    /// `InterruptedException`, when the thread is interrupted.
    fn get(&self) -> Result<()> {
        let mut value = self.value();
        while value.is_none() {
            let (reacquired, waited) = crate::util::wait_interruptibly(&self.done, value, None)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            value = reacquired;
            waited.map_err(crate::error::LuceneError::thread_interrupted)?;
        }
        Ok(())
    }

    /// `CompletableFuture.get(timeout, unit)`: blocks until the future is
    /// done, `deadline` passes or the thread is interrupted, and returns
    /// whether it is done. A future already done is returned without a look at
    /// the interrupt status; otherwise an interrupt comes before the timeout,
    /// even when the deadline has passed.
    ///
    /// # Errors
    ///
    /// As [`get`](Self::get).
    fn get_until(&self, deadline: std::time::Instant) -> Result<bool> {
        let mut value = self.value();
        while value.is_none() {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let (reacquired, waited) = crate::util::wait_interruptibly(
                &self.done,
                value,
                Some(remaining.min(INTERRUPTIBLE_WAIT_STRETCH)),
            )
            .unwrap_or_else(std::sync::PoisonError::into_inner);
            value = reacquired;
            waited.map_err(crate::error::LuceneError::thread_interrupted)?;
            if value.is_none() && remaining.is_zero() {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// One merge the policy wants performed.
///
/// Equivalent to `MergePolicy.OneMerge` (`MergePolicy.java:183-479`),
/// including the `MergeReader` list `IndexWriter` fills in
/// ([`merge_readers`](Self::get_merge_reader)), the abort flag and the pause
/// lock the rate limiter drives, and the completion the caller awaits.
///
/// # Divergences from Lucene 10.6.1
///
/// * Java's `OneMerge` is one object every holder shares. It is `Clone` here,
///   and every field a holder may change after the policy built it lives
///   behind an `Arc`, so a clone observes the change; the field docs say which.
/// * There is no `OneMergeProgress` object and no `getMergeProgress()`. Its
///   abort flag, its `pauseLock`/`pausing` pair and its per-reason pause
///   times are fields of this merge, shared with the merge's
///   [`MergeRateLimiter`](crate::index::merge_scheduler::MergeRateLimiter),
///   which records the pauses; [`get_pause_times`](Self::get_pause_times) is
///   `getMergeProgress().getPauseTimes()`. The owning thread, which Java's
///   progress uses only in assertions, is a field of this merge too, set by
///   [`merge_init`](Self::merge_init).
/// * Java completes the `mergeCompleted` future with the merge's success flag.
///   There is no `CompletableFuture` in Rust's standard library, so the
///   future is a value behind a mutex and a condition variable
///   ([`complete`](Self::complete), [`has_finished`](Self::has_finished),
///   [`has_completed_successfully`](Self::has_completed_successfully),
///   `r#await`): it is set once, and a waiter blocks until it is set, as on
///   the future.
/// * `error` keeps a [duplicate](crate::error::LuceneError::duplicate) of the
///   error rather than the `Throwable` itself, and the overridable methods
///   (`wrapForMerge`, `reorder`, `mergeFinished`, `onMergeComplete`) are
///   closures a policy installs rather than subclass overrides; the field docs
///   give the reasons.
#[derive(Clone)]
pub struct OneMerge {
    /// The segments to merge, in the order the policy chose.
    pub segments: Vec<SegmentCommitInfo>,
    /// Sum of `max_doc` across `segments`.
    pub total_max_doc: i32,
    /// Estimated size of the merged segment, set by the writer.
    pub estimated_merge_bytes: i64,
    /// Sum of the sizes of `segments`, set by the writer.
    pub total_merge_bytes: i64,
    /// Target segment count when this merge came from `forceMerge`; `-1`
    /// otherwise.
    ///
    /// Equivalent to `OneMerge.maxNumSegments`. Java mutates the field of the
    /// one `OneMerge` object the writer, the scheduler's merge thread and the
    /// policy's `MergeSpecification` all hold: `forceMerge` marks pending and
    /// running merges (`IndexWriter.java:2282-2289`) and the merge thread
    /// reads the value back when it finishes (`IndexWriter.java:5220-5225`).
    /// `OneMerge` is `Clone` here, so the value is shared through an `Arc`, as
    /// [`merge_start_ns`](Self::merge_start_ns) is; read it with
    /// [`max_num_segments`](Self::max_num_segments) and set it with
    /// [`set_max_num_segments`](Self::set_max_num_segments).
    max_num_segments: Arc<AtomicI32>,
    /// Whether the merge reads through the writer's pooled readers.
    pub uses_pooled_readers: bool,
    /// Whether the merge was registered with the writer.
    pub register_done: bool,
    /// The writer's merge generation when this merge was registered.
    pub merge_gen: i64,
    /// Whether the merge came from another index, through `addIndexes`.
    pub is_external: bool,
    /// Set when the writer aborts this merge.
    ///
    /// Equivalent to `OneMerge.isAborted`. Java declares it `volatile` and
    /// shares the one `OneMerge` object between the writer and the merge
    /// thread; `OneMerge` is `Clone` here, so the flag is shared through an
    /// `Arc` and a clone still observes the abort.
    aborted: Arc<AtomicBool>,
    /// The lock and condition a merge paused by its rate limiter waits on.
    ///
    /// Equivalent to `OneMergeProgress.pauseLock` and `pausing`: shared with
    /// the [`MergeRateLimiter`](crate::index::merge_scheduler::MergeRateLimiter)
    /// built for this merge, so that [`set_aborted`](Self::set_aborted) wakes a
    /// paused merge, as `OneMergeProgress.abort()` does.
    pause_signal: Arc<PauseSignal>,
    /// The nanoseconds this merge spent paused, per reason.
    ///
    /// Equivalent to `OneMergeProgress.pauseTimesNS` (`MergePolicy.java:94,
    /// 106-111`): shared with the
    /// [`MergeRateLimiter`](crate::index::merge_scheduler::MergeRateLimiter)
    /// built for this merge, which records into it as
    /// `OneMergeProgress.pauseNanos` does, and shared through an `Arc` so a
    /// clone observes the same totals.
    pause_times_ns: Arc<crate::index::merge_scheduler::PauseTimes>,
    /// Whether the merge has run to completion, and if so whether it
    /// succeeded.
    ///
    /// Equivalent to `OneMerge.mergeCompleted` (`MergePolicy.java:184`), the
    /// `CompletableFuture<Boolean>` that `close(success, ...)` completes once
    /// with the merge's success flag (`MergePolicy.java:281`); see
    /// [`MergeCompletion`]. Shared through an `Arc` so every clone of the
    /// merge sees, and waits for, the same completion.
    merged: Arc<MergeCompletion>,
    /// The error that stopped this merge.
    ///
    /// Equivalent to `OneMerge.error`, which `setException` records and
    /// `getException` hands back (`MergePolicy.java:339-346`).
    /// A [`LuceneError`](crate::error::LuceneError) has a single owner, so the
    /// merge keeps a [duplicate](crate::error::LuceneError::duplicate) — the
    /// same variant, message and cause — and hands out duplicates of it.
    error: Arc<Mutex<Option<crate::error::LuceneError>>>,
    /// The merged segment, once the writer has built it.
    ///
    /// Equivalent to `OneMerge.info`. Java sets and mutates it on the one
    /// `OneMerge` object the policy's `MergeSpecification` also holds, so the
    /// specification — and the `MergeObserver` over it — renders the merged
    /// segment's name (`MergePolicy.java:358-359`) and returns it from
    /// `getMergeInfo()`. `OneMerge` is `Clone` here, so the slot is shared
    /// through an `Arc<Mutex<_>>`, as [`error`](Self::get_error) is.
    info: Arc<Mutex<Option<SegmentCommitInfo>>>,
    /// When the merge started, in nanoseconds on
    /// [`now_ns`](crate::index::merge_scheduler::now_ns)'s clock, or `-1`
    /// before the writer starts it.
    ///
    /// Equivalent to `OneMerge.mergeStartNS`, a `volatile long` the writer sets
    /// in `mergeInit`/`addIndexesReaderMerge` and `ConcurrentMergeScheduler`
    /// reads from its own reference to the same `OneMerge` (`isBacklog`,
    /// `updateMergeThreads`; `ConcurrentMergeScheduler.java:394,, 823`).
    /// `OneMerge` is `Clone` here and the scheduler holds a clone, so the
    /// value is shared through an `Arc`, as [`aborted`](Self::is_aborted) is;
    /// read it with [`merge_start_ns`](Self::merge_start_ns).
    merge_start_ns: Arc<AtomicI64>,
    /// The thread executing the merge.
    ///
    /// Equivalent to `OneMergeProgress.owner` (`MergePolicy.java:103`), set
    /// once by [`merge_init`](Self::merge_init) and read only by assertions;
    /// shared through an `Arc` as every field a holder sets after the policy
    /// built the merge.
    merge_thread: Arc<OnceLock<std::thread::ThreadId>>,
    /// The readers the writer opened over [`segments`](Self::segments).
    ///
    /// Equivalent to `OneMerge.mergeReaders`. Java replaces the list wholesale
    /// under the writer's monitor; the port shares it through an `Arc<Mutex<_>>`
    /// so a cloned `OneMerge` still sees the readers the original opened.
    merge_readers: Arc<Mutex<Vec<MergeReader>>>,
    /// The hook that wraps each reader just before it is merged.
    ///
    /// Equivalent to overriding `OneMerge.wrapForMerge(CodecReader)`. Java
    /// expresses it by subclassing; Rust has no subclassing here, so the
    /// override is a closure a wrapping policy installs.
    wrap_for_merge: Option<MergeReaderWrapper>,
    /// The hook that renumbers the merged view's documents.
    ///
    /// Equivalent to overriding `OneMerge.reorder(CodecReader, Directory,
    /// Executor)`; see [`MergeReorderer`].
    reorder: Option<MergeReorderer>,
    /// The hook that runs once the merge is done and its readers are closed.
    ///
    /// Equivalent to overriding `OneMerge.mergeFinished(boolean, boolean)`; see
    /// [`MergeFinishedHook`]. Shared through an `Arc` so a cloned `OneMerge`
    /// still carries the override Java's single object would have carried.
    merge_finished: Option<MergeFinishedHook>,
    /// The hook that runs just before the merge is applied to the writer's
    /// `SegmentInfos`.
    ///
    /// Equivalent to overriding `OneMerge.onMergeComplete()`; see
    /// [`MergeCompleteHook`].
    on_merge_complete: Option<MergeCompleteHook>,
    /// The `onMergeComplete()` of the merge `IndexWriter.preparePointInTimeMerge`
    /// wraps this one in (`IndexWriter.java:4074-4087`), which runs under the
    /// writer's lock; see [`PointInTimeMergeCompleteHook`].
    on_point_in_time_merge_complete: Option<PointInTimeMergeCompleteHook>,
    /// When set, [`init_merge_readers`](Self::init_merge_readers) opens the
    /// readers only the first time it is called.
    ///
    /// Equivalent to the `onlyOnce` `AtomicBoolean` of the anonymous `OneMerge`
    /// subclass `IndexWriter.preparePointInTimeMerge` installs
    /// (`IndexWriter.java:4008,4089-4099`): that merge pulls its readers as
    /// point-in-time readers while the writer's lock is held, so the later
    /// `initMergeReaders` call `mergeMiddle` makes must not open a second set.
    init_merge_readers_once: Option<Arc<AtomicBool>>,
    /// Equivalent to overriding `OneMerge.setMergeInfo(SegmentCommitInfo)`;
    /// see [`SetMergeInfoHook`].
    set_merge_info_override: Option<SetMergeInfoHook>,
    /// Equivalent to overriding `OneMerge.initMergeReaders(IOFunction)`;
    /// see [`InitMergeReadersHook`].
    init_merge_readers_override: Option<InitMergeReadersHook>,
    /// The state a Java subclass of `OneMerge` adds, read back through
    /// [`as_any`](Self::as_any).
    ///
    /// Equivalent to declaring a subclass of `MergePolicy.OneMerge` (for
    /// example `TestOneMergeWrappingMergePolicy.WrappedOneMerge`, whose
    /// `original` field a test reads after `instanceof`). Rust has no
    /// subclassing, so the subclass's fields are a value the creator attaches.
    subclass: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

/// Replaces [`OneMerge::set_merge_info`].
///
/// Equivalent to overriding `MergePolicy.OneMerge.setMergeInfo(SegmentCommitInfo)`
/// (`MergePolicy.java:326-328`) in a subclass; the override reaches the base
/// behaviour through [`OneMerge::super_set_merge_info`].
pub type SetMergeInfoHook = Arc<dyn Fn(&OneMerge, SegmentCommitInfo) + Send + Sync>;

/// The reader factory [`OneMerge::init_merge_readers`] hands to an
/// [`InitMergeReadersHook`]: Java's `IOFunction<SegmentCommitInfo, MergeReader>`.
pub type MergeReaderFactory<'a> = dyn FnMut(&SegmentCommitInfo) -> Result<MergeReader> + 'a;

/// Replaces [`OneMerge::init_merge_readers`].
///
/// Equivalent to overriding the package-private
/// `MergePolicy.OneMerge.initMergeReaders(IOFunction)` (`MergePolicy.java:245-260`)
/// in a subclass (`TestIndexWriterMergePolicy.testForceMergeDVUpdateFileWithConcurrentFlush`);
/// the override reaches the base behaviour through
/// [`OneMerge::super_init_merge_readers`].
pub type InitMergeReadersHook =
    Arc<dyn Fn(&OneMerge, &mut MergeReaderFactory<'_>) -> Result<()> + Send + Sync>;

impl std::fmt::Debug for OneMerge {
    /// Renders the fields Java's `OneMerge` carries; the reader-wrapping hook is
    /// a closure and has no representation.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OneMerge")
            .field("segments", &self.segments)
            .field("total_max_doc", &self.total_max_doc)
            .field("estimated_merge_bytes", &self.estimated_merge_bytes)
            .field("total_merge_bytes", &self.total_merge_bytes)
            .field("max_num_segments", &self.max_num_segments())
            .field("uses_pooled_readers", &self.uses_pooled_readers)
            .field("register_done", &self.register_done)
            .field("merge_gen", &self.merge_gen)
            .field("is_external", &self.is_external)
            .field("info", &self.info)
            .field("merge_start_ns", &self.merge_start_ns())
            .finish_non_exhaustive()
    }
}

impl OneMerge {
    /// Creates a merge over `segments`.
    ///
    /// Equivalent to `OneMerge(List<SegmentCommitInfo>)`
    /// (`MergePolicy.java:218-228`).
    ///
    /// # Errors
    ///
    /// Returns Java's `RuntimeException` when `segments` is empty, and the
    /// `IllegalStateException` of a segment whose `maxDoc` is not set. The
    /// document total is summed with Java's wrapping `int` arithmetic
    /// (`IntStream.sum`).
    pub fn new(segments: Vec<SegmentCommitInfo>) -> Result<Self> {
        if segments.is_empty() {
            return Err(crate::error::LuceneError::unchecked(
                "java.lang.RuntimeException",
                "segments must include at least one segment",
            ));
        }
        let mut total_max_doc = 0i32;
        for segment in &segments {
            total_max_doc = total_max_doc.wrapping_add(segment.info.max_doc()?);
        }
        Ok(Self {
            segments,
            total_max_doc,
            estimated_merge_bytes: 0,
            total_merge_bytes: 0,
            max_num_segments: Arc::new(AtomicI32::new(-1)),
            uses_pooled_readers: true,
            register_done: false,
            merge_gen: 0,
            is_external: false,
            aborted: Arc::new(AtomicBool::new(false)),
            pause_signal: Arc::new(PauseSignal::default()),
            pause_times_ns: Arc::new(Default::default()),
            merged: Arc::new(MergeCompletion::default()),
            error: Arc::new(Mutex::new(None)),
            info: Arc::new(Mutex::new(None)),
            merge_start_ns: Arc::new(AtomicI64::new(-1)),
            merge_thread: Arc::new(OnceLock::new()),
            merge_readers: Arc::new(Mutex::new(Vec::new())),
            wrap_for_merge: None,
            reorder: None,
            merge_finished: None,
            on_merge_complete: None,
            on_point_in_time_merge_complete: None,
            init_merge_readers_once: None,
            set_merge_info_override: None,
            init_merge_readers_override: None,
            subclass: None,
        })
    }

    /// Creates a merge that wraps `one_merge`: it takes its segments, merge
    /// readers, document total and pooled-reader flag, with a fresh progress,
    /// completion and no override.
    ///
    /// Equivalent to the protected constructor `OneMerge(OneMerge)`
    /// ("Constructor for wrapping", `MergePolicy.java:251-258`); public so
    /// that wrapping policies and tests can call it, as Java subclasses do.
    pub fn wrapping(one_merge: &OneMerge) -> Self {
        let mut merge = Self::from_codec_readers(Vec::new());
        merge.segments = one_merge.segments.clone();
        merge.merge_readers = Arc::new(Mutex::new(one_merge.get_merge_reader()));
        merge.total_max_doc = one_merge.total_max_doc;
        merge.uses_pooled_readers = one_merge.uses_pooled_readers;
        merge
    }

    /// Creates a merge directly over codec readers, as
    /// `IndexWriter.addIndexes(CodecReader...)` does.
    ///
    /// Equivalent to `OneMerge(CodecReader...)`: the segment list stays empty,
    /// `total_max_doc` counts the live documents of the readers, and the merge
    /// does not use the writer's pooled readers.
    pub fn from_codec_readers(codec_readers: Vec<Arc<dyn CodecReader>>) -> Self {
        let mut readers = Vec::with_capacity(codec_readers.len());
        let mut total_docs = 0i32;
        for reader in codec_readers {
            let live_docs = reader.get_live_docs();
            total_docs += reader.num_docs();
            readers.push(MergeReader::from_codec_reader(
                reader,
                live_docs.map(Arc::from),
            ));
        }
        Self {
            segments: Vec::new(),
            total_max_doc: total_docs,
            estimated_merge_bytes: 0,
            total_merge_bytes: 0,
            max_num_segments: Arc::new(AtomicI32::new(-1)),
            uses_pooled_readers: false,
            register_done: false,
            merge_gen: 0,
            is_external: false,
            aborted: Arc::new(AtomicBool::new(false)),
            pause_signal: Arc::new(PauseSignal::default()),
            pause_times_ns: Arc::new(Default::default()),
            merged: Arc::new(MergeCompletion::default()),
            error: Arc::new(Mutex::new(None)),
            info: Arc::new(Mutex::new(None)),
            merge_start_ns: Arc::new(AtomicI64::new(-1)),
            merge_thread: Arc::new(OnceLock::new()),
            merge_readers: Arc::new(Mutex::new(readers)),
            wrap_for_merge: None,
            reorder: None,
            merge_finished: None,
            on_merge_complete: None,
            on_point_in_time_merge_complete: None,
            init_merge_readers_once: None,
            set_merge_info_override: None,
            init_merge_readers_override: None,
            subclass: None,
        }
    }

    /// Opens one [`MergeReader`] per input segment, through `reader_factory`.
    ///
    /// Equivalent to `OneMerge.initMergeReaders(IOFunction<SegmentCommitInfo, MergeReader>)`.
    /// Java assigns whatever readers were opened even when the factory fails
    /// part way, so that the caller's cleanup can close them; so does this.
    ///
    /// # Errors
    ///
    /// Propagates the first failure of `reader_factory`, after recording the
    /// readers opened before it.
    pub fn init_merge_readers<F>(&self, mut reader_factory: F) -> Result<()>
    where
        F: FnMut(&SegmentCommitInfo) -> Result<MergeReader>,
    {
        match self.init_merge_readers_override.clone() {
            Some(hook) => hook(self, &mut reader_factory),
            None => self.super_init_merge_readers(&mut reader_factory),
        }
    }

    /// Installs the override of [`init_merge_readers`](Self::init_merge_readers);
    /// see [`InitMergeReadersHook`].
    pub fn set_init_merge_readers_override(&mut self, hook: InitMergeReadersHook) {
        self.init_merge_readers_override = Some(hook);
    }

    /// The base `OneMerge.initMergeReaders(IOFunction)`
    /// (`MergePolicy.java:245-260`), which an override installed with
    /// [`set_init_merge_readers_override`](Self::set_init_merge_readers_override)
    /// calls as `super.initMergeReaders(readerFactory)`.
    ///
    /// # Errors
    ///
    /// As [`init_merge_readers`](Self::init_merge_readers).
    pub fn super_init_merge_readers(
        &self,
        reader_factory: &mut MergeReaderFactory<'_>,
    ) -> Result<()> {
        // Equivalent to the `onlyOnce.compareAndSet(false, true)` guard the
        // point-in-time merge wrapper puts in front of `super.initMergeReaders`.
        // The writer claims it and opens every reader under one hold of its
        // lock, before any merge thread can take the merge
        // (`IndexWriter.java:4003-4135`); a later caller therefore finds the
        // readers in place, or a merge the failed claim aborted.
        if let Some(once) = self.init_merge_readers_once.as_ref() {
            if once
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                debug_assert!(
                    self.is_aborted() || !self.get_merge_reader().is_empty(),
                    "the point-in-time merge's readers were claimed but never opened"
                );
                return Ok(());
            }
        }
        debug_assert!(
            self.get_merge_reader().is_empty(),
            "merge readers must be empty"
        );
        debug_assert!(!self.has_finished(), "merge is already done");
        let mut readers = Vec::with_capacity(self.segments.len());
        crate::util::IOUtils::try_finally(
            &mut readers,
            |readers| {
                for info in &self.segments {
                    // Hold onto the "live" reader; we will use this to commit
                    // merged deletes.
                    readers.push(reader_factory(info)?);
                }
                Ok(())
            },
            // `finally { this.mergeReaders = List.copyOf(readers); }`
            // (`MergePolicy.java:468-472`): whatever was opened is assigned,
            // so an exception still leaves the readers reachable for closing.
            |readers| {
                *self
                    .merge_readers
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = std::mem::take(readers);
                Ok(())
            },
        )
    }

    /// Returns the merge readers, or an empty list when they were not opened.
    ///
    /// Equivalent to `OneMerge.getMergeReader()`.
    pub fn get_merge_reader(&self) -> Vec<MergeReader> {
        self.merge_readers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Releases the merge readers and returns them, so the caller can close
    /// them.
    ///
    /// Equivalent to the reader half of the final `OneMerge.close(boolean,
    /// boolean, IOConsumer<MergeReader>)`, which clears `mergeReaders` and then
    /// applies the consumer to every reader it held.
    pub fn take_merge_readers(&self) -> Vec<MergeReader> {
        std::mem::take(
            &mut *self
                .merge_readers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Installs the hook that wraps each reader just before it is merged.
    ///
    /// Equivalent to overriding `OneMerge.wrapForMerge(CodecReader)`; see
    /// [`MergeReaderWrapper`].
    pub fn set_wrap_for_merge(&mut self, wrap: MergeReaderWrapper) {
        self.wrap_for_merge = Some(wrap);
    }

    /// Wraps `reader` prior to merging.
    ///
    /// Equivalent to `OneMerge.wrapForMerge(CodecReader)`, whose base
    /// implementation returns the reader unchanged.
    ///
    /// # Errors
    ///
    /// Propagates whatever the installed wrapper raises.
    pub fn wrap_for_merge(&self, reader: Arc<dyn CodecReader>) -> Result<Arc<dyn CodecReader>> {
        match &self.wrap_for_merge {
            Some(wrap) => wrap(reader),
            None => Ok(reader),
        }
    }

    /// Installs the hook that renumbers the merged view's documents.
    ///
    /// Equivalent to overriding `OneMerge.reorder(CodecReader, Directory,
    /// Executor)`; see [`MergeReorderer`].
    pub fn set_reorder(&mut self, reorder: MergeReorderer) {
        self.reorder = Some(reorder);
    }

    /// Renumbers the documents of `reader`, or leaves them alone.
    ///
    /// Equivalent to `OneMerge.reorder(CodecReader, Directory, Executor)`
    /// (`MergePolicy.java:317-320`), whose base implementation returns `null`.
    /// `executor` is the one the writer hands on, the merge scheduler's
    /// intra-merge executor, which the installed hook may use to parallelise
    /// the reordering; `None` stands for Java's `null`.
    ///
    /// # Errors
    ///
    /// Propagates whatever the installed reorderer raises.
    pub fn reorder(
        &self,
        reader: Arc<dyn CodecReader>,
        dir: &Arc<dyn crate::store::Directory>,
        executor: Option<&Arc<dyn crate::search::task_executor::Executor>>,
    ) -> Result<Option<Arc<crate::index::index_sorter::SorterDocMap>>> {
        match &self.reorder {
            Some(reorder) => reorder(reader, dir, executor),
            None => Ok(None),
        }
    }

    /// Installs the guard that lets the readers be opened only once.
    ///
    /// Equivalent to the `onlyOnce` flag of the anonymous `OneMerge` subclass
    /// `IndexWriter.preparePointInTimeMerge` installs; see
    /// [`init_merge_readers`](Self::init_merge_readers).
    pub fn set_init_merge_readers_once(&mut self) {
        self.init_merge_readers_once = Some(Arc::new(AtomicBool::new(false)));
    }

    /// Installs the hook that runs once the merge is done and its readers are
    /// closed.
    ///
    /// Equivalent to overriding `OneMerge.mergeFinished(boolean, boolean)`; see
    /// [`MergeFinishedHook`].
    pub fn set_merge_finished(&mut self, hook: MergeFinishedHook) {
        self.merge_finished = Some(hook);
    }

    /// Returns the hook installed by [`set_merge_finished`](Self::set_merge_finished),
    /// if any.
    ///
    /// A wrapping `OneMerge` calls the `mergeFinished` of the merge it wraps
    /// (`IndexWriter.java:4069`); since the wrapper here is the same merge with
    /// a new hook, it reads the old one first so that it can still call it.
    pub(crate) fn merge_finished_hook(&self) -> Option<MergeFinishedHook> {
        self.merge_finished.clone()
    }

    /// Reports that the merge is done and every reader it held is closed.
    ///
    /// Equivalent to `OneMerge.mergeFinished(boolean success, boolean
    /// segmentDropped)`, whose base implementation does nothing.
    ///
    /// # Errors
    ///
    /// Propagates whatever the installed hook raises.
    pub fn merge_finished(
        &self,
        success: bool,
        segment_dropped: bool,
        deleter: Option<&mut crate::index::IndexFileDeleter>,
    ) -> Result<()> {
        match &self.merge_finished {
            Some(hook) => hook(self, success, segment_dropped, deleter),
            None => Ok(()),
        }
    }

    /// Installs the hook that runs just before the merge is applied to the
    /// writer's `SegmentInfos`.
    ///
    /// Equivalent to overriding `OneMerge.onMergeComplete()`; see
    /// [`MergeCompleteHook`].
    pub fn set_on_merge_complete(&mut self, hook: MergeCompleteHook) {
        self.on_merge_complete = Some(hook);
    }

    /// Installs the writer's own hook; see [`PointInTimeMergeCompleteHook`].
    pub(crate) fn set_on_point_in_time_merge_complete(
        &mut self,
        hook: PointInTimeMergeCompleteHook,
    ) {
        self.on_point_in_time_merge_complete = Some(hook);
    }

    /// Runs the hook installed by
    /// [`set_on_point_in_time_merge_complete`](Self::set_on_point_in_time_merge_complete),
    /// if any, for a caller holding the writer's lock.
    ///
    /// # Errors
    ///
    /// Propagates whatever the installed hook raises.
    pub(crate) fn on_point_in_time_merge_complete(
        &self,
        state: &mut crate::index::index_writer::WriterState,
    ) -> Result<()> {
        match &self.on_point_in_time_merge_complete {
            Some(hook) => hook(self, state),
            None => Ok(()),
        }
    }

    /// Reports that the merged segment is about to be applied to the writer's
    /// `SegmentInfos`.
    ///
    /// Equivalent to `OneMerge.onMergeComplete()`, whose base implementation
    /// does nothing.
    ///
    /// # Errors
    ///
    /// Propagates whatever the installed hook raises.
    pub fn on_merge_complete(&self) -> Result<()> {
        match &self.on_merge_complete {
            Some(hook) => hook(self),
            None => Ok(()),
        }
    }

    /// Returns what the store needs to know about this merge when opening
    /// files for it.
    ///
    /// Equivalent to `OneMerge.getStoreMergeInfo()`.
    pub fn get_store_merge_info(&self) -> crate::store::MergeInfo {
        crate::store::MergeInfo::new(
            self.total_max_doc,
            self.estimated_merge_bytes,
            self.is_external,
            self.max_num_segments(),
        )
    }

    /// Marks the merge as started on the calling thread.
    ///
    /// Equivalent to `OneMerge.mergeInit()` (`MergePolicy.java:264-266`):
    /// `mergeProgress.setMergeThread(Thread.currentThread())`, whose `assert
    /// this.owner == null` (`MergePolicy.java:170-173`) refuses a second call.
    pub fn merge_init(&self) {
        let recorded = self.merge_thread.set(std::thread::current().id());
        debug_assert!(recorded.is_ok(), "mergeInit called twice on one merge");
    }

    /// Returns when the merge started, in nanoseconds on
    /// [`now_ns`](crate::index::merge_scheduler::now_ns)'s clock, or `-1`
    /// when it has not started.
    ///
    /// Equivalent to reading `OneMerge.mergeStartNS`.
    pub fn merge_start_ns(&self) -> i64 {
        self.merge_start_ns.load(Ordering::Acquire)
    }

    /// Returns the segment count the forced merge this merge belongs to is
    /// driving towards, or `-1` when it is not part of a forced merge.
    ///
    /// Equivalent to reading `OneMerge.maxNumSegments`.
    pub fn max_num_segments(&self) -> i32 {
        self.max_num_segments.load(Ordering::Acquire)
    }

    /// Marks this merge as part of a forced merge down to `max_num_segments`.
    ///
    /// Equivalent to assigning `OneMerge.maxNumSegments`
    /// (`IndexWriter.java:2282-2289, 5320`). Every clone of this merge observes
    /// the new value, as every holder of Java's single object does — in
    /// particular the merge thread already running it.
    pub fn set_max_num_segments(&self, max_num_segments: i32) {
        self.max_num_segments
            .store(max_num_segments, Ordering::Release);
    }

    /// Records when the merge started.
    ///
    /// Equivalent to assigning `OneMerge.mergeStartNS`
    /// (`IndexWriter.java:3629, 5739`). Every clone of this merge observes the
    /// new value, as every holder of Java's single object does.
    pub fn set_merge_start_ns(&self, merge_start_ns: i64) {
        self.merge_start_ns.store(merge_start_ns, Ordering::Release);
    }

    /// Returns the flag [`set_aborted`](Self::set_aborted) raises, shared with
    /// every clone of this merge.
    ///
    /// `ConcurrentMergeScheduler` builds the merge's
    /// [`MergeRateLimiter`](crate::index::merge_scheduler::MergeRateLimiter)
    /// over it, as Java builds the limiter over `merge.getMergeProgress()`
    /// (`ConcurrentMergeScheduler.java:720`), so a paused merge sees the abort.
    pub(crate) fn aborted_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.aborted)
    }

    /// Attaches the state of a Java subclass of `OneMerge`; see
    /// [`as_any`](Self::as_any).
    pub fn set_subclass(&mut self, state: Arc<dyn std::any::Any + Send + Sync>) {
        self.subclass = Some(state);
    }

    /// Returns the state of the Java subclass this merge stands for, or
    /// `None` for a plain `OneMerge`.
    ///
    /// Equivalent to `merge instanceof Subclass` followed by the cast: the
    /// caller downcasts the returned value to the subclass's state type.
    pub fn as_any(&self) -> Option<&(dyn std::any::Any + Send + Sync)> {
        self.subclass.as_deref()
    }

    /// Returns whether `other` is this very merge — a clone of it, or the
    /// value it was cloned from.
    ///
    /// Equivalent to Java's identity comparison of two `OneMerge` references
    /// (`mergeThread.merge != merge`, `ConcurrentMergeScheduler.java:809`):
    /// clones share their abort flag, so its address identifies the merge.
    pub fn is_same_merge(&self, other: &OneMerge) -> bool {
        Arc::ptr_eq(&self.aborted, &other.aborted)
    }

    /// Marks this merge aborted, so the running merge stops at its next check.
    ///
    /// Equivalent to `OneMerge.setAborted()`.
    pub fn set_aborted(&self) {
        self.aborted.store(true, Ordering::Release);
        // `OneMergeProgress.abort()` wakes up any paused merge thread.
        let (lock, pausing) = &*self.pause_signal;
        let _guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pausing.notify_all();
    }

    /// Returns the lock and condition a paused merge waits on, shared with
    /// every clone of this merge.
    pub(crate) fn pause_signal(&self) -> Arc<PauseSignal> {
        Arc::clone(&self.pause_signal)
    }

    /// Returns the per-reason pause counters, shared with every clone of this
    /// merge, for the rate limiter that records into them.
    pub(crate) fn pause_times_ns(&self) -> Arc<crate::index::merge_scheduler::PauseTimes> {
        Arc::clone(&self.pause_times_ns)
    }

    /// Returns how long this merge was paused, per reason, in nanoseconds.
    ///
    /// Equivalent to `OneMerge.getMergeProgress().getPauseTimes()`
    /// (`MergePolicy.java:165-168, 416-418`).
    ///
    /// **Divergence from Lucene 10.6.1.** Java collects the `EnumMap` into a
    /// `HashMap` (`Collectors.toMap`), whose iteration order follows the
    /// identity hash codes of the enum constants and so is not fixed from one
    /// JVM run to the next. This port returns the entries in declaration
    /// order, which is one of the orders Java can produce.
    pub fn get_pause_times(&self) -> Vec<(crate::index::merge_scheduler::PauseReason, i64)> {
        crate::index::merge_scheduler::PauseReason::VALUES
            .iter()
            .map(|reason| {
                (
                    *reason,
                    self.pause_times_ns[reason.ordinal()].load(Ordering::Relaxed),
                )
            })
            .collect()
    }

    /// Returns whether this merge was aborted.
    ///
    /// Equivalent to `OneMerge.isAborted()`.
    pub fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Acquire)
    }

    /// Fails with `MergeAborted` once this merge has been aborted.
    ///
    /// Equivalent to `OneMerge.checkAborted()` (`MergePolicy.java:406-410`),
    /// which throws `MergePolicy.MergeAbortedException` with the message
    /// `"merge is aborted: " + segString()`. Merge loops call it periodically so
    /// that `IndexWriter.rollback` and `deleteAll` do not have to wait for a
    /// long merge to finish.
    pub fn check_aborted(&self) -> Result<()> {
        if self.is_aborted() {
            return Err(crate::error::LuceneError::from(
                crate::error::LuceneErrorKind::MergeAborted(format!(
                    "merge is aborted: {}",
                    self.seg_string()
                )),
            ));
        }
        Ok(())
    }

    /// Records the error that stopped this merge.
    ///
    /// Equivalent to `OneMerge.setException(Throwable)`
    /// (`MergePolicy.java:339-341`).
    pub fn set_error(&self, error: &crate::error::LuceneError) {
        *self
            .error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error.duplicate());
    }

    /// Returns the error that stopped this merge, rendered, if any.
    ///
    /// The message of [`get_exception`](Self::get_exception).
    pub fn get_error(&self) -> Option<String> {
        self.error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(ToString::to_string)
    }

    /// Returns the error that stopped this merge, if any.
    ///
    /// Equivalent to `OneMerge.getException()` (`MergePolicy.java:344-346`):
    /// an equal error, the same variant, message and cause.
    pub fn get_exception(&self) -> Option<crate::error::LuceneError> {
        self.error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(crate::error::LuceneError::duplicate)
    }

    /// Completes the merge with its success flag, and returns whether this
    /// call completed it — `false` when it was already complete, which is left
    /// unchanged.
    ///
    /// Equivalent to `mergeCompleted.complete(success)`, which
    /// `OneMerge.close(boolean, boolean, IOConsumer)` calls first
    /// (`MergePolicy.java:281`).
    pub fn complete(&self, success: bool) -> bool {
        self.merged.complete(success)
    }

    /// Closes the merge: completes it with `success`, runs its
    /// `mergeFinished` hook, then hands every merge reader to
    /// `reader_consumer`, even when the hook fails.
    ///
    /// Equivalent to the package-private final
    /// `OneMerge.close(boolean, boolean, IOConsumer<MergeReader>)`
    /// (`MergePolicy.java:277-291`); public here so that the tests of the
    /// `index` package can call it, as Java's do. The hook gets no deleter,
    /// as when the merge is finished outside the writer.
    ///
    /// # Errors
    ///
    /// [`LuceneErrorKind::IllegalState`](crate::error::LuceneErrorKind::IllegalState)
    /// ("merge has already finished") when the merge was already complete;
    /// otherwise the first failure of the consumer, the later ones suppressed
    /// into it, or else the one of the hook.
    pub fn close(
        &self,
        success: bool,
        segment_dropped: bool,
        reader_consumer: impl FnMut(MergeReader) -> Result<()>,
    ) -> Result<()> {
        if !self.complete(success) {
            return Err(crate::error::LuceneError::illegal_state(
                "merge has already finished".to_string(),
            ));
        }
        crate::util::IOUtils::try_finally(
            &mut (),
            |()| self.merge_finished(success, segment_dropped, None),
            // `finally { … IOUtils.applyToAll(readers, readerConsumer); }`
            // (`MergePolicy.java:286-290`): every reader is consumed, whatever
            // the hook or the consumer throws.
            |()| {
                let readers = self.take_merge_readers().into_iter().map(Some).collect();
                crate::util::IOUtils::apply_to_all(readers, reader_consumer)
            },
        )
    }

    /// Returns whether the merge has run to completion. Never blocks.
    ///
    /// Equivalent to `OneMerge.hasFinished()` (`MergePolicy.java:440-442`):
    /// `mergeCompleted.isDone()`.
    pub fn has_finished(&self) -> bool {
        self.merged.get_now().is_some()
    }

    /// Returns whether the merge completed successfully, or `None` while it
    /// has not completed. Never blocks.
    ///
    /// Equivalent to the package-private `OneMerge.hasCompletedSuccessfully()`
    /// (`MergePolicy.java:449-451`): `Optional.ofNullable(mergeCompleted.getNow(null))`.
    pub fn has_completed_successfully(&self) -> Option<bool> {
        self.merged.get_now()
    }

    /// Waits at most `timeout` for this merge to be completed, and returns
    /// whether it was.
    ///
    /// Equivalent to the package-private `OneMerge.await(long, TimeUnit)`
    /// (`MergePolicy.java:425-434`): `mergeCompleted.get(timeout, timeUnit)`,
    /// whose `TimeoutException` is the `false` answer. The `long` and
    /// `TimeUnit` pair becomes a [`Duration`](std::time::Duration).
    ///
    /// # Errors
    ///
    /// `ThreadInterruptedException` when the thread is interrupted while the
    /// merge is not completed (`MergePolicy.java:429-430`).
    pub fn r#await(&self, timeout: std::time::Duration) -> Result<bool> {
        self.merged.get_until(std::time::Instant::now() + timeout)
    }

    /// Returns the total number of documents to be merged; this does not
    /// account for deleted documents.
    ///
    /// Equivalent to `OneMerge.totalNumDocs()`, which returns `totalMaxDoc`.
    pub fn total_num_docs(&self) -> i32 {
        self.total_max_doc
    }

    /// Returns the summed byte size of the merge inputs.
    ///
    /// Equivalent to `OneMerge.totalBytesSize()`.
    pub fn total_bytes_size(&self) -> i64 {
        self.total_merge_bytes
    }

    /// Records the merged segment this merge produced; every clone of this
    /// merge sees it.
    ///
    /// Equivalent to `OneMerge.setMergeInfo(SegmentCommitInfo)`.
    pub fn set_merge_info(&self, info: SegmentCommitInfo) {
        match &self.set_merge_info_override {
            Some(hook) => hook(self, info),
            None => self.super_set_merge_info(info),
        }
    }

    /// The base `OneMerge.setMergeInfo(SegmentCommitInfo)`
    /// (`MergePolicy.java:326-328`), which an override installed with
    /// [`set_set_merge_info_override`](Self::set_set_merge_info_override)
    /// calls as `super.setMergeInfo(info)`.
    pub fn super_set_merge_info(&self, info: SegmentCommitInfo) {
        *self.info() = Some(info);
    }

    /// Installs the override of [`set_merge_info`](Self::set_merge_info).
    ///
    /// Equivalent to an anonymous `OneMerge` subclass overriding
    /// `setMergeInfo` (`TestAddIndexes.testSetDiagnostics`); see
    /// [`SetMergeInfoHook`].
    pub fn set_set_merge_info_override(&mut self, hook: SetMergeInfoHook) {
        self.set_merge_info_override = Some(hook);
    }

    /// Returns the merged segment, once the writer has built it.
    ///
    /// Equivalent to `OneMerge.getMergeInfo()`. Java returns the shared object;
    /// this returns a copy of it, and [`info`](Self::info) gives the writer
    /// the shared slot itself.
    pub fn get_merge_info(&self) -> Option<SegmentCommitInfo> {
        self.info().clone()
    }

    /// Locks the shared merged-segment slot: Java's package-private
    /// `OneMerge.info` field, which `IndexWriter` reads and mutates in place.
    ///
    /// Java's field is a plain reference that `segString()` reads without a
    /// lock (`MergePolicy.java:349-368`); this slot is a mutex, which gives it
    /// a place in the writer's lock order. The writer reads it while it holds
    /// its own lock — `forceMerge` marks every pending and running merge's
    /// segment (`IndexWriter.java:2282-2289`) and renders a failed one
    /// (`IndexWriter.java:2295-2313`) — and so may any code the writer calls
    /// under that lock, such as an `InfoStream` that renders a merge with
    /// [`seg_string`](Self::seg_string). The guard must therefore never be
    /// held while the writer's lock is taken — a failure that deletes files
    /// through the writer is one such call — and must not be held across a
    /// call that renders or locks this merge again, such as
    /// [`seg_string`](Self::seg_string).
    ///
    /// Public so that a [`SetMergeInfoHook`] can change the merged segment it
    /// has just set, as Java's override changes the shared `info` object.
    pub fn info(&self) -> std::sync::MutexGuard<'_, Option<SegmentCommitInfo>> {
        self.info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the slot [`info`](Self::info) locks is free, for the tests of
    /// the writer's lock order.
    #[cfg(test)]
    pub(crate) fn info_is_free(&self) -> bool {
        !matches!(
            self.info.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        )
    }

    /// Returns how many documents the merged segment will hold, before deletes
    /// are applied.
    ///
    /// Equivalent to `OneMerge.totalMaxDoc()`.
    pub fn total_max_doc(&self) -> i32 {
        self.total_max_doc
    }

    /// Renders the merge the way Lucene's `segString()` does.
    ///
    /// Equivalent to `OneMerge.segString()` (`MergePolicy.java:349-368`): each
    /// segment's `toString()`, separated by spaces, then `" into "` and the
    /// merged segment's name once it is known, the `maxNumSegments` of a forced
    /// merge, and `" [ABORTED]"` for an aborted merge.
    pub fn seg_string(&self) -> String {
        let mut out = self
            .segments
            .iter()
            .map(|segment| segment.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        if let Some(info) = self.info().as_ref() {
            out.push_str(" into ");
            out.push_str(&info.info.name);
        }
        let max_num_segments = self.max_num_segments();
        if max_num_segments != -1 {
            out.push_str(&format!(" [maxNumSegments={max_num_segments}]"));
        }
        if self.is_aborted() {
            out.push_str(" [ABORTED]");
        }
        out
    }
}

/// A set of merges the policy wants performed together.
///
/// Equivalent to `MergePolicy.MergeSpecification`.
#[derive(Debug, Default, Clone)]
pub struct MergeSpecification {
    /// The merges, in the order the policy chose.
    pub merges: Vec<OneMerge>,
}

impl MergeSpecification {
    /// Creates an empty specification.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a merge.
    pub fn add(&mut self, merge: OneMerge) {
        self.merges.push(merge);
    }

    /// Returns whether the specification holds no merges.
    pub fn is_empty(&self) -> bool {
        self.merges.is_empty()
    }

    /// Waits at most `timeout_millis` for every merge of this specification to
    /// finish, and returns whether they all did.
    ///
    /// Equivalent to the package-private
    /// `MergePolicy.MergeSpecification.await(long timeout, TimeUnit unit)`
    /// (`MergePolicy.java:539-549`), called with milliseconds: it blocks on
    /// [`get_merge_completed_futures`](Self::get_merge_completed_futures)
    /// for at most the timeout, whose `TimeoutException` is the `false`
    /// answer. A timeout that is not positive does not wait, as
    /// `CompletableFuture.get` with such a timeout does not.
    ///
    /// # Errors
    ///
    /// `ThreadInterruptedException` when the thread is interrupted while a
    /// merge is not finished (`MergePolicy.java:544-545`).
    pub fn r#await(&self, timeout_millis: i64) -> Result<bool> {
        let timeout = std::time::Duration::from_millis(timeout_millis.max(0).unsigned_abs());
        self.get_merge_completed_futures().join_timeout(timeout)
    }
}

impl MergeSpecification {
    /// Returns a handle that completes once every merge of this specification
    /// has finished.
    ///
    /// Equivalent to the package-private
    /// `MergePolicy.MergeSpecification.getMergeCompletedFutures()`, which is
    /// `CompletableFuture.allOf` over each merge's `mergeCompleted`.
    pub fn get_merge_completed_futures(&self) -> MergeCompletedFuture {
        MergeCompletedFuture {
            merges: self.merges.clone(),
        }
    }

    /// Waits, without a time limit, for every merge of this specification to
    /// finish, and returns `true`.
    ///
    /// Equivalent to the package-private `MergeSpecification.await()`, which
    /// blocks on [`get_merge_completed_futures`](Self::get_merge_completed_futures)
    /// and returns `true` unless the future fails — which it never does,
    /// because each `mergeCompleted` is completed normally, with the merge's
    /// success flag. The name differs from Java's because Rust has no
    /// overloading and `r#await` is the timed variant.
    ///
    /// # Errors
    ///
    /// `ThreadInterruptedException` when the thread is interrupted while a
    /// merge is not finished (`MergePolicy.java:531-532`).
    pub fn await_completion(&self) -> Result<bool> {
        self.get_merge_completed_futures().get()?;
        Ok(true)
    }
}

/// Completes once every merge of a [`MergeSpecification`] has finished.
///
/// **Divergence from Lucene 10.6.1.** Stands in for the JDK
/// `CompletableFuture<Void>` that
/// `MergeSpecification.getMergeCompletedFutures()` builds with
/// `CompletableFuture.allOf` over each merge's `mergeCompleted` future, and
/// that `MergeObserver.awaitAsync()` hands out. Rust's standard library has
/// no `CompletableFuture`, so this handle offers the operations a holder of
/// that future uses, `isDone()`, `join()` and the timed `get`, over the
/// merges' own completions: it is done once every one of them is, and a wait
/// blocks on each in turn, as the composite future completes only after its
/// last component.
#[derive(Debug, Clone)]
pub struct MergeCompletedFuture {
    merges: Vec<OneMerge>,
}

impl MergeCompletedFuture {
    /// Returns whether every merge has finished.
    ///
    /// Equivalent to `CompletableFuture.isDone()`.
    pub fn is_done(&self) -> bool {
        self.merges.iter().all(OneMerge::has_finished)
    }

    /// Blocks until every merge has finished.
    ///
    /// Equivalent to `CompletableFuture.join()`, which ignores an interrupt.
    pub fn join(&self) {
        for merge in &self.merges {
            merge.merged.join();
        }
    }

    /// Blocks until every merge has finished or the thread is interrupted.
    ///
    /// Equivalent to `CompletableFuture.get()`, with the
    /// `InterruptedException` wrapped as its caller,
    /// [`MergeSpecification::await_completion`], wraps it.
    fn get(&self) -> Result<()> {
        self.merges.iter().try_for_each(|merge| merge.merged.get())
    }

    /// Blocks for at most `timeout` until every merge has finished, and
    /// returns whether they all did.
    ///
    /// Equivalent to `CompletableFuture.get(long, TimeUnit)`, whose
    /// `TimeoutException` is the `false` answer. The deadline is shared by
    /// every merge, so the whole wait lasts at most `timeout`.
    ///
    /// # Errors
    ///
    /// `ThreadInterruptedException`, in which Lucene wraps the
    /// `InterruptedException` of that `get`, when the thread is interrupted
    /// while a merge is not finished.
    pub fn join_timeout(&self, timeout: std::time::Duration) -> Result<bool> {
        let deadline = std::time::Instant::now() + timeout;
        for merge in &self.merges {
            if !merge.merged.get_until(deadline)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Returns whether the future completed exceptionally.
    ///
    /// Equivalent to `CompletableFuture.isCompletedExceptionally()` on the
    /// `CompletableFuture.allOf` of the merges' `mergeCompleted` futures
    /// (`MergePolicy.getMergeCompletedFutures`). Each of those is only ever
    /// completed normally, with the merge's success flag
    /// (`mergeCompleted.complete(success)`, `MergePolicy.java:281`), so the
    /// answer is always `false`.
    pub fn is_completed_exceptionally(&self) -> bool {
        false
    }
}

/// Monitors the merges a call to `IndexWriter::force_merge_deletes` started,
/// and waits for them.
///
/// Equivalent to `org.apache.lucene.index.MergePolicy.MergeObserver`
/// (`MergePolicy.java:944-1032`), which `IndexWriter.forceMergeDeletes(boolean)`
/// returns. When no merges were needed it holds no specification:
/// [`num_merges`](Self::num_merges) is `0` and `r#await`
/// returns `true` at once.
///
/// It holds the merges the policy chose, sharing their completion, abort and
/// merged-segment state with the writer's own copies, as Java shares the very
/// `OneMerge` objects: [`num_completed_merges`] and the waits follow the merges
/// as they run, and the [`Display`](std::fmt::Display) shows each merged
/// segment's name (`" into _N"`) once `IndexWriter.mergeInit` has set it.
///
/// [`num_completed_merges`]: Self::num_completed_merges
#[derive(Debug, Clone)]
pub struct MergeObserver {
    spec: Option<MergeSpecification>,
}

impl MergeObserver {
    /// Observes `spec`, or nothing when no merges were needed.
    ///
    /// Equivalent to the package-private
    /// `MergeObserver(MergePolicy.MergeSpecification)`.
    pub(crate) fn new(spec: Option<MergeSpecification>) -> Self {
        Self { spec }
    }

    /// Returns how many merges were scheduled, `0` when none were.
    ///
    /// Equivalent to `MergeObserver.numMerges()`.
    pub fn num_merges(&self) -> i32 {
        self.spec
            .as_ref()
            .map_or(0, |spec| spec.merges.len() as i32)
    }

    /// Returns how many of the scheduled merges have finished.
    ///
    /// Equivalent to `MergeObserver.numCompletedMerges()`.
    pub fn num_completed_merges(&self) -> i32 {
        self.spec.as_ref().map_or(0, |spec| {
            spec.merges
                .iter()
                .filter(|merge| merge.has_finished())
                .count() as i32
        })
    }

    /// Waits for every scheduled merge to finish; returns `true` at once when
    /// none was scheduled.
    ///
    /// Equivalent to `MergeObserver.await()`, which is
    /// `spec == null || spec.await()`.
    ///
    /// # Errors
    ///
    /// As [`MergeSpecification::await_completion`].
    pub fn r#await(&self) -> Result<bool> {
        match &self.spec {
            None => Ok(true),
            Some(spec) => spec.await_completion(),
        }
    }

    /// Waits at most `timeout` for every scheduled merge to finish; returns
    /// `true` at once when none was scheduled, and `false` when the time ran
    /// out first.
    ///
    /// Equivalent to `MergeObserver.await(long, TimeUnit)`, which is
    /// `spec == null || spec.await(timeout, unit)`; the `long` and `TimeUnit`
    /// pair becomes a [`Duration`](std::time::Duration).
    ///
    /// # Errors
    ///
    /// As [`MergeSpecification::await`].
    pub fn await_timeout(&self, timeout: std::time::Duration) -> Result<bool> {
        match &self.spec {
            None => Ok(true),
            Some(spec) => spec.get_merge_completed_futures().join_timeout(timeout),
        }
    }

    /// Returns a handle that completes once every scheduled merge has
    /// finished — already complete when none was scheduled.
    ///
    /// Equivalent to `MergeObserver.awaitAsync()`; see
    /// [`MergeCompletedFuture`] for what stands in for the
    /// `CompletableFuture<Void>` Java returns.
    pub fn await_async(&self) -> MergeCompletedFuture {
        match &self.spec {
            None => MergeCompletedFuture { merges: Vec::new() },
            Some(spec) => spec.get_merge_completed_futures(),
        }
    }
}

impl std::fmt::Display for MergeObserver {
    /// Equivalent to `MergeObserver.toString()`:
    /// `"MergeObserver: no merges"`, or
    /// `String.format(Locale.ROOT, "MergeObserver: %d merges\n%s", numMerges(), spec)`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.spec {
            None => f.write_str("MergeObserver: no merges"),
            Some(spec) => write!(f, "MergeObserver: {} merges\n{spec}", self.num_merges()),
        }
    }
}

impl std::fmt::Display for MergeSpecification {
    /// Equivalent to `MergeSpecification.toString()`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MergeSpec:")?;
        for (i, merge) in self.merges.iter().enumerate() {
            write!(f, "\n  {}: {}", i + 1, merge.seg_string())?;
        }
        Ok(())
    }
}

/// Default ratio above which a merged segment is not written as a compound file.
pub const DEFAULT_NO_CFS_RATIO: f64 = 1.0;
/// Default size above which a merged segment is not written as a compound file.
pub const DEFAULT_MAX_CFS_SEGMENT_SIZE: i64 = i64::MAX;

/// The two compound-file settings every merge policy carries.
///
/// Equivalent to the protected `MergePolicy.noCFSRatio` and
/// `MergePolicy.maxCFSSegmentSize` fields, which the base class declares once
/// and every subclass shares. Rust has no implementation inheritance, so the
/// pair is a value each policy composes.
///
/// Java's setters are public and reachable through any alias of the policy —
/// `FilterMergePolicy.setNoCFSRatio` calls straight into the wrapped policy —
/// so the fields are held in atomics and written through `&self`, which is what
/// lets a policy behind an `Arc` still be configured.
#[derive(Debug)]
pub struct CfsSettings {
    /// `noCFSRatio`, held as the bit pattern of an `f64`.
    no_cfs_ratio: std::sync::atomic::AtomicU64,
    /// `maxCFSSegmentSize`, in bytes.
    max_cfs_segment_size: std::sync::atomic::AtomicI64,
}

impl Clone for CfsSettings {
    fn clone(&self) -> Self {
        Self::new(self.get_no_cfs_ratio(), self.get_max_cfs_segment_size())
    }
}

impl Default for CfsSettings {
    fn default() -> Self {
        Self::new(DEFAULT_NO_CFS_RATIO, DEFAULT_MAX_CFS_SEGMENT_SIZE)
    }
}

impl CfsSettings {
    /// Creates the pair with the given ratio and byte cap.
    pub fn new(no_cfs_ratio: f64, max_cfs_segment_size: i64) -> Self {
        Self {
            no_cfs_ratio: std::sync::atomic::AtomicU64::new(no_cfs_ratio.to_bits()),
            max_cfs_segment_size: std::sync::atomic::AtomicI64::new(max_cfs_segment_size),
        }
    }

    /// Returns the current `noCFSRatio`.
    ///
    /// Equivalent to `MergePolicy.getNoCFSRatio()`.
    pub fn get_no_cfs_ratio(&self) -> f64 {
        f64::from_bits(self.no_cfs_ratio.load(Ordering::Relaxed))
    }

    /// Sets the fraction of the index above which a merged segment is left out
    /// of a compound file even when compound files are enabled.
    ///
    /// Equivalent to `MergePolicy.setNoCFSRatio(double)`. Set it to `1.0` to
    /// always use a compound file regardless of merge size.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument)
    /// when `no_cfs_ratio` is outside `[0.0, 1.0]`.
    pub fn set_no_cfs_ratio(&self, no_cfs_ratio: f64) -> Result<()> {
        // `MergePolicy.java:815`: `NaN` passes, as in Java.
        #[allow(clippy::manual_range_contains)]
        if no_cfs_ratio < 0.0 || no_cfs_ratio > 1.0 {
            return Err(crate::error::LuceneError::illegal_argument(format!(
                "noCFSRatio must be 0.0 to 1.0 inclusive; got {}",
                crate::util::java_fmt::double_to_string(no_cfs_ratio)
            )));
        }
        self.no_cfs_ratio
            .store(no_cfs_ratio.to_bits(), Ordering::Relaxed);
        Ok(())
    }

    /// Returns the largest size allowed for a compound-file segment, in bytes.
    pub fn get_max_cfs_segment_size(&self) -> i64 {
        self.max_cfs_segment_size.load(Ordering::Relaxed)
    }

    /// Returns the largest size allowed for a compound-file segment, in MB.
    ///
    /// Equivalent to `MergePolicy.getMaxCFSSegmentSizeMB()`.
    pub fn get_max_cfs_segment_size_mb(&self) -> f64 {
        self.get_max_cfs_segment_size() as f64 / 1024. / 1024.
    }

    /// Sets the size above which a merged segment is left out of a compound
    /// file even when compound files are enabled.
    ///
    /// Equivalent to `MergePolicy.setMaxCFSSegmentSizeMB(double)`. Set it to
    /// `f64::INFINITY` (the default) with a ratio of `1.0` to always use a
    /// compound file regardless of merge size.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument)
    /// when `v` is negative.
    pub fn set_max_cfs_segment_size_mb(&self, v: f64) -> Result<()> {
        if v < 0.0 {
            return Err(crate::error::LuceneError::illegal_argument(format!(
                "maxCFSSegmentSizeMB must be >=0 (got {})",
                crate::util::java_fmt::double_to_string(v)
            )));
        }
        let v = v * 1024. * 1024.;
        // Java casts the double to long, which saturates at Long.MAX_VALUE.
        let bytes = if v > i64::MAX as f64 {
            i64::MAX
        } else {
            v as i64
        };
        self.max_cfs_segment_size.store(bytes, Ordering::Relaxed);
        Ok(())
    }
}

/// Hands out a segment's latest reader on demand.
///
/// Equivalent to the `IOSupplier<CodecReader>` Java's merge policies are given
/// by `keepFullyDeletedSegment` and `numDeletesToMerge`.
pub type CodecReaderSupplier<'a> =
    dyn FnMut() -> Result<Arc<dyn crate::index::codec_reader::CodecReader>> + 'a;

/// Decides which segments to merge and when.
///
/// Equivalent to `org.apache.lucene.index.MergePolicy`.
/// [`std::fmt::Display`] is a supertrait because `FilterMergePolicy.toString()`
/// concatenates the policy it wraps, and `LiveIndexWriterConfig.toString()`
/// concatenates the configured policy.
pub trait MergePolicy: Send + Sync + std::fmt::Display {
    /// Returns the merges to run for `merge_trigger`, or `None` when there are
    /// none.
    ///
    /// Equivalent to `MergePolicy.findMerges(MergeTrigger, SegmentInfos, MergeContext)`.
    fn find_merges(
        &self,
        merge_trigger: MergeTrigger,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>>;

    /// Returns the merges that turn the readers handed to
    /// [`IndexWriter::add_indexes_codec_readers`](crate::index::index_writer::IndexWriter::add_indexes_codec_readers)
    /// into segments of the index, or `None` when there are none.
    ///
    /// Equivalent to `MergePolicy.findMerges(CodecReader...)`
    /// (`MergePolicy.java:642-646`); the name differs because Rust has no
    /// overloading. The default creates a single merge over every reader —
    /// the lowest concurrency; a policy may override it to merge each reader
    /// on its own.
    ///
    /// # Errors
    ///
    /// An override may fail; the default does not.
    fn find_merges_for_readers(
        &self,
        readers: &[Arc<dyn CodecReader>],
    ) -> Result<Option<MergeSpecification>> {
        let mut merge_spec = MergeSpecification::new();
        merge_spec.add(OneMerge::from_codec_readers(readers.to_vec()));
        Ok(Some(merge_spec))
    }

    /// Returns the merges that bring the index down to `max_num_segments`.
    ///
    /// Equivalent to `MergePolicy.findForcedMerges`.
    fn find_forced_merges(
        &self,
        segment_infos: &SegmentInfos,
        max_num_segments: i32,
        segments_to_merge: &HashMap<String, bool>,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>>;

    /// Returns the merges that expunge deleted documents.
    ///
    /// Equivalent to `MergePolicy.findForcedDeletesMerges`.
    fn find_forced_deletes_merges(
        &self,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>>;

    /// Identifies merges to run synchronously on commit.
    ///
    /// Equivalent to `MergePolicy.findFullFlushMerges`. The default returns the
    /// natural merges from [`find_merges`](Self::find_merges) whose segments are
    /// all below [`max_full_flush_merge_size`](Self::max_full_flush_merge_size).
    fn find_full_flush_merges(
        &self,
        merge_trigger: MergeTrigger,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        let Some(merge_spec) = self.find_merges(merge_trigger, segment_infos, merge_context)?
        else {
            return Ok(None);
        };
        let max_size = self.max_full_flush_merge_size();
        let mut new_spec: Option<MergeSpecification> = None;
        for one_merge in merge_spec.merges {
            let mut below_max = true;
            for sci in &one_merge.segments {
                if self.size(sci, merge_context)? >= max_size {
                    below_max = false;
                    break;
                }
            }
            if below_max {
                new_spec
                    .get_or_insert_with(MergeSpecification::new)
                    .add(one_merge);
            }
        }
        Ok(new_spec)
    }

    /// Returns whether the merged segment should be written as a compound file.
    ///
    /// Equivalent to `MergePolicy.useCompoundFile`. The default returns `true`
    /// exactly when the merged segment's size is at or below both
    /// [`get_max_cfs_segment_size`](Self::get_max_cfs_segment_size) and
    /// [`get_no_cfs_ratio`](Self::get_no_cfs_ratio) times the total index size.
    fn use_compound_file(
        &self,
        infos: &SegmentInfos,
        merged_info: &SegmentCommitInfo,
        merge_context: &dyn MergeContext,
    ) -> Result<bool> {
        if self.get_no_cfs_ratio() == 0.0 {
            return Ok(false);
        }
        let merged_info_size = self.size(merged_info, merge_context)?;
        if merged_info_size > self.get_max_cfs_segment_size() {
            return Ok(false);
        }
        if self.get_no_cfs_ratio() >= 1.0 {
            return Ok(true);
        }
        let mut total_size = 0i64;
        for info in infos.iter() {
            total_size += self.size(info, merge_context)?;
        }
        Ok(merged_info_size as f64 <= self.get_no_cfs_ratio() * total_size as f64)
    }

    /// Returns the byte size of `info`, prorated by the fraction of its
    /// documents that are not deleted.
    ///
    /// Equivalent to `MergePolicy.size(SegmentCommitInfo, MergeContext)`
    /// (`MergePolicy.java:761-769`); the body is [`merge_policy_size`], which
    /// an override reaches where Java calls `super.size`.
    fn size(&self, info: &SegmentCommitInfo, merge_context: &dyn MergeContext) -> Result<i64> {
        merge_policy_size(self, info, merge_context)
    }

    /// Returns the largest segment size a full-flush merge may include.
    ///
    /// Equivalent to `MergePolicy.maxFullFlushMergeSize()`.
    fn max_full_flush_merge_size(&self) -> i64 {
        0
    }

    /// Returns whether `info` is already fully merged: no pending deletes, and
    /// its compound-file state already matches what this policy would choose.
    ///
    /// Equivalent to `MergePolicy.isMerged(SegmentInfos, SegmentCommitInfo, MergeContext)`.
    fn is_merged(
        &self,
        infos: &SegmentInfos,
        info: &SegmentCommitInfo,
        merge_context: &dyn MergeContext,
    ) -> Result<bool> {
        let del_count = merge_context.num_deletes_to_merge(info)?;
        debug_assert!(self.assert_del_count(del_count, info)?);
        Ok(del_count == 0
            && self.use_compound_file(infos, info, merge_context)?
                == info.info.get_use_compound_file())
    }

    /// Returns whether a segment whose documents are all deleted must be kept.
    ///
    /// Equivalent to `MergePolicy.keepFullyDeletedSegment(IOSupplier<CodecReader>)`
    /// (`MergePolicy.java:845-848`), which answers `false`. `reader_supplier`
    /// hands out the segment's latest reader, for a policy that must look at
    /// the documents — `SoftDeletesRetentionMergePolicy` keeps a segment whose
    /// documents its retention query still matches.
    ///
    /// # Errors
    ///
    /// Propagates whatever obtaining or searching the reader raises.
    fn keep_fully_deleted_segment(
        &self,
        _reader_supplier: &mut CodecReaderSupplier<'_>,
    ) -> Result<bool> {
        Ok(false)
    }

    /// Returns the number of deletes a merge would claim back for `info`.
    ///
    /// Equivalent to `MergePolicy.numDeletesToMerge(SegmentCommitInfo, int, IOSupplier<CodecReader>)`.
    /// The default returns `del_count` unchanged; a soft-deletes-aware policy
    /// overrides it to exclude deletes that must survive the merge.
    fn num_deletes_to_merge_default(&self, _info: &SegmentCommitInfo, del_count: i32) -> i32 {
        del_count
    }

    /// Returns the number of deletes a merge would claim back for `info`,
    /// given a supplier of the segment's latest reader.
    ///
    /// Equivalent to `MergePolicy.numDeletesToMerge(SegmentCommitInfo, int,
    /// IOSupplier<CodecReader>)`, as `ReadersAndUpdates.numDeletesToMerge` calls
    /// it. The default answers
    /// [`num_deletes_to_merge_default`](Self::num_deletes_to_merge_default)
    /// without opening the reader; a policy that must look at the documents —
    /// `SoftDeletesRetentionMergePolicy` — overrides it, and a filtering policy
    /// forwards it.
    ///
    /// # Errors
    ///
    /// Propagates whatever obtaining or searching the reader raises.
    fn num_deletes_to_merge_with_reader(
        &self,
        info: &SegmentCommitInfo,
        del_count: i32,
        _reader_supplier: &mut dyn FnMut() -> Result<
            Arc<dyn crate::index::codec_reader::CodecReader>,
        >,
    ) -> Result<i32> {
        Ok(self.num_deletes_to_merge_default(info, del_count))
    }

    /// Returns the ratio above which a merged segment is not a compound file.
    ///
    /// Equivalent to `MergePolicy.getNoCFSRatio()`.
    fn get_no_cfs_ratio(&self) -> f64 {
        DEFAULT_NO_CFS_RATIO
    }

    /// Returns the size above which a merged segment is not a compound file.
    fn get_max_cfs_segment_size(&self) -> i64 {
        DEFAULT_MAX_CFS_SEGMENT_SIZE
    }

    /// Returns the largest size allowed for a compound-file segment, in MB.
    ///
    /// Equivalent to `MergePolicy.getMaxCFSSegmentSizeMB()`.
    fn get_max_cfs_segment_size_mb(&self) -> f64 {
        self.get_max_cfs_segment_size() as f64 / 1024. / 1024.
    }

    /// Sets the fraction of the index above which a merged segment is left out
    /// of a compound file even when compound files are enabled.
    ///
    /// Equivalent to `MergePolicy.setNoCFSRatio(double)`. The default reports
    /// that this policy has no such setting to write; every policy that carries
    /// [`CfsSettings`] overrides it.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument)
    /// when the ratio is outside `[0.0, 1.0]`, and
    /// [`LuceneErrorKind::UnsupportedOperation`](crate::error::LuceneErrorKind::UnsupportedOperation)
    /// when the policy holds no compound-file settings.
    fn set_no_cfs_ratio(&self, no_cfs_ratio: f64) -> Result<()> {
        let _ = no_cfs_ratio;
        Err(crate::error::LuceneError::unsupported_operation(
            "this merge policy has no compound-file settings to set".to_string(),
        ))
    }

    /// Sets the size above which a merged segment is left out of a compound
    /// file even when compound files are enabled.
    ///
    /// Equivalent to `MergePolicy.setMaxCFSSegmentSizeMB(double)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument)
    /// when `v` is negative, and
    /// [`LuceneErrorKind::UnsupportedOperation`](crate::error::LuceneErrorKind::UnsupportedOperation)
    /// when the policy holds no compound-file settings.
    fn set_max_cfs_segment_size_mb(&self, v: f64) -> Result<()> {
        let _ = v;
        Err(crate::error::LuceneError::unsupported_operation(
            "this merge policy has no compound-file settings to set".to_string(),
        ))
    }

    /// Asserts that `del_count` is a valid delete count for `info`.
    ///
    /// Equivalent to `MergePolicy.assertDelCount(int, SegmentCommitInfo)`,
    /// which Java only ever calls from inside an `assert`, so the check runs in
    /// a test build and vanishes otherwise. `debug_assert!` is the same
    /// arrangement here.
    ///
    /// # Errors
    ///
    /// Returns an error when `info`'s document count cannot be read.
    fn assert_del_count(&self, del_count: i32, info: &SegmentCommitInfo) -> Result<bool> {
        debug_assert!(del_count >= 0, "delCount must be positive: {del_count}");
        let max_doc = info.info.max_doc()?;
        debug_assert!(
            del_count <= max_doc,
            "delCount: {del_count} must be leq than maxDoc: {max_doc}"
        );
        Ok(true)
    }

    /// This policy as [`Any`](std::any::Any), for the `instanceof` tests Java
    /// code makes on a `MergePolicy` (`TestUtil.reduceOpenFiles` narrows to
    /// `LogMergePolicy` or `TieredMergePolicy`, `TestUtil.java:1460-1466`).
    ///
    /// **This has no counterpart in Lucene 10.6.1.** Java tests the run-time
    /// class of any object; a Rust trait object exposes its concrete type only
    /// through `Any`, which an implementation opts into by returning
    /// `Some(self)`. The default, `None`, answers `false` to every such test.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }
}

/// Returns the byte size of `info`, prorated by the fraction of its documents
/// that are not deleted.
///
/// The body of `MergePolicy.size(SegmentCommitInfo, MergeContext)`
/// (`MergePolicy.java:761-769`), which the trait's default
/// [`MergePolicy::size`] runs. It is a free function so that an override can
/// reach it where Java calls `super.size(info, mergeContext)`, as
/// `LogMergePolicy.sizeBytes` does (`LogMergePolicy.java:180-185`).
///
/// # Errors
///
/// Propagates whatever reading the segment's files, `max_doc` or delete count
/// raises.
pub fn merge_policy_size<P: MergePolicy + ?Sized>(
    policy: &P,
    info: &SegmentCommitInfo,
    merge_context: &dyn MergeContext,
) -> Result<i64> {
    // `info.sizeInBytes()` (`MergePolicy.java:762`): the memoised size.
    let byte_size = info.size_in_bytes()?;
    let del_count = merge_context.num_deletes_to_merge(info)?;
    debug_assert!(policy.assert_del_count(del_count, info)?);
    let max_doc = info.info.max_doc()?;
    let del_ratio = if max_doc <= 0 {
        0.0
    } else {
        f64::from(del_count) / f64::from(max_doc)
    };
    debug_assert!(del_ratio <= 1.0);
    Ok(if max_doc <= 0 {
        byte_size
    } else {
        (byte_size as f64 * (1.0 - del_ratio)) as i64
    })
}

/// `segmentsToMerge` as Java's `Map<SegmentCommitInfo, Boolean>.toString()`:
/// `{info=true, ...}`, each key by `SegmentCommitInfo.toString()`, which holds
/// no deletion count (`SegmentCommitInfo.java:400-402`); the order is a hash
/// order in Java too. The map is keyed by name, so a key no longer in
/// `segment_infos` (a segment already merged away) renders as its name, where
/// Java still holds the object.
fn segments_to_merge_string(
    segment_infos: &SegmentInfos,
    segments_to_merge: &HashMap<String, bool>,
) -> String {
    let entries: Vec<String> = segments_to_merge
        .iter()
        .map(|(name, is_original)| {
            let key = segment_infos
                .iter()
                .find(|info| &info.info.name == name)
                .map_or_else(|| name.clone(), ToString::to_string);
            format!("{key}={is_original}")
        })
        .collect();
    format!("{{{}}}", entries.join(", "))
}

/// Renders `infos` the way `MergePolicy.segString(MergeContext, Iterable)` does.
///
/// # Errors
///
/// Propagates what [`MergeContext::num_deleted_docs`] raises.
pub fn seg_string<'a>(
    merge_context: &dyn MergeContext,
    infos: impl IntoIterator<Item = &'a SegmentCommitInfo>,
) -> Result<String> {
    Ok(infos
        .into_iter()
        .map(|info| {
            // `info.toString(mergeContext.numDeletedDocs(info) - info.getDelCount())`
            // (`MergePolicy.java:872-876`) is `SegmentCommitInfo.toString(int
            // pendingDelCount)`, which adds the segment's own deletion count
            // back: the segment renders with every deletion the context knows.
            Ok(info.to_string_with_pending_del_count(
                merge_context.num_deleted_docs(info)? - info.get_del_count(),
            ))
        })
        .collect::<Result<Vec<_>>>()?
        .join(" "))
}

/// Logs `message` to the merge context's info stream under the `"MP"` component,
/// when it is enabled.
///
/// Equivalent to `MergePolicy.message(String, MergeContext)`.
pub fn mp_message(message: &str, merge_context: &dyn MergeContext) {
    if mp_verbose(merge_context) {
        merge_context.get_info_stream().message("MP", message);
    }
}

/// Returns whether the merge context's info stream is enabled for `"MP"`.
///
/// Equivalent to `MergePolicy.verbose(MergeContext)`.
pub fn mp_verbose(merge_context: &dyn MergeContext) -> bool {
    merge_context.get_info_stream().is_enabled("MP")
}

/// A policy that never merges.
///
/// Equivalent to `org.apache.lucene.index.NoMergePolicy`: a singleton,
/// reachable through [`NoMergePolicy::instance`] (Java's `INSTANCE`), whose
/// constructor is private (`NoMergePolicy.java:32-37`). As in Java, the
/// compound-file settings belong to that one instance.
#[derive(Debug)]
pub struct NoMergePolicy {
    /// The compound-file settings Java's `NoMergePolicy` inherits from
    /// `MergePolicy` and whose setters it overrides to call `super`.
    cfs: CfsSettings,
}

static NO_MERGE_POLICY: std::sync::LazyLock<Arc<NoMergePolicy>> =
    std::sync::LazyLock::new(|| Arc::new(NoMergePolicy::new()));

impl NoMergePolicy {
    /// The private constructor (`NoMergePolicy.java:32-34`), with the
    /// compound-file defaults of the base class.
    fn new() -> Self {
        Self {
            cfs: CfsSettings::default(),
        }
    }

    /// Returns the single instance of this policy.
    ///
    /// Equivalent to `NoMergePolicy.INSTANCE`.
    pub fn instance() -> Arc<NoMergePolicy> {
        Arc::clone(&NO_MERGE_POLICY)
    }
}

impl MergePolicy for NoMergePolicy {
    /// The concrete policy, so that a caller can test `instanceof
    /// NoMergePolicy` (`RandomIndexWriter`'s constructor draws
    /// `doRandomForceMerge` only when it is not one,
    /// `RandomIndexWriter.java:177`).
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn find_merges(
        &self,
        _merge_trigger: MergeTrigger,
        _segment_infos: &SegmentInfos,
        _merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        Ok(None)
    }

    fn find_forced_merges(
        &self,
        _segment_infos: &SegmentInfos,
        _max_num_segments: i32,
        _segments_to_merge: &HashMap<String, bool>,
        _merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        Ok(None)
    }

    fn find_forced_deletes_merges(
        &self,
        _segment_infos: &SegmentInfos,
        _merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        Ok(None)
    }

    /// `NoMergePolicy.findMerges(CodecReader...)` (`NoMergePolicy.java:43-51`):
    /// `super.findMerges(readers)`, so that `addIndexes(CodecReader...)`
    /// still adds the readers.
    fn find_merges_for_readers(
        &self,
        readers: &[Arc<dyn CodecReader>],
    ) -> Result<Option<MergeSpecification>> {
        let mut merge_spec = MergeSpecification::new();
        merge_spec.add(OneMerge::from_codec_readers(readers.to_vec()));
        Ok(Some(merge_spec))
    }

    /// `NoMergePolicy.findFullFlushMerges` (`NoMergePolicy.java:67-70`): `null`.
    fn find_full_flush_merges(
        &self,
        _merge_trigger: MergeTrigger,
        _segment_infos: &SegmentInfos,
        _merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        Ok(None)
    }

    /// `NoMergePolicy.useCompoundFile` (`NoMergePolicy.java:73-76`): the new
    /// segment's own setting, `newSegment.info.getUseCompoundFile()`.
    fn use_compound_file(
        &self,
        _infos: &SegmentInfos,
        merged_info: &SegmentCommitInfo,
        _merge_context: &dyn MergeContext,
    ) -> Result<bool> {
        Ok(merged_info.info.get_use_compound_file())
    }

    /// `NoMergePolicy.size` (`NoMergePolicy.java:79-81`): `Long.MAX_VALUE`.
    fn size(&self, _info: &SegmentCommitInfo, _merge_context: &dyn MergeContext) -> Result<i64> {
        Ok(i64::MAX)
    }

    /// `NoMergePolicy.keepFullyDeletedSegment` (`NoMergePolicy.java:104-107`):
    /// `super.keepFullyDeletedSegment(readerIOSupplier)`, which is `false`.
    fn keep_fully_deleted_segment(
        &self,
        _reader_supplier: &mut CodecReaderSupplier<'_>,
    ) -> Result<bool> {
        Ok(false)
    }

    /// `NoMergePolicy.numDeletesToMerge` (`NoMergePolicy.java:110-114`):
    /// `super.numDeletesToMerge(info, delCount, readerSupplier)`, which is
    /// `delCount`.
    fn num_deletes_to_merge_with_reader(
        &self,
        info: &SegmentCommitInfo,
        del_count: i32,
        _reader_supplier: &mut dyn FnMut() -> Result<Arc<dyn CodecReader>>,
    ) -> Result<i32> {
        Ok(self.num_deletes_to_merge_default(info, del_count))
    }

    fn get_no_cfs_ratio(&self) -> f64 {
        self.cfs.get_no_cfs_ratio()
    }

    fn get_max_cfs_segment_size(&self) -> i64 {
        self.cfs.get_max_cfs_segment_size()
    }

    fn get_max_cfs_segment_size_mb(&self) -> f64 {
        self.cfs.get_max_cfs_segment_size_mb()
    }

    fn set_no_cfs_ratio(&self, no_cfs_ratio: f64) -> Result<()> {
        self.cfs.set_no_cfs_ratio(no_cfs_ratio)
    }

    fn set_max_cfs_segment_size_mb(&self, v: f64) -> Result<()> {
        self.cfs.set_max_cfs_segment_size_mb(v)
    }
}

/// A policy that forwards every decision to a wrapped policy.
///
/// Equivalent to `org.apache.lucene.index.FilterMergePolicy`.
pub struct FilterMergePolicy {
    /// The wrapped policy.
    pub(crate) inner: Arc<dyn MergePolicy>,
}

impl FilterMergePolicy {
    /// Wraps `inner`.
    pub fn new(inner: Arc<dyn MergePolicy>) -> Self {
        Self { inner }
    }

    /// Returns the wrapped policy.
    pub fn get_delegate(&self) -> &Arc<dyn MergePolicy> {
        &self.inner
    }

    /// Returns the wrapped policy.
    ///
    /// Equivalent to `org.apache.lucene.index.FilterMergePolicy#unwrap`, the
    /// implementation of `org.apache.lucene.util.Unwrappable<MergePolicy>`.
    pub fn unwrap(&self) -> Arc<dyn MergePolicy> {
        Arc::clone(&self.inner)
    }
}

impl MergePolicy for FilterMergePolicy {
    /// This policy answers with itself, so that Java's `instanceof
    /// FilterMergePolicy` can be asked
    /// (`BaseMergePolicyTestCase.testFindForcedDeletesMerges`).
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn find_merges(
        &self,
        merge_trigger: MergeTrigger,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        self.inner
            .find_merges(merge_trigger, segment_infos, merge_context)
    }

    /// Equivalent to `FilterMergePolicy.findMerges(CodecReader...)`
    /// (`FilterMergePolicy.java:50-53`): `in.findMerges(readers)`.
    fn find_merges_for_readers(
        &self,
        readers: &[Arc<dyn CodecReader>],
    ) -> Result<Option<MergeSpecification>> {
        self.inner.find_merges_for_readers(readers)
    }

    fn find_forced_merges(
        &self,
        segment_infos: &SegmentInfos,
        max_num_segments: i32,
        segments_to_merge: &HashMap<String, bool>,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        self.inner.find_forced_merges(
            segment_infos,
            max_num_segments,
            segments_to_merge,
            merge_context,
        )
    }

    fn find_forced_deletes_merges(
        &self,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        self.inner
            .find_forced_deletes_merges(segment_infos, merge_context)
    }

    fn find_full_flush_merges(
        &self,
        merge_trigger: MergeTrigger,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        self.inner
            .find_full_flush_merges(merge_trigger, segment_infos, merge_context)
    }

    fn use_compound_file(
        &self,
        infos: &SegmentInfos,
        merged_info: &SegmentCommitInfo,
        merge_context: &dyn MergeContext,
    ) -> Result<bool> {
        self.inner
            .use_compound_file(infos, merged_info, merge_context)
    }

    fn get_no_cfs_ratio(&self) -> f64 {
        self.inner.get_no_cfs_ratio()
    }

    fn get_max_cfs_segment_size(&self) -> i64 {
        self.inner.get_max_cfs_segment_size()
    }

    fn get_max_cfs_segment_size_mb(&self) -> f64 {
        self.inner.get_max_cfs_segment_size_mb()
    }

    fn set_no_cfs_ratio(&self, no_cfs_ratio: f64) -> Result<()> {
        self.inner.set_no_cfs_ratio(no_cfs_ratio)
    }

    fn set_max_cfs_segment_size_mb(&self, v: f64) -> Result<()> {
        self.inner.set_max_cfs_segment_size_mb(v)
    }

    fn size(&self, info: &SegmentCommitInfo, merge_context: &dyn MergeContext) -> Result<i64> {
        self.inner.size(info, merge_context)
    }

    fn keep_fully_deleted_segment(
        &self,
        reader_supplier: &mut CodecReaderSupplier<'_>,
    ) -> Result<bool> {
        self.inner.keep_fully_deleted_segment(reader_supplier)
    }

    fn num_deletes_to_merge_default(&self, info: &SegmentCommitInfo, del_count: i32) -> i32 {
        self.inner.num_deletes_to_merge_default(info, del_count)
    }

    fn num_deletes_to_merge_with_reader(
        &self,
        info: &SegmentCommitInfo,
        del_count: i32,
        reader_supplier: &mut dyn FnMut()
            -> Result<Arc<dyn crate::index::codec_reader::CodecReader>>,
    ) -> Result<i32> {
        self.inner
            .num_deletes_to_merge_with_reader(info, del_count, reader_supplier)
    }

    fn max_full_flush_merge_size(&self) -> i64 {
        self.inner.max_full_flush_merge_size()
    }
}

/// A policy that wraps every merge another policy produces.
///
/// Equivalent to `org.apache.lucene.index.OneMergeWrappingMergePolicy`.
pub struct OneMergeWrappingMergePolicy {
    inner: Arc<dyn MergePolicy>,
    wrap: Arc<dyn Fn(OneMerge) -> OneMerge + Send + Sync>,
}

impl OneMergeWrappingMergePolicy {
    /// Wraps `inner`, passing every merge it produces through `wrap`.
    pub fn new(
        inner: Arc<dyn MergePolicy>,
        wrap: Arc<dyn Fn(OneMerge) -> OneMerge + Send + Sync>,
    ) -> Self {
        Self { inner, wrap }
    }

    fn wrap_spec(&self, spec: Option<MergeSpecification>) -> Option<MergeSpecification> {
        spec.map(|spec| MergeSpecification {
            merges: spec.merges.into_iter().map(|m| (self.wrap)(m)).collect(),
        })
    }
}

impl MergePolicy for OneMergeWrappingMergePolicy {
    fn find_merges(
        &self,
        merge_trigger: MergeTrigger,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        Ok(self.wrap_spec(
            self.inner
                .find_merges(merge_trigger, segment_infos, merge_context)?,
        ))
    }

    /// Inherited from `FilterMergePolicy.findMerges(CodecReader...)`
    /// (`FilterMergePolicy.java:50-53`), which `OneMergeWrappingMergePolicy` does not
    /// override: `in.findMerges(readers)`, unwrapped.
    fn find_merges_for_readers(
        &self,
        readers: &[Arc<dyn CodecReader>],
    ) -> Result<Option<MergeSpecification>> {
        self.inner.find_merges_for_readers(readers)
    }

    fn find_forced_merges(
        &self,
        segment_infos: &SegmentInfos,
        max_num_segments: i32,
        segments_to_merge: &HashMap<String, bool>,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        Ok(self.wrap_spec(self.inner.find_forced_merges(
            segment_infos,
            max_num_segments,
            segments_to_merge,
            merge_context,
        )?))
    }

    fn find_forced_deletes_merges(
        &self,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        Ok(self.wrap_spec(
            self.inner
                .find_forced_deletes_merges(segment_infos, merge_context)?,
        ))
    }

    fn find_full_flush_merges(
        &self,
        merge_trigger: MergeTrigger,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        Ok(self.wrap_spec(self.inner.find_full_flush_merges(
            merge_trigger,
            segment_infos,
            merge_context,
        )?))
    }

    // `OneMergeWrappingMergePolicy` extends `FilterMergePolicy` in Lucene, so every method it does
    // not override forwards to the wrapped policy.
    fn use_compound_file(
        &self,
        infos: &SegmentInfos,
        merged_info: &SegmentCommitInfo,
        merge_context: &dyn MergeContext,
    ) -> Result<bool> {
        self.inner
            .use_compound_file(infos, merged_info, merge_context)
    }

    fn get_no_cfs_ratio(&self) -> f64 {
        self.inner.get_no_cfs_ratio()
    }

    fn get_max_cfs_segment_size(&self) -> i64 {
        self.inner.get_max_cfs_segment_size()
    }

    fn get_max_cfs_segment_size_mb(&self) -> f64 {
        self.inner.get_max_cfs_segment_size_mb()
    }

    fn set_no_cfs_ratio(&self, no_cfs_ratio: f64) -> Result<()> {
        self.inner.set_no_cfs_ratio(no_cfs_ratio)
    }

    fn set_max_cfs_segment_size_mb(&self, v: f64) -> Result<()> {
        self.inner.set_max_cfs_segment_size_mb(v)
    }

    fn size(&self, info: &SegmentCommitInfo, merge_context: &dyn MergeContext) -> Result<i64> {
        self.inner.size(info, merge_context)
    }

    fn keep_fully_deleted_segment(
        &self,
        reader_supplier: &mut CodecReaderSupplier<'_>,
    ) -> Result<bool> {
        self.inner.keep_fully_deleted_segment(reader_supplier)
    }

    fn num_deletes_to_merge_default(&self, info: &SegmentCommitInfo, del_count: i32) -> i32 {
        self.inner.num_deletes_to_merge_default(info, del_count)
    }

    fn num_deletes_to_merge_with_reader(
        &self,
        info: &SegmentCommitInfo,
        del_count: i32,
        reader_supplier: &mut CodecReaderSupplier<'_>,
    ) -> Result<i32> {
        self.inner
            .num_deletes_to_merge_with_reader(info, del_count, reader_supplier)
    }

    fn max_full_flush_merge_size(&self) -> i64 {
        self.inner.max_full_flush_merge_size()
    }
}

// -----------------------------------------------------------------------------
// TieredMergePolicy
// -----------------------------------------------------------------------------

/// Default ratio above which `TieredMergePolicy` stops using compound files.
pub const TIERED_DEFAULT_NO_CFS_RATIO: f64 = 0.1;

/// The score of one candidate merge, and how it was reached.
///
/// Equivalent to the protected abstract class
/// `org.apache.lucene.index.TieredMergePolicy.MergeScore`
/// (`TieredMergePolicy.java:315-325`), whose two methods are package-private
/// and abstract. `TieredMergePolicy.findMerges` and its forced variants score
/// every candidate, keep the lowest score, and report each score with its
/// explanation to the merge context's info stream.
pub trait MergeScore {
    /// Returns the score of this merge candidate; lower scores are better.
    ///
    /// Equivalent to `MergeScore.getScore()`.
    fn get_score(&self) -> f64;

    /// Returns a human-readable explanation of how the merge got its score.
    ///
    /// Equivalent to `MergeScore.getExplanation()`.
    fn get_explanation(&self) -> String;
}

/// The anonymous [`MergeScore`] `TieredMergePolicy.score` returns.
#[derive(Debug, Clone, Copy)]
struct TieredMergeScore {
    score: f64,
    skew: f64,
    non_del_ratio: f64,
}

impl MergeScore for TieredMergeScore {
    fn get_score(&self) -> f64 {
        self.score
    }

    /// `"skew=" + String.format(Locale.ROOT, "%.3f", skew) + " nonDelRatio=" +
    /// String.format(Locale.ROOT, "%.3f", nonDelRatio)`.
    fn get_explanation(&self) -> String {
        format!(
            "skew={} nonDelRatio={}",
            format_fixed(self.skew, 3),
            format_fixed(self.non_del_ratio, 3)
        )
    }
}

/// The kind of merge `doFindMerges` selects.
///
/// Equivalent to the private enum `TieredMergePolicy.MERGE_TYPE`
/// (`TieredMergePolicy.java:118-122`). Lucene 10.6.1 passes only `NATURAL`
/// (from `findMerges`) and `FORCE_MERGE_DELETES` (from
/// `findForcedDeletesMerges`); `FORCE_MERGE` is declared and never passed,
/// and is kept so the conditions on the type read as Java's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
enum TieredMergeType {
    /// `NATURAL`.
    Natural,
    /// `FORCE_MERGE`.
    ForceMerge,
    /// `FORCE_MERGE_DELETES`.
    ForceMergeDeletes,
}

/// A segment's size and document counts, captured once so a concurrent delete
/// cannot change them mid-sort.
///
/// Equivalent to `TieredMergePolicy.SegmentSizeAndDocs`.
#[derive(Debug, Clone)]
struct SegmentSizeAndDocs {
    index: usize,
    name: String,
    /// Size in bytes, pro-rated by the fraction of documents still live.
    size_in_bytes: i64,
    del_count: i32,
    max_doc: i32,
}

impl std::fmt::Display for SegmentSizeAndDocs {
    /// `Object.toString()`, which Java's class does not override: the class
    /// name and the identity hash, here the one of
    /// [`java_identity_hash_code_stand_in`].
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const CLASS: &str = "org.apache.lucene.index.TieredMergePolicy$SegmentSizeAndDocs";
        let hash = java_identity_hash_code_stand_in(&format!("{CLASS}#{}", self.name));
        write!(f, "{CLASS}@{hash:x}")
    }
}

/// `"eligible=" + sortedSizeAndDocs` (`TieredMergePolicy.java`).
fn eligible_string(sorted: &[SegmentSizeAndDocs]) -> String {
    let segments: Vec<String> = sorted.iter().map(ToString::to_string).collect();
    format!("eligible=[{}]", segments.join(", "))
}

/// An `int` setting of a merge policy that Java's public setter can change on
/// the live policy, through any alias of it.
///
/// Java's `LogMergePolicy.setMergeFactor` and
/// `TieredMergePolicy.setMaxMergeAtOnce` write a plain field of the policy the
/// `IndexWriterConfig` holds (`TestUtil.reduceOpenFiles` calls them on
/// `w.getConfig().getMergePolicy()`, `TestUtil.java:1456-1471`). The config
/// holds the policy behind an `Arc`, so the setting is held in an atomic and
/// written through `&self`, as [`CfsSettings`] does for `noCFSRatio`. Reads
/// and writes are `Relaxed`: Java's fields are plain, not `volatile`.
#[derive(Debug)]
struct LiveI32(std::sync::atomic::AtomicI32);

impl LiveI32 {
    fn new(v: i32) -> Self {
        Self(std::sync::atomic::AtomicI32::new(v))
    }

    fn get(&self) -> i32 {
        self.0.load(Ordering::Relaxed)
    }

    fn set(&self, v: i32) {
        self.0.store(v, Ordering::Relaxed);
    }
}

impl Clone for LiveI32 {
    fn clone(&self) -> Self {
        Self::new(self.get())
    }
}

/// A `double` setting of a merge policy that Java's public setter can change
/// on the live policy (`TieredMergePolicy.setSegmentsPerTier`), held as the
/// bit pattern of an `f64`; see [`LiveI32`].
#[derive(Debug)]
struct LiveF64(std::sync::atomic::AtomicU64);

impl LiveF64 {
    fn new(v: f64) -> Self {
        Self(std::sync::atomic::AtomicU64::new(v.to_bits()))
    }

    fn get(&self) -> f64 {
        f64::from_bits(self.0.load(Ordering::Relaxed))
    }

    fn set(&self, v: f64) {
        self.0.store(v.to_bits(), Ordering::Relaxed);
    }
}

impl Clone for LiveF64 {
    fn clone(&self) -> Self {
        Self::new(self.get())
    }
}

/// A `long` setting of a merge policy that Java's public setter can change
/// on the live policy (`TieredMergePolicy.setMaxMergedSegmentMB`,
/// `setFloorSegmentMB`), which `LuceneTestCase.maybeChangeLiveIndexWriterConfig`
/// changes on an open writer; see [`LiveI32`].
#[derive(Debug)]
struct LiveI64(std::sync::atomic::AtomicI64);

impl LiveI64 {
    fn new(v: i64) -> Self {
        Self(std::sync::atomic::AtomicI64::new(v))
    }

    fn get(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }

    fn set(&self, v: i64) {
        self.0.store(v, Ordering::Relaxed);
    }
}

impl Clone for LiveI64 {
    fn clone(&self) -> Self {
        Self::new(self.get())
    }
}

/// A `boolean` setting of a merge policy that Java's public setter can
/// change on the live policy (`LogMergePolicy.setCalibrateSizeByDeletes`);
/// see [`LiveI32`].
#[derive(Debug)]
struct LiveBool(std::sync::atomic::AtomicBool);

impl LiveBool {
    fn new(v: bool) -> Self {
        Self(std::sync::atomic::AtomicBool::new(v))
    }

    fn get(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    fn set(&self, v: bool) {
        self.0.store(v, Ordering::Relaxed);
    }
}

impl Clone for LiveBool {
    fn clone(&self) -> Self {
        Self::new(self.get())
    }
}

/// Selects merges by grouping segments into size tiers.
///
/// Equivalent to `org.apache.lucene.index.TieredMergePolicy`, the default merge
/// policy of Lucene 10.6.1. It separates how many segments may be merged at once
/// from how many are allowed per tier, and refuses to build a segment larger
/// than `max_merged_segment_bytes` unless deletes make it worthwhile.
#[derive(Debug, Clone)]
pub struct TieredMergePolicy {
    max_merge_at_once: LiveI32,
    max_merged_segment_bytes: LiveI64,
    floor_segment_bytes: LiveI64,
    segs_per_tier: LiveF64,
    force_merge_deletes_pct_allowed: LiveF64,
    deletes_pct_allowed: LiveF64,
    target_search_concurrency: i32,
    cfs: CfsSettings,
}

impl Default for TieredMergePolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl TieredMergePolicy {
    /// Creates the policy with Lucene 10.6.1's defaults.
    pub fn new() -> Self {
        Self {
            max_merge_at_once: LiveI32::new(10),
            max_merged_segment_bytes: LiveI64::new(5 * 1024 * 1024 * 1024),
            floor_segment_bytes: LiveI64::new(16 * 1024 * 1024),
            segs_per_tier: LiveF64::new(8.0),
            force_merge_deletes_pct_allowed: LiveF64::new(10.0),
            deletes_pct_allowed: LiveF64::new(20.0),
            target_search_concurrency: 1,
            cfs: CfsSettings::new(TIERED_DEFAULT_NO_CFS_RATIO, DEFAULT_MAX_CFS_SEGMENT_SIZE),
        }
    }

    /// Sets how many segments may be merged at once.
    ///
    /// Equivalent to `TieredMergePolicy.setMaxMergeAtOnce(int)`. It takes
    /// `&self` because Java changes the live policy an `IndexWriterConfig`
    /// holds (see `LiveI32`).
    ///
    /// # Errors
    ///
    /// Returns `IllegalArgument` when `v` is below 2.
    pub fn set_max_merge_at_once(&self, v: i32) -> Result<&Self> {
        if v < 2 {
            return Err(crate::error::LuceneError::illegal_argument(format!(
                "maxMergeAtOnce must be > 1 (got {v})"
            )));
        }
        self.max_merge_at_once.set(v);
        Ok(self)
    }

    /// Sets the largest merged segment, in megabytes.
    pub fn set_max_merged_segment_mb(&self, v: f64) -> Result<&Self> {
        if v < 0.0 {
            return Err(crate::error::LuceneError::illegal_argument(format!(
                "maxMergedSegmentMB must be >=0 (got {})",
                crate::util::java_fmt::double_to_string(v)
            )));
        }
        // `v > Long.MAX_VALUE ? Long.MAX_VALUE : (long) v`: the cast saturates,
        // and `NaN` becomes 0, as in Java.
        self.max_merged_segment_bytes
            .set((v * 1024.0 * 1024.0) as i64);
        Ok(self)
    }

    /// Sets the size below which segments are treated as equally small.
    pub fn set_floor_segment_mb(&self, v: f64) -> Result<&Self> {
        if v <= 0.0 {
            return Err(crate::error::LuceneError::illegal_argument(format!(
                "floorSegmentMB must be > 0.0 (got {})",
                crate::util::java_fmt::double_to_string(v)
            )));
        }
        let bytes = v * 1024.0 * 1024.0;
        self.floor_segment_bytes.set(if bytes > i64::MAX as f64 {
            i64::MAX
        } else {
            bytes as i64
        });
        Ok(self)
    }

    /// Returns the size below which segments are treated as equally small, in
    /// megabytes.
    ///
    /// Equivalent to `TieredMergePolicy.getFloorSegmentMB()`, which divides the
    /// stored byte count by `1024 * 1024.` — so the value read back is the one
    /// that survived the `double`-to-`long` truncation in the setter, not the
    /// one that was passed in.
    pub fn get_floor_segment_mb(&self) -> f64 {
        self.floor_segment_bytes.get() as f64 / (1024.0 * 1024.0)
    }

    /// Sets how many segments are allowed per tier.
    ///
    /// Equivalent to `TieredMergePolicy.setSegmentsPerTier(double)`. It takes
    /// `&self` because Java changes the live policy an `IndexWriterConfig`
    /// holds (see `LiveI32`).
    ///
    /// # Errors
    ///
    /// Returns `IllegalArgument` when `v` is below 2.0.
    pub fn set_segments_per_tier(&self, v: f64) -> Result<&Self> {
        if v < 2.0 {
            return Err(crate::error::LuceneError::illegal_argument(format!(
                "segmentsPerTier must be >= 2.0 (got {})",
                crate::util::java_fmt::double_to_string(v)
            )));
        }
        self.segs_per_tier.set(v);
        Ok(self)
    }

    /// Sets the percentage of deleted documents the index may carry before the
    /// policy starts merging to reclaim them.
    pub fn set_deletes_pct_allowed(&self, v: f64) -> Result<&Self> {
        if v <= 0.0 || v > 50.0 {
            return Err(crate::error::LuceneError::illegal_argument(format!(
                "indexPctDeletedTarget must be > 0 and <= 50 (got {})",
                crate::util::java_fmt::double_to_string(v)
            )));
        }
        self.deletes_pct_allowed.set(v);
        Ok(self)
    }

    /// Returns the maximum percentage of the doc-id space deleted documents may
    /// take.
    ///
    /// Equivalent to `TieredMergePolicy.getDeletesPctAllowed()`.
    pub fn get_deletes_pct_allowed(&self) -> f64 {
        self.deletes_pct_allowed.get()
    }

    /// Sets the delete percentage above which `forceMergeDeletes` rewrites a
    /// segment.
    ///
    /// Equivalent to `TieredMergePolicy.setForceMergeDeletesPctAllowed(double)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneError`](crate::error::LuceneError)`::IllegalArgument`
    /// when `v` is outside `[0.0, 100.0]`.
    pub fn set_force_merge_deletes_pct_allowed(&self, v: f64) -> Result<&Self> {
        // `TieredMergePolicy.java:235`: `NaN` passes, as in Java.
        #[allow(clippy::manual_range_contains)]
        if v < 0.0 || v > 100.0 {
            return Err(crate::error::LuceneError::illegal_argument(format!(
                "forceMergeDeletesPctAllowed must be between 0.0 and 100.0 inclusive (got {})",
                crate::util::java_fmt::double_to_string(v)
            )));
        }
        self.force_merge_deletes_pct_allowed.set(v);
        Ok(self)
    }

    /// Returns the delete percentage above which `forceMergeDeletes` rewrites a
    /// segment.
    ///
    /// Equivalent to `TieredMergePolicy.getForceMergeDeletesPctAllowed()`.
    pub fn get_force_merge_deletes_pct_allowed(&self) -> f64 {
        self.force_merge_deletes_pct_allowed.get()
    }

    /// Sets how many search-concurrency slices the policy aims for.
    pub fn set_target_search_concurrency(&mut self, v: i32) -> Result<&mut Self> {
        if v < 1 {
            return Err(crate::error::LuceneError::illegal_argument(format!(
                "targetSearchConcurrency must be >= 1 (got {v})"
            )));
        }
        self.target_search_concurrency = v;
        Ok(self)
    }

    /// Returns how many segments may be merged at once.
    ///
    /// Equivalent to `TieredMergePolicy.getMaxMergeAtOnce()`.
    pub fn get_max_merge_at_once(&self) -> i32 {
        self.max_merge_at_once.get()
    }

    /// Returns the largest merged segment, in megabytes.
    ///
    /// Equivalent to `TieredMergePolicy.getMaxMergedSegmentMB()`, which divides
    /// the stored byte count by `1024.0 / 1024.0`.
    pub fn get_max_merged_segment_mb(&self) -> f64 {
        self.max_merged_segment_bytes.get() as f64 / 1024.0 / 1024.0
    }

    /// Returns how many segments are allowed per tier.
    ///
    /// Equivalent to `TieredMergePolicy.getSegmentsPerTier()`.
    pub fn get_segments_per_tier(&self) -> f64 {
        self.segs_per_tier.get()
    }

    /// Returns how many search-concurrency slices the policy aims for.
    ///
    /// Equivalent to `TieredMergePolicy.getTargetSearchConcurrency()`.
    pub fn get_target_search_concurrency(&self) -> i32 {
        self.target_search_concurrency
    }

    /// Raises `bytes` to the floor segment size.
    fn floor_size(&self, bytes: i64) -> i64 {
        self.floor_segment_bytes.get().max(bytes)
    }

    /// Returns how many live documents a merged segment may hold:
    /// `Math.ceilDiv(totalMaxDoc - totalDelDocs, targetSearchConcurrency)`.
    ///
    /// Equivalent to the package-private
    /// `TieredMergePolicy.getMaxAllowedDocs(int, int)`, which
    /// `TestTieredMergePolicy` reaches from its package.
    pub fn max_allowed_docs(&self, total_max_doc: i32, total_del_docs: i32) -> i32 {
        let live = total_max_doc - total_del_docs;
        let concurrency = self.target_search_concurrency.max(1);
        live.div_euclid(concurrency) + i32::from(live.rem_euclid(concurrency) != 0)
    }

    /// Captures each segment's size and doc counts, sorted largest first with
    /// the name breaking ties, as Java does so a concurrent delete cannot upset
    /// the sort.
    fn sorted_by_segment_size(
        &self,
        infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Vec<SegmentSizeAndDocs>> {
        let mut sorted = Vec::with_capacity(infos.size());
        for (index, info) in infos.iter().enumerate() {
            // `new SegmentSizeAndDocs(info, size(info, mergeContext),
            // mergeContext.numDeletesToMerge(info))`
            // (`TieredMergePolicy.java:335-339`): the size is pro-rated by
            // `MergePolicy.size`, with its `1.0 - delRatio` arithmetic.
            let size_in_bytes = self.size(info, merge_context)?;
            let del_count = merge_context.num_deletes_to_merge(info)?;
            let max_doc = info.info.max_doc()?;
            sorted.push(SegmentSizeAndDocs {
                index,
                name: info.info.name.clone(),
                size_in_bytes,
                del_count,
                max_doc,
            });
        }
        sorted.sort_by(|a, b| {
            b.size_in_bytes
                .cmp(&a.size_in_bytes)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(sorted)
    }

    /// Scores a candidate merge; lower is better.
    ///
    /// Equivalent to the protected `TieredMergePolicy.score(List, boolean,
    /// Map)` (`TieredMergePolicy.java:717-784`), which returns an anonymous
    /// [`MergeScore`] carrying the score and an explanation naming its two
    /// factors, `skew` and `nonDelRatio`. Each candidate's size *after* the
    /// merge is the pro-rated size `candidate` carries; its size *before* is the
    /// segment's full size on disk, `info.sizeInBytes()`, so `nonDelRatio`
    /// measures the deletions the merge reclaims.
    ///
    /// # Errors
    ///
    /// Propagates whatever reading a segment's size raises.
    fn score(
        &self,
        infos: &SegmentInfos,
        candidate: &[&SegmentSizeAndDocs],
        hit_too_large: bool,
    ) -> Result<TieredMergeScore> {
        let mut tot_before_merge_bytes = 0i64;
        let mut tot_after_merge_bytes = 0i64;
        let mut tot_after_merge_bytes_floored = 0i64;
        for segment in candidate {
            let seg_bytes = segment.size_in_bytes;
            tot_after_merge_bytes += seg_bytes;
            tot_after_merge_bytes_floored += self.floor_size(seg_bytes);
            // `info.sizeInBytes()` (`TieredMergePolicy.java:730`).
            tot_before_merge_bytes += infos.info(segment.index).size_in_bytes()?;
        }

        // Roughly measure "skew" of the merge, i.e. how "balanced" the merge
        // is (whether the segments are about the same size), which can range
        // from 1.0/numSegsBeingMerged (good) to 1.0 (poor). Heavily lopsided
        // merges (skew near 1.0) are no good; they mean O(N^2) merge cost over
        // time.
        let skew = if hit_too_large {
            // Pretend the merge has perfect skew; skew doesn't matter in this
            // case because this merge will not "cascade" and so it cannot lead
            // to N^2 merge cost over time.
            let merge_factor = java_math::min_f64(
                f64::from(self.max_merge_at_once.get()),
                self.segs_per_tier.get(),
            ) as i32;
            1.0 / f64::from(merge_factor)
        } else {
            self.floor_size(candidate[0].size_in_bytes) as f64
                / tot_after_merge_bytes_floored as f64
        };

        // Strongly favor merges with less skew (smaller mergeScore is better).
        let mut merge_score = skew;

        // Gently favor smaller merges over bigger ones. We don't want to make
        // this exponent too large else we can end up doing poor merges of small
        // segments in order to avoid the large merges.
        merge_score *= java_math::pow(tot_after_merge_bytes as f64, 0.05);

        // Strongly favor merges that reclaim deletes.
        let non_del_ratio = tot_after_merge_bytes as f64 / tot_before_merge_bytes as f64;
        // `Math.pow(nonDelRatio, 2)`, which every JVM computes as the product.
        merge_score *= non_del_ratio * non_del_ratio;

        Ok(TieredMergeScore {
            score: merge_score,
            skew,
            non_del_ratio,
        })
    }

    /// The shared search Java performs for both natural and forced merges.
    ///
    /// Equivalent to `TieredMergePolicy.doFindMerges`.
    #[allow(clippy::too_many_arguments)]
    fn do_find_merges(
        &self,
        infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
        sorted_eligible: &[SegmentSizeAndDocs],
        merge_factor: i32,
        allowed_seg_count: i32,
        allowed_del_count: i32,
        allowed_doc_count: i32,
        merge_type: TieredMergeType,
        max_merge_is_running: bool,
    ) -> Result<Option<MergeSpecification>> {
        let mut eligible: Vec<&SegmentSizeAndDocs> = sorted_eligible.iter().collect();
        let original_sorted_size = eligible.len();
        if mp_verbose(merge_context) {
            mp_message(
                &format!("findMerges: {original_sorted_size} segments"),
                merge_context,
            );
        }
        if original_sorted_size == 0 {
            return Ok(None);
        }

        let mut spec: Option<MergeSpecification> = None;
        let mut have_one_large_merge = false;

        loop {
            if mp_verbose(merge_context) {
                mp_message(
                    &format!(
                        "  allowedSegmentCount={allowed_seg_count} vs count={original_sorted_size} \
                         (eligible count={})",
                        eligible.len()
                    ),
                    merge_context,
                );
            }
            if eligible.is_empty() {
                return Ok(spec);
            }
            let remaining_del_count: i32 = eligible.iter().map(|s| s.del_count).sum();
            if merge_type == TieredMergeType::Natural
                && eligible.len() as i32 <= allowed_seg_count
                && remaining_del_count <= allowed_del_count
            {
                return Ok(spec);
            }

            let mut best: Option<Vec<&SegmentSizeAndDocs>> = None;
            let mut best_score: Option<TieredMergeScore> = None;
            let mut best_too_large = false;
            let mut best_merge_bytes = 0i64;

            for start_idx in 0..eligible.len() {
                let mut candidate: Vec<&SegmentSizeAndDocs> = Vec::new();
                let mut hit_too_large = false;
                let mut bytes_this_merge = 0i64;
                let mut doc_count_this_merge = 0i64;

                let mut idx = start_idx;
                while idx < eligible.len()
                    && (candidate.len() as i32) < self.max_merge_at_once.get()
                    && ((candidate.len() as i32) < merge_factor
                        || bytes_this_merge < self.floor_segment_bytes.get())
                    && bytes_this_merge < self.max_merged_segment_bytes.get()
                    && (bytes_this_merge < self.floor_segment_bytes.get()
                        || doc_count_this_merge <= i64::from(allowed_doc_count))
                {
                    let segment = eligible[idx];
                    let seg_bytes = segment.size_in_bytes;
                    let seg_doc_count = i64::from(segment.max_doc - segment.del_count);

                    if bytes_this_merge + seg_bytes > self.max_merged_segment_bytes.get()
                        || (bytes_this_merge > self.floor_segment_bytes.get()
                            && doc_count_this_merge + seg_doc_count > i64::from(allowed_doc_count))
                    {
                        hit_too_large |=
                            bytes_this_merge + seg_bytes > self.max_merged_segment_bytes.get();
                        if !candidate.is_empty() {
                            // Keep going so smaller segments can still be packed
                            // into this merge.
                            idx += 1;
                            continue;
                        }
                    }
                    candidate.push(segment);
                    bytes_this_merge += seg_bytes;
                    doc_count_this_merge += seg_doc_count;
                    idx += 1;
                }

                // We should never see an empty candidate: we iterated over
                // maxMergeAtOnce segments, and already pre-excluded the
                // too-large segments.
                debug_assert!(!candidate.is_empty());
                if candidate.is_empty() {
                    continue;
                }

                let biggest = candidate[0];
                if !hit_too_large
                    && merge_type == TieredMergeType::Natural
                    && (bytes_this_merge as f64) < biggest.size_in_bytes as f64 * 1.5
                    && (biggest.del_count as f64)
                        < biggest.max_doc as f64 * self.deletes_pct_allowed.get() / 100.0
                {
                    // Reject a merge whose output is not at least 50% larger than
                    // its biggest input: rewriting it again and again is the
                    // O(N^2) trap. The exception is a merge that reclaims many
                    // deletes from that biggest segment.
                    continue;
                }

                if candidate.len() == 1 && biggest.del_count == 0 {
                    // A singleton merge with no deletes achieves nothing.
                    continue;
                }

                if best.is_some() && !hit_too_large && (candidate.len() as i32) < merge_factor {
                    // Past this point only smaller merges remain.
                    break;
                }

                let score = self.score(infos, &candidate, hit_too_large)?;
                if mp_verbose(merge_context) {
                    let candidate_infos = candidate.iter().map(|s| infos.info(s.index));
                    mp_message(
                        &format!(
                            "  maybe={} score={} {} tooLarge={hit_too_large} size={} MB",
                            seg_string(merge_context, candidate_infos)?,
                            double_to_string(score.get_score()),
                            score.get_explanation(),
                            format_fixed(bytes_this_merge as f64 / 1024. / 1024., 3),
                        ),
                        merge_context,
                    );
                }

                if best_score
                    .as_ref()
                    .is_none_or(|best_score| score.get_score() < best_score.get_score())
                    && (!hit_too_large || !max_merge_is_running)
                {
                    best_score = Some(score);
                    best_too_large = hit_too_large;
                    best_merge_bytes = bytes_this_merge;
                    best = Some(candidate);
                }
            }

            let Some(best) = best else {
                return Ok(spec);
            };

            // The mergeType == FORCE_MERGE_DELETES behaves as the code does
            // currently and can create a large number of concurrent big
            // merges (`TieredMergePolicy.java:680-687`).
            if !have_one_large_merge
                || !best_too_large
                || merge_type == TieredMergeType::ForceMergeDeletes
            {
                have_one_large_merge |= best_too_large;
                let segments: Vec<SegmentCommitInfo> = best
                    .iter()
                    .map(|s| infos.info(s.index).clone())
                    .collect::<Vec<_>>();
                let merge = OneMerge::new(segments)?;
                if mp_verbose(merge_context) {
                    let best_score = best_score.as_ref().expect("best has a score");
                    mp_message(
                        &format!(
                            "  add merge={} size={} MB score={} {}{}",
                            seg_string(merge_context, merge.segments.iter())?,
                            format_fixed(best_merge_bytes as f64 / 1024. / 1024., 3),
                            format_fixed(best_score.get_score(), 3),
                            best_score.get_explanation(),
                            if best_too_large { " [max merge]" } else { "" }
                        ),
                        merge_context,
                    );
                }
                spec.get_or_insert_with(MergeSpecification::new).add(merge);
            }

            // Drop the chosen segments and look for another merge.
            let chosen: HashSet<usize> = best.iter().map(|s| s.index).collect();
            eligible.retain(|s| !chosen.contains(&s.index));
        }
    }
}

impl MergePolicy for TieredMergePolicy {
    /// This policy answers with itself: Java's `instanceof` on it is `true`
    /// (also for `LogByteSizeMergePolicy` and `LogDocMergePolicy`, which this
    /// port builds as a `LogMergePolicy`).
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn find_merges(
        &self,
        _merge_trigger: MergeTrigger,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        let merging = merge_context.get_merging_segments();
        // Compute total index bytes & print details about the index
        let mut tot_index_bytes = 0i64;
        let mut min_segment_bytes = i64::MAX;

        let mut total_del_docs = 0i32;
        let mut total_max_doc = 0i32;

        let mut merging_bytes = 0i64;

        let mut sorted = self.sorted_by_segment_size(segment_infos, merge_context)?;
        let mut kept: Vec<SegmentSizeAndDocs> = Vec::with_capacity(sorted.len());
        for seg_size_docs in sorted.drain(..) {
            let seg_bytes = seg_size_docs.size_in_bytes;
            if mp_verbose(merge_context) {
                let mut extra = if merging.contains(&seg_size_docs.name) {
                    " [merging]".to_string()
                } else {
                    String::new()
                };
                if seg_bytes >= self.max_merged_segment_bytes.get() {
                    extra.push_str(" [skip: too large]");
                } else if seg_bytes < self.floor_segment_bytes.get() {
                    extra.push_str(" [floored]");
                }
                mp_message(
                    &format!(
                        "  seg={} size={} MB{extra}",
                        seg_string(
                            merge_context,
                            std::iter::once(segment_infos.info(seg_size_docs.index))
                        )?,
                        format_fixed(seg_bytes as f64 / 1024. / 1024., 3)
                    ),
                    merge_context,
                );
            }
            if merging.contains(&seg_size_docs.name) {
                merging_bytes += seg_size_docs.size_in_bytes;
                // if this segment is merging, then its deletes are being
                // reclaimed already. only count live docs in the total max doc
                total_max_doc += seg_size_docs.max_doc - seg_size_docs.del_count;
            } else {
                total_del_docs += seg_size_docs.del_count;
                total_max_doc += seg_size_docs.max_doc;
            }

            min_segment_bytes = seg_bytes.min(min_segment_bytes);
            tot_index_bytes += seg_bytes;
            if !merging.contains(&seg_size_docs.name) {
                kept.push(seg_size_docs);
            }
        }
        let mut sorted = kept;
        debug_assert!(total_max_doc >= 0);
        debug_assert!(total_del_docs >= 0);

        // `100 * (double) totalDelDocs / totalMaxDoc`: NaN when the index
        // holds no document, as in Java.
        let total_del_pct = 100.0 * f64::from(total_del_docs) / f64::from(total_max_doc);
        let mut allowed_del_count =
            (self.deletes_pct_allowed.get() * f64::from(total_max_doc) / 100.0) as i32;

        // If we have too-large segments, grace them out of the maximum segment
        // count. If we're above certain thresholds of deleted docs, we can
        // merge very large segments.
        let mut too_big_count = 0i32;
        // We relax merging for the bigger segments for concurrency reasons, as
        // we want to have several segments on the highest tier without
        // over-merging on the lower tiers.
        let mut concurrency_count = 0i32;
        let mut allowed_seg_count = 0.0f64;

        // remove large segments from consideration under two conditions.
        // 1> Overall percent deleted docs relatively small and this segment is
        // larger than 50% maxSegSize
        // 2> overall percent deleted docs large and this segment is large and
        // has few deleted docs
        sorted.retain(|seg_size_docs| {
            // `100 * (double) delCount / (double) maxDoc`: NaN for an empty
            // segment, which then fails both comparisons, as in Java.
            let seg_del_pct =
                100.0 * f64::from(seg_size_docs.del_count) / f64::from(seg_size_docs.max_doc);
            if seg_size_docs.size_in_bytes > self.max_merged_segment_bytes.get() / 2
                && (total_del_pct <= self.deletes_pct_allowed.get()
                    || seg_del_pct <= self.deletes_pct_allowed.get())
            {
                too_big_count += 1;
                tot_index_bytes -= seg_size_docs.size_in_bytes;
                allowed_del_count -= seg_size_docs.del_count;
                false
            } else {
                if concurrency_count + too_big_count < self.target_search_concurrency - 1 {
                    // Make sure we count a whole segment for the first
                    // targetSearchConcurrency-1 segments to avoid over merging
                    // on the lower levels.
                    concurrency_count += 1;
                    allowed_seg_count += 1.0;
                    tot_index_bytes -= seg_size_docs.size_in_bytes;
                }
                true
            }
        });
        allowed_del_count = allowed_del_count.max(0);

        let merge_factor = java_math::min_f64(
            f64::from(self.max_merge_at_once.get()),
            self.segs_per_tier.get(),
        ) as i32;
        // Compute max allowed segments for the remainder of the index
        let mut level_size = min_segment_bytes.max(self.floor_segment_bytes.get());
        let mut bytes_left = tot_index_bytes;
        loop {
            let seg_count_level = bytes_left as f64 / level_size as f64;
            if seg_count_level < self.segs_per_tier.get()
                || level_size == self.max_merged_segment_bytes.get()
            {
                allowed_seg_count += seg_count_level.ceil();
                break;
            }
            allowed_seg_count += self.segs_per_tier.get();
            // `bytesLeft -= segsPerTier * levelSize`: a compound assignment,
            // `(long) (bytesLeft - segsPerTier * levelSize)`.
            bytes_left = (bytes_left as f64 - self.segs_per_tier.get() * level_size as f64) as i64;
            // `levelSize * mergeFactor` wraps on overflow, as Java's `long`.
            level_size = self
                .max_merged_segment_bytes
                .get()
                .min(level_size.wrapping_mul(i64::from(merge_factor)));
        }
        // allowedSegCount may occasionally be less than segsPerTier
        // if segment sizes are below the floor size
        allowed_seg_count = java_math::max_f64(allowed_seg_count, self.segs_per_tier.get());
        // No need to merge if the total number of segments (including too big
        // segments) is less than or equal to the target search concurrency.
        allowed_seg_count = java_math::max_f64(
            allowed_seg_count,
            f64::from(self.target_search_concurrency - too_big_count),
        );
        let allowed_doc_count = self.max_allowed_docs(total_max_doc, total_del_docs);

        if mp_verbose(merge_context) && too_big_count > 0 {
            mp_message(
                &format!(
                    "  allowedSegmentCount={} vs count={} (eligible count={}) tooBigCount= \
                     {too_big_count}  allowedDocCount={allowed_doc_count} vs doc count={}",
                    double_to_string(allowed_seg_count),
                    segment_infos.size(),
                    sorted.len(),
                    segment_infos.total_max_doc()?
                ),
                merge_context,
            );
        }
        self.do_find_merges(
            segment_infos,
            merge_context,
            &sorted,
            merge_factor,
            allowed_seg_count as i32,
            allowed_del_count,
            allowed_doc_count,
            TieredMergeType::Natural,
            merging_bytes >= self.max_merged_segment_bytes.get(),
        )
    }

    /// Selects the merges of a forced merge down to `max_num_segments`.
    ///
    /// Equivalent to `TieredMergePolicy.findForcedMerges`
    /// (`TieredMergePolicy.java:787-964`): only the segments of
    /// `segments_to_merge` take part; segments already merging stop the
    /// selection; segments with deletions always take part; segments without
    /// deletions larger than the target size are left alone; and the
    /// remaining segments are packed, smallest first, into bins of at most
    /// `maxMergeBytes` until the forced merge would leave `max_num_segments`
    /// segments.
    ///
    /// The `eligible=` message holds the identity strings of the private
    /// `SegmentSizeAndDocs` objects, as Java's does; a JVM draws their hashes
    /// at random, so the digits differ.
    fn find_forced_merges(
        &self,
        segment_infos: &SegmentInfos,
        max_num_segments: i32,
        segments_to_merge: &HashMap<String, bool>,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        if mp_verbose(merge_context) {
            mp_message(
                &format!(
                    "findForcedMerges maxSegmentCount={max_num_segments} infos={} \
                     segmentsToMerge={}",
                    seg_string(merge_context, segment_infos.iter())?,
                    segments_to_merge_string(segment_infos, segments_to_merge)
                ),
                merge_context,
            );
        }

        let mut sorted = self.sorted_by_segment_size(segment_infos, merge_context)?;

        let mut total_merge_bytes = 0i64;
        let merging = merge_context.get_merging_segments();

        // Trim the list down, remove if we're respecting max segment size and
        // it's not original. Presumably it's been merged before and is close
        // enough to the max segment size we shouldn't add it in again.
        let mut force_merge_running = false;
        sorted.retain(|seg| {
            if !segments_to_merge.contains_key(&seg.name) {
                false
            } else if merging.contains(&seg.name) {
                force_merge_running = true;
                false
            } else {
                total_merge_bytes += seg.size_in_bytes;
                true
            }
        });

        let mut max_merge_bytes = self.max_merged_segment_bytes.get();

        // Set the maximum segment size based on how many segments have been
        // specified.
        if max_num_segments == 1 {
            max_merge_bytes = i64::MAX;
        } else if max_num_segments != i32::MAX {
            max_merge_bytes = ((total_merge_bytes as f64 / f64::from(max_num_segments)) as i64)
                .max(self.max_merged_segment_bytes.get());
            // Fudge this up a bit so we have a better chance of not having to
            // do a second pass of merging to get down to the requested target
            // segment count.
            max_merge_bytes = (max_merge_bytes as f64 * 1.25) as i64;
        }

        let mut found_deletes = false;
        sorted.retain(|seg| {
            let is_original = segments_to_merge.get(&seg.name).copied();
            if seg.del_count != 0 {
                // This is forceMerge; all segments with deleted docs should be
                // merged.
                if is_original == Some(true) {
                    found_deletes = true;
                }
                return true;
            }
            // Let the scoring handle whether to merge large segments.
            if max_num_segments == i32::MAX && is_original == Some(false) {
                return false;
            }
            // Don't try to merge a segment with no deleted docs that's over
            // the max size.
            !(max_num_segments != i32::MAX && seg.size_in_bytes >= max_merge_bytes)
        });

        // Nothing to merge this round.
        if sorted.is_empty() {
            return Ok(None);
        }

        // We only bail if there are no deletions.
        if !found_deletes {
            let info_zero = segment_infos.info(sorted[0].index);
            if (max_num_segments != i32::MAX
                && max_num_segments > 1
                && sorted.len() as i32 <= max_num_segments)
                || (max_num_segments == 1
                    && sorted.len() == 1
                    && (segments_to_merge.contains_key(&info_zero.info.name)
                        || self.is_merged(segment_infos, info_zero, merge_context)?))
            {
                if mp_verbose(merge_context) {
                    mp_message("already merged", merge_context);
                }
                return Ok(None);
            }
        }

        if mp_verbose(merge_context) {
            mp_message(&eligible_string(&sorted), merge_context);
        }

        let starting_segment_count = sorted.len();
        if force_merge_running {
            return Ok(None);
        }

        // This is the special case of merging down to one segment.
        if max_num_segments == 1 && total_merge_bytes < max_merge_bytes {
            let all_of_them: Vec<SegmentCommitInfo> = sorted
                .iter()
                .map(|s| segment_infos.info(s.index).clone())
                .collect();
            let mut spec = MergeSpecification::new();
            spec.add(OneMerge::new(all_of_them)?);
            return Ok(Some(spec));
        }

        let mut spec: Option<MergeSpecification> = None;

        let mut index = starting_segment_count as isize - 1;
        let mut resulting_segments = starting_segment_count as i32;
        loop {
            let mut candidate: Vec<SegmentCommitInfo> = Vec::new();
            let mut current_candidate_bytes = 0i64;
            while index >= 0 && resulting_segments > max_num_segments {
                let current = segment_infos.info(sorted[index as usize].index);
                let initial_candidate_size = candidate.len();
                // `current.sizeInBytes()` (`TieredMergePolicy.java:928`).
                let current_segment_size = current.size_in_bytes()?;
                // We either add to the bin because there's space or because it
                // is the smallest possible bin since decrementing the index
                // will move us to even larger segments.
                if current_candidate_bytes + current_segment_size <= max_merge_bytes
                    || initial_candidate_size < 2
                {
                    candidate.push(current.clone());
                    index -= 1;
                    current_candidate_bytes += current_segment_size;
                    if initial_candidate_size > 0 {
                        // Any merge that handles two or more segments reduces
                        // the resulting number of segments by the number of
                        // segments handled - 1.
                        resulting_segments -= 1;
                    }
                } else {
                    break;
                }
            }
            // While a force merge is running, only merges that cover the
            // maximum allowed number of segments or that create a segment
            // close to the maximum allowed segment size are permitted.
            if candidate.len() > 1
                && (!force_merge_running
                    || current_candidate_bytes as f64 > 0.7 * max_merge_bytes as f64)
            {
                let merge = OneMerge::new(candidate)?;
                if mp_verbose(merge_context) {
                    mp_message(
                        &format!(
                            "add merge={}",
                            seg_string(merge_context, merge.segments.iter())?
                        ),
                        merge_context,
                    );
                }
                spec.get_or_insert_with(MergeSpecification::new).add(merge);
            } else {
                return Ok(spec);
            }
        }
    }

    /// Selects the merges of a forced merge of deletes.
    ///
    /// Equivalent to `TieredMergePolicy.findForcedDeletesMerges`
    /// (`TieredMergePolicy.java:966-1020`): nothing is merged unless some
    /// segment not already merging has more than
    /// `forceMergeDeletesPctAllowed` percent of its documents deleted; the
    /// segments over that threshold and not merging are then handed to
    /// `doFindMerges` with no merge-factor or segment-count limit, and with the
    /// document budget of the whole index.
    ///
    /// The `eligible=` message holds the identity strings of the private
    /// `SegmentSizeAndDocs` objects, as Java's does; a JVM draws their hashes
    /// at random, so the digits differ.
    fn find_forced_deletes_merges(
        &self,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        if mp_verbose(merge_context) {
            mp_message(
                &format!(
                    "findForcedDeletesMerges infos={} forceMergeDeletesPctAllowed={}",
                    seg_string(merge_context, segment_infos.iter())?,
                    double_to_string(self.force_merge_deletes_pct_allowed.get())
                ),
                merge_context,
            );
        }

        // First do a quick check that there's any work to do.
        let merging = merge_context.get_merging_segments();

        let mut have_work = false;
        let mut total_del_count = 0i32;
        for info in segment_infos.iter() {
            let del_count = merge_context.num_deletes_to_merge(info)?;
            debug_assert!(self.assert_del_count(del_count, info)?);
            total_del_count += del_count;
            // `100. * ((double) delCount) / info.info.maxDoc()`: the product
            // first, then the quotient, as Java evaluates it.
            let pct_deletes = 100.0 * f64::from(del_count) / f64::from(info.info.max_doc()?);
            have_work = have_work
                || (pct_deletes > self.force_merge_deletes_pct_allowed.get()
                    && !merging.contains(&info.info.name));
        }

        if !have_work {
            return Ok(None);
        }

        let mut sorted_infos = self.sorted_by_segment_size(segment_infos, merge_context)?;
        sorted_infos.retain(|seg| {
            // `100. * ((double) delCount / (double) maxDoc)`: here the
            // quotient comes first. A segment with `maxDoc == 0` yields NaN and
            // stays, as in Java.
            let pct_deletes = 100.0 * (f64::from(seg.del_count) / f64::from(seg.max_doc));
            !(merging.contains(&seg.name)
                || pct_deletes <= self.force_merge_deletes_pct_allowed.get())
        });

        if mp_verbose(merge_context) {
            mp_message(&eligible_string(&sorted_infos), merge_context);
        }
        self.do_find_merges(
            segment_infos,
            merge_context,
            &sorted_infos,
            i32::MAX,
            i32::MAX,
            0,
            self.max_allowed_docs(segment_infos.total_max_doc()?, total_del_count),
            TieredMergeType::ForceMergeDeletes,
            false,
        )
    }

    /// Full-flush merges only take segments below the floor segment size.
    ///
    /// Equivalent to `TieredMergePolicy.maxFullFlushMergeSize()`
    /// (`TieredMergePolicy.java:225-228`).
    fn max_full_flush_merge_size(&self) -> i64 {
        self.floor_segment_bytes.get()
    }

    fn get_no_cfs_ratio(&self) -> f64 {
        self.cfs.get_no_cfs_ratio()
    }

    fn get_max_cfs_segment_size(&self) -> i64 {
        self.cfs.get_max_cfs_segment_size()
    }

    fn set_no_cfs_ratio(&self, no_cfs_ratio: f64) -> Result<()> {
        self.cfs.set_no_cfs_ratio(no_cfs_ratio)
    }

    fn set_max_cfs_segment_size_mb(&self, v: f64) -> Result<()> {
        self.cfs.set_max_cfs_segment_size_mb(v)
    }
}

// -----------------------------------------------------------------------------
// LogMergePolicy
// -----------------------------------------------------------------------------

/// Default number of segments merged at once by a [`LogMergePolicy`].
pub const DEFAULT_MERGE_FACTOR: i32 = 10;
/// Default cap on the documents a merged segment may hold.
pub const DEFAULT_MAX_MERGE_DOCS: i32 = i32::MAX;
/// Default ratio above which a log policy stops using compound files.
pub const LOG_DEFAULT_NO_CFS_RATIO: f64 = 0.1;
/// Width of one level, in log units: with a merge factor of 10 the largest and
/// smallest segment of a merge differ by at most about 5.6x.
pub const LEVEL_LOG_SPAN: f64 = 0.75;

/// How a [`LogMergePolicy`] measures a segment: the method a Java subclass of
/// the abstract `LogMergePolicy` supplies.
///
/// Equivalent to the protected `size(SegmentCommitInfo, MergeContext)` that a
/// subclass of the abstract `LogMergePolicy` (`LogMergePolicy.java:42`)
/// overrides, as `LogDocMergePolicy.java:41` and `LogByteSizeMergePolicy.java:52`
/// do. Lucene's two implementations are [`LogByteSize`] and [`LogDocSize`]; a
/// user implements this trait where Java code would subclass `LogMergePolicy`
/// and override `size`, and builds the policy with [`LogMergePolicy::new`].
///
/// **Divergence from Lucene 10.6.1.** Rust has no implementation inheritance,
/// so the overridable method lives on this strategy object, which receives the
/// policy whose protected helpers ([`LogMergePolicy::size_bytes`],
/// [`LogMergePolicy::size_docs`]) and settings Java's override reaches through
/// `this`. The level arithmetic and merge selection are unchanged.
pub trait LogMergeSize: Send + Sync + std::fmt::Debug {
    /// Returns the size of `info` in this policy's unit.
    ///
    /// Equivalent to `LogMergePolicy.size(SegmentCommitInfo, MergeContext)`.
    ///
    /// # Errors
    ///
    /// Propagates whatever reading the segment's size raises.
    fn size(
        &self,
        policy: &LogMergePolicy,
        info: &SegmentCommitInfo,
        merge_context: &dyn MergeContext,
    ) -> Result<i64>;

    /// The simple name of the Java class this measurement stands for, which
    /// `LogMergePolicy.toString()` prints as `getClass().getSimpleName()`
    /// (`LogMergePolicy.java:726`).
    fn simple_name(&self) -> &str;
}

/// Measures a segment by bytes on disk.
///
/// Equivalent to `LogByteSizeMergePolicy.size`, which returns `sizeBytes`
/// (`LogByteSizeMergePolicy.java:51-54`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LogByteSize;

impl LogMergeSize for LogByteSize {
    fn size(
        &self,
        policy: &LogMergePolicy,
        info: &SegmentCommitInfo,
        merge_context: &dyn MergeContext,
    ) -> Result<i64> {
        policy.size_bytes(info, merge_context)
    }

    fn simple_name(&self) -> &str {
        "LogByteSizeMergePolicy"
    }
}

/// Measures a segment by document count.
///
/// Equivalent to `LogDocMergePolicy.size`, which returns `sizeDocs`
/// (`LogDocMergePolicy.java:40-43`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LogDocSize;

impl LogMergeSize for LogDocSize {
    fn size(
        &self,
        policy: &LogMergePolicy,
        info: &SegmentCommitInfo,
        merge_context: &dyn MergeContext,
    ) -> Result<i64> {
        policy.size_docs(info, merge_context)
    }

    fn simple_name(&self) -> &str {
        "LogDocMergePolicy"
    }
}

/// A segment paired with its quantised level.
struct SegmentInfoAndLevel {
    index: usize,
    /// Java keeps the level as a `float`; the levels are compared in `f32`
    /// so that segments at a level boundary quantize as Lucene's do.
    level: f32,
}

/// Merges segments of roughly equal size, in levels.
///
/// Equivalent to `org.apache.lucene.index.LogMergePolicy`, whose two concrete
/// subclasses differ only in how they measure a segment.
///
/// **Divergence from Lucene 10.6.1.** Java splits this into the abstract
/// `LogMergePolicy` plus `LogByteSizeMergePolicy` and `LogDocMergePolicy`, which
/// override the single method `size`. Rust has no implementation inheritance, so
/// the overridable `size` is the [`LogMergeSize`] the policy holds, and the two
/// subclasses are the constructors [`by_byte_size`](Self::by_byte_size) and
/// [`by_doc_count`](Self::by_doc_count). The level arithmetic and merge
/// selection are unchanged.
#[derive(Debug, Clone)]
pub struct LogMergePolicy {
    merge_factor: LiveI32,
    min_merge_size: i64,
    max_merge_size: LiveI64,
    max_merge_size_for_forced_merge: i64,
    max_merge_docs: LiveI32,
    calibrate_size_by_deletes: LiveBool,
    target_search_concurrency: i32,
    size: Arc<dyn LogMergeSize>,
    cfs: CfsSettings,
}

impl LogMergePolicy {
    /// Creates a policy that measures segments with `size`, every other
    /// setting at `LogMergePolicy`'s own default.
    ///
    /// Equivalent to the `LogMergePolicy()` constructor a Java subclass calls
    /// (`LogMergePolicy.java:100-102` and the field initialisers above it):
    /// `minMergeSize` and `maxMergeSize` start at `0`, as Java's uninitialised
    /// `long` fields do, and a subclass sets them.
    pub fn new(size: Arc<dyn LogMergeSize>) -> Self {
        Self {
            merge_factor: LiveI32::new(DEFAULT_MERGE_FACTOR),
            min_merge_size: 0,
            max_merge_size: LiveI64::new(0),
            max_merge_size_for_forced_merge: i64::MAX,
            max_merge_docs: LiveI32::new(DEFAULT_MAX_MERGE_DOCS),
            calibrate_size_by_deletes: LiveBool::new(true),
            target_search_concurrency: 1,
            size,
            cfs: CfsSettings::new(LOG_DEFAULT_NO_CFS_RATIO, DEFAULT_MAX_CFS_SEGMENT_SIZE),
        }
    }

    /// Answers `policy instanceof LogByteSizeMergePolicy`: whether this
    /// policy is the one [`by_byte_size`](Self::by_byte_size) models.
    ///
    /// **This has no counterpart in Lucene 10.6.1.** Java tests the runtime
    /// subclass; this port models the subclass as the policy's
    /// [`LogMergeSize`], so the test reads its simple name. Needed by
    /// `Test2BPoints`, `Test2BPositions`, … (`if (mp instanceof
    /// LogByteSizeMergePolicy)`).
    pub fn is_log_byte_size_merge_policy(&self) -> bool {
        self.size.simple_name() == "LogByteSizeMergePolicy"
    }

    /// Creates a policy measuring segments by bytes.
    ///
    /// Equivalent to `org.apache.lucene.index.LogByteSizeMergePolicy()`
    /// (`LogByteSizeMergePolicy.java:43-50`).
    pub fn by_byte_size() -> Self {
        Self {
            min_merge_size: 16 * 1024 * 1024,
            max_merge_size: LiveI64::new(2048 * 1024 * 1024),
            max_merge_size_for_forced_merge: i64::MAX,
            ..Self::new(Arc::new(LogByteSize))
        }
    }

    /// Creates a policy measuring segments by document count.
    ///
    /// Equivalent to `org.apache.lucene.index.LogDocMergePolicy()`
    /// (`LogDocMergePolicy.java:31-38`).
    pub fn by_doc_count() -> Self {
        Self {
            min_merge_size: 1000,
            max_merge_size: LiveI64::new(i64::MAX),
            max_merge_size_for_forced_merge: i64::MAX,
            ..Self::new(Arc::new(LogDocSize))
        }
    }

    /// Sets how many segments are merged at once.
    ///
    /// Equivalent to `LogMergePolicy.setMergeFactor(int)`. It takes `&self`
    /// because Java changes the live policy an `IndexWriterConfig` holds (see
    /// `LiveI32`).
    ///
    /// # Errors
    ///
    /// Returns `IllegalArgument` when `v` is below 2.
    pub fn set_merge_factor(&self, v: i32) -> Result<&Self> {
        if v < 2 {
            return Err(crate::error::LuceneError::illegal_argument(
                "mergeFactor cannot be less than 2",
            ));
        }
        self.merge_factor.set(v);
        Ok(self)
    }

    /// Returns the protected field `LogMergePolicy.minMergeSize`: segments
    /// smaller than this are merged anyway (bytes or documents, as the
    /// policy measures).
    pub fn min_merge_size(&self) -> i64 {
        self.min_merge_size
    }

    /// Returns the protected field `LogMergePolicy.maxMergeSize`: segments
    /// larger than this are not merged by natural merges.
    pub fn max_merge_size(&self) -> i64 {
        self.max_merge_size.get()
    }

    /// Returns the merge factor.
    pub fn get_merge_factor(&self) -> i32 {
        self.merge_factor.get()
    }

    /// Sets the cap on documents in a merged segment.
    ///
    /// Equivalent to `LogMergePolicy.setMaxMergeDocs(int)`, which changes the
    /// live policy every holder shares (as `LuceneTestCase.ensureSaneIWCOnNightly`
    /// relies on): the setting is held in an atomic and written through `&self`.
    pub fn set_max_merge_docs(&self, v: i32) -> &Self {
        self.max_merge_docs.set(v);
        self
    }

    /// Returns the cap on documents in a merged segment.
    ///
    /// Equivalent to `LogMergePolicy.getMaxMergeDocs()`.
    pub fn get_max_merge_docs(&self) -> i32 {
        self.max_merge_docs.get()
    }

    /// Sets whether a segment's size discounts its deleted documents.
    pub fn set_calibrate_size_by_deletes(&self, v: bool) -> &Self {
        self.calibrate_size_by_deletes.set(v);
        self
    }

    /// Returns whether a segment's size discounts its deleted documents.
    ///
    /// Equivalent to `LogMergePolicy.getCalibrateSizeByDeletes()`.
    pub fn get_calibrate_size_by_deletes(&self) -> bool {
        self.calibrate_size_by_deletes.get()
    }

    /// Sets how many search-concurrency slices the policy aims for.
    ///
    /// Equivalent to `LogMergePolicy.setTargetSearchConcurrency(int)`. Java
    /// declares it `void`; this port returns `&mut Self` so that it chains the
    /// way the other `LogMergePolicy` setters here do.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneError`](crate::error::LuceneError)`::IllegalArgument`
    /// when `v` is below 1.
    pub fn set_target_search_concurrency(&mut self, v: i32) -> Result<&mut Self> {
        if v < 1 {
            return Err(crate::error::LuceneError::illegal_argument(format!(
                "targetSearchConcurrency must be >= 1 (got {v})"
            )));
        }
        self.target_search_concurrency = v;
        Ok(self)
    }

    /// Returns how many search-concurrency slices the policy aims for.
    ///
    /// Equivalent to `LogMergePolicy.getTargetSearchConcurrency()`.
    pub fn get_target_search_concurrency(&self) -> i32 {
        self.target_search_concurrency
    }

    /// Sets the largest segment, in bytes, that may be merged with other
    /// segments.
    ///
    /// Equivalent to a subclass writing the protected field
    /// `LogMergePolicy.maxMergeSize` (`LogMergePolicy.java:77`), as
    /// `AlcoholicMergePolicy`'s constructor does.
    pub fn set_max_merge_size(&mut self, max_merge_size: i64) -> &mut Self {
        self.max_merge_size.set(max_merge_size);
        self
    }

    /// Sets the largest segment, in MB, that may be merged with other segments.
    ///
    /// Equivalent to `LogByteSizeMergePolicy.setMaxMergeMB(double)`. Small
    /// values — under 50 MB, say — suit interactive indexing, because they cap
    /// how long a merge can pause it; larger values suit batch indexing and
    /// faster searches. [`set_max_merge_docs`](Self::set_max_merge_docs) caps
    /// the same thing by document count, and either bound can stop a merge.
    /// Like Java's, it changes the live policy every holder shares: the
    /// setting is held in an atomic and written through `&self`.
    pub fn set_max_merge_mb(&self, mb: f64) -> &Self {
        self.max_merge_size.set(Self::mb_to_bytes(mb));
        self
    }

    /// Returns the largest segment, in MB, that may be merged with other
    /// segments.
    ///
    /// Equivalent to `LogByteSizeMergePolicy.getMaxMergeMB()`.
    pub fn get_max_merge_mb(&self) -> f64 {
        self.max_merge_size.get() as f64 / 1024. / 1024.
    }

    /// Sets the largest segment, in MB, that may be merged during a forced
    /// merge.
    ///
    /// Equivalent to `LogByteSizeMergePolicy.setMaxMergeMBForForcedMerge(double)`.
    /// Setting it low leaves the index with more than one segment even after
    /// `forceMerge`.
    pub fn set_max_merge_mb_for_forced_merge(&mut self, mb: f64) -> &mut Self {
        self.max_merge_size_for_forced_merge = Self::mb_to_bytes(mb);
        self
    }

    /// Returns the largest segment, in MB, that may be merged during a forced
    /// merge.
    ///
    /// Equivalent to `LogByteSizeMergePolicy.getMaxMergeMBForForcedMerge()`.
    pub fn get_max_merge_mb_for_forced_merge(&self) -> f64 {
        self.max_merge_size_for_forced_merge as f64 / 1024. / 1024.
    }

    /// Sets the minimum size, in MB, of the lowest level of segments.
    ///
    /// Equivalent to `LogByteSizeMergePolicy.setMinMergeMB(double)`. Segments
    /// below this size are candidates for a full-flush merge and are merged
    /// more aggressively, so that the index does not accumulate a long tail of
    /// small segments; a large value raises the merge cost of indexing when
    /// small segments are flushed.
    pub fn set_min_merge_mb(&mut self, mb: f64) -> &mut Self {
        self.min_merge_size = Self::mb_to_bytes(mb);
        self
    }

    /// Returns the minimum size, in MB, for a segment to remain un-merged.
    ///
    /// Equivalent to `LogByteSizeMergePolicy.getMinMergeMB()`.
    pub fn get_min_merge_mb(&self) -> f64 {
        self.min_merge_size as f64 / 1024. / 1024.
    }

    /// Sets the minimum size, in documents, of the lowest level of segments.
    ///
    /// Equivalent to `LogDocMergePolicy.setMinMergeDocs(int)`.
    pub fn set_min_merge_docs(&mut self, min_merge_docs: i32) -> &mut Self {
        self.min_merge_size = i64::from(min_merge_docs);
        self
    }

    /// Returns the minimum size, in documents, for a segment to remain
    /// un-merged.
    ///
    /// Equivalent to `LogDocMergePolicy.getMinMergeDocs()`.
    pub fn get_min_merge_docs(&self) -> i32 {
        self.min_merge_size as i32
    }

    /// Converts megabytes to bytes the way Java's `(long) (mb * 1024 * 1024)`
    /// does: a product too large for a `long` becomes `Long.MAX_VALUE`, which
    /// is how `DEFAULT_MAX_MERGE_MB_FOR_FORCED_MERGE` — itself `Long.MAX_VALUE`
    /// — ends up meaning "no limit".
    fn mb_to_bytes(mb: f64) -> i64 {
        let bytes = mb * 1024. * 1024.;
        if bytes >= i64::MAX as f64 {
            i64::MAX
        } else if bytes <= i64::MIN as f64 {
            i64::MIN
        } else {
            bytes as i64
        }
    }

    /// Returns the live document count of `info`, or its full `max_doc` when
    /// deletes are not calibrated.
    ///
    /// Equivalent to the protected `LogMergePolicy.sizeDocs`
    /// (`LogMergePolicy.java:166-174`), which a [`LogMergeSize`] may call.
    ///
    /// # Errors
    ///
    /// Propagates whatever reading `max_doc` or the delete count raises.
    pub fn size_docs(
        &self,
        info: &SegmentCommitInfo,
        merge_context: &dyn MergeContext,
    ) -> Result<i64> {
        if self.calibrate_size_by_deletes.get() {
            let del_count = merge_context.num_deletes_to_merge(info)?;
            debug_assert!(MergePolicy::assert_del_count(self, del_count, info)?);
            Ok(i64::from(info.info.max_doc()?) - i64::from(del_count))
        } else {
            Ok(i64::from(info.info.max_doc()?))
        }
    }

    /// Returns the on-disk size of `info`, pro-rated by live documents when
    /// deletes are calibrated.
    ///
    /// Equivalent to the protected `LogMergePolicy.sizeBytes`
    /// (`LogMergePolicy.java:180-185`), which a [`LogMergeSize`] may call.
    ///
    /// # Errors
    ///
    /// Propagates whatever reading the segment's files or delete count raises.
    pub fn size_bytes(
        &self,
        info: &SegmentCommitInfo,
        merge_context: &dyn MergeContext,
    ) -> Result<i64> {
        if self.calibrate_size_by_deletes.get() {
            // `super.size(info, mergeContext)`: `MergePolicy.size`, not this
            // policy's override.
            return merge_policy_size(self, info, merge_context);
        }
        // `info.sizeInBytes()` (`LogMergePolicy.java:184`).
        info.size_in_bytes()
    }

    /// Returns the size of `info` in this policy's unit.
    ///
    /// Equivalent to `LogMergePolicy.size`, which each subclass overrides;
    /// the override is the policy's [`LogMergeSize`].
    fn size(&self, info: &SegmentCommitInfo, merge_context: &dyn MergeContext) -> Result<i64> {
        self.size.size(self, info, merge_context)
    }

    /// Returns whether the number of segments eligible for merging is at most
    /// `max_num_segments`.
    ///
    /// Equivalent to `LogMergePolicy.isMerged(SegmentInfos, int, Map, MergeContext)`.
    fn is_merged_to(
        &self,
        infos: &SegmentInfos,
        max_num_segments: i32,
        segments_to_merge: &HashMap<String, bool>,
        merge_context: &dyn MergeContext,
    ) -> Result<bool> {
        let num_segments = infos.size();
        let mut num_to_merge = 0i32;
        let mut merge_info: Option<&SegmentCommitInfo> = None;
        let mut segment_is_original = false;
        let mut i = 0;
        while i < num_segments && num_to_merge <= max_num_segments {
            let info = infos.info(i);
            if let Some(&is_original) = segments_to_merge.get(&info.info.name) {
                segment_is_original = is_original;
                num_to_merge += 1;
                merge_info = Some(info);
            }
            i += 1;
        }

        if num_to_merge > max_num_segments {
            return Ok(false);
        }
        if num_to_merge != 1 || !segment_is_original {
            return Ok(true);
        }
        let merge_info = merge_info.expect("INVARIANT: numToMerge == 1 implies a segment was seen");
        self.is_merged(infos, merge_info, merge_context)
    }

    /// Returns the merges needed to force-merge the index, honouring
    /// `maxMergeSizeForForcedMerge` and `maxMergeDocs`.
    ///
    /// Equivalent to the private
    /// `LogMergePolicy.findForcedMergesSizeLimit(SegmentInfos, int, MergeContext)`.
    /// It tries to respect `maxNumSegments`, but a size constraint may leave
    /// more segments than that behind.
    fn find_forced_merges_size_limit(
        &self,
        infos: &SegmentInfos,
        mut last: usize,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        let mut spec = MergeSpecification::new();
        let segments = infos.as_slice();

        // Java walks `start` down from `last - 1` to 0 and then reads it once
        // more after the pre-increment in the tail condition; the loop below
        // keeps `start` one greater so it never goes below zero, and the tail
        // reads it directly.
        let mut start = last;
        while start > 0 {
            start -= 1;
            let info = infos.info(start);
            if self.size(info, merge_context)? > self.max_merge_size_for_forced_merge
                || self.size_docs(info, merge_context)? > i64::from(self.max_merge_docs.get())
            {
                if mp_verbose(merge_context) {
                    mp_message(
                        &format!(
                            "findForcedMergesSizeLimit: skip segment={}: size is > maxMergeSize ({}) or sizeDocs is > maxMergeDocs ({})",
                            info, self.max_merge_size_for_forced_merge, self.max_merge_docs.get()
                        ),
                        merge_context,
                    );
                }
                // Skip that segment, and add a merge for the segments to its
                // right unless there is only one and it is already merged.
                if last - start - 1 > 1
                    || (start != last - 1
                        && !self.is_merged(infos, infos.info(start + 1), merge_context)?)
                {
                    spec.add(OneMerge::new(segments[start + 1..last].to_vec())?);
                }
                last = start;
            } else if last - start == self.merge_factor.get() as usize {
                // mergeFactor eligible segments were found; add them as a merge.
                spec.add(OneMerge::new(segments[start..last].to_vec())?);
                last = start;
            }
        }

        // Add any left-over segments, unless there is just one already fully
        // merged.
        if last > 0
            && (start + 1 < last || !self.is_merged(infos, infos.info(start), merge_context)?)
        {
            spec.add(OneMerge::new(segments[start..last].to_vec())?);
        }

        Ok(if spec.is_empty() { None } else { Some(spec) })
    }

    /// Returns the merges needed to force-merge the index down to exactly
    /// `max_num_segments` segments.
    ///
    /// Equivalent to the private
    /// `LogMergePolicy.findForcedMergesMaxNumSegments(SegmentInfos, int, int, MergeContext)`,
    /// which is constrained only by `maxNumSegments`.
    fn find_forced_merges_max_num_segments(
        &self,
        infos: &SegmentInfos,
        max_num_segments: i32,
        mut last: usize,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        let mut spec = MergeSpecification::new();
        let segments = infos.as_slice();
        let merge_factor = self.merge_factor.get() as usize;

        // First enrol all "full" merges — mergeFactor segments each — so they
        // can run concurrently.
        while last as i64 - i64::from(max_num_segments) + 1 >= merge_factor as i64 {
            spec.add(OneMerge::new(segments[last - merge_factor..last].to_vec())?);
            last -= merge_factor;
        }

        // Only when no full merge is pending do we add a final partial merge of
        // fewer than mergeFactor segments.
        if spec.is_empty() {
            if max_num_segments == 1 {
                // We must merge down to one segment, so the choice is simple.
                if last > 1 || !self.is_merged(infos, infos.info(0), merge_context)? {
                    spec.add(OneMerge::new(segments[0..last].to_vec())?);
                }
            } else if last > max_num_segments as usize {
                // Pick the least costly partial merge that does not make the
                // index lopsided: always taking the tail would, over time.
                //
                // This many segments must be merged to leave maxNumSegments in
                // the index, counting from when forceMerge was first started.
                let final_merge_size = last - max_num_segments as usize + 1;

                // Consider every possible starting point.
                let mut best_size = 0i64;
                let mut best_start = 0usize;

                for i in 0..(last - final_merge_size + 1) {
                    let mut sum_size = 0i64;
                    for j in 0..final_merge_size {
                        sum_size += self.size(infos.info(j + i), merge_context)?;
                    }
                    if i == 0
                        || (sum_size < 2 * self.size(infos.info(i - 1), merge_context)?
                            && sum_size < best_size)
                    {
                        best_start = i;
                        best_size = sum_size;
                    }
                }

                spec.add(OneMerge::new(
                    segments[best_start..best_start + final_merge_size].to_vec(),
                )?);
            }
        }

        Ok(if spec.is_empty() { None } else { Some(spec) })
    }
}

impl MergePolicy for LogMergePolicy {
    /// This policy answers with itself: Java's `instanceof` on it is `true`
    /// (also for `LogByteSizeMergePolicy` and `LogDocMergePolicy`, which this
    /// port builds as a `LogMergePolicy`).
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn find_merges(
        &self,
        _merge_trigger: MergeTrigger,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        let num_segments = segment_infos.size();
        if mp_verbose(merge_context) {
            mp_message(
                &format!("findMerges: {num_segments} segments"),
                merge_context,
            );
        }
        let merging = merge_context.get_merging_segments();

        // A segment's level is the log of its size, base mergeFactor. Java
        // computes it in `float` (`LogMergePolicy.java:94-110`).
        let norm = java_math::log(f64::from(self.merge_factor.get())) as f32;
        let mut levels: Vec<SegmentInfoAndLevel> = Vec::with_capacity(num_segments);
        let mut total_doc_count = 0i64;
        for index in 0..num_segments {
            let info = segment_infos.info(index);
            total_doc_count += self.size_docs(info, merge_context)?;
            let size = self.size(info, merge_context)?.max(1);
            let level = java_math::log(size as f64) as f32 / norm;
            levels.push(SegmentInfoAndLevel { index, level });

            if mp_verbose(merge_context) {
                // The byte size is asked for even when the policy counts
                // documents (`LogMergePolicy.java:524-539`), which reads the
                // length of every file of a segment not measured yet.
                let seg_bytes = self.size_bytes(info, merge_context)?;
                let mut extra = String::new();
                if merging.contains(&info.info.name) {
                    extra.push_str(" [merging]");
                }
                if size >= self.max_merge_size.get() {
                    extra.push_str(" [skip: too large]");
                }
                mp_message(
                    &format!(
                        "seg={} level={} size={} MB{extra}",
                        seg_string(merge_context, [info])?,
                        float_to_string(level),
                        format_fixed(seg_bytes as f64 / 1024. / 1024., 3)
                    ),
                    merge_context,
                );
            }
        }

        let level_floor = if self.min_merge_size <= 0 {
            0.0f32
        } else {
            (java_math::log(self.min_merge_size as f64) / f64::from(norm)) as f32
        };

        let n = levels.len();
        // The maximum level to the right of each position, so a level can be
        // defined by looking forward only once.
        let mut max_levels = vec![-1.0f32; n + 1];
        for i in (0..n).rev() {
            max_levels[i] = levels[i].level.max(max_levels[i + 1]);
        }

        let mut spec: Option<MergeSpecification> = None;
        let mut start = 0usize;
        while start < n {
            let max_level = max_levels[start];
            let level_bottom = if max_level > level_floor {
                // With a merge factor of 10, this means that the biggest
                // segment and the smallest segment that take part of a merge
                // have a size difference of at most 5.6x.
                (f64::from(max_level) - LEVEL_LOG_SPAN) as f32
            } else {
                // For segments below the floor size, we allow more unbalanced
                // merges, but still somewhat balanced to avoid running into
                // O(n^2) merging: at most 31.6x with a merge factor of 10.
                (f64::from(max_level) - 2.0 * LEVEL_LOG_SPAN) as f32
            };

            let mut upto = n as i64 - 1;
            while upto >= start as i64 {
                if levels[upto as usize].level >= level_bottom {
                    break;
                }
                upto -= 1;
            }
            if mp_verbose(merge_context) {
                mp_message(
                    &format!(
                        "  level {} to {}: {} segments",
                        float_to_string(level_bottom),
                        float_to_string(max_level),
                        1 + upto - start as i64
                    ),
                    merge_context,
                );
            }

            let concurrency = self.target_search_concurrency.max(1);
            let per_slice = total_doc_count.div_euclid(i64::from(concurrency))
                + i64::from(total_doc_count.rem_euclid(i64::from(concurrency)) != 0);
            let max_merge_docs = i64::from(self.max_merge_docs.get()).min(per_slice);

            let mut end = start + self.merge_factor.get() as usize;
            while end as i64 <= 1 + upto {
                let mut any_merging = false;
                let mut merge_size = 0i64;
                let mut merge_docs = 0i64;

                let mut i = start;
                while i < end {
                    let info = segment_infos.info(levels[i].index);
                    if merging.contains(&info.info.name) {
                        any_merging = true;
                        break;
                    }
                    let segment_size = self.size(info, merge_context)?;
                    let segment_docs = self.size_docs(info, merge_context)?;
                    if merge_size + segment_size > self.max_merge_size.get()
                        || merge_docs + segment_docs > max_merge_docs
                    {
                        // The merge is full; stop adding to it.
                        end = if i == start {
                            if mp_verbose(merge_context) {
                                mp_message(
                                    &format!(
                                        "    {i} is larger than the max merge size/docs; ignoring"
                                    ),
                                    merge_context,
                                );
                            }
                            i + 1
                        } else {
                            i
                        };
                        break;
                    }
                    merge_size += segment_size;
                    merge_docs += segment_docs;
                    i += 1;
                }

                if end - start >= self.merge_factor.get() as usize
                    && self.min_merge_size < self.max_merge_size.get()
                    && merge_size < self.min_merge_size
                    && !any_merging
                {
                    // Still under the minimum merged size: keep packing.
                    while (end as i64) < 1 + upto {
                        let info = segment_infos.info(levels[end].index);
                        if merging.contains(&info.info.name) {
                            any_merging = true;
                            break;
                        }
                        let segment_size = self.size(info, merge_context)?;
                        let segment_docs = self.size_docs(info, merge_context)?;
                        if merge_size + segment_size > self.min_merge_size
                            || merge_docs + segment_docs > max_merge_docs
                        {
                            break;
                        }
                        merge_size += segment_size;
                        merge_docs += segment_docs;
                        end += 1;
                    }
                }

                if !any_merging && end - start > 1 {
                    let segments: Vec<SegmentCommitInfo> = (start..end)
                        .map(|i| segment_infos.info(levels[i].index).clone())
                        .collect();
                    if mp_verbose(merge_context) {
                        mp_message(
                            &format!(
                                "  add merge={} start={start} end={end}",
                                seg_string(merge_context, &segments)?
                            ),
                            merge_context,
                        );
                    }
                    spec.get_or_insert_with(MergeSpecification::new)
                        .add(OneMerge::new(segments)?);
                }

                start = end;
                end = start + self.merge_factor.get() as usize;
            }
            start = (1 + upto) as usize;
        }

        Ok(spec)
    }

    fn find_forced_merges(
        &self,
        segment_infos: &SegmentInfos,
        max_num_segments: i32,
        segments_to_merge: &HashMap<String, bool>,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        debug_assert!(max_num_segments > 0);
        if mp_verbose(merge_context) {
            mp_message(
                &format!(
                    "findForcedMerges: maxNumSegs={max_num_segments} segsToMerge={}",
                    segments_to_merge_string(segment_infos, segments_to_merge)
                ),
                merge_context,
            );
        }

        // If the segments are already merged — there is only one, say — or
        // there are fewer than maxNumSegments of them.
        if self.is_merged_to(
            segment_infos,
            max_num_segments,
            segments_to_merge,
            merge_context,
        )? {
            if mp_verbose(merge_context) {
                mp_message("already merged; skip", merge_context);
            }
            return Ok(None);
        }

        // Find the newest (rightmost) segment that needs to be merged; others
        // may have been flushed since merging started.
        let mut last = segment_infos.size();
        while last > 0 {
            last -= 1;
            let info = segment_infos.info(last);
            if segments_to_merge.contains_key(&info.info.name) {
                last += 1;
                break;
            }
        }

        if last == 0 {
            if mp_verbose(merge_context) {
                mp_message("last == 0; skip", merge_context);
            }
            return Ok(None);
        }

        // There is only one segment already, and it is merged.
        if max_num_segments == 1
            && last == 1
            && self.is_merged(segment_infos, segment_infos.info(0), merge_context)?
        {
            if mp_verbose(merge_context) {
                mp_message("already 1 seg; skip", merge_context);
            }
            return Ok(None);
        }

        // Check whether any segment is above the threshold.
        let mut any_too_large = false;
        for i in 0..last {
            let info = segment_infos.info(i);
            if self.size(info, merge_context)? > self.max_merge_size_for_forced_merge
                || self.size_docs(info, merge_context)? > i64::from(self.max_merge_docs.get())
            {
                any_too_large = true;
                break;
            }
        }

        if any_too_large {
            self.find_forced_merges_size_limit(segment_infos, last, merge_context)
        } else {
            self.find_forced_merges_max_num_segments(
                segment_infos,
                max_num_segments,
                last,
                merge_context,
            )
        }
    }

    fn find_forced_deletes_merges(
        &self,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        let segments = segment_infos.as_slice();
        let num_segments = segments.len();
        if mp_verbose(merge_context) {
            mp_message(
                &format!("findForcedDeleteMerges: {num_segments} segments"),
                merge_context,
            );
        }

        let mut spec = MergeSpecification::new();
        let add_merge = |spec: &mut MergeSpecification, first: usize, end: usize| -> Result<()> {
            if mp_verbose(merge_context) {
                mp_message(
                    &format!("  add merge {first} to {} inclusive", end - 1),
                    merge_context,
                );
            }
            spec.add(OneMerge::new(segments[first..end].to_vec())?);
            Ok(())
        };
        let mut first_segment_with_deletions: Option<usize> = None;
        for (i, info) in segments.iter().enumerate() {
            let del_count = merge_context.num_deletes_to_merge(info)?;
            debug_assert!(self.assert_del_count(del_count, info)?);
            if del_count > 0 {
                if mp_verbose(merge_context) {
                    mp_message(
                        &format!("  segment {} has deletions", info.info.name),
                        merge_context,
                    );
                }
                match first_segment_with_deletions {
                    None => first_segment_with_deletions = Some(i),
                    Some(first) if i - first == self.merge_factor.get() as usize => {
                        // We've seen mergeFactor segments in a row with
                        // deletions, so force a merge now.
                        add_merge(&mut spec, first, i)?;
                        first_segment_with_deletions = Some(i);
                    }
                    Some(_) => {}
                }
            } else if let Some(first) = first_segment_with_deletions.take() {
                // End of a sequence of segments with deletions, so merge those
                // past segments even if it's fewer than mergeFactor segments.
                add_merge(&mut spec, first, i)?;
            }
        }

        if let Some(first) = first_segment_with_deletions {
            add_merge(&mut spec, first, num_segments)?;
        }

        // Never `null`, even without a merge (`LogMergePolicy.java:474`).
        Ok(Some(spec))
    }

    /// Equivalent to `LogDocMergePolicy.size` / `LogByteSizeMergePolicy.size`,
    /// the subclasses' overrides of `MergePolicy.size`.
    fn size(&self, info: &SegmentCommitInfo, merge_context: &dyn MergeContext) -> Result<i64> {
        LogMergePolicy::size(self, info, merge_context)
    }

    /// Full-flush merges only take segments below the minimum merge size.
    ///
    /// Equivalent to `LogMergePolicy.maxFullFlushMergeSize()`
    /// (`LogMergePolicy.java:215-218`).
    fn max_full_flush_merge_size(&self) -> i64 {
        self.min_merge_size
    }

    fn get_no_cfs_ratio(&self) -> f64 {
        self.cfs.get_no_cfs_ratio()
    }

    fn get_max_cfs_segment_size(&self) -> i64 {
        self.cfs.get_max_cfs_segment_size()
    }

    fn set_no_cfs_ratio(&self, no_cfs_ratio: f64) -> Result<()> {
        self.cfs.set_no_cfs_ratio(no_cfs_ratio)
    }

    fn set_max_cfs_segment_size_mb(&self, v: f64) -> Result<()> {
        self.cfs.set_max_cfs_segment_size_mb(v)
    }
}

/// A [`MergeContext`] that remembers each segment's delete count.
///
/// Equivalent to `org.apache.lucene.index.CachingMergeContext`. Counting the
/// deletes to merge can be expensive, and a policy asks for the same segment
/// many times while it searches.
///
/// **Divergence from Lucene 10.6.1.** Java's map is keyed by the
/// `SegmentCommitInfo` object; here the key is the segment's name, which is
/// unique among the segments of a writer (see `IndexWriter.segmentsToMerge` in
/// this port). It differs only for a hand-made [`SegmentInfos`] that holds two
/// segments of one name, which no writer produces.
pub struct CachingMergeContext<'a> {
    inner: &'a dyn MergeContext,
    cached: std::sync::Mutex<HashMap<String, i32>>,
}

impl<'a> CachingMergeContext<'a> {
    /// Wraps `inner`.
    pub fn new(inner: &'a dyn MergeContext) -> Self {
        Self {
            inner,
            cached: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Returns a copy of the cached counts, keyed by segment name.
    ///
    /// Equivalent to reading the package-private field
    /// `CachingMergeContext.cachedNumDeletesToMerge`, as the tests of the
    /// `index` package do; public here for them.
    pub fn cached_num_deletes_to_merge(&self) -> HashMap<String, i32> {
        self.cached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl MergeContext for CachingMergeContext<'_> {
    fn num_deletes_to_merge(&self, info: &SegmentCommitInfo) -> Result<i32> {
        if let Some(count) = self
            .cached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&info.info.name)
        {
            return Ok(*count);
        }
        let count = self.inner.num_deletes_to_merge(info)?;
        self.cached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(info.info.name.clone(), count);
        Ok(count)
    }

    fn num_deleted_docs(&self, info: &SegmentCommitInfo) -> Result<i32> {
        self.inner.num_deleted_docs(info)
    }

    fn get_merging_segments(&self) -> HashSet<String> {
        self.inner.get_merging_segments()
    }

    fn get_info_stream(&self) -> Arc<dyn InfoStream> {
        self.inner.get_info_stream()
    }
}

/// A policy that forces old-format segments to be rewritten by a forced merge.
///
/// Equivalent to `org.apache.lucene.index.UpgradeIndexMergePolicy`, which
/// `IndexUpgrader` uses. Natural merges pass straight through to the wrapped
/// policy; a forced merge additionally sweeps up every segment written by an
/// older Lucene release.
pub struct UpgradeIndexMergePolicy {
    inner: Arc<dyn MergePolicy>,
}

impl UpgradeIndexMergePolicy {
    /// Wraps `inner`.
    pub fn new(inner: Arc<dyn MergePolicy>) -> Self {
        Self { inner }
    }

    /// Returns whether `info` was written by an older release and so needs
    /// rewriting.
    ///
    /// Equivalent to `UpgradeIndexMergePolicy.shouldUpgradeSegment`.
    pub fn should_upgrade_segment(info: &SegmentCommitInfo) -> bool {
        info.info.version() != crate::util::extra::Version::LATEST
    }

    /// Returns the wrapped policy.
    ///
    /// Equivalent to `FilterMergePolicy.unwrap()`, which
    /// `UpgradeIndexMergePolicy extends FilterMergePolicy` inherits.
    pub fn unwrap(&self) -> Arc<dyn MergePolicy> {
        Arc::clone(&self.inner)
    }
}

impl MergePolicy for UpgradeIndexMergePolicy {
    /// This policy answers with itself, so that Java's `instanceof
    /// UpgradeIndexMergePolicy` (and, through [`Self::unwrap`], `instanceof
    /// FilterMergePolicy`) can be asked.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn find_merges(
        &self,
        merge_trigger: MergeTrigger,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        self.inner
            .find_merges(merge_trigger, segment_infos, merge_context)
    }

    /// Inherited from `FilterMergePolicy.findMerges(CodecReader...)`
    /// (`FilterMergePolicy.java:50-53`), which `UpgradeIndexMergePolicy` does not
    /// override: `in.findMerges(readers)`, unwrapped.
    fn find_merges_for_readers(
        &self,
        readers: &[Arc<dyn CodecReader>],
    ) -> Result<Option<MergeSpecification>> {
        self.inner.find_merges_for_readers(readers)
    }

    fn find_forced_merges(
        &self,
        segment_infos: &SegmentInfos,
        max_num_segments: i32,
        segments_to_merge: &HashMap<String, bool>,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        // Java keeps the caller's `Boolean` for each old segment, so the
        // wrapped policy still sees which ones were original
        // (`UpgradeIndexMergePolicy.java:87-93`).
        let mut old_segments: HashMap<String, bool> = segment_infos
            .iter()
            .filter_map(|info| {
                let original = segments_to_merge.get(&info.info.name)?;
                Self::should_upgrade_segment(info).then(|| (info.info.name.clone(), *original))
            })
            .collect();
        if old_segments.is_empty() {
            return Ok(None);
        }

        let mut spec = self.inner.find_forced_merges(
            segment_infos,
            max_num_segments,
            &old_segments,
            merge_context,
        )?;

        if let Some(spec) = spec.as_ref() {
            for merge in &spec.merges {
                for segment in &merge.segments {
                    old_segments.remove(&segment.info.name);
                }
            }
        }

        // Whatever the wrapped policy left behind still has to be rewritten, so
        // gather it into one extra merge.
        if !old_segments.is_empty() {
            let leftovers: Vec<SegmentCommitInfo> = segment_infos
                .iter()
                .filter(|info| old_segments.contains_key(&info.info.name))
                .cloned()
                .collect();
            if !leftovers.is_empty() {
                spec.get_or_insert_with(MergeSpecification::new)
                    .add(OneMerge::new(leftovers)?);
            }
        }

        Ok(spec)
    }

    fn find_forced_deletes_merges(
        &self,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        self.inner
            .find_forced_deletes_merges(segment_infos, merge_context)
    }

    fn get_no_cfs_ratio(&self) -> f64 {
        self.inner.get_no_cfs_ratio()
    }

    fn get_max_cfs_segment_size(&self) -> i64 {
        self.inner.get_max_cfs_segment_size()
    }

    fn get_max_cfs_segment_size_mb(&self) -> f64 {
        self.inner.get_max_cfs_segment_size_mb()
    }

    fn set_no_cfs_ratio(&self, no_cfs_ratio: f64) -> Result<()> {
        self.inner.set_no_cfs_ratio(no_cfs_ratio)
    }

    fn set_max_cfs_segment_size_mb(&self, v: f64) -> Result<()> {
        self.inner.set_max_cfs_segment_size_mb(v)
    }

    // `UpgradeIndexMergePolicy` extends `FilterMergePolicy` in Lucene, so every method it does
    // not override forwards to the wrapped policy.
    fn use_compound_file(
        &self,
        infos: &SegmentInfos,
        merged_info: &SegmentCommitInfo,
        merge_context: &dyn MergeContext,
    ) -> Result<bool> {
        self.inner
            .use_compound_file(infos, merged_info, merge_context)
    }

    fn size(&self, info: &SegmentCommitInfo, merge_context: &dyn MergeContext) -> Result<i64> {
        self.inner.size(info, merge_context)
    }

    fn keep_fully_deleted_segment(
        &self,
        reader_supplier: &mut CodecReaderSupplier<'_>,
    ) -> Result<bool> {
        self.inner.keep_fully_deleted_segment(reader_supplier)
    }

    fn num_deletes_to_merge_default(&self, info: &SegmentCommitInfo, del_count: i32) -> i32 {
        self.inner.num_deletes_to_merge_default(info, del_count)
    }

    fn num_deletes_to_merge_with_reader(
        &self,
        info: &SegmentCommitInfo,
        del_count: i32,
        reader_supplier: &mut CodecReaderSupplier<'_>,
    ) -> Result<i32> {
        self.inner
            .num_deletes_to_merge_with_reader(info, del_count, reader_supplier)
    }

    fn max_full_flush_merge_size(&self) -> i64 {
        self.inner.max_full_flush_merge_size()
    }
}

// -----------------------------------------------------------------------------
// TemporalMergePolicy
// -----------------------------------------------------------------------------

/// Returns whether `c` is white space by Java's `Character.isWhitespace(int)`,
/// the predicate `String.isBlank()` applies to every code point.
///
/// It is not Rust's [`char::is_whitespace`] (the Unicode `White_Space`
/// property): Java excludes the no-break spaces U+00A0, U+2007 and U+202F and
/// the next-line control U+0085, and includes the separator controls
/// U+001C–U+001F. Java's rule is a space, line or paragraph separator
/// (categories `Zs`, `Zl`, `Zp`) other than a no-break space, or one of
/// U+0009–U+000D and U+001C–U+001F. The set below is the one
/// `Character.isWhitespace` accepts when enumerated over every code point on
/// OpenJDK 25.
fn is_java_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000D}'
            | '\u{001C}'..='\u{001F}'
            | '\u{0020}'
            | '\u{1680}'
            | '\u{2000}'..='\u{2006}'
            | '\u{2008}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{205F}'
            | '\u{3000}'
    )
}

/// The span of a segment's temporal field, in milliseconds since the epoch.
///
/// Equivalent to `TemporalMergePolicy.SegmentDateRange`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentDateRange {
    /// Oldest value in the segment.
    pub min_date: i64,
    /// Newest value in the segment.
    pub max_date: i64,
}

/// Groups segments into time windows and merges within a window, so an
/// append-mostly time-series index keeps recent data compact without rewriting
/// old data.
///
/// Equivalent to `org.apache.lucene.index.TemporalMergePolicy`.
///
/// Each segment's temporal range is read straight from its files through the
/// codec (`TemporalMergePolicy.java:592-700`), so flushed segments that are not
/// yet committed take part too; tests can override the ranges with
/// [`set_segment_date_range_overrides`](Self::set_segment_date_range_overrides).
#[derive(Debug, Clone)]
pub struct TemporalMergePolicy {
    temporal_field: String,
    base_time_seconds: i64,
    min_threshold: usize,
    max_threshold: usize,
    use_exponential_buckets: bool,
    max_window_size_seconds: i64,
    max_age_seconds: i64,
    compaction_ratio: f64,
    force_merge_deletes_pct_allowed: f64,
    /// Equivalent to `TemporalMergePolicy.segmentDateRangeOverrides`, `null`
    /// (here `None`) unless a test installed overrides.
    segment_date_range_overrides: Option<HashMap<String, SegmentDateRange>>,
}

impl Default for TemporalMergePolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl TemporalMergePolicy {
    /// Creates the policy with Lucene 10.6.1's defaults.
    pub fn new() -> Self {
        Self {
            temporal_field: String::new(),
            base_time_seconds: 3600,
            min_threshold: 4,
            max_threshold: 8,
            use_exponential_buckets: true,
            max_window_size_seconds: 365 * 24 * 3600,
            max_age_seconds: i64::MAX,
            compaction_ratio: 1.2,
            force_merge_deletes_pct_allowed: 10.0,
            segment_date_range_overrides: None,
        }
    }

    /// Returns the field carrying each document's timestamp.
    ///
    /// Equivalent to `TemporalMergePolicy.getTemporalField()`.
    pub fn get_temporal_field(&self) -> &str {
        &self.temporal_field
    }

    /// Returns the width of the newest time window, in seconds.
    ///
    /// Equivalent to `TemporalMergePolicy.getBaseTimeInSeconds()`.
    pub fn get_base_time_in_seconds(&self) -> i64 {
        self.base_time_seconds
    }

    /// Returns the minimum number of segments a time window needs before it is
    /// merged.
    ///
    /// Equivalent to `TemporalMergePolicy.getMinThreshold()`, whose Java return
    /// type is `int`; this port keeps the `usize` its setter takes.
    pub fn get_min_threshold(&self) -> usize {
        self.min_threshold
    }

    /// Returns the maximum number of segments merged at once within a time
    /// window.
    ///
    /// Equivalent to `TemporalMergePolicy.getMaxThreshold()`, whose Java return
    /// type is `int`; this port keeps the `usize` its setter takes.
    pub fn get_max_threshold(&self) -> usize {
        self.max_threshold
    }

    /// Returns the compaction ratio that decides when a window is merged.
    ///
    /// Equivalent to `TemporalMergePolicy.getCompactionRatio()`.
    pub fn get_compaction_ratio(&self) -> f64 {
        self.compaction_ratio
    }

    /// Returns the age beyond which a segment is no longer merged.
    ///
    /// Equivalent to `TemporalMergePolicy.getMaxAgeSeconds()`.
    pub fn get_max_age_seconds(&self) -> i64 {
        self.max_age_seconds
    }

    /// Sets the field carrying each document's timestamp.
    ///
    /// Equivalent to `TemporalMergePolicy.setTemporalField(String)`
    /// (`TemporalMergePolicy.java:128-134`).
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument)
    /// when the name is blank — empty or made only of the characters Java's
    /// `String.isBlank()` treats as white space (`is_java_whitespace`).
    pub fn set_temporal_field(&mut self, field: impl Into<String>) -> Result<&mut Self> {
        let field = field.into();
        if field.chars().all(is_java_whitespace) {
            return Err(crate::error::LuceneError::illegal_argument(
                "temporalField cannot be blank".to_string(),
            ));
        }
        self.temporal_field = field;
        Ok(self)
    }

    /// Sets the width of the newest bucket, in seconds.
    ///
    /// Equivalent to `TemporalMergePolicy.setBaseTimeInSeconds(long)`
    /// (`TemporalMergePolicy.java:159-165`).
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument)
    /// when the value is not positive.
    pub fn set_base_time_in_seconds(&mut self, v: i64) -> Result<&mut Self> {
        if v <= 0 {
            return Err(crate::error::LuceneError::illegal_argument(
                "baseTimeSeconds must be positive".to_string(),
            ));
        }
        self.base_time_seconds = v;
        Ok(self)
    }

    /// Sets how many segments a window needs before it is merged.
    ///
    /// Equivalent to `TemporalMergePolicy.setMinThreshold(int)`
    /// (`TemporalMergePolicy.java:188-198`).
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument)
    /// when the value is below 2 or above the maximum threshold.
    pub fn set_min_threshold(&mut self, v: usize) -> Result<&mut Self> {
        if v < 2 {
            return Err(crate::error::LuceneError::illegal_argument(
                "minThreshold must be at least 2".to_string(),
            ));
        }
        if v > self.max_threshold {
            return Err(crate::error::LuceneError::illegal_argument(format!(
                "minThreshold cannot exceed maxThreshold ({})",
                self.max_threshold
            )));
        }
        self.min_threshold = v;
        Ok(self)
    }

    /// Sets how many segments may be merged from one window at a time.
    ///
    /// Equivalent to `TemporalMergePolicy.setMaxThreshold(int)`
    /// (`TemporalMergePolicy.java:243-250`).
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument)
    /// when the value is below the minimum threshold.
    pub fn set_max_threshold(&mut self, v: usize) -> Result<&mut Self> {
        if v < self.min_threshold {
            return Err(crate::error::LuceneError::illegal_argument(format!(
                "maxThreshold must be >= minThreshold ({})",
                self.min_threshold
            )));
        }
        self.max_threshold = v;
        Ok(self)
    }

    /// Uses fixed-width buckets instead of exponentially widening ones.
    pub fn disable_exponential_buckets(&mut self) -> &mut Self {
        self.use_exponential_buckets = false;
        self
    }

    /// Sets the ratio of merged documents to largest input that triggers a merge.
    ///
    /// Equivalent to `TemporalMergePolicy.setCompactionRatio(double)`
    /// (`TemporalMergePolicy.java:279-285`).
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument)
    /// when the ratio is below `1.0`. As in Java, `NaN` passes the check.
    pub fn set_compaction_ratio(&mut self, v: f64) -> Result<&mut Self> {
        if v < 1.0 {
            return Err(crate::error::LuceneError::illegal_argument(
                "compactionRatio must be >= 1.0".to_string(),
            ));
        }
        self.compaction_ratio = v;
        Ok(self)
    }

    /// Sets the age past which segments are left alone.
    ///
    /// Equivalent to `TemporalMergePolicy.setMaxAgeSeconds(long)`
    /// (`TemporalMergePolicy.java:334-340`).
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument)
    /// when the value is not positive.
    pub fn set_max_age_seconds(&mut self, v: i64) -> Result<&mut Self> {
        if v <= 0 {
            return Err(crate::error::LuceneError::illegal_argument(
                "maxAgeSeconds must be positive".to_string(),
            ));
        }
        self.max_age_seconds = v;
        Ok(self)
    }

    /// Overrides the date ranges read from the segments, by segment name.
    ///
    /// Equivalent to
    /// `TemporalMergePolicy.setSegmentDateRangeOverrides(Map<SegmentCommitInfo, SegmentDateRange>)`
    /// (`TemporalMergePolicy.java:378-381`), which Java marks "visible for
    /// testing": once set, the policy plans against these ranges instead of
    /// reading the segments' point values. The map is keyed by segment name,
    /// the identity this port's `SegmentInfos` uses, because a
    /// `SegmentCommitInfo` is not hashable here.
    pub fn set_segment_date_range_overrides(
        &mut self,
        overrides: HashMap<String, SegmentDateRange>,
    ) -> &mut Self {
        self.segment_date_range_overrides = Some(overrides);
        self
    }

    /// Returns the bucket a timestamp falls into: the start of the window that
    /// contains it, or `-1` for data older than `max_age_seconds`.
    ///
    /// Equivalent to `TemporalMergePolicy.getBucketForTimestamp`.
    fn bucket_for_timestamp(&self, timestamp_seconds: i64, now_seconds: i64) -> i64 {
        let age_seconds = (now_seconds - timestamp_seconds).max(0);
        if age_seconds > self.max_age_seconds {
            // One sentinel bucket for everything too old to be worth rewriting.
            return -1;
        }
        if !self.use_exponential_buckets {
            return (timestamp_seconds / self.base_time_seconds) * self.base_time_seconds;
        }
        let mut bucket_size = self.base_time_seconds;
        while age_seconds >= bucket_size.saturating_mul(self.min_threshold as i64)
            && bucket_size < self.max_window_size_seconds
        {
            bucket_size = bucket_size.saturating_mul(self.min_threshold as i64);
        }
        if bucket_size > self.max_window_size_seconds {
            bucket_size = self.max_window_size_seconds;
        }
        (timestamp_seconds / bucket_size) * bucket_size
    }

    /// Returns the configured maximum window size, in seconds.
    ///
    /// Equivalent to `TemporalMergePolicy.getMaxWindowSizeSeconds()`.
    pub fn get_max_window_size_seconds(&self) -> i64 {
        self.max_window_size_seconds
    }

    /// Sets the maximum window size, in seconds.
    ///
    /// Equivalent to `TemporalMergePolicy.setMaxWindowSizeSeconds(long)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument)
    /// when the value is not positive.
    pub fn set_max_window_size_seconds(&mut self, seconds: i64) -> Result<&mut Self> {
        if seconds <= 0 {
            return Err(crate::error::LuceneError::illegal_argument(
                "maxWindowSizeSeconds must be positive".to_string(),
            ));
        }
        self.max_window_size_seconds = seconds;
        Ok(self)
    }

    /// Returns the percentage of deletions above which `force_merge_deletes`
    /// rewrites a segment.
    ///
    /// Equivalent to `TemporalMergePolicy.getForceMergeDeletesPctAllowed()`.
    pub fn get_force_merge_deletes_pct_allowed(&self) -> f64 {
        self.force_merge_deletes_pct_allowed
    }

    /// Sets the percentage of deletions above which `force_merge_deletes`
    /// rewrites a segment.
    ///
    /// Equivalent to `TemporalMergePolicy.setForceMergeDeletesPctAllowed(double)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument)
    /// when the value is negative.
    pub fn set_force_merge_deletes_pct_allowed(&mut self, pct: f64) -> Result<&mut Self> {
        if pct < 0.0 {
            return Err(crate::error::LuceneError::illegal_argument(
                "forceMergeDeletesPctAllowed must be >= 0".to_string(),
            ));
        }
        self.force_merge_deletes_pct_allowed = pct;
        Ok(self)
    }

    /// Returns whether the window sizes grow exponentially with age.
    ///
    /// Equivalent to `TemporalMergePolicy.getUseExponentialBuckets()`.
    pub fn get_use_exponential_buckets(&self) -> bool {
        self.use_exponential_buckets
    }

    /// Infers the unit of the temporal field from the largest value it holds,
    /// and returns the factor that converts it to milliseconds.
    ///
    /// Equivalent to `TemporalMergePolicy.getTemporalFieldDivisor(long)`. A
    /// positive result divides, a negative one multiplies by its magnitude:
    /// values above 10^14 are microseconds, above 10^11 milliseconds, and
    /// anything else seconds. The schema is not available to the policy, so the
    /// unit has to be inferred from the data — which is exactly what Lucene
    /// does here.
    fn get_temporal_field_divisor(&self, max_value: i64) -> i64 {
        if max_value > 100_000_000_000_000 {
            // Above 10^14: microseconds.
            1_000
        } else if max_value > 100_000_000_000 {
            // Above 10^11: milliseconds.
            1
        } else {
            // Otherwise: seconds.
            -1000
        }
    }

    /// Places one segment in the bucket its newest value falls into.
    ///
    /// Equivalent to `TemporalMergePolicy.assignToBucket(Map, long, SegmentCommitInfo, SegmentDateRange)`
    /// (`TemporalMergePolicy.java:771-781`).
    fn assign_to_bucket(
        &self,
        buckets: &mut BTreeMap<i64, Vec<SegmentCommitInfo>>,
        now: i64,
        segment: &SegmentCommitInfo,
        date_range: &SegmentDateRange,
    ) {
        let max_date_seconds = date_range.max_date / 1000;
        let bucket = self.bucket_for_timestamp(max_date_seconds, now / 1000);
        buckets.entry(bucket).or_default().push(segment.clone());
    }

    /// Groups the segments into time windows by their newest value.
    ///
    /// Equivalent to `TemporalMergePolicy.groupSegmentsByTimeWindow(Map)`
    /// (`TemporalMergePolicy.java:755-769`). The `TreeMap` Java fills is a
    /// [`BTreeMap`] here, so the windows come out oldest first in both.
    ///
    /// Java iterates a `HashMap<SegmentCommitInfo, SegmentDateRange>`, whose
    /// keys hash by identity (`SegmentCommitInfo` does not override
    /// `hashCode`), so the order of the segments inside one window is
    /// unspecified and changes from one JVM run to the next. This port walks
    /// the ranges in the order [`resolve_segment_date_ranges`](Self::resolve_segment_date_ranges)
    /// lists them — `SegmentInfos` order — which is one of the orders Java may
    /// produce.
    fn group_segments_by_time_window(
        &self,
        segment_date_ranges: &[(SegmentCommitInfo, SegmentDateRange)],
    ) -> BTreeMap<i64, Vec<SegmentCommitInfo>> {
        // Map from window identifier (bucket start timestamp) to segments.
        let mut buckets: BTreeMap<i64, Vec<SegmentCommitInfo>> = BTreeMap::new();
        let now = now_millis();
        for (segment, date_range) in segment_date_ranges {
            self.assign_to_bucket(&mut buckets, now, segment, date_range);
        }
        buckets
    }

    /// Plans the merges that bring `candidates` down to `max_segment_count`
    /// segments.
    ///
    /// Equivalent to `TemporalMergePolicy.buildForcedMerges(List, int)`
    /// (`TemporalMergePolicy.java:929-951`). Each batch is sized to the
    /// reduction still needed, capped at the maximum number of inputs one merge
    /// may take.
    ///
    /// # Errors
    ///
    /// Propagates whatever building a [`OneMerge`] raises, as Java's
    /// `new OneMerge(List)` does.
    fn build_forced_merges(
        &self,
        candidates: &[SegmentCommitInfo],
        max_segment_count: usize,
    ) -> Result<Option<MergeSpecification>> {
        if candidates.len() < 2 {
            return Ok(None);
        }
        let mut spec: Option<MergeSpecification> = None;
        let mut remaining = candidates.len();
        let mut offset = 0usize;

        while remaining > max_segment_count && candidates.len() - offset >= 2 {
            let needed_reduction = remaining - max_segment_count;
            let mut merge_inputs = self.max_threshold.min(2.max(needed_reduction + 1));
            merge_inputs = merge_inputs.min(candidates.len() - offset);

            let batch = candidates[offset..offset + merge_inputs].to_vec();
            spec.get_or_insert_with(MergeSpecification::new)
                .add(OneMerge::new(batch)?);
            offset += merge_inputs;
            remaining -= merge_inputs - 1;
        }
        Ok(spec)
    }

    /// Plans one merge per full batch of `max_threshold` segments, in order,
    /// plus one for a trailing batch of at least two.
    ///
    /// Equivalent to `TemporalMergePolicy.buildSequentialMerges(List)`
    /// (`TemporalMergePolicy.java:953-977`).
    ///
    /// # Errors
    ///
    /// Propagates whatever building a [`OneMerge`] raises.
    fn build_sequential_merges(
        &self,
        candidates: &[SegmentCommitInfo],
    ) -> Result<Option<MergeSpecification>> {
        if candidates.len() < 2 {
            return Ok(None);
        }
        let mut spec: Option<MergeSpecification> = None;
        let mut batch: Vec<SegmentCommitInfo> = Vec::with_capacity(self.max_threshold);

        for info in candidates {
            batch.push(info.clone());
            if batch.len() == self.max_threshold {
                spec.get_or_insert_with(MergeSpecification::new)
                    .add(OneMerge::new(std::mem::take(&mut batch))?);
            }
        }
        if batch.len() > 1 {
            spec.get_or_insert_with(MergeSpecification::new)
                .add(OneMerge::new(batch)?);
        }
        Ok(spec)
    }

    /// Reads the newest and oldest value of the temporal field in one segment,
    /// straight from the segment's files through its codec.
    ///
    /// Equivalent to `TemporalMergePolicy.extractDateRangeFromSegment(SegmentCommitInfo)`
    /// (`TemporalMergePolicy.java:629-700`). The codec is used rather than a
    /// reader so that segments flushed but not yet committed are seen too.
    /// Returns `None` when the segment does not carry the field, carries it as
    /// something other than a point field — a legacy segment, or one written
    /// before a schema change — or has no point values for it.
    ///
    /// Java also logs a warning through `java.util.logging` for the non-point
    /// case; this port has no such logger, so the segment is skipped silently.
    ///
    /// # Errors
    ///
    /// Propagates whatever opening the compound file, the field infos or the
    /// points reader raises.
    fn extract_date_range_from_segment(
        &self,
        segment_info: &SegmentCommitInfo,
    ) -> Result<Option<SegmentDateRange>> {
        let si = &segment_info.info;
        let codec = si
            .codec()
            .ok_or_else(crate::error::LuceneError::null_pointer)?;
        let context = &*crate::store::READONCE_IO_CONTEXT;

        let mut compound_dir = if si.get_use_compound_file() {
            Some(Arc::<dyn crate::codecs::CompoundDirectory>::from(
                codec
                    .compound_format()
                    .get_compound_reader(&si.directory, si)?,
            ))
        } else {
            None
        };
        let range = IOUtils::try_block(|| {
            let reader_dir: Arc<dyn crate::store::Directory> = match compound_dir.as_ref() {
                Some(compound) => Arc::clone(compound) as Arc<dyn crate::store::Directory>,
                None => Arc::clone(&si.directory),
            };
            let field_infos =
                codec
                    .field_infos_format()
                    .read(reader_dir.as_ref(), si, "", context)?;
            // Validate that the temporal field exists and is a point field.
            let Some(field_info) = field_infos.field_info(&self.temporal_field) else {
                return Ok(None);
            };
            if field_info.point_dimension_count == 0 {
                return Ok(None);
            }

            // Read point values using the codec, in Java's
            // `try (PointsReader pointsReader = ...)` (`TemporalMergePolicy.java:695-731`).
            let read_state =
                crate::codecs::state::SegmentReadState::new(reader_dir, si, &field_infos, context);
            let mut points_reader = codec.points_format().fields_reader(&read_state)?;
            IOUtils::try_with_resource(
                points_reader.as_mut(),
                |points_reader| self.date_range_from_points(points_reader),
                |points_reader| points_reader.close(),
            )
        });
        // Close compound directory if we opened it (never close si.dir); as in
        // Java's `finally`, a failure to close replaces the outcome
        // (`TemporalMergePolicy.java:732-736`).
        if let Some(compound_dir) = compound_dir.take() {
            compound_dir.close()?;
        }
        range.map_err(Thrown::rethrow)
    }

    /// The body of `extractDateRangeFromSegment`'s `try (PointsReader ...)`
    /// block (`TemporalMergePolicy.java:698-730`).
    fn date_range_from_points(
        &self,
        points_reader: &dyn crate::codecs::PointsReader,
    ) -> crate::error::Result<Option<SegmentDateRange>> {
        let Some(point_values) = points_reader.get_values(&self.temporal_field)? else {
            return Ok(None);
        };
        let (Some(min_packed), Some(max_packed)) = (
            point_values.min_packed_value()?,
            point_values.max_packed_value()?,
        ) else {
            return Ok(None);
        };

        // Decode the packed values as longs: the schema is not available, so
        // the unit is inferred from their magnitude.
        let min_date = crate::document::LongPoint::decode_dimension(&min_packed, 0);
        let max_date = crate::document::LongPoint::decode_dimension(&max_packed, 0);
        // Convert to milliseconds based on the detected unit.
        let divisor = self.get_temporal_field_divisor(max_date);
        let (min_date_millis, max_date_millis) = if divisor < 0 {
            let multiplier = -divisor;
            (
                min_date.wrapping_mul(multiplier),
                max_date.wrapping_mul(multiplier),
            )
        } else {
            (min_date / divisor, max_date / divisor)
        };
        Ok(Some(SegmentDateRange {
            min_date: min_date_millis,
            max_date: max_date_millis,
        }))
    }

    /// Reads the date range of every segment that carries the temporal field.
    ///
    /// Equivalent to `TemporalMergePolicy.extractSegmentDateRanges(SegmentInfos)`
    /// (`TemporalMergePolicy.java:629-651`). A segment whose files cannot be
    /// read is skipped rather than failing the whole planning pass, as Java's
    /// `catch (IOException)` does; Java also logs the failure through
    /// `java.util.logging`, which this port does not have.
    ///
    /// The ranges are returned in `SegmentInfos` order; see
    /// [`group_segments_by_time_window`](Self::group_segments_by_time_window)
    /// for why that is one of the orders Java's `HashMap` may yield.
    fn extract_segment_date_ranges(
        &self,
        segments: &SegmentInfos,
    ) -> Vec<(SegmentCommitInfo, SegmentDateRange)> {
        let mut ranges = Vec::new();
        for segment_info in segments.iter() {
            if let Ok(Some(range)) = self.extract_date_range_from_segment(segment_info) {
                ranges.push((segment_info.clone(), range));
            }
        }
        ranges
    }

    /// Returns the date ranges to plan against: the overrides set through
    /// [`set_segment_date_range_overrides`](Self::set_segment_date_range_overrides)
    /// when there are any, otherwise the ones read from the segments' files.
    ///
    /// Equivalent to `TemporalMergePolicy.resolveSegmentDateRanges(SegmentInfos)`
    /// (`TemporalMergePolicy.java:980-984`). Java returns the override map
    /// itself; every caller only looks up the segments of `segments` in it, so
    /// this port returns those entries, in `SegmentInfos` order.
    fn resolve_segment_date_ranges(
        &self,
        segments: &SegmentInfos,
    ) -> Vec<(SegmentCommitInfo, SegmentDateRange)> {
        if let Some(overrides) = self.segment_date_range_overrides.as_ref() {
            return segments
                .iter()
                .filter_map(|info| {
                    overrides
                        .get(&info.info.name)
                        .map(|range| (info.clone(), *range))
                })
                .collect();
        }
        self.extract_segment_date_ranges(segments)
    }

    /// Turns the time-window buckets into a merge specification.
    ///
    /// Equivalent to `TemporalMergePolicy.findMergeCandidates(Map, Map)`
    /// (`TemporalMergePolicy.java:819-855`): every window with at least
    /// `min_threshold` segments contributes the merges
    /// `plan_window_merges` finds for it, the `-1`
    /// sentinel bucket — data older than `max_age_seconds` — is skipped, and a
    /// run that plans nothing returns `None` rather than an empty
    /// specification.
    ///
    /// # Errors
    ///
    /// Propagates whatever building a [`OneMerge`] raises.
    ///
    /// Package-private in Java; public here so the tests of the `index`
    /// package reach it (`TestTemporalMergePolicy`).
    pub fn find_merge_candidates(
        &self,
        buckets: BTreeMap<i64, Vec<SegmentCommitInfo>>,
        segment_date_ranges: &HashMap<String, SegmentDateRange>,
    ) -> Result<Option<MergeSpecification>> {
        let mut spec: Option<MergeSpecification> = None;
        for (window_start, segments_in_window) in buckets {
            // Skip old data bucket (-1 sentinel) - don't merge very old data.
            if window_start == -1 {
                continue;
            }
            if segments_in_window.len() < self.min_threshold {
                continue;
            }
            let merges_for_window =
                self.plan_window_merges(window_start, segments_in_window, segment_date_ranges)?;
            if merges_for_window.is_empty() {
                continue;
            }
            let spec = spec.get_or_insert_with(MergeSpecification::new);
            for merge_segments in merges_for_window {
                spec.add(OneMerge::new(merge_segments)?);
            }
        }
        Ok(spec)
    }

    /// Plans the merges of one window, enforcing the compaction ratio and the
    /// thresholds; segments are sorted by their newest timestamp so that recent
    /// data is merged first.
    ///
    /// Equivalent to `TemporalMergePolicy.planWindowMerges(long, List, Map)`
    /// (`TemporalMergePolicy.java:861-926`). `window_start` is unused, as in
    /// Java. The sort is stable, as Java's `List.sort` is.
    ///
    /// # Errors
    ///
    /// Propagates whatever reading a segment's `max_doc` raises.
    fn plan_window_merges(
        &self,
        _window_start: i64,
        segments_in_window: Vec<SegmentCommitInfo>,
        segment_date_ranges: &HashMap<String, SegmentDateRange>,
    ) -> Result<Vec<Vec<SegmentCommitInfo>>> {
        let max_date = |sci: &SegmentCommitInfo| {
            segment_date_ranges
                .get(&sci.info.name)
                .map(|range| range.max_date)
                .expect("INVARIANT: every bucketed segment was bucketed by its date range")
        };
        let mut ordered = segments_in_window;
        // `Comparator.comparingLong(maxDate).reversed()`.
        ordered.sort_by_key(|sci| std::cmp::Reverse(max_date(sci)));

        let mut planned: Vec<Vec<SegmentCommitInfo>> = Vec::new();
        let mut cursor = 0usize;

        while ordered.len() - cursor >= self.min_threshold {
            let mut total_docs = 0i64;
            let mut largest_docs = 0i64;
            let mut end = cursor;
            let mut emitted_merge = false;

            while end < ordered.len() && end - cursor < self.max_threshold {
                let doc_count = i64::from(ordered[end].info.max_doc()?);
                total_docs += doc_count;
                largest_docs = largest_docs.max(doc_count);
                end += 1;

                let candidate_size = end - cursor;
                if candidate_size < self.min_threshold {
                    continue;
                }
                let reached_max = candidate_size == self.max_threshold;
                let exhausted_segments = end == ordered.len();

                // In aggressive mode (ratio <= 1.0), merge when the window is
                // full or there is nothing left to add; in normal mode, when
                // the ratio is satisfied or the window is full.
                let emit = if self.compaction_ratio <= 1.0 {
                    reached_max || exhausted_segments
                } else {
                    let ratio_satisfied =
                        total_docs as f64 >= (largest_docs as f64 * self.compaction_ratio).ceil();
                    ratio_satisfied || reached_max
                };
                if emit {
                    planned.push(ordered[cursor..end].to_vec());
                    cursor = end;
                    emitted_merge = true;
                    break;
                }
            }

            if !emitted_merge {
                break;
            }
        }
        Ok(planned)
    }

    /// Returns whether the temporal field is unset: Java's
    /// `temporalField == null || temporalField.isBlank()`.
    fn temporal_field_is_blank(&self) -> bool {
        self.temporal_field.chars().all(is_java_whitespace)
    }
}

/// Indexes resolved date ranges by segment name, the identity this port's
/// `SegmentInfos` uses for a `SegmentCommitInfo`.
fn ranges_by_name(
    ranges: &[(SegmentCommitInfo, SegmentDateRange)],
) -> HashMap<String, SegmentDateRange> {
    ranges
        .iter()
        .map(|(info, range)| (info.info.name.clone(), *range))
        .collect()
}

impl MergePolicy for TemporalMergePolicy {
    /// Equivalent to `TemporalMergePolicy.findMerges(MergeTrigger, SegmentInfos, MergeContext)`
    /// (`TemporalMergePolicy.java:380-423`).
    fn find_merges(
        &self,
        _merge_trigger: MergeTrigger,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        if self.temporal_field_is_blank() || segment_infos.size() == 0 {
            // No date field configured, nothing to do.
            return Ok(None);
        }

        // Identify which segments are already being processed by the merge
        // scheduler, to avoid already-merging errors.
        let already_merging = merge_context.get_merging_segments();

        // Resolve date ranges for all segments.
        let all_ranges = self.resolve_segment_date_ranges(segment_infos);
        if all_ranges.is_empty() {
            return Ok(None);
        }
        let all_ranges = ranges_by_name(&all_ranges);

        // Group only segments that are NOT already merging into time windows.
        let mut window_buckets: BTreeMap<i64, Vec<SegmentCommitInfo>> = BTreeMap::new();
        let now = now_millis();
        for info in segment_infos.iter() {
            // Skip segments that are already being merged.
            if already_merging.contains(&info.info.name) {
                continue;
            }
            if let Some(range) = all_ranges.get(&info.info.name) {
                self.assign_to_bucket(&mut window_buckets, now, info, range);
            }
        }
        if window_buckets.is_empty() {
            return Ok(None);
        }

        // Find merge candidates within time windows (only considering
        // available segments).
        self.find_merge_candidates(window_buckets, &all_ranges)
    }

    /// Equivalent to `TemporalMergePolicy.findForcedMerges(SegmentInfos, int, Map, MergeContext)`
    /// (`TemporalMergePolicy.java:427-525`). The segments to merge are keyed by
    /// segment name, the identity this port's `SegmentInfos` uses.
    fn find_forced_merges(
        &self,
        segment_infos: &SegmentInfos,
        max_segment_count: i32,
        segments_to_merge: &HashMap<String, bool>,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        if max_segment_count < 1 {
            return Err(crate::error::LuceneError::illegal_argument(
                "maxSegmentCount must be >= 1".to_string(),
            ));
        }

        let segment_date_ranges = self.resolve_segment_date_ranges(segment_infos);
        if segment_date_ranges.is_empty() {
            return Ok(None);
        }
        let segment_date_ranges = ranges_by_name(&segment_date_ranges);

        let merge_all = segments_to_merge.is_empty();
        let merging = merge_context.get_merging_segments();
        let mut eligible_ranges: Vec<(SegmentCommitInfo, SegmentDateRange)> = Vec::new();
        let mut force_merge_running = false;

        for info in segment_infos.iter() {
            let include = merge_all || segments_to_merge.contains_key(&info.info.name);
            if include {
                if merging.contains(&info.info.name) {
                    force_merge_running = true;
                    break;
                }
                if let Some(range) = segment_date_ranges.get(&info.info.name) {
                    eligible_ranges.push((info.clone(), *range));
                }
            }
        }

        if force_merge_running {
            return Ok(None);
        }
        if eligible_ranges.is_empty() {
            return Ok(None);
        }

        let window_buckets = self.group_segments_by_time_window(&eligible_ranges);
        let window_count = window_buckets.len();
        if window_count == 0 {
            return Ok(None);
        }

        // Calculate target segments per window based on max_segment_count.
        // IMPORTANT: we NEVER merge across time buckets, even in forceMerge. If
        // max_segment_count < window_count, we end up with more segments than
        // requested.
        let eligible_windows = window_buckets.len();
        let mut segments_per_window = 1.max(max_segment_count as usize / eligible_windows);
        // Cap at max_threshold to ensure we still merge aggressively even with
        // few windows: without this cap, a single window with 27 segments and
        // max_segment_count = 32 would schedule no merges.
        segments_per_window = segments_per_window.min(self.max_threshold);

        let mut spec: Option<MergeSpecification> = None;
        for (window_start, bucket_segments) in window_buckets {
            // Skip old data bucket (-1 sentinel) - don't merge very old data.
            if window_start == -1 {
                continue;
            }
            if bucket_segments.len() < 2 {
                continue;
            }
            let Some(bucket_spec) =
                self.build_forced_merges(&bucket_segments, segments_per_window)?
            else {
                continue;
            };
            let spec = spec.get_or_insert_with(MergeSpecification::new);
            for merge in bucket_spec.merges {
                spec.add(merge);
            }
        }
        Ok(spec)
    }

    /// Equivalent to `TemporalMergePolicy.findForcedDeletesMerges(SegmentInfos, MergeContext)`
    /// (`TemporalMergePolicy.java:527-582`). Java first returns `null` for a
    /// `null` context; a Rust reference is never null.
    fn find_forced_deletes_merges(
        &self,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        let segment_date_ranges = self.resolve_segment_date_ranges(segment_infos);
        if segment_date_ranges.is_empty() {
            return Ok(None);
        }
        let segment_date_ranges = ranges_by_name(&segment_date_ranges);

        let merging = merge_context.get_merging_segments();
        let mut candidate_ranges: Vec<(SegmentCommitInfo, SegmentDateRange)> = Vec::new();
        let mut delete_ratios: HashMap<String, f64> = HashMap::new();

        for info in segment_infos.iter() {
            if merging.contains(&info.info.name) {
                continue;
            }
            let del_count = merge_context.num_deletes_to_merge(info)?;
            if del_count <= 0 {
                continue;
            }
            let max_doc = 1.max(info.info.max_doc()?);
            let pct_deletes = (100.0 * f64::from(del_count)) / f64::from(max_doc);
            if pct_deletes > self.force_merge_deletes_pct_allowed {
                if let Some(range) = segment_date_ranges.get(&info.info.name) {
                    candidate_ranges.push((info.clone(), *range));
                    delete_ratios.insert(info.info.name.clone(), pct_deletes);
                }
            }
        }

        if candidate_ranges.is_empty() {
            return Ok(None);
        }

        let window_buckets = self.group_segments_by_time_window(&candidate_ranges);
        let mut spec: Option<MergeSpecification> = None;
        for (_, mut bucket_segments) in window_buckets {
            if bucket_segments.len() < 2 {
                continue;
            }
            // Most deletions first, by `Double.compare`; both sorts are stable.
            let ratio =
                |sci: &SegmentCommitInfo| delete_ratios.get(&sci.info.name).copied().unwrap_or(0.0);
            bucket_segments.sort_by(|a, b| crate::util::java_double_compare(ratio(b), ratio(a)));
            let Some(bucket_spec) = self.build_sequential_merges(&bucket_segments)? else {
                continue;
            };
            let spec = spec.get_or_insert_with(MergeSpecification::new);
            for merge in bucket_spec.merges {
                spec.add(merge);
            }
        }
        Ok(spec)
    }
}

/// Supplies the retention query afresh on each use.
///
/// Equivalent to the `Supplier<Query>` a
/// [`SoftDeletesRetentionMergePolicy`] is constructed with, which Lucene calls
/// again for every reader so that a time-based retention window moves.
pub type RetentionQuerySupplier = Arc<dyn Fn() -> Arc<dyn crate::search::Query> + Send + Sync>;

/// A policy that keeps soft-deleted documents a retention query still matches.
///
/// Equivalent to `org.apache.lucene.index.SoftDeletesRetentionMergePolicy`.
/// It wraps every merge so that, as each input reader is merged, the documents
/// that carry a value in the soft-deletes field **and** match the retention
/// query are marked live again; that is how a retention window keeps modified
/// documents visible until it moves past them.
pub struct SoftDeletesRetentionMergePolicy {
    field: String,
    retention_query_supplier: RetentionQuerySupplier,
    inner: Arc<dyn MergePolicy>,
}

impl std::fmt::Debug for SoftDeletesRetentionMergePolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SoftDeletesRetentionMergePolicy")
            .field("field", &self.field)
            .finish_non_exhaustive()
    }
}

impl SoftDeletesRetentionMergePolicy {
    /// Creates the policy over `field`, delegating selection to `inner`.
    ///
    /// Equivalent to
    /// `SoftDeletesRetentionMergePolicy(String, Supplier<Query>, MergePolicy)`.
    pub fn new(
        field: impl Into<String>,
        retention_query_supplier: RetentionQuerySupplier,
        inner: Arc<dyn MergePolicy>,
    ) -> Self {
        Self {
            field: field.into(),
            retention_query_supplier,
            inner,
        }
    }

    /// Returns the soft-deletes field.
    pub fn field(&self) -> &str {
        &self.field
    }

    /// Wraps `merge` so that every reader it merges passes through
    /// [`apply_retention_query`](Self::apply_retention_query).
    ///
    /// Equivalent to the `OneMerge` subclass Java's constructor installs
    /// through `OneMergeWrappingMergePolicy`: `wrapForMerge` first applies the
    /// wrapped merge's own wrapper, and then, if the reader has any deletions
    /// at all, the retention query.
    ///
    /// The result is a new merge of the same segments, as Java's
    /// `new MergePolicy.OneMerge(toWrap.segments)` is: apart from its reader
    /// wrapper, nothing the wrapped merge overrides (its `reorder`, say) is
    /// carried over.
    fn wrap_merge(&self, to_wrap: &OneMerge) -> Result<OneMerge> {
        let field = self.field.clone();
        let supplier = Arc::clone(&self.retention_query_supplier);
        let inner_wrap = to_wrap.wrap_for_merge.clone();
        let mut merge = OneMerge::new(to_wrap.segments.clone())?;
        merge.set_wrap_for_merge(Arc::new(move |reader: Arc<dyn CodecReader>| {
            // The deletions of the reader itself decide, not those of the view
            // the wrapped merge makes of it
            // (`SoftDeletesRetentionMergePolicy.java:59-65`).
            let has_deletes = reader.get_live_docs().is_some();
            let wrapped = match &inner_wrap {
                Some(wrap) => wrap(reader)?,
                None => reader,
            };
            // No deletes - just keep going.
            if !has_deletes {
                return Ok(wrapped);
            }
            SoftDeletesRetentionMergePolicy::apply_retention_query(&field, supplier(), wrapped)
        }));
        Ok(merge)
    }

    fn wrap_spec(&self, spec: Option<MergeSpecification>) -> Result<Option<MergeSpecification>> {
        let Some(spec) = spec else {
            return Ok(None);
        };
        let mut wrapped = MergeSpecification::new();
        for merge in &spec.merges {
            wrapped.add(self.wrap_merge(merge)?);
        }
        Ok(Some(wrapped))
    }

    /// Marks live again every soft-deleted document of `reader` that has a value
    /// in `soft_delete_field` and matches `retention_query`.
    ///
    /// Equivalent to the package-private
    /// `org.apache.lucene.index.SoftDeletesRetentionMergePolicy#applyRetentionQuery`,
    /// which Lucene leaves package-private so its tests can drive it directly.
    /// The search runs over a view of the segment whose live documents are
    /// exactly the *deleted* ones, so only documents that are currently deleted
    /// can be brought back.
    ///
    /// # Errors
    ///
    /// Propagates whatever building or running the retention scorer raises.
    pub fn apply_retention_query(
        soft_delete_field: &str,
        retention_query: Arc<dyn crate::search::Query>,
        reader: Arc<dyn CodecReader>,
    ) -> Result<Arc<dyn CodecReader>> {
        // No deletes - just keep going.
        let Some(live_docs) = reader.get_live_docs() else {
            return Ok(reader);
        };
        let live_docs: Arc<dyn Bits> = Arc::from(live_docs);
        let max_doc = reader.max_doc();
        let num_docs = reader.num_docs();

        let deleted_only: Arc<dyn Bits> = Arc::new(InvertedBits {
            inner: Arc::clone(&live_docs),
        });
        let wrapped_reader = Arc::new(
            crate::index::filter_reader::FilterCodecReader::wrap_live_docs(
                Arc::clone(&reader),
                Some(deleted_only),
                max_doc - num_docs,
            ),
        );

        let mut builder = crate::search::boolean_query::Builder::new();
        builder.add(
            Arc::new(crate::search::field_exists_query::FieldExistsQuery::new(
                soft_delete_field,
            )),
            crate::search::boolean_clause::Occur::FILTER,
        )?;
        builder.add(
            retention_query,
            crate::search::boolean_clause::Occur::FILTER,
        )?;
        let query: Arc<dyn crate::search::Query> = Arc::new(builder.build());

        let Some(mut scorer) = Self::get_scorer(query, wrapped_reader)? else {
            return Ok(reader);
        };

        let mut clone_live_docs = crate::util::FixedBitSet::copy_of(live_docs.as_ref());
        let mut num_extra_live_docs = 0i32;
        let iterator = scorer.iterator();
        loop {
            let doc = iterator.next_doc()?;
            if doc == crate::search::NO_MORE_DOCS {
                break;
            }
            if !clone_live_docs.get_and_set(doc as usize) {
                // If we bring one back to live we need to account for it.
                num_extra_live_docs += 1;
            }
        }
        debug_assert!(
            num_docs + num_extra_live_docs <= max_doc,
            "numDocs: {num_docs} numExtraLiveDocs: {num_extra_live_docs} maxDoc: {max_doc}"
        );
        Ok(Arc::new(
            crate::index::filter_reader::FilterCodecReader::wrap_live_docs(
                reader,
                Some(Arc::new(clone_live_docs) as Arc<dyn Bits>),
                num_docs + num_extra_live_docs,
            ),
        ))
    }

    /// Builds an unscored, uncached scorer for `query` over the single leaf
    /// `reader`.
    ///
    /// Equivalent to the private static
    /// `org.apache.lucene.index.SoftDeletesRetentionMergePolicy#getScorer`.
    /// The searcher's query cache is disabled, because the reader is a
    /// throwaway view whose live documents were altered.
    ///
    /// Java takes a `CodecReader`; this port takes the concrete reader type,
    /// because Rust cannot widen an `Arc<dyn CodecReader>` into the
    /// `Arc<dyn IndexReader>` an `IndexSearcher` needs — the two traits are
    /// related by a blanket impl, not by inheritance. Every Lucene call site
    /// passes a `FilterCodecReader.wrapLiveDocs` result, which is concrete.
    ///
    /// # Errors
    ///
    /// Propagates whatever rewriting the query or building the weight raises.
    fn get_scorer<R: CodecReader>(
        query: Arc<dyn crate::search::Query>,
        reader: Arc<R>,
    ) -> Result<Option<Box<dyn crate::search::Scorer>>> {
        let index_reader: Arc<dyn crate::index::IndexReader> = Arc::clone(&reader) as _;
        let mut searcher = crate::search::IndexSearcher::new(Arc::clone(&index_reader))?;
        searcher.set_query_cache(None);
        let rewritten = searcher.rewrite(query)?;
        let weight = searcher.create_weight(
            rewritten,
            crate::search::score_mode::ScoreMode::COMPLETE_NO_SCORES,
            1.0,
        )?;
        // `reader.getContext()`: the leaf reader's own context, the very one
        // `new IndexSearcher(reader)` holds as its only leaf.
        let context = searcher
            .get_leaf_contexts()
            .first()
            .cloned()
            .expect("INVARIANT: a searcher over a leaf reader has that leaf");
        weight.scorer(&context)
    }
}

/// The complement of another [`Bits`].
///
/// Equivalent to the anonymous `Bits` that
/// `SoftDeletesRetentionMergePolicy.applyRetentionQuery` builds so that the
/// retention search only visits the segment's *deleted* documents.
#[derive(Debug)]
struct InvertedBits {
    inner: Arc<dyn Bits>,
}

impl Bits for InvertedBits {
    fn get(&self, index: usize) -> bool {
        !self.inner.get(index)
    }

    /// Forwards to the wrapped bits' `try_get`, so that an error they raise
    /// (`ExitableDirectoryReader.java:370-398`, whose `get` throws through
    /// every wrapper that delegates to it) is not swallowed here.
    fn try_get(&self, index: usize) -> Result<bool> {
        self.inner.try_get(index).map(|bit| !bit)
    }

    fn length(&self) -> usize {
        self.inner.length()
    }
}

impl MergePolicy for SoftDeletesRetentionMergePolicy {
    fn find_merges(
        &self,
        merge_trigger: MergeTrigger,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        self.wrap_spec(
            self.inner
                .find_merges(merge_trigger, segment_infos, merge_context)?,
        )
    }

    /// Inherited from `FilterMergePolicy.findMerges(CodecReader...)`
    /// (`FilterMergePolicy.java:50-53`), which `SoftDeletesRetentionMergePolicy` does not
    /// override: `in.findMerges(readers)`, unwrapped.
    fn find_merges_for_readers(
        &self,
        readers: &[Arc<dyn CodecReader>],
    ) -> Result<Option<MergeSpecification>> {
        self.inner.find_merges_for_readers(readers)
    }

    fn find_forced_merges(
        &self,
        segment_infos: &SegmentInfos,
        max_num_segments: i32,
        segments_to_merge: &HashMap<String, bool>,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        self.wrap_spec(self.inner.find_forced_merges(
            segment_infos,
            max_num_segments,
            segments_to_merge,
            merge_context,
        )?)
    }

    fn find_forced_deletes_merges(
        &self,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        self.wrap_spec(
            self.inner
                .find_forced_deletes_merges(segment_infos, merge_context)?,
        )
    }

    fn find_full_flush_merges(
        &self,
        merge_trigger: MergeTrigger,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        self.wrap_spec(self.inner.find_full_flush_merges(
            merge_trigger,
            segment_infos,
            merge_context,
        )?)
    }

    fn get_no_cfs_ratio(&self) -> f64 {
        self.inner.get_no_cfs_ratio()
    }

    fn get_max_cfs_segment_size(&self) -> i64 {
        self.inner.get_max_cfs_segment_size()
    }

    fn get_max_cfs_segment_size_mb(&self) -> f64 {
        self.inner.get_max_cfs_segment_size_mb()
    }

    fn set_no_cfs_ratio(&self, no_cfs_ratio: f64) -> Result<()> {
        self.inner.set_no_cfs_ratio(no_cfs_ratio)
    }

    fn set_max_cfs_segment_size_mb(&self, v: f64) -> Result<()> {
        self.inner.set_max_cfs_segment_size_mb(v)
    }

    /// Equivalent to `SoftDeletesRetentionMergePolicy.keepFullyDeletedSegment(
    /// IOSupplier<CodecReader>)` (`SoftDeletesRetentionMergePolicy.java:79-94`):
    /// a fully deleted segment is kept when the retention query still matches
    /// one of its documents. A single hit is enough, so the soft-deletes field
    /// is not consulted: the search runs over a view with no deletions at all.
    fn keep_fully_deleted_segment(
        &self,
        reader_supplier: &mut CodecReaderSupplier<'_>,
    ) -> Result<bool> {
        let reader = reader_supplier()?;
        let max_doc = reader.max_doc();
        // We only need a single hit to keep it; no need for soft deletes to be
        // checked.
        let unfiltered = Arc::new(
            crate::index::filter_reader::FilterCodecReader::wrap_live_docs(reader, None, max_doc),
        );
        if let Some(mut scorer) = Self::get_scorer((self.retention_query_supplier)(), unfiltered)? {
            let at_least_one_hit = scorer.iterator().next_doc()? != crate::search::NO_MORE_DOCS;
            return Ok(at_least_one_hit);
        }
        self.inner.keep_fully_deleted_segment(reader_supplier)
    }

    fn num_deletes_to_merge_default(&self, info: &SegmentCommitInfo, del_count: i32) -> i32 {
        self.inner.num_deletes_to_merge_default(info, del_count)
    }

    /// Equivalent to `SoftDeletesRetentionMergePolicy.numDeletesToMerge(
    /// SegmentCommitInfo, int, IOSupplier<CodecReader>)`: the soft-deleted
    /// documents the retention query still matches are not reclaimed.
    fn num_deletes_to_merge_with_reader(
        &self,
        info: &SegmentCommitInfo,
        del_count: i32,
        reader_supplier: &mut dyn FnMut()
            -> Result<Arc<dyn crate::index::codec_reader::CodecReader>>,
    ) -> Result<i32> {
        // `super.numDeletesToMerge(info, delCount, readerSupplier)`
        // (`SoftDeletesRetentionMergePolicy.java:157`): the wrapped policy's own
        // reader-aware answer.
        let num_deletes_to_merge =
            self.inner
                .num_deletes_to_merge_with_reader(info, del_count, reader_supplier)?;
        if num_deletes_to_merge != 0 && info.get_soft_del_count() > 0 {
            return self.num_deletes_to_merge_for(info, num_deletes_to_merge, reader_supplier()?);
        }
        debug_assert!(
            num_deletes_to_merge >= 0,
            "numDeletesToMerge: {num_deletes_to_merge}"
        );
        debug_assert!(
            num_deletes_to_merge <= info.info.max_doc()?,
            "numDeletesToMerge: {num_deletes_to_merge} maxDoc:{}",
            info.info.max_doc()?
        );
        Ok(num_deletes_to_merge)
    }

    // `SoftDeletesRetentionMergePolicy` extends `OneMergeWrappingMergePolicy`,
    // a `FilterMergePolicy`, so the methods it does not override forward to
    // the wrapped policy.
    fn use_compound_file(
        &self,
        infos: &SegmentInfos,
        merged_info: &SegmentCommitInfo,
        merge_context: &dyn MergeContext,
    ) -> Result<bool> {
        self.inner
            .use_compound_file(infos, merged_info, merge_context)
    }

    fn size(&self, info: &SegmentCommitInfo, merge_context: &dyn MergeContext) -> Result<i64> {
        self.inner.size(info, merge_context)
    }

    fn max_full_flush_merge_size(&self) -> i64 {
        self.inner.max_full_flush_merge_size()
    }
}

impl SoftDeletesRetentionMergePolicy {
    /// The body of `SoftDeletesRetentionMergePolicy.numDeletesToMerge` once the
    /// wrapped policy answered `num_deletes_to_merge` and the segment has soft
    /// deletes (`SoftDeletesRetentionMergePolicy.java:158-180`): the
    /// soft-deleted documents the retention query still matches are not
    /// reclaimed.
    ///
    /// # Errors
    ///
    /// Propagates whatever building or running the retention scorer raises.
    fn num_deletes_to_merge_for(
        &self,
        info: &SegmentCommitInfo,
        num_deletes_to_merge: i32,
        reader: Arc<dyn CodecReader>,
    ) -> Result<i32> {
        {
            if let Some(live_docs) = reader.get_live_docs() {
                let mut builder = crate::search::boolean_query::Builder::new();
                builder.add(
                    Arc::new(crate::search::field_exists_query::FieldExistsQuery::new(
                        &self.field,
                    )),
                    crate::search::boolean_clause::Occur::FILTER,
                )?;
                builder.add(
                    (self.retention_query_supplier)(),
                    crate::search::boolean_clause::Occur::FILTER,
                )?;
                let query: Arc<dyn crate::search::Query> = Arc::new(builder.build());
                let max_doc = reader.max_doc();
                let num_deleted = max_doc - reader.num_docs();
                let unfiltered = Arc::new(
                    crate::index::filter_reader::FilterCodecReader::wrap_live_docs(
                        Arc::clone(&reader),
                        None,
                        max_doc,
                    ),
                );
                if let Some(mut scorer) = Self::get_scorer(query, unfiltered)? {
                    let mut num_deleted_docs = num_deleted;
                    let iterator = scorer.iterator();
                    loop {
                        let doc = iterator.next_doc()?;
                        if doc == crate::search::NO_MORE_DOCS {
                            break;
                        }
                        if !live_docs.get(doc as usize) {
                            num_deleted_docs -= 1;
                        }
                    }
                    return Ok(num_deleted_docs);
                }
            }
        }
        debug_assert!(
            num_deletes_to_merge >= 0,
            "numDeletesToMerge: {num_deletes_to_merge}"
        );
        debug_assert!(
            num_deletes_to_merge <= info.info.max_doc()?,
            "numDeletesToMerge: {num_deletes_to_merge} maxDoc:{}",
            info.info.max_doc()?
        );
        Ok(num_deletes_to_merge)
    }
}

/// Returns the current time in milliseconds since the Unix epoch.
///
/// Equivalent to `System.currentTimeMillis()`, which `TemporalMergePolicy`
/// reads to decide which time window a segment belongs to.
fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod merge_policy_setting_tests {
    use super::*;

    /// `NoMergePolicy` answers `instanceof NoMergePolicy` through `as_any`.
    #[test]
    fn no_merge_policy_is_an_instance_of_itself() {
        let policy: Arc<dyn MergePolicy> = NoMergePolicy::instance();
        assert!(policy.as_any().is_some_and(|any| any.is::<NoMergePolicy>()));
    }

    // Every expected value below was measured by running the getters of the real
    // `lucene-core-10.5.0.jar` (see the task record for the harness), not derived
    // from this port's own arithmetic.

    #[test]
    fn tiered_defaults_match_lucene() {
        let p = TieredMergePolicy::new();
        assert_eq!(p.get_max_merge_at_once(), 10);
        assert_eq!(p.get_max_merged_segment_mb(), 5120.0);
        assert_eq!(p.get_floor_segment_mb(), 16.0);
        assert_eq!(p.get_segments_per_tier(), 8.0);
        assert_eq!(p.get_deletes_pct_allowed(), 20.0);
        assert_eq!(p.get_force_merge_deletes_pct_allowed(), 10.0);
        assert_eq!(p.get_target_search_concurrency(), 1);
    }

    #[test]
    fn tiered_getters_read_back_what_the_setters_stored() {
        let mut p = TieredMergePolicy::new();
        p.set_max_merge_at_once(3).unwrap();
        p.set_max_merged_segment_mb(7.5).unwrap();
        p.set_floor_segment_mb(0.5).unwrap();
        p.set_segments_per_tier(4.0).unwrap();
        p.set_deletes_pct_allowed(33.0).unwrap();
        p.set_force_merge_deletes_pct_allowed(25.0).unwrap();
        p.set_target_search_concurrency(6).unwrap();
        assert_eq!(p.get_max_merge_at_once(), 3);
        assert_eq!(p.get_max_merged_segment_mb(), 7.5);
        assert_eq!(p.get_floor_segment_mb(), 0.5);
        assert_eq!(p.get_segments_per_tier(), 4.0);
        assert_eq!(p.get_deletes_pct_allowed(), 33.0);
        assert_eq!(p.get_force_merge_deletes_pct_allowed(), 25.0);
        assert_eq!(p.get_target_search_concurrency(), 6);
    }

    /// Regression for a divergence this port carried: `set_floor_segment_mb`
    /// clamped the stored byte count to a minimum of 1, a bound Lucene does not
    /// have. `TieredMergePolicy.setFloorSegmentMB(1.0 / (1024 * 1024 * 2))` in
    /// `lucene-core-10.5.0.jar` truncates to 0 bytes, so `getFloorSegmentMB()`
    /// reads back `0.0`; with the clamp this port read back 9.5367431640625e-7.
    #[test]
    fn floor_segment_mb_below_one_byte_truncates_to_zero_like_lucene() {
        let p = TieredMergePolicy::new();
        p.set_floor_segment_mb(1.0 / (1024.0 * 1024.0 * 2.0))
            .unwrap();
        assert_eq!(p.get_floor_segment_mb(), 0.0);
    }

    /// Regression for a divergence this port carried: `set_deletes_pct_allowed`
    /// required `v >= 5.0`, while Lucene 10.6.1 requires only `v > 0`
    /// (`TieredMergePolicy.java:177-184`). The jar accepts 1.0 and reads it
    /// back; this port rejected it.
    #[test]
    fn deletes_pct_allowed_accepts_everything_above_zero() {
        let p = TieredMergePolicy::new();
        p.set_deletes_pct_allowed(1.0).unwrap();
        assert_eq!(p.get_deletes_pct_allowed(), 1.0);
        let err = p.set_deletes_pct_allowed(0.0).unwrap_err().to_string();
        assert!(
            err.contains("indexPctDeletedTarget must be > 0 and <= 50 (got 0.0)"),
            "{err}"
        );
        assert!(p.set_deletes_pct_allowed(50.0).is_ok());
        assert!(p.set_deletes_pct_allowed(50.1).is_err());
    }

    #[test]
    fn force_merge_deletes_pct_allowed_bounds_match_lucene() {
        let p = TieredMergePolicy::new();
        assert!(p.set_force_merge_deletes_pct_allowed(0.0).is_ok());
        assert!(p.set_force_merge_deletes_pct_allowed(100.0).is_ok());
        let err = p
            .set_force_merge_deletes_pct_allowed(101.0)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(
                "forceMergeDeletesPctAllowed must be between 0.0 and 100.0 inclusive (got 101.0)"
            ),
            "{err}"
        );
        assert!(p.set_force_merge_deletes_pct_allowed(-0.1).is_err());
    }

    #[test]
    fn log_merge_policy_defaults_match_lucene() {
        let p = LogMergePolicy::by_byte_size();
        assert_eq!(p.get_max_merge_docs(), i32::MAX);
        assert!(p.get_calibrate_size_by_deletes());
        assert_eq!(p.get_target_search_concurrency(), 1);
        assert_eq!(p.get_merge_factor(), 10);
        assert_eq!(p.get_min_merge_mb(), 16.0);
        assert_eq!(p.get_max_merge_mb(), 2048.0);

        let d = LogMergePolicy::by_doc_count();
        assert_eq!(d.get_min_merge_docs(), 1000);
        assert_eq!(d.get_max_merge_docs(), i32::MAX);
    }

    #[test]
    fn log_merge_policy_getters_read_back_what_the_setters_stored() {
        let mut p = LogMergePolicy::by_byte_size();
        p.set_max_merge_docs(1_234);
        p.set_calibrate_size_by_deletes(false);
        p.set_target_search_concurrency(4).unwrap();
        assert_eq!(p.get_max_merge_docs(), 1_234);
        assert!(!p.get_calibrate_size_by_deletes());
        assert_eq!(p.get_target_search_concurrency(), 4);
        let err = p.set_target_search_concurrency(0).unwrap_err().to_string();
        assert!(
            err.contains("targetSearchConcurrency must be >= 1 (got 0)"),
            "{err}"
        );
    }

    #[test]
    fn temporal_defaults_match_lucene() {
        let p = TemporalMergePolicy::new();
        assert_eq!(p.get_temporal_field(), "");
        assert_eq!(p.get_base_time_in_seconds(), 3600);
        assert_eq!(p.get_min_threshold(), 4);
        assert_eq!(p.get_max_threshold(), 8);
        assert_eq!(p.get_compaction_ratio(), 1.2);
        assert_eq!(p.get_max_age_seconds(), i64::MAX);
        assert!(p.get_use_exponential_buckets());
        assert_eq!(p.get_force_merge_deletes_pct_allowed(), 10.0);
        assert_eq!(p.get_max_window_size_seconds(), 31_536_000);
    }

    #[test]
    fn temporal_getters_read_back_what_the_setters_stored() {
        let mut p = TemporalMergePolicy::new();
        p.set_temporal_field("timestamp").unwrap();
        p.set_base_time_in_seconds(60).unwrap();
        p.set_max_threshold(16).unwrap();
        p.set_min_threshold(3).unwrap();
        p.set_compaction_ratio(2.5).unwrap();
        p.set_max_age_seconds(86_400).unwrap();
        assert_eq!(p.get_temporal_field(), "timestamp");
        assert_eq!(p.get_base_time_in_seconds(), 60);
        assert_eq!(p.get_min_threshold(), 3);
        assert_eq!(p.get_max_threshold(), 16);
        assert_eq!(p.get_compaction_ratio(), 2.5);
        assert_eq!(p.get_max_age_seconds(), 86_400);
    }

    /// `TemporalMergePolicy.java:128-365`: every setter rejects what Java's
    /// rejects, with Java's message, and leaves the old value in place.
    #[test]
    fn temporal_setters_reject_what_java_rejects() {
        fn message(result: Result<&mut TemporalMergePolicy>) -> String {
            match result {
                Err(ref __lerr)
                    if let crate::error::LuceneErrorKind::IllegalArgument { message, .. } =
                        &__lerr.kind =>
                {
                    message.clone()
                }
                other => panic!(
                    "expected IllegalArgumentException, got {:?}",
                    other.map(|_| ())
                ),
            }
        }
        let mut p = TemporalMergePolicy::new();
        for blank in [
            "",
            " ",
            "\t\n\u{000B}\u{000C}\r",
            "\u{001C}\u{001D}\u{001E}\u{001F}",
            "\u{2028}\u{3000}",
        ] {
            assert_eq!(
                message(p.set_temporal_field(blank)),
                "temporalField cannot be blank",
                "{blank:?}"
            );
        }
        // Not blank to Java although Rust's `char::is_whitespace` says white
        // space: the no-break spaces and NEL.
        assert!(p.temporal_field_is_blank(), "the default field is blank");
        for not_blank in ["\u{00A0}", "\u{2007}", "\u{202F}", "\u{0085}"] {
            p.set_temporal_field(not_blank).unwrap();
            assert_eq!(p.get_temporal_field(), not_blank);
            // The policy is active: `findMerges` does not treat it as unset.
            assert!(!p.temporal_field_is_blank(), "{not_blank:?}");
        }
        assert_eq!(
            message(p.set_min_threshold(1)),
            "minThreshold must be at least 2"
        );
        assert_eq!(
            message(p.set_min_threshold(9)),
            "minThreshold cannot exceed maxThreshold (8)"
        );
        assert_eq!(p.get_min_threshold(), 4);
        p.set_min_threshold(8).unwrap();
        assert_eq!(
            message(p.set_max_threshold(7)),
            "maxThreshold must be >= minThreshold (8)"
        );
        assert_eq!(
            message(p.set_compaction_ratio(0.99)),
            "compactionRatio must be >= 1.0"
        );
        p.set_compaction_ratio(1.0).unwrap();
        assert_eq!(
            message(p.set_max_age_seconds(0)),
            "maxAgeSeconds must be positive"
        );
        assert_eq!(
            message(p.set_max_age_seconds(-1)),
            "maxAgeSeconds must be positive"
        );
        assert_eq!(p.get_max_age_seconds(), i64::MAX);
        assert_eq!(
            message(p.set_base_time_in_seconds(0)),
            "baseTimeSeconds must be positive"
        );
    }
}

// -----------------------------------------------------------------------------
// Object contracts: the `toString()` bodies of the merge policies
// -----------------------------------------------------------------------------

impl std::fmt::Display for NoMergePolicy {
    /// Port of `NoMergePolicy.toString()`, which is the bare class name with no
    /// parentheses and no fields.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NoMergePolicy")
    }
}

impl std::fmt::Display for FilterMergePolicy {
    /// Port of `FilterMergePolicy.toString()`, which is
    /// `getClass().getSimpleName() + "(" + in + ")"`.
    ///
    /// Java's `getSimpleName()` is the *runtime* class, so a subclass of
    /// `FilterMergePolicy` names itself; this port has no subclasses of it, so
    /// the name is fixed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FilterMergePolicy({})", self.inner)
    }
}

impl std::fmt::Display for LogMergePolicy {
    /// Port of `LogMergePolicy.toString()`.
    ///
    /// Java's `getClass().getSimpleName()` resolves to the concrete subclass,
    /// `LogByteSizeMergePolicy` or `LogDocMergePolicy`. This port models the
    /// subclass as the policy's [`LogMergeSize`], so the name is taken from
    /// [`LogMergeSize::simple_name`].
    ///
    /// `maxCFSSegmentSizeMB` and `noCFSRatio` are Java `double`s, rendered by
    /// `Double.toString`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::util::java_fmt::double_to_string;
        let simple_name = self.size.simple_name();
        write!(
            f,
            "[{simple_name}: minMergeSize={}, mergeFactor={}, maxMergeSize={}, \
             maxMergeSizeForForcedMerge={}, calibrateSizeByDeletes={}, maxMergeDocs={}, \
             maxCFSSegmentSizeMB={}, noCFSRatio={}]",
            self.min_merge_size,
            self.merge_factor.get(),
            self.max_merge_size.get(),
            self.max_merge_size_for_forced_merge,
            self.calibrate_size_by_deletes.get(),
            self.max_merge_docs.get(),
            double_to_string(self.cfs.get_max_cfs_segment_size_mb()),
            double_to_string(self.cfs.get_no_cfs_ratio()),
        )
    }
}

impl std::fmt::Display for TieredMergePolicy {
    /// Port of `TieredMergePolicy.toString()`.
    ///
    /// Note the missing `]`: Java opens with `"[" + getClass().getSimpleName() +
    /// ": "` and never closes the bracket, and this port reproduces the string
    /// as Lucene emits it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::util::java_fmt::double_to_string;
        write!(
            f,
            "[TieredMergePolicy: maxMergeAtOnce={}, maxMergedSegmentMB={}, floorSegmentMB={}, \
             forceMergeDeletesPctAllowed={}, segmentsPerTier={}, maxCFSSegmentSizeMB={}, \
             noCFSRatio={}, deletesPctAllowed={}, targetSearchConcurrency={}",
            self.max_merge_at_once.get(),
            double_to_string(self.max_merged_segment_bytes.get() as f64 / 1024. / 1024.),
            double_to_string(self.floor_segment_bytes.get() as f64 / 1024. / 1024.),
            double_to_string(self.force_merge_deletes_pct_allowed.get()),
            double_to_string(self.segs_per_tier.get()),
            double_to_string(self.cfs.get_max_cfs_segment_size_mb()),
            double_to_string(self.cfs.get_no_cfs_ratio()),
            double_to_string(self.deletes_pct_allowed.get()),
            self.target_search_concurrency,
        )
    }
}

impl std::fmt::Display for TemporalMergePolicy {
    /// Port of `TemporalMergePolicy.toString()`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::util::java_fmt::double_to_string;
        write!(
            f,
            "[TemporalMergePolicy: temporalField={}, baseTimeSeconds={}, minThreshold={}, \
             maxThreshold={}, useExponentialBuckets={}, maxWindowSizeSeconds={}, \
             maxAgeSeconds={}, compactionRatio={}, forceMergeDeletesPctAllowed={}]",
            self.temporal_field,
            self.base_time_seconds,
            self.min_threshold,
            self.max_threshold,
            self.use_exponential_buckets,
            self.max_window_size_seconds,
            self.max_age_seconds,
            double_to_string(self.compaction_ratio),
            double_to_string(self.force_merge_deletes_pct_allowed),
        )
    }
}

impl std::fmt::Display for OneMergeWrappingMergePolicy {
    /// Java's `OneMergeWrappingMergePolicy extends FilterMergePolicy` and does
    /// not override `toString()`, so it prints
    /// `getClass().getSimpleName() + "(" + in + ")"` with its own name.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "OneMergeWrappingMergePolicy({})", self.inner)
    }
}

impl std::fmt::Display for UpgradeIndexMergePolicy {
    /// Inherited from `FilterMergePolicy.toString()`, with this class's name.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "UpgradeIndexMergePolicy({})", self.inner)
    }
}

impl std::fmt::Display for SoftDeletesRetentionMergePolicy {
    /// Inherited from `FilterMergePolicy.toString()`, with this class's name.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SoftDeletesRetentionMergePolicy({})", self.inner)
    }
}

#[cfg(test)]
mod reader_variant_forwarding_tests {
    //! The wrapping policies forward the reader-taking hooks to the policy they
    //! wrap, as `FilterMergePolicy` does in Lucene (`FilterMergePolicy.java`),
    //! which `OneMergeWrappingMergePolicy` and `UpgradeIndexMergePolicy`
    //! extend; `SoftDeletesRetentionMergePolicy` starts from the wrapped
    //! policy's reader variant (`SoftDeletesRetentionMergePolicy.java:157`).
    use super::*;
    use crate::codecs::Lucene104Codec;
    use crate::error::LuceneError;
    use crate::index::codec_reader::CodecReader;
    use crate::store::Directory;
    use crate::util::Version;

    /// A policy whose reader-taking hooks answer values no default produces.
    struct Marker;

    impl std::fmt::Display for Marker {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Marker")
        }
    }

    impl MergePolicy for Marker {
        fn find_merges(
            &self,
            _merge_trigger: MergeTrigger,
            _segment_infos: &SegmentInfos,
            _merge_context: &dyn MergeContext,
        ) -> Result<Option<MergeSpecification>> {
            Ok(None)
        }

        fn find_forced_merges(
            &self,
            _segment_infos: &SegmentInfos,
            _max_num_segments: i32,
            _segments_to_merge: &HashMap<String, bool>,
            _merge_context: &dyn MergeContext,
        ) -> Result<Option<MergeSpecification>> {
            Ok(None)
        }

        fn find_forced_deletes_merges(
            &self,
            _segment_infos: &SegmentInfos,
            _merge_context: &dyn MergeContext,
        ) -> Result<Option<MergeSpecification>> {
            Ok(None)
        }

        fn keep_fully_deleted_segment(
            &self,
            _reader_supplier: &mut CodecReaderSupplier<'_>,
        ) -> Result<bool> {
            Ok(true)
        }

        fn num_deletes_to_merge_with_reader(
            &self,
            _info: &SegmentCommitInfo,
            _del_count: i32,
            _reader_supplier: &mut dyn FnMut() -> Result<Arc<dyn CodecReader>>,
        ) -> Result<i32> {
            Ok(7)
        }

        fn max_full_flush_merge_size(&self) -> i64 {
            11
        }
    }

    fn sci() -> SegmentCommitInfo {
        let dir: Arc<dyn Directory> = Arc::new(crate::store::ByteBuffersDirectory::default());
        let info = crate::index::SegmentInfo::new(
            dir,
            Version::LATEST,
            Some(Version::LATEST),
            "_0".to_string(),
            10,
            false,
            false,
            Arc::new(Lucene104Codec::new()),
            HashMap::new(),
            [0u8; crate::util::string_helper::ID_LENGTH],
            HashMap::new(),
            None,
        )
        .unwrap();
        SegmentCommitInfo::new(info, 0, 0, -1, -1, -1, [0u8; 16]).unwrap()
    }

    /// A supplier the hooks under test must not need.
    fn no_reader() -> Result<Arc<dyn CodecReader>> {
        Err(LuceneError::illegal_state(
            "no reader in this test".to_string(),
        ))
    }

    fn assert_forwards(policy: &dyn MergePolicy) {
        let info = sci();
        assert_eq!(
            policy
                .num_deletes_to_merge_with_reader(&info, 3, &mut no_reader)
                .unwrap(),
            7
        );
        assert!(policy.keep_fully_deleted_segment(&mut no_reader).unwrap());
        assert_eq!(policy.max_full_flush_merge_size(), 11);
    }

    #[test]
    fn one_merge_wrapping_policy_forwards_the_reader_hooks() {
        assert_forwards(&OneMergeWrappingMergePolicy::new(
            Arc::new(Marker),
            Arc::new(|merge| merge),
        ));
    }

    #[test]
    fn upgrade_index_policy_forwards_the_reader_hooks() {
        assert_forwards(&UpgradeIndexMergePolicy::new(Arc::new(Marker)));
    }

    #[test]
    fn retention_policy_starts_from_the_wrapped_reader_variant() {
        let policy = SoftDeletesRetentionMergePolicy::new(
            "soft",
            Arc::new(|| {
                Arc::new(crate::search::MatchAllDocsQuery) as Arc<dyn crate::search::Query>
            }),
            Arc::new(Marker),
        );
        // The segment has no soft deletes, so the retention policy answers
        // what the wrapped policy's reader variant answered, without a reader.
        assert_eq!(
            policy
                .num_deletes_to_merge_with_reader(&sci(), 3, &mut no_reader)
                .unwrap(),
            7
        );
        assert_eq!(policy.max_full_flush_merge_size(), 11);
    }
}

#[cfg(test)]
mod log_merge_policy_size_tests {
    //! `LogMergePolicy.sizeDocs` and `sizeBytes` (`LogMergePolicy.java:166-185`)
    //! and the `MergePolicy.size` they defer to (`MergePolicy.java:761-769`).
    use super::*;
    use crate::codecs::Lucene104Codec;
    use crate::store::{ByteBuffersDirectory, Directory, DEFAULT_IO_CONTEXT};
    use crate::util::{NoOutputInfoStream, Version};

    /// A merge context that reports a fixed number of deletes to merge.
    struct Deletes(i32);

    impl MergeContext for Deletes {
        fn num_deletes_to_merge(&self, _info: &SegmentCommitInfo) -> Result<i32> {
            Ok(self.0)
        }

        fn num_deleted_docs(&self, _info: &SegmentCommitInfo) -> crate::error::Result<i32> {
            Ok(self.0)
        }

        fn get_merging_segments(&self) -> HashSet<String> {
            HashSet::new()
        }

        fn get_info_stream(&self) -> Arc<dyn InfoStream> {
            Arc::new(NoOutputInfoStream)
        }
    }

    /// A segment of `max_doc` documents whose only file holds `bytes` bytes.
    fn segment(max_doc: i32, bytes: usize) -> SegmentCommitInfo {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let mut out = dir.create_output("_0.dat", &*DEFAULT_IO_CONTEXT).unwrap();
        out.write_bytes(&vec![0u8; bytes], 0, bytes).unwrap();
        out.close().unwrap();
        let info = crate::index::SegmentInfo::new(
            dir,
            Version::LATEST,
            Some(Version::LATEST),
            "_0".to_string(),
            max_doc,
            false,
            false,
            Arc::new(Lucene104Codec::new()),
            HashMap::new(),
            [0u8; crate::util::string_helper::ID_LENGTH],
            HashMap::new(),
            None,
        )
        .unwrap();
        info.set_files(["_0.dat".to_string()]).unwrap();
        SegmentCommitInfo::new(info, 0, 0, -1, -1, -1, [0u8; 16]).unwrap()
    }

    /// `sizeBytes` with calibration is `super.size`, which computes
    /// `(long) (byteSize * (1.0 - delCount / maxDoc))`. For 10 bytes, 10
    /// documents and 9 deletes that is `(long) 0.9999999999999998 == 0`;
    /// pro-rating by the live ratio `(maxDoc - delCount) / maxDoc` gives 1.
    #[test]
    fn size_bytes_prorates_as_merge_policy_size_does() {
        let info = segment(10, 10);
        let policy = LogMergePolicy::by_byte_size();
        assert_eq!(policy.size_bytes(&info, &Deletes(9)).unwrap(), 0);
        assert_eq!(MergePolicy::size(&policy, &info, &Deletes(9)).unwrap(), 0);
        assert_eq!(policy.size_bytes(&info, &Deletes(0)).unwrap(), 10);
        // Without calibration the deletes are ignored: `info.sizeInBytes()`.
        policy.set_calibrate_size_by_deletes(false);
        assert_eq!(policy.size_bytes(&info, &Deletes(9)).unwrap(), 10);
    }

    /// `sizeDocs` subtracts the deletes to merge only when calibrating.
    #[test]
    fn size_docs_subtracts_deletes_only_when_calibrating() {
        let info = segment(10, 1);
        let policy = LogMergePolicy::by_doc_count();
        assert_eq!(policy.size_docs(&info, &Deletes(4)).unwrap(), 6);
        assert_eq!(MergePolicy::size(&policy, &info, &Deletes(4)).unwrap(), 6);
        policy.set_calibrate_size_by_deletes(false);
        assert_eq!(policy.size_docs(&info, &Deletes(4)).unwrap(), 10);
        assert_eq!(MergePolicy::size(&policy, &info, &Deletes(4)).unwrap(), 10);
    }
}

#[cfg(test)]
mod compound_reader_close_tests {
    //! The compound readers opened to read a segment's field infos or points
    //! are closed, as Java's `try (Directory cfs = ...)`
    //! (`IndexWriter.java:1263-1265`) and `finally { compoundDir.close(); }`
    //! (`TemporalMergePolicy.java:732-736`) close them: a memory-mapped `.cfs`
    //! holds a permit on its segment's shared arena until it is closed.
    use super::*;
    use crate::document::{Document, LongPoint};
    use crate::index::index_writer::IndexWriter;
    use crate::index::readers_and_updates::PendingSoftDeletes;
    use crate::index::{IndexWriterConfig, SegmentInfos};
    use crate::store::Directory;

    #[test]
    fn reading_a_compound_segment_leaves_no_shared_arena_behind() {
        let _ = crate::codecs::register_codec("Lucene104", crate::codecs::Lucene104Codec::new());
        let tmp = tempfile::tempdir().unwrap();
        let mmap = Arc::new(crate::store::FSDirectory::open(tmp.path()).unwrap());
        let dir = Arc::clone(&mmap) as Arc<dyn Directory>;
        {
            let writer = IndexWriter::new(Arc::clone(&dir), IndexWriterConfig::new()).unwrap();
            let mut doc = Document::new();
            doc.add(LongPoint::new("ts", &[1_700_000_000_000]).unwrap());
            writer.add_document(&doc).unwrap();
            writer.commit().unwrap();
            writer.rollback().unwrap();
        }
        let infos = SegmentInfos::read_latest_commit(Arc::clone(&dir)).unwrap();
        let segment = infos.iter().next().expect("one segment");
        assert!(segment.info.get_use_compound_file());
        let mut policy = TemporalMergePolicy::new();
        policy.set_temporal_field("ts").unwrap();
        for _ in 0..8 {
            IndexWriter::read_field_infos(segment).unwrap();
            PendingSoftDeletes::read_field_infos(segment).unwrap();
            assert!(policy
                .extract_date_range_from_segment(segment)
                .unwrap()
                .is_some());
            assert_eq!(
                mmap.shared_arena_count(),
                0,
                "a compound reader was left open"
            );
        }
    }
}

#[cfg(test)]
mod merge_completion_tests {
    //! `OneMerge.mergeCompleted` is a `CompletableFuture<Boolean>` completed
    //! once with the merge's success flag (`MergePolicy.java:184, 281`); the
    //! waits block on it (`MergePolicy.java:425-451, 520-549`).
    use super::*;
    use std::time::Duration;

    fn merge() -> OneMerge {
        OneMerge::new(vec![crate::codecs::tests::test_segment_commit_info(
            "_0", 1,
        )])
        .unwrap()
    }

    /// Counts the calls of `num_deletes_to_merge` and answers with the count.
    struct CountingContext(std::sync::atomic::AtomicI32);

    impl MergeContext for CountingContext {
        fn num_deletes_to_merge(&self, _info: &SegmentCommitInfo) -> Result<i32> {
            Ok(self.0.fetch_add(1, Ordering::Relaxed) + 1)
        }

        fn num_deleted_docs(&self, _info: &SegmentCommitInfo) -> Result<i32> {
            Ok(0)
        }

        fn get_merging_segments(&self) -> std::collections::HashSet<String> {
            std::collections::HashSet::new()
        }

        fn get_info_stream(&self) -> Arc<dyn InfoStream> {
            Arc::new(crate::util::NoOutputInfoStream)
        }
    }

    /// `CachingMergeContext` asks its delegate once per segment, so the count
    /// is the same during a whole merge selection
    /// (`CachingMergeContext.java:36-44`).
    #[test]
    fn a_delete_count_is_cached_despite_a_poisoned_lock() {
        let inner = CountingContext(std::sync::atomic::AtomicI32::new(0));
        let context = CachingMergeContext::new(&inner);
        crate::util::poison(&context.cached);
        let info = crate::codecs::tests::test_segment_commit_info("_0", 1);
        assert_eq!(context.num_deletes_to_merge(&info).unwrap(), 1);
        assert_eq!(context.num_deletes_to_merge(&info).unwrap(), 1);
        assert_eq!(
            context.cached_num_deletes_to_merge(),
            HashMap::from([("_0".to_string(), 1)])
        );
    }

    /// The reader of a segment with one empty document.
    fn segment_reader() -> Arc<crate::index::SegmentReader> {
        use crate::document::Document;
        use crate::index::index_writer::IndexWriter;
        use crate::index::{IndexReader, IndexWriterConfig};
        use crate::store::{ByteBuffersDirectory, Directory};

        let _ = crate::codecs::register_codec("Lucene104", crate::codecs::Lucene104Codec::new());
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let writer = IndexWriter::new(Arc::clone(&dir), IndexWriterConfig::new()).unwrap();
        writer.add_document(&Document::new()).unwrap();
        writer.close().unwrap();
        let reader = crate::index::directory_reader::open(dir).unwrap() as Arc<dyn IndexReader>;
        let leaves = reader.leaves().unwrap();
        leaves[0]
            .leaf_reader()
            .into_segment_reader()
            .expect("a segment reader")
    }

    /// The `finally` of `OneMerge.initMergeReaders` (`MergePolicy.java:468-472`)
    /// keeps the readers opened before the factory failed, and the one of
    /// `OneMerge.close` (`:286-290`) hands every reader to the consumer though
    /// `mergeFinished` and the consumer fail; a panic, the port's unchecked
    /// exception, skipped both once.
    #[test]
    fn a_panic_leaves_no_merge_reader_behind() {
        use std::panic::{catch_unwind, AssertUnwindSafe};

        let info = |name: &str| crate::codecs::tests::test_segment_commit_info(name, 1);
        let mut merge = OneMerge::new(vec![info("_0"), info("_1"), info("_2")]).unwrap();
        merge.set_merge_finished(Arc::new(|_, _, _, _| panic!("merge finished")));
        let reader = segment_reader();
        let mut opened = 0;
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            merge.init_merge_readers(|_| {
                opened += 1;
                assert!(opened < 3, "the third reader fails");
                Ok(MergeReader::from_segment_reader(Arc::clone(&reader), None))
            })
        }));
        assert!(panicked.is_err());
        assert_eq!(merge.get_merge_reader().len(), 2);

        let mut consumed = 0;
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            merge.close(false, false, |_| {
                consumed += 1;
                assert!(consumed > 1, "the first reader fails");
                Ok(())
            })
        }))
        .expect_err("the panic of the consumer goes on");
        assert_eq!(consumed, 2, "every reader is consumed");
        assert_eq!(
            panicked.downcast_ref::<&str>(),
            Some(&"the first reader fails"),
            "the `finally` replaces the failure of the hook"
        );
        assert!(merge.get_merge_reader().is_empty());
        assert_eq!(merge.has_completed_successfully(), Some(false));
    }

    /// Java's `error` and `mergeReaders` are plain fields: a panic of another
    /// thread does not keep them from being set or read.
    #[test]
    fn the_error_and_the_readers_are_kept_despite_poisoned_locks() {
        let segment_reader = segment_reader();
        let merge = merge();
        crate::util::poison(&merge.error);
        crate::util::poison(&merge.merge_readers);

        merge.set_error(&crate::error::LuceneError::illegal_state("merge failed"));
        assert!(
            merge
                .get_exception()
                .is_some_and(|error| error.to_string().contains("merge failed")),
            "the error was lost"
        );

        merge
            .init_merge_readers(|_| {
                Ok(MergeReader::from_segment_reader(
                    Arc::clone(&segment_reader),
                    None,
                ))
            })
            .unwrap();
        assert_eq!(merge.get_merge_reader().len(), 1);
        assert_eq!(merge.take_merge_readers().len(), 1);
        assert!(merge.get_merge_reader().is_empty());
    }

    /// `complete` sets the value once; `hasFinished`, `hasCompletedSuccessfully`
    /// and `await` read it without blocking once it is set.
    #[test]
    fn a_merge_is_completed_once_with_its_success_flag() {
        let merge = merge();
        assert!(!merge.has_finished());
        assert_eq!(merge.has_completed_successfully(), None);
        assert!(
            !merge.r#await(Duration::ZERO).unwrap(),
            "not done: the wait times out"
        );
        assert!(merge.complete(false));
        assert!(!merge.complete(true), "the value is set only once");
        assert!(merge.has_finished());
        assert_eq!(merge.has_completed_successfully(), Some(false));
        assert!(merge.r#await(Duration::ZERO).unwrap());
    }

    /// The specification's waits return once another thread completes the
    /// last of its merges, and time out while one is pending.
    #[test]
    fn the_waits_return_once_another_thread_completes_every_merge() {
        let first = merge();
        let second = merge();
        let mut spec = MergeSpecification::new();
        spec.add(first.clone());
        spec.add(second.clone());
        assert!(!spec.r#await(0).unwrap());
        assert!(!spec.r#await(-5).unwrap());
        assert!(!spec
            .get_merge_completed_futures()
            .join_timeout(Duration::from_millis(20))
            .unwrap());

        let completer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            assert!(first.complete(true));
            std::thread::sleep(Duration::from_millis(50));
            assert!(second.complete(false));
        });
        assert!(spec.r#await(30_000).unwrap());
        completer.join().unwrap();
        assert!(spec.await_completion().unwrap());
        spec.get_merge_completed_futures().join();
        assert!(spec.get_merge_completed_futures().is_done());
        assert_eq!(
            spec.merges
                .iter()
                .map(OneMerge::has_completed_successfully)
                .collect::<Vec<_>>(),
            vec![Some(true), Some(false)]
        );
        let observer = MergeObserver::new(Some(spec));
        assert_eq!(observer.num_completed_merges(), 2);
        assert!(observer.await_timeout(Duration::ZERO).unwrap());
        assert!(observer.r#await().unwrap());
    }

    /// Runs `wait` on a thread of its own, interrupts that thread once it
    /// waits, and checks that the wait ends with Lucene's exception and clears
    /// the interrupt status.
    fn assert_interrupt_ends(wait: impl FnOnce() -> Result<bool> + Send + 'static) {
        use crate::util::InterruptHandle;
        use std::sync::mpsc;
        use std::time::Instant;

        let (handle_tx, handle_rx) = mpsc::channel();
        let (outcome_tx, outcome_rx) = mpsc::channel();
        std::thread::spawn(move || {
            handle_tx.send(InterruptHandle::current()).unwrap();
            let outcome = wait().map_err(|error| (error.java_simple_name(), error.to_string()));
            let _ = outcome_tx.send((outcome, InterruptHandle::current().is_interrupted()));
        });
        let handle = handle_rx.recv().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !handle.is_waiting() {
            assert!(Instant::now() < deadline, "the thread never waited");
            std::thread::sleep(Duration::from_millis(1));
        }
        handle.interrupt();
        let outcome = outcome_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("the interrupt did not end the wait");
        assert_eq!(
            outcome,
            (
                Err((
                    "ThreadInterruptedException",
                    "java.lang.InterruptedException".to_string()
                )),
                false
            )
        );
    }

    /// `OneMerge.await` turns the `InterruptedException` of its future into a
    /// `ThreadInterruptedException` (`MergePolicy.java:429-430`).
    #[test]
    fn an_interrupt_ends_the_wait_for_one_merge() {
        let merge = merge();
        assert_interrupt_ends(move || merge.r#await(Duration::from_secs(60)));
    }

    /// `MergeSpecification.await()` does so too (`MergePolicy.java:531-532`),
    /// here on the second of its merges.
    #[test]
    fn an_interrupt_ends_the_untimed_wait_for_a_specification() {
        let mut spec = MergeSpecification::new();
        spec.add(merge());
        spec.add(merge());
        assert!(spec.merges[0].complete(true));
        assert_interrupt_ends(move || spec.await_completion());
    }

    /// `MergeSpecification.await(long, TimeUnit)` does so too
    /// (`MergePolicy.java:544-545`).
    #[test]
    fn an_interrupt_ends_the_timed_wait_for_a_specification() {
        let mut spec = MergeSpecification::new();
        spec.add(merge());
        assert_interrupt_ends(move || spec.r#await(60_000));
    }

    /// `CompletableFuture.get` looks at the interrupt status only while the
    /// future is not done, and then before the timeout: an interrupted thread
    /// gets the exception even with a timeout of zero, and keeps its status
    /// when the merge is completed.
    #[test]
    fn an_interrupt_status_set_before_the_wait_counts_only_for_a_pending_merge() {
        use crate::util::InterruptHandle;

        let merge = merge();
        InterruptHandle::current().interrupt();
        let error = merge.r#await(Duration::ZERO).unwrap_err();
        assert_eq!(error.java_simple_name(), "ThreadInterruptedException");
        assert!(
            !InterruptHandle::interrupted(),
            "the wait clears the status"
        );

        assert!(merge.complete(true));
        InterruptHandle::current().interrupt();
        assert!(merge.r#await(Duration::ZERO).unwrap());
        assert!(InterruptHandle::interrupted(), "the status is kept");
    }
}

#[cfg(test)]
mod tiered_merge_policy_selection_tests {
    //! rmp #256: `TieredMergePolicy.findMerges`, `doFindMerges`,
    //! `findForcedMerges` and `findForcedDeletesMerges`
    //! (`TieredMergePolicy.java:355-1020`) as Lucene 10.6.1 writes them: the
    //! `MERGE_TYPE` conditions, the compound `bytesLeft -= segsPerTier *
    //! levelSize`, and the `MP` diagnostic lines.
    use super::*;
    use crate::codecs::Lucene104Codec;
    use crate::store::{ByteBuffersDirectory, Directory, DEFAULT_IO_CONTEXT};
    use crate::util::Version;

    /// An info stream that records the `MP` messages.
    #[derive(Default)]
    struct Recording(Mutex<Vec<String>>);

    impl InfoStream for Recording {
        fn java_class_name(&self) -> &'static str {
            "org.apache.lucene.tests.util.NullInfoStream"
        }
        fn message(&self, component: &str, message: &str) {
            if component == "MP" {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(message.to_string());
            }
        }
        fn is_enabled(&self, _component: &str) -> bool {
            true
        }
        fn close(&self) {}
    }

    /// A merge context whose deletes are each segment's `delCount`, nothing
    /// merging, messages recorded.
    struct Context(Arc<Recording>);

    impl MergeContext for Context {
        fn num_deletes_to_merge(&self, info: &SegmentCommitInfo) -> Result<i32> {
            Ok(info.get_del_count())
        }
        fn num_deleted_docs(&self, info: &SegmentCommitInfo) -> crate::error::Result<i32> {
            Ok(info.get_del_count())
        }
        fn get_merging_segments(&self) -> HashSet<String> {
            HashSet::new()
        }
        fn get_info_stream(&self) -> Arc<dyn InfoStream> {
            Arc::clone(&self.0) as Arc<dyn InfoStream>
        }
    }

    /// A segment `name` of `max_doc` documents, `del_count` deleted, whose
    /// only file holds `bytes` bytes.
    fn segment(name: &str, max_doc: i32, del_count: i32, bytes: usize) -> SegmentCommitInfo {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let file = format!("{name}.dat");
        let mut out = dir.create_output(&file, &*DEFAULT_IO_CONTEXT).unwrap();
        out.write_bytes(&vec![0u8; bytes], 0, bytes).unwrap();
        out.close().unwrap();
        let info = crate::index::SegmentInfo::new(
            dir,
            Version::LATEST,
            Some(Version::LATEST),
            name.to_string(),
            max_doc,
            false,
            false,
            Arc::new(Lucene104Codec::new()),
            HashMap::new(),
            [0u8; crate::util::string_helper::ID_LENGTH],
            HashMap::new(),
            None,
        )
        .unwrap();
        info.set_files([file]).unwrap();
        SegmentCommitInfo::new(info, del_count, 0, -1, -1, -1, [0u8; 16]).unwrap()
    }

    /// `n` bytes, as a size in MB the setters turn back into `n` bytes.
    fn mb(n: i64) -> f64 {
        n as f64 / 1024.0 / 1024.0
    }

    fn infos(segments: Vec<SegmentCommitInfo>) -> SegmentInfos {
        let mut infos = SegmentInfos::new(i32::from(Version::LATEST.major)).unwrap();
        for s in segments {
            infos.add(s).unwrap();
        }
        infos
    }

    fn names(spec: &MergeSpecification) -> Vec<Vec<String>> {
        spec.merges
            .iter()
            .map(|m| m.segments.iter().map(|s| s.info.name.clone()).collect())
            .collect()
    }

    /// `LogMergePolicy.findMerges` logs each segment with its byte size even
    /// when the policy counts documents, which measures the segment's files
    /// (`LogMergePolicy.java:498-540, 596-600, 676-685`).
    #[test]
    fn log_doc_merge_policy_logs_as_lucene_does() {
        let recording = Arc::new(Recording::default());
        let context = Context(Arc::clone(&recording));
        let policy = LogMergePolicy::by_doc_count();
        policy.set_merge_factor(2).unwrap();
        let infos = infos(vec![
            segment("_0", 1, 0, 1024 * 1024),
            segment("_1", 1, 0, 2 * 1024 * 1024),
        ]);
        let spec = policy
            .find_merges(MergeTrigger::SegmentFlush, &infos, &context)
            .unwrap()
            .unwrap();
        assert_eq!(names(&spec), vec![vec!["_0", "_1"]]);
        let first = seg_string(&context, [infos.info(0)]).unwrap();
        let second = seg_string(&context, [infos.info(1)]).unwrap();
        assert_eq!(
            *recording.0.lock().unwrap(),
            vec![
                "findMerges: 2 segments".to_string(),
                format!("seg={first} level=0.0 size=1.000 MB"),
                format!("seg={second} level=0.0 size=2.000 MB"),
                "  level -1.5 to 0.0: 2 segments".to_string(),
                format!("  add merge={first} {second} start=0 end=2"),
            ]
        );
    }

    /// Five 1-byte segments, floor 1 byte, `segmentsPerTier` 2.5: Java's
    /// `bytesLeft -= 2.5 * 1` leaves `(long) (5 - 2.5) == 2` bytes, so the
    /// second level counts one segment and `allowedSegCount` is
    /// `max(2.5 + 1, 2.5) = 3.5`, printed by `doFindMerges` as `3`.
    /// Subtracting `(long) 2.5 == 2` instead leaves 3 bytes and allows 4.
    #[test]
    fn natural_merges_count_levels_with_the_compound_subtraction() {
        let policy = TieredMergePolicy::new();
        policy.set_floor_segment_mb(mb(1)).unwrap();
        policy.set_segments_per_tier(2.5).unwrap();
        let infos = infos((0..5).map(|i| segment(&format!("_{i}"), 1, 0, 1)).collect());
        let stream = Arc::new(Recording::default());
        policy
            .find_merges(
                MergeTrigger::SegmentFlush,
                &infos,
                &Context(Arc::clone(&stream)),
            )
            .unwrap();
        let lines = stream
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(
            lines
                .iter()
                .any(|l| l == "  allowedSegmentCount=3 vs count=5 (eligible count=5)"),
            "{lines:?}"
        );
    }

    /// The diagnostic lines of `findMerges` and `doFindMerges`
    /// (`TieredMergePolicy.java:372-387, 515-543, 694-705`): one `  seg=`
    /// line per segment, `findMerges: N segments`, the `allowedSegmentCount`
    /// line of each round, and an `  add merge=` line per merge selected.
    #[test]
    fn natural_merges_print_the_lines_lucene_prints() {
        let policy = TieredMergePolicy::new();
        policy.set_floor_segment_mb(mb(1)).unwrap();
        let infos = infos(
            (0..12)
                .map(|i| segment(&format!("_{i}"), 1, 0, 10))
                .collect(),
        );
        let stream = Arc::new(Recording::default());
        let spec = policy
            .find_merges(
                MergeTrigger::SegmentFlush,
                &infos,
                &Context(Arc::clone(&stream)),
            )
            .unwrap()
            .expect("twelve equal segments over a tier of 8 merge");
        let lines = stream
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(lines.iter().filter(|l| l.starts_with("  seg=")).count(), 12);
        assert!(lines.iter().any(|l| l == "findMerges: 12 segments"));
        assert!(lines.iter().any(|l| l.starts_with("  maybe=")));
        let adds: Vec<&String> = lines
            .iter()
            .filter(|l| l.starts_with("  add merge="))
            .collect();
        assert_eq!(adds.len(), spec.merges.len(), "{lines:?}");
        assert!(adds[0].contains(" size=0.000 MB score="), "{}", adds[0]);
    }

    /// `findForcedDeletesMerges` passes `FORCE_MERGE_DELETES`, for which
    /// `doFindMerges` keeps every too-large merge it finds in one call
    /// (`TieredMergePolicy.java:680-687`); a natural selection keeps one.
    /// Four 60-byte segments, each half deleted, under a 100-byte maximum:
    /// every pair is too large, so each round selects one segment alone.
    /// The last round's candidate has no next segment to overflow it, so it
    /// is not too large: Lucene 10.5.0 prints three `[max merge]` lines and
    /// a plain `add merge=_3`, the lines checked here.
    #[test]
    fn forced_deletes_keep_every_too_large_merge() {
        let policy = TieredMergePolicy::new();
        policy.set_floor_segment_mb(mb(1)).unwrap();
        policy.set_max_merged_segment_mb(mb(100)).unwrap();
        let infos = infos(
            (0..4)
                .map(|i| segment(&format!("_{i}"), 10, 5, 120))
                .collect(),
        );
        let stream = Arc::new(Recording::default());
        let spec = policy
            .find_forced_deletes_merges(&infos, &Context(Arc::clone(&stream)))
            .unwrap()
            .expect("every segment is over forceMergeDeletesPctAllowed");
        assert_eq!(
            names(&spec),
            vec![vec!["_0"], vec!["_1"], vec!["_2"], vec!["_3"]]
        );
        let lines = stream
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.starts_with("  add merge=") && l.ends_with(" [max merge]"))
                .count(),
            3,
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|l| l
                == "  add merge=_3(10.6.1):C10/5 size=0.000 MB score=0.307 skew=1.000 nonDelRatio=0.500"),
            "{lines:?}"
        );
    }

    /// `findForcedMerges` down to one segment merges every segment of
    /// `segmentsToMerge` in one merge, largest first
    /// (`TieredMergePolicy.java:912-920`); down to two, it packs the
    /// smallest segments into bins of at most `1.25 *
    /// max(totalMergeBytes / 2, maxMergedSegmentBytes)` bytes, from the
    /// smallest (`TieredMergePolicy.java:922-963`).
    #[test]
    fn forced_merges_select_as_lucene_does() {
        let policy = TieredMergePolicy::new();
        policy.set_floor_segment_mb(mb(1)).unwrap();
        policy.set_max_merged_segment_mb(mb(40)).unwrap();
        let sizes = [50usize, 40, 30, 20, 10];
        let segments: Vec<SegmentCommitInfo> = sizes
            .iter()
            .enumerate()
            .map(|(i, &b)| segment(&format!("_{i}"), 10, 0, b))
            .collect();
        let infos = infos(segments);
        let to_merge: HashMap<String, bool> = (0..5).map(|i| (format!("_{i}"), true)).collect();
        let ctx = Context(Arc::new(Recording::default()));

        let one = policy
            .find_forced_merges(&infos, 1, &to_merge, &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(names(&one), vec![vec!["_0", "_1", "_2", "_3", "_4"]]);

        // totalMergeBytes 150; maxMergeBytes = (long) (max(75, 40) * 1.25)
        // = 93. Smallest first: 10+20+30 = 60, +40 = 100 > 93, so the first
        // bin is [_4, _3, _2] (3 -> 1 leaves 3 segments), then [_1, _0]
        // (2 -> 1 leaves 2).
        let two = policy
            .find_forced_merges(&infos, 2, &to_merge, &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(names(&two), vec![vec!["_4", "_3", "_2"], vec!["_1", "_0"]]);
    }

    /// A context with one `[merging]` segment, `_1`.
    struct MergingContext(Context);

    impl MergeContext for MergingContext {
        fn num_deletes_to_merge(&self, info: &SegmentCommitInfo) -> Result<i32> {
            self.0.num_deletes_to_merge(info)
        }
        fn num_deleted_docs(&self, info: &SegmentCommitInfo) -> Result<i32> {
            self.0.num_deleted_docs(info)
        }
        fn get_merging_segments(&self) -> HashSet<String> {
            HashSet::from(["_1".to_string()])
        }
        fn get_info_stream(&self) -> Arc<dyn InfoStream> {
            self.0.get_info_stream()
        }
    }

    /// `LogMergePolicy.findForcedDeletesMerges` (`LogMergePolicy.java:417-475`)
    /// merges runs of adjacent segments with deletions, at most `mergeFactor`
    /// at a time, whether or not one is merging already.
    #[test]
    fn log_forced_deletes_merge_adjacent_segments() {
        let recording = Arc::new(Recording::default());
        let context = MergingContext(Context(Arc::clone(&recording)));
        let policy = LogMergePolicy::by_doc_count();
        policy.set_merge_factor(2).unwrap();
        let deletes = [1, 1, 1, 0, 1];
        let infos = infos(
            deletes
                .iter()
                .enumerate()
                .map(|(i, &d)| segment(&format!("_{i}"), 10, d, 10))
                .collect(),
        );
        let spec = policy
            .find_forced_deletes_merges(&infos, &context)
            .unwrap()
            .unwrap();
        assert_eq!(names(&spec), vec![vec!["_0", "_1"], vec!["_2"], vec!["_4"]]);
        assert_eq!(
            *recording.0.lock().unwrap(),
            [
                "findForcedDeleteMerges: 5 segments",
                "  segment _0 has deletions",
                "  segment _1 has deletions",
                "  segment _2 has deletions",
                "  add merge 0 to 1 inclusive",
                "  add merge 2 to 2 inclusive",
                "  segment _4 has deletions",
                "  add merge 4 to 4 inclusive",
            ]
        );
    }

    /// Without deletions the specification is empty, not `null`.
    #[test]
    fn log_forced_deletes_without_deletions_are_an_empty_specification() {
        let context = Context(Arc::new(Recording::default()));
        let spec = LogMergePolicy::by_doc_count()
            .find_forced_deletes_merges(&infos(vec![segment("_0", 10, 0, 10)]), &context)
            .unwrap();
        assert!(spec.expect("not null").is_empty());
    }

    /// The `segsToMerge` map renders as Java's, and a segment past the size
    /// limit is logged whole (`LogMergePolicy.java:236-247, 345-349`).
    #[test]
    fn log_forced_merges_log_whole_segments() {
        let recording = Arc::new(Recording::default());
        let mut policy = LogMergePolicy::by_byte_size();
        policy.set_max_merge_mb_for_forced_merge(mb(50));
        let infos = infos(vec![segment("_0", 10, 4, 1000)]);
        let to_merge = HashMap::from([("_0".to_string(), true)]);
        policy
            .find_forced_merges(&infos, 1, &to_merge, &Context(Arc::clone(&recording)))
            .unwrap();
        let info = infos.info(0);
        assert_eq!(
            *recording.0.lock().unwrap(),
            [
                format!("findForcedMerges: maxNumSegs=1 segsToMerge={{{info}=true}}"),
                format!(
                    "findForcedMergesSizeLimit: skip segment={info}: size is > maxMergeSize (50) \
                     or sizeDocs is > maxMergeDocs (2147483647)"
                ),
            ]
        );
    }

    /// `eligible=` prints a list of objects without a `toString()` of theirs.
    #[test]
    fn tiered_eligible_segments_print_as_java_objects() {
        let recording = Arc::new(Recording::default());
        TieredMergePolicy::new()
            .find_forced_deletes_merges(
                &infos(vec![segment("_0", 10, 5, 100)]),
                &Context(Arc::clone(&recording)),
            )
            .unwrap();
        let lines = recording.0.lock().unwrap();
        assert!(
            lines[1].starts_with(
                "eligible=[org.apache.lucene.index.TieredMergePolicy$SegmentSizeAndDocs@"
            ),
            "{lines:?}"
        );
    }

    /// `(long) NaN` is 0 (`TieredMergePolicy.setMaxMergedSegmentMB`).
    #[test]
    fn tiered_max_merged_segment_mb_of_nan_is_zero() {
        let policy = TieredMergePolicy::new();
        policy.set_max_merged_segment_mb(f64::NAN).unwrap();
        assert_eq!(policy.get_max_merged_segment_mb(), 0.0);
    }

    /// `OneMerge.totalNumDocs()` counts deleted documents.
    #[test]
    fn total_num_docs_counts_deleted_documents() {
        let merge = OneMerge::new(vec![segment("_0", 10, 4, 10), segment("_1", 5, 0, 10)]);
        assert_eq!(merge.unwrap().total_num_docs(), 15);
    }

    /// `SoftDeletesRetentionMergePolicy` hands over a new merge of the same
    /// segments (`SoftDeletesRetentionMergePolicy.java:55-68`): what the
    /// wrapped merge overrides besides its reader wrapper is not kept.
    #[test]
    fn retention_makes_a_new_merge_of_the_same_segments() {
        let wrapped = Arc::new(OneMergeWrappingMergePolicy::new(
            Arc::new(LogMergePolicy::by_doc_count()),
            Arc::new(|mut merge: OneMerge| {
                merge.set_reorder(Arc::new(|_, _, _| panic!("reorder is not inherited")));
                merge
            }),
        ));
        let policy = SoftDeletesRetentionMergePolicy::new(
            "soft",
            Arc::new(|| Arc::new(crate::search::MatchAllDocsQuery::instance()) as _),
            wrapped,
        );
        let spec = policy
            .find_forced_deletes_merges(
                &infos(vec![segment("_0", 10, 5, 100)]),
                &Context(Arc::new(Recording::default())),
            )
            .unwrap()
            .unwrap();
        assert_eq!(names(&spec), vec![vec!["_0"]]);
        assert!(spec.merges[0].reorder.is_none());
        assert!(spec.merges[0].wrap_for_merge.is_some());
    }
}
