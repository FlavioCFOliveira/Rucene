//! Merge schedulers ported from `org.apache.lucene.index`.
//!
//! Covers `MergeScheduler` with its `MergeSource`, `SerialMergeScheduler`,
//! `NoMergeScheduler`, `ConcurrentMergeScheduler` with its `MergeThread`,
//! `MergeRateLimiter`, and `MultiIndexMergeScheduler` with its
//! `CombinedMergeScheduler`.

use std::any::Any;
use std::cell::RefCell;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use crate::error::{LuceneError, LuceneErrorKind, Result};
use crate::index::merge_policy::{MergeTrigger, OneMerge, PauseSignal, INTERRUPTIBLE_WAIT_STRETCH};
use crate::search::Executor;
use crate::store::{
    BufferedChecksumIndexInput, Directory, IOContext, IndexInput, IndexOutput, Lock,
    RateLimitedIndexOutput,
};
use crate::util::concurrent::NamedThreadFactory;
use crate::util::{wait_interruptibly, IOUtils, InfoStream, SameThreadExecutorService};

/// Where a scheduler gets its merges and how it runs them.
///
/// Equivalent to `MergeScheduler.MergeSource`, which `IndexWriter` implements
/// through its `IndexWriterMergeSource` record.
///
/// A scheduler that runs merges on threads of its own keeps the source for as
/// long as those threads run — Java's `MergeThread` holds the reference it was
/// handed — so [`MergeScheduler::merge`] takes it as an owned
/// `Arc<dyn MergeSource>`. The [`Any`] supertrait is what lets
/// `CombinedMergeScheduler.sync(Directory)` ask, as Java's `instanceof` does,
/// whether a merge thread's source is a [`TaggedMergeSource`]; the
/// [`Display`](fmt::Display) supertrait is Java's `toString()`, which
/// `ConcurrentMergeScheduler.merge` logs.
pub trait MergeSource: Any + Send + Sync + fmt::Display {
    /// Returns the next merge the policy asked for, or `None`.
    ///
    /// Equivalent to `MergeSource.getNextMerge()`.
    ///
    /// # Errors
    ///
    /// `IndexWriter`'s source returns [`LuceneErrorKind::IllegalState`] once the
    /// writer hit a tragedy, where Java throws `IllegalStateException`
    /// (`IndexWriter.java:2550-2554`).
    fn get_next_merge(&self) -> Result<Option<OneMerge>>;

    /// Reports that a merge finished.
    ///
    /// Equivalent to `MergeSource.onMergeFinished(OneMerge)`.
    fn on_merge_finished(&self, merge: &OneMerge);

    /// Returns whether merges are waiting to be scheduled.
    ///
    /// Equivalent to `MergeSource.hasPendingMerges()`.
    ///
    /// # Errors
    ///
    /// `IndexWriter`'s source returns [`LuceneErrorKind::IllegalState`] once the
    /// writer hit a tragedy, where Java throws `IllegalStateException`
    /// (`IndexWriter.java:2571-2576`).
    fn has_pending_merges(&self) -> Result<bool>;

    /// Runs `merge`, replacing its segments with the merged one.
    ///
    /// Equivalent to `MergeSource.merge(OneMerge)`.
    fn merge(&self, merge: OneMerge) -> Result<()>;
}

/// Decides when and on which thread merges run.
///
/// Equivalent to `org.apache.lucene.index.MergeScheduler`.
pub trait MergeScheduler: Send + Sync + fmt::Display {
    /// Runs whatever merges `merge_source` currently offers.
    ///
    /// Equivalent to `MergeScheduler.merge(MergeSource, MergeTrigger)`. The
    /// source is owned (`Arc`) because a scheduler such as
    /// [`ConcurrentMergeScheduler`] hands it to merge threads that outlive this
    /// call, as Java's `MergeThread` keeps its `mergeSource` reference.
    ///
    /// # Errors
    ///
    /// Propagates whatever the scheduler or the source raises.
    fn merge(&self, merge_source: Arc<dyn MergeSource>, trigger: MergeTrigger) -> Result<()>;

    /// Wraps the directory a merge writes to, so the scheduler can throttle
    /// the merge's writes.
    ///
    /// Equivalent to `MergeScheduler.wrapForMerge(OneMerge, Directory)`, a
    /// no-op by default.
    ///
    /// # Errors
    ///
    /// [`ConcurrentMergeScheduler`] fails when it is not called from one of its
    /// merge threads, where Java throws `AssertionError`.
    fn wrap_for_merge(
        &self,
        merge: &OneMerge,
        directory: Arc<dyn Directory>,
    ) -> Result<Arc<dyn Directory>> {
        let _ = merge;
        Ok(directory)
    }

    /// Returns this scheduler's own `SameThreadExecutorService`.
    ///
    /// Equivalent to the private field `MergeScheduler.executor`
    /// (`MergeScheduler.java:38`), which every scheduler instance creates. A
    /// Rust trait holds no fields, so each implementation stores the service
    /// and returns it here; the base methods
    /// [`get_intra_merge_executor`](Self::get_intra_merge_executor) and
    /// [`close`](Self::close) use it exactly as Java's do.
    fn same_thread_executor(&self) -> &Arc<SameThreadExecutorService>;

    /// Returns the executor `merge` runs its intra-merge work on, or `None`
    /// where Java returns `null`.
    ///
    /// Equivalent to `MergeScheduler.getIntraMergeExecutor(OneMerge)`
    /// (`MergeScheduler.java:60-67`), whose default is this scheduler's
    /// [`same_thread_executor`](Self::same_thread_executor): every intra-merge
    /// action runs on its calling thread.
    ///
    /// # Errors
    ///
    /// [`NoMergeScheduler`] fails with
    /// [`LuceneErrorKind::UnsupportedOperation`], as Java's throws
    /// `UnsupportedOperationException`.
    fn get_intra_merge_executor(&self, merge: &OneMerge) -> Result<Option<Arc<dyn Executor>>> {
        let _ = merge;
        Ok(Some(
            Arc::clone(self.same_thread_executor()) as Arc<dyn Executor>
        ))
    }

    /// Releases the scheduler's resources.
    ///
    /// Equivalent to `MergeScheduler.close()` (`MergeScheduler.java:71-73`),
    /// which shuts [`same_thread_executor`](Self::same_thread_executor) down;
    /// an override reaches it through [`merge_scheduler_close`], Java's
    /// `super.close()`.
    ///
    /// # Errors
    ///
    /// Propagates whatever closing the scheduler raises.
    fn close(&self) -> Result<()> {
        merge_scheduler_close(self)
    }

    /// Hands the scheduler the writer's info stream and directory.
    ///
    /// Equivalent to the package-private
    /// `MergeScheduler.initialize(InfoStream, Directory)`, which `IndexWriter`
    /// calls once at construction (`IndexWriter.java:965`). The base
    /// implementation only records the info stream;
    /// [`ConcurrentMergeScheduler`] overrides it to resolve its thread
    /// defaults.
    ///
    /// # Errors
    ///
    /// Propagates whatever inspecting `directory` raises.
    fn initialize(
        &self,
        info_stream: Arc<dyn InfoStream>,
        directory: &Arc<dyn Directory>,
    ) -> Result<()> {
        let _ = directory;
        self.set_info_stream(info_stream);
        Ok(())
    }

    /// Installs the info stream messages are logged to.
    ///
    /// Equivalent to assigning `MergeScheduler.infoStream`, a protected field
    /// in Java. Rust traits carry no fields, so the assignment is a method a
    /// scheduler that keeps an info stream overrides; the default drops it,
    /// which is what a scheduler that never logs would do with the field.
    fn set_info_stream(&self, info_stream: Arc<dyn InfoStream>) {
        let _ = info_stream;
    }

    /// Returns the info stream messages are logged to, if one was installed.
    ///
    /// Equivalent to reading the protected `MergeScheduler.infoStream` field.
    fn get_info_stream(&self) -> Option<Arc<dyn InfoStream>> {
        None
    }

    /// Returns whether info-stream messages are enabled for the `"MS"`
    /// component.
    ///
    /// Equivalent to the protected `org.apache.lucene.index.MergeScheduler#verbose`,
    /// which callers pair with [`message`](Self::message) so that an expensive
    /// message is not built when nothing will read it.
    fn verbose(&self) -> bool {
        self.get_info_stream()
            .is_some_and(|stream| stream.is_enabled(MS))
    }

    /// Logs `message` under the `"MS"` component.
    ///
    /// Equivalent to the protected `org.apache.lucene.index.MergeScheduler#message`.
    /// Java dereferences the field without a null check, assuming
    /// [`verbose`](Self::verbose) was consulted first; this port simply does
    /// nothing when no stream is installed.
    fn message(&self, message: &str) {
        if let Some(stream) = self.get_info_stream() {
            stream.message(MS, message);
        }
    }

    /// This scheduler as [`Any`], for the `instanceof` tests
    /// Java code makes on a `MergeScheduler` (`TestUtil.syncConcurrentMerges`
    /// and `TestUtil.reduceOpenFiles` narrow to `ConcurrentMergeScheduler`,
    /// `TestUtil.java:309-311`, `:1467-1470`).
    ///
    /// **This has no counterpart in Lucene 10.6.1.** Java tests the run-time
    /// class of any object; a Rust trait object exposes its concrete type only
    /// through `Any`, which an implementation opts into by returning
    /// `Some(self)`. The default, `None`, answers `false` to every such test.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }
}

/// The body of `MergeScheduler.close()` (`MergeScheduler.java:71-73`): shuts
/// the scheduler's own `SameThreadExecutorService` down.
///
/// The default [`MergeScheduler::close`] runs it; an override calls it where
/// Java calls `super.close()`, as `ConcurrentMergeScheduler.close()` does.
///
/// # Errors
///
/// Never fails; the `Result` is `close()`'s `IOException`.
pub fn merge_scheduler_close<S: MergeScheduler + ?Sized>(scheduler: &S) -> Result<()> {
    scheduler.same_thread_executor().shutdown();
    Ok(())
}

/// The info-stream component name Lucene logs merge scheduling under.
///
/// Equivalent to the `"MS"` literal `MergeScheduler.verbose()` and
/// `MergeScheduler.message(String)` pass to the info stream.
pub const MS: &str = "MS";

/// A scheduler that runs every merge on the calling thread, one after another.
///
/// Equivalent to `org.apache.lucene.index.SerialMergeScheduler`.
#[derive(Debug, Default)]
pub struct SerialMergeScheduler {
    /// Serialises callers, as Java's `synchronized merge` does.
    lock: Mutex<()>,
    /// Equivalent to the inherited `MergeScheduler.executor`.
    executor: Arc<SameThreadExecutorService>,
}

impl SerialMergeScheduler {
    /// Creates the scheduler.
    pub fn new() -> Self {
        Self::default()
    }
}

impl MergeScheduler for SerialMergeScheduler {
    /// This scheduler answers with itself: Java's `getClass()` /
    /// `instanceof SerialMergeScheduler` on it.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    /// Equivalent to `SerialMergeScheduler.merge(MergeSource, MergeTrigger)`
    /// (`SerialMergeScheduler.java:31-40`).
    fn merge(&self, merge_source: Arc<dyn MergeSource>, _trigger: MergeTrigger) -> Result<()> {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while let Some(merge) = merge_source.get_next_merge()? {
            merge_source.merge(merge)?;
        }
        Ok(())
    }

    fn same_thread_executor(&self) -> &Arc<SameThreadExecutorService> {
        &self.executor
    }

    /// Equivalent to `SerialMergeScheduler.close()`
    /// (`SerialMergeScheduler.java:43`), which does nothing: unlike the base
    /// `close()`, it leaves the executor running.
    fn close(&self) -> Result<()> {
        Ok(())
    }
}

/// A scheduler that never runs a merge.
///
/// Equivalent to `org.apache.lucene.index.NoMergeScheduler`: a singleton,
/// reachable through [`NoMergeScheduler::instance`] (Java's `INSTANCE`), whose
/// constructor is private (`NoMergeScheduler.java:34-39`).
#[derive(Debug)]
pub struct NoMergeScheduler {
    /// Prevents construction outside this module, as Java's private
    /// constructor does.
    _private: (),
}

static NO_MERGE_SCHEDULER: std::sync::LazyLock<Arc<NoMergeScheduler>> =
    std::sync::LazyLock::new(|| Arc::new(NoMergeScheduler { _private: () }));

impl NoMergeScheduler {
    /// Returns the single instance of this scheduler.
    ///
    /// Equivalent to `NoMergeScheduler.INSTANCE`.
    pub fn instance() -> Arc<NoMergeScheduler> {
        Arc::clone(&NO_MERGE_SCHEDULER)
    }
}

impl MergeScheduler for NoMergeScheduler {
    fn merge(&self, _merge_source: Arc<dyn MergeSource>, _trigger: MergeTrigger) -> Result<()> {
        Ok(())
    }

    /// `NoMergeScheduler.wrapForMerge` (`NoMergeScheduler.java:44-47`): `in`.
    fn wrap_for_merge(
        &self,
        _merge: &OneMerge,
        directory: Arc<dyn Directory>,
    ) -> Result<Arc<dyn Directory>> {
        Ok(directory)
    }

    /// The executor of `NoMergeScheduler.INSTANCE`, Java's only instance
    /// (`NoMergeScheduler.java:31-36`), so one process-wide service is that
    /// instance's field.
    fn same_thread_executor(&self) -> &Arc<SameThreadExecutorService> {
        static EXECUTOR: OnceLock<Arc<SameThreadExecutorService>> = OnceLock::new();
        EXECUTOR.get_or_init(|| Arc::new(SameThreadExecutorService::new()))
    }

    /// Equivalent to `NoMergeScheduler.close()` (`NoMergeScheduler.java:42`),
    /// which does nothing.
    fn close(&self) -> Result<()> {
        Ok(())
    }

    /// Equivalent to `NoMergeScheduler.getIntraMergeExecutor(OneMerge)`
    /// (`NoMergeScheduler.java:57-60`), which throws.
    fn get_intra_merge_executor(&self, _merge: &OneMerge) -> Result<Option<Arc<dyn Executor>>> {
        Err(LuceneError::unsupported_operation(
            "NoMergeScheduler does not support merges".to_string(),
        ))
    }
}

/// Default number of merges that may run at once when the count is not derived
/// from the machine.
pub const DEFAULT_MAX_MERGE_COUNT: i32 = 6;

/// The system property that overrides the core count the dynamic defaults are
/// computed from.
///
/// Equivalent to `ConcurrentMergeScheduler.DEFAULT_CPU_CORE_COUNT_PROPERTY`.
pub const DEFAULT_CPU_CORE_COUNT_PROPERTY: &str = "lucene.cms.override_core_count";
/// Default number of merge threads.
pub const DEFAULT_MAX_THREAD_COUNT: i32 = 3;
/// Sentinel telling `set_max_merges_and_threads` to derive both counts from the
/// machine's core count.
///
/// Equivalent to `ConcurrentMergeScheduler.AUTO_DETECT_MERGES_AND_THREADS`.
pub const AUTO_DETECT_MERGES_AND_THREADS: i32 = -1;
/// Initial IO throttle rate once auto-throttling is enabled.
///
/// Equivalent to `ConcurrentMergeScheduler.START_MB_PER_SEC`.
const START_MB_PER_SEC: f64 = 20.0;
/// Floor of the auto IO throttle.
///
/// Equivalent to `ConcurrentMergeScheduler.MIN_MERGE_MB_PER_SEC`.
const MIN_MERGE_MB_PER_SEC: f64 = 5.0;
/// Ceiling of the auto IO throttle.
///
/// Equivalent to `ConcurrentMergeScheduler.MAX_MERGE_MB_PER_SEC`.
const MAX_MERGE_MB_PER_SEC: f64 = 10240.0;
/// Merges below this size are neither throttled nor counted as backlog.
///
/// Equivalent to `ConcurrentMergeScheduler.MIN_BIG_MERGE_MB`.
const MIN_BIG_MERGE_MB: f64 = 50.0;

/// Overrides `ConcurrentMergeScheduler.doMerge(MergeSource, OneMerge)`.
///
/// Java subclasses the scheduler and overrides the protected method; Rust has
/// no subclassing, so the override is a closure installed with
/// [`ConcurrentMergeScheduler::set_do_merge_override`] — the pattern
/// [`OneMerge`]'s hooks already use. The closure receives the scheduler so it
/// can call [`ConcurrentMergeScheduler::default_do_merge`], Java's
/// `super.doMerge(mergeSource, merge)`.
pub type DoMergeOverride = Arc<
    dyn Fn(&ConcurrentMergeScheduler, &Arc<dyn MergeSource>, OneMerge) -> Result<()> + Send + Sync,
>;

/// Overrides `ConcurrentMergeScheduler.handleMergeException(Throwable)`, as
/// [`DoMergeOverride`] overrides `doMerge`.
pub type HandleMergeExceptionOverride = Arc<dyn Fn(LuceneError) + Send + Sync>;

/// Overrides `ConcurrentMergeScheduler.maybeStall(MergeSource)`, as
/// [`DoMergeOverride`] overrides `doMerge`.
///
/// Java's `maybeStall` is `synchronized`; the hook runs while the scheduler's
/// lock is held, so it must not call a method of the scheduler that takes it.
/// The one override Lucene's test framework writes returns `true`
/// (`LuceneTestCase.newIndexWriterConfig`, `LuceneTestCase.java:983-989`).
pub type MaybeStallOverride = Arc<dyn Fn(&Arc<dyn MergeSource>) -> Result<bool> + Send + Sync>;

/// Overrides `ConcurrentMergeScheduler.getIntraMergeExecutor(OneMerge)`, as
/// [`DoMergeOverride`] overrides `doMerge`. The closure receives the
/// scheduler so it can read
/// [`ConcurrentMergeScheduler::intra_merge_executor`], Java's protected
/// `intraMergeExecutor` field.
pub type IntraMergeExecutorOverride = Arc<
    dyn Fn(&ConcurrentMergeScheduler, &OneMerge) -> Result<Option<Arc<dyn Executor>>> + Send + Sync,
>;

/// Overrides `ConcurrentMergeScheduler.getMergeThread(MergeSource,
/// OneMerge)` (`ConcurrentMergeScheduler.java:668-674`), as
/// [`DoMergeOverride`] overrides `doMerge`: returns the thread object that
/// will run `merge`, typically built with [`MergeThread::new`].
///
/// Java's `getMergeThread` is `synchronized`; the hook runs while the
/// scheduler's lock is held, so it must not call a method of the scheduler
/// that takes it.
///
/// Its first argument is Java's `super.getMergeThread(mergeSource, merge)`:
/// the default, which names the thread `Lucene Merge Thread #N`.
pub type GetMergeThreadOverride = Arc<
    dyn Fn(
            &mut dyn FnMut(Arc<dyn MergeSource>, OneMerge) -> Result<Arc<MergeThread>>,
            Arc<dyn MergeSource>,
            OneMerge,
        ) -> Result<Arc<MergeThread>>
        + Send
        + Sync,
>;

/// Overrides `ConcurrentMergeScheduler.doStall()`
/// (`ConcurrentMergeScheduler.java:654-661`), as [`DoMergeOverride`]
/// overrides `doMerge`.
///
/// Java's `doStall` is `synchronized`; the hook runs while the scheduler's
/// lock is held, so it must not call a method of the scheduler that takes it.
/// Its argument is Java's `super.doStall()`: the default stall, which waits
/// on the scheduler's monitor.
pub type DoStallOverride = Arc<dyn Fn(&mut dyn FnMut() -> Result<()>) -> Result<()> + Send + Sync>;

/// Overrides `ConcurrentMergeScheduler.close()`
/// (`ConcurrentMergeScheduler.java:467-477`), as [`DoMergeOverride`]
/// overrides `doMerge`: a Java subclass that declares `public void close()
/// {}` (`TestIndexWriter.testCloseWhileMergeIsRunning`) replaces the inherited
/// body. The hook receives the scheduler, Java's `this`; the inherited body is
/// [`ConcurrentMergeScheduler::default_close`].
pub type CloseOverride = Arc<dyn Fn(&ConcurrentMergeScheduler) -> Result<()> + Send + Sync>;

/// The body of a [`MergeThread`] that overrides `run()`, as Java's anonymous
/// subclass `mergeScheduler.new MergeThread(mergeSource, merge) { public void
/// run() { … } }` does (`TestConcurrentMergeScheduler.java:282-299`). It
/// receives the thread object, Java's `this`.
pub type MergeThreadRun = Box<dyn FnOnce(&Arc<MergeThread>) + Send>;

/// A scheduler that runs each merge on a background thread of its own.
///
/// Equivalent to `org.apache.lucene.index.ConcurrentMergeScheduler`:
/// [`merge`](MergeScheduler::merge) starts one long-lived [`MergeThread`] per
/// merge and returns at once; the threads are kept in a list the scheduler
/// re-rates whenever it changes (`updateMergeThreads`), pausing the biggest
/// merges beyond `maxThreadCount` and throttling the rest when auto IO
/// throttling is on; a producer is stalled once `maxMergeCount` merges are
/// running and more are pending (`maybeStall`); and [`sync`](Self::sync) waits
/// for the threads.
///
/// Java's monitor — every `synchronized` method, `wait` and `notifyAll` — is
/// the mutex over the scheduler's state together with a condition variable.
/// Java's monitor is reentrant and `runOnMergeFinished` calls `merge` while
/// holding it; a Rust mutex is not, so the locked bodies take the guard and the
/// public methods lock once and call them.
///
/// The value is a handle: the state is shared, through an `Arc`, with the
/// merge threads, which call back into the scheduler as Java's inner
/// `MergeThread` class calls its enclosing instance.
///
/// **Divergences from Lucene 10.6.1.**
///
/// * Java's protected `doMerge`, `handleMergeException`, `getMergeThread`
///   and `doStall` are overridden by subclassing; here they are overridden
///   with [`set_do_merge_override`](Self::set_do_merge_override),
///   [`set_handle_merge_exception_override`](Self::set_handle_merge_exception_override),
///   [`set_get_merge_thread_override`](Self::set_get_merge_thread_override)
///   and [`set_do_stall_override`](Self::set_do_stall_override); a
///   `MergeThread` subclass overriding `run()` is
///   [`MergeThread::with_run`].
pub struct ConcurrentMergeScheduler {
    shared: Arc<CmsShared>,
}

/// The state a [`ConcurrentMergeScheduler`] handle shares with its merge
/// threads.
struct CmsShared {
    /// The fields Java guards with the scheduler's monitor.
    monitor: Mutex<CmsState>,
    /// The monitor's `wait`/`notifyAll`, shared so that an interrupter can
    /// wake a thread stalled on it ([`wait_interruptibly`]).
    monitor_cond: Arc<Condvar>,
    /// The sink `verbose()`/`message()` report to.
    ///
    /// Equivalent to the protected `MergeScheduler.infoStream` field, which
    /// Java reads without the monitor; it is kept outside the monitor here so
    /// that a merge source may log through the scheduler while the scheduler's
    /// monitor is held, as `IndexWriterMergeSource.getNextMerge` does.
    info_stream: Mutex<Option<Arc<dyn InfoStream>>>,
    /// Set by the test hook that swallows merge failures.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.suppressExceptions`, which Java
    /// reads from the merge threads without the monitor.
    suppress_exceptions: AtomicBool,
    /// The `doMerge` override, if one was installed.
    do_merge_override: Mutex<Option<DoMergeOverride>>,
    /// The `handleMergeException` override, if one was installed.
    handle_merge_exception_override: Mutex<Option<HandleMergeExceptionOverride>>,
    /// See [`MaybeStallOverride`].
    maybe_stall_override: Mutex<Option<MaybeStallOverride>>,
    /// See [`IntraMergeExecutorOverride`].
    intra_merge_executor_override: Mutex<Option<IntraMergeExecutorOverride>>,
    /// See [`GetMergeThreadOverride`].
    get_merge_thread_override: Mutex<Option<GetMergeThreadOverride>>,
    /// See [`DoStallOverride`].
    do_stall_override: Mutex<Option<DoStallOverride>>,
    close_override: Mutex<Option<CloseOverride>>,
    /// The executor big merges run their intra-merge work on, created by
    /// `initialize` and shut down by `close`.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.intraMergeExecutor`
    /// (`ConcurrentMergeScheduler.java:117`).
    intra_merge_executor: Mutex<Option<Arc<CachedExecutor>>>,
    /// Equivalent to the inherited `MergeScheduler.executor`.
    executor: Arc<SameThreadExecutorService>,
}

/// The fields of `ConcurrentMergeScheduler` Java guards with its monitor.
struct CmsState {
    /// Equivalent to `ConcurrentMergeScheduler.mergeThreads`.
    merge_threads: Vec<Arc<MergeThread>>,
    /// Equivalent to `ConcurrentMergeScheduler.maxThreadCount`.
    max_thread_count: i32,
    /// Equivalent to `ConcurrentMergeScheduler.maxMergeCount`.
    max_merge_count: i32,
    /// Equivalent to `ConcurrentMergeScheduler.mergeThreadCounter`.
    merge_thread_counter: u64,
    /// Equivalent to `ConcurrentMergeScheduler.targetMBPerSec`.
    target_mb_per_sec: f64,
    /// Equivalent to `ConcurrentMergeScheduler.doAutoIOThrottle`.
    do_auto_io_throttle: bool,
    /// Equivalent to `ConcurrentMergeScheduler.forceMergeMBPerSec`.
    force_merge_mb_per_sec: f64,
}

/// A hold of the scheduler's monitor that a wait gives up and takes back.
///
/// The methods Java nests in the monitor share one hold by reference, so a
/// `finally` still has it after a panic of its `try` block.
struct CmsMonitor<'a>(Option<MutexGuard<'a, CmsState>>);

impl CmsMonitor<'_> {
    /// `wait(timeout)` on the monitor, interruptible.
    fn wait(
        &mut self,
        condvar: &Arc<Condvar>,
        timeout: Duration,
    ) -> std::result::Result<(), crate::util::InterruptedException> {
        let guard = self
            .0
            .take()
            .expect("INVARIANT: only this method empties the slot, and it fills it again");
        let (guard, waited) = wait_interruptibly(condvar, guard, Some(timeout))
            .unwrap_or_else(PoisonError::into_inner);
        self.0 = Some(guard);
        waited
    }
}

impl std::ops::Deref for CmsMonitor<'_> {
    type Target = CmsState;

    fn deref(&self) -> &CmsState {
        self.0
            .as_ref()
            .expect("INVARIANT: the monitor is held outside `wait`")
    }
}

impl std::ops::DerefMut for CmsMonitor<'_> {
    fn deref_mut(&mut self) -> &mut CmsState {
        self.0
            .as_mut()
            .expect("INVARIANT: the monitor is held outside `wait`")
    }
}

thread_local! {
    /// The [`MergeThread`] the current thread runs, if it is one.
    ///
    /// Java asks `Thread.currentThread()` and casts it to `MergeThread`
    /// (`ConcurrentMergeScheduler.java:292-303`); a Rust thread is not an
    /// object the scheduler can subclass, so each merge thread records itself
    /// here when it starts.
    static CURRENT_MERGE_THREAD: RefCell<Option<Arc<MergeThread>>> = const { RefCell::new(None) };
}

/// Where a [`MergeThread`] is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThreadLife {
    /// Created, not yet started.
    New,
    /// Started and still running.
    Alive,
    /// Its body has returned.
    Terminated,
}

/// Runs one merge, then exits.
///
/// Equivalent to `ConcurrentMergeScheduler.MergeThread`. Java's class is a
/// `Thread` subclass; this is the object the scheduler keeps in its list, and
/// it runs on a named OS thread (`Lucene Merge Thread #N`) that
/// [`ConcurrentMergeScheduler`] spawns for it. `isAlive()` and `join()` are
/// answered from its life cycle, which the thread updates as it starts and
/// ends.
pub struct MergeThread {
    /// Equivalent to `MergeThread.mergeSource`; `None` once the thread has
    /// terminated.
    ///
    /// **Divergence from Lucene 10.6.1, with no visible effect.** Java keeps
    /// the reference for the life of the `MergeThread` object, and a thread
    /// whose merge failed stays in `mergeThreads` until `updateMergeThreads`
    /// prunes it (`ConcurrentMergeScheduler.java:328-336`); the garbage
    /// collector reclaims the writer whatever cycle that closes. With
    /// reference counting, `IndexWriter` → config → scheduler →
    /// `mergeThreads` → this source → `IndexWriter` is a cycle that would
    /// keep the writer, and its directory's write lock, alive for ever. The
    /// thread therefore drops the source when its body ends; nothing reads it
    /// afterwards, since every reader of a merge thread's source asks for an
    /// alive thread first.
    merge_source: Mutex<Option<Arc<dyn MergeSource>>>,
    /// Equivalent to `MergeThread.merge`: a clone sharing the writer's
    /// merge's abort flag, start time and result.
    merge: OneMerge,
    /// Equivalent to `MergeThread.rateLimiter`.
    rate_limiter: Arc<MergeRateLimiter>,
    /// Equivalent to `Thread.getName()`.
    name: String,
    /// The OS thread running this merge, once spawned.
    thread_id: OnceLock<std::thread::ThreadId>,
    /// The life cycle `isAlive()` and `join()` read.
    life: Mutex<ThreadLife>,
    /// Signalled when the thread terminates.
    terminated: Condvar,
    /// The overriding `run()` body, if this thread was built with
    /// [`with_run`](Self::with_run); taken when the thread runs.
    run_override: Mutex<Option<MergeThreadRun>>,
}

impl fmt::Debug for MergeThread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MergeThread")
            .field("name", &self.name)
            .field("merge", &self.merge)
            .field("life", &self.life())
            .finish_non_exhaustive()
    }
}

impl MergeThread {
    /// Creates the thread object for one merge.
    ///
    /// Equivalent to `MergeThread(MergeSource, OneMerge)`
    /// (`ConcurrentMergeScheduler.java:716-721`), whose rate limiter is built
    /// over the merge's progress; here it shares the merge's abort flag.
    ///
    /// `name` is the thread's name: Java's `getMergeThread` (and a subclass's
    /// override) sets it with `setName` right after construction.
    pub fn new(merge_source: Arc<dyn MergeSource>, merge: OneMerge, name: String) -> Self {
        let rate_limiter = Arc::new(MergeRateLimiter::for_merge(&merge));
        Self {
            merge_source: Mutex::new(Some(merge_source)),
            merge,
            rate_limiter,
            name,
            thread_id: OnceLock::new(),
            life: Mutex::new(ThreadLife::New),
            terminated: Condvar::new(),
            run_override: Mutex::new(None),
        }
    }

    /// Creates a thread object whose `run()` is `run` instead of the merge
    /// loop: Java's anonymous subclass of the inner class `MergeThread` that
    /// overrides `run()` (see [`MergeThreadRun`]).
    pub fn with_run(
        merge_source: Arc<dyn MergeSource>,
        merge: OneMerge,
        name: String,
        run: MergeThreadRun,
    ) -> Self {
        let thread = Self::new(merge_source, merge, name);
        *thread
            .run_override
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(run);
        thread
    }

    fn life(&self) -> ThreadLife {
        *self.life.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_life(&self, life: ThreadLife) {
        *self.life.lock().unwrap_or_else(PoisonError::into_inner) = life;
        if life == ThreadLife::Terminated {
            self.terminated.notify_all();
        }
    }

    /// Returns the merge this thread runs.
    pub fn merge(&self) -> &OneMerge {
        &self.merge
    }

    /// Returns the limiter throttling this merge's writes.
    pub fn rate_limiter(&self) -> &Arc<MergeRateLimiter> {
        &self.rate_limiter
    }

    /// Returns the merge source this thread merges for, or `None` once the
    /// thread has terminated (see the field's divergence note).
    pub fn merge_source(&self) -> Option<Arc<dyn MergeSource>> {
        self.merge_source
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Returns the thread's name, `Lucene Merge Thread #N`.
    ///
    /// Equivalent to `Thread.getName()`.
    pub fn get_name(&self) -> &str {
        &self.name
    }

    /// Returns whether the thread has started and not yet finished.
    ///
    /// Equivalent to `Thread.isAlive()`.
    pub fn is_alive(&self) -> bool {
        self.life() == ThreadLife::Alive
    }

    /// Returns whether this is the calling thread.
    ///
    /// Equivalent to comparing with `Thread.currentThread()`.
    pub fn is_current_thread(&self) -> bool {
        self.thread_id.get() == Some(&std::thread::current().id())
    }

    /// Waits until the thread has finished.
    ///
    /// Equivalent to `Thread.join()`; returns at once for a thread that never
    /// started or already finished.
    pub fn join(&self) {
        let mut life = self.life.lock().unwrap_or_else(PoisonError::into_inner);
        while *life == ThreadLife::Alive {
            life = self
                .terminated
                .wait(life)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Orders merges largest first.
    ///
    /// Equivalent to `MergeThread.compareTo(MergeThread)`, which
    /// `updateMergeThreads` sorts by so that the biggest merges keep running
    /// and the smallest are the ones paused.
    pub fn compare_to(&self, other: &Self) -> std::cmp::Ordering {
        other
            .merge
            .estimated_merge_bytes
            .cmp(&self.merge.estimated_merge_bytes)
    }
}

/// Marks a [`MergeThread`] terminated however its body ends, panics included,
/// so that `join` and `isAlive` never wait on a thread that is gone.
struct TerminateOnDrop(Arc<MergeThread>);

impl Drop for TerminateOnDrop {
    fn drop(&mut self) {
        CURRENT_MERGE_THREAD.with(|current| current.borrow_mut().take());
        // Break the writer → scheduler → thread → source → writer cycle (see
        // `MergeThread::merge_source`) before the thread is reported dead.
        let source = self
            .0
            .merge_source
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        drop(source);
        self.0.set_life(ThreadLife::Terminated);
    }
}

impl Default for ConcurrentMergeScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl ConcurrentMergeScheduler {
    /// Creates a scheduler with all settings at their defaults.
    ///
    /// Equivalent to `ConcurrentMergeScheduler()`.
    pub fn new() -> Self {
        Self {
            shared: Arc::new(CmsShared {
                monitor: Mutex::new(CmsState {
                    merge_threads: Vec::new(),
                    max_thread_count: AUTO_DETECT_MERGES_AND_THREADS,
                    max_merge_count: AUTO_DETECT_MERGES_AND_THREADS,
                    merge_thread_counter: 0,
                    target_mb_per_sec: START_MB_PER_SEC,
                    do_auto_io_throttle: false,
                    force_merge_mb_per_sec: f64::INFINITY,
                }),
                monitor_cond: Arc::new(Condvar::new()),
                info_stream: Mutex::new(None),
                suppress_exceptions: AtomicBool::new(false),
                do_merge_override: Mutex::new(None),
                handle_merge_exception_override: Mutex::new(None),
                maybe_stall_override: Mutex::new(None),
                intra_merge_executor_override: Mutex::new(None),
                get_merge_thread_override: Mutex::new(None),
                do_stall_override: Mutex::new(None),
                close_override: Mutex::new(None),
                intra_merge_executor: Mutex::new(None),
                executor: Arc::new(SameThreadExecutorService::new()),
            }),
        }
    }

    /// Returns another handle on this same scheduler, for a merge thread.
    fn handle(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Takes the scheduler's monitor.
    ///
    /// Java has no lock poisoning; recovering the guard keeps a panic on one
    /// thread from turning every later call into a different failure.
    fn lock(&self) -> MutexGuard<'_, CmsState> {
        self.shared
            .monitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the scheduler's monitor, for a method that may wait on it.
    fn monitor(&self) -> CmsMonitor<'_> {
        CmsMonitor(Some(self.lock()))
    }

    /// Installs the info stream this scheduler logs to.
    ///
    /// Equivalent to assigning the protected `MergeScheduler.infoStream`
    /// field, which `CombinedMergeScheduler.setInfoStream` does directly
    /// because a combined scheduler is never handed to an `IndexWriter` and so
    /// never sees `initialize`.
    pub fn set_info_stream(&self, info_stream: Arc<dyn InfoStream>) {
        *self
            .shared
            .info_stream
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(info_stream);
    }

    /// Returns the info stream this scheduler logs to, if one was installed.
    pub fn get_info_stream(&self) -> Option<Arc<dyn InfoStream>> {
        self.shared
            .info_stream
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Returns whether `"MS"` messages are enabled.
    ///
    /// Equivalent to `MergeScheduler.verbose()`.
    fn verbose(&self) -> bool {
        self.get_info_stream()
            .is_some_and(|stream| stream.is_enabled(MS))
    }

    /// Logs `message` under `"MS"`.
    ///
    /// Equivalent to `MergeScheduler.message(String)`.
    fn message(&self, message: &str) {
        if let Some(stream) = self.get_info_stream() {
            stream.message(MS, message);
        }
    }

    /// Installs, or with `None` removes, the override of `doMerge`.
    ///
    /// See [`DoMergeOverride`].
    pub fn set_do_merge_override(&self, hook: Option<DoMergeOverride>) {
        *self
            .shared
            .do_merge_override
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = hook;
    }

    /// Installs, or with `None` removes, the override of
    /// `handleMergeException`.
    ///
    /// See [`HandleMergeExceptionOverride`].
    pub fn set_handle_merge_exception_override(&self, hook: Option<HandleMergeExceptionOverride>) {
        *self
            .shared
            .handle_merge_exception_override
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = hook;
    }

    /// Installs, or with `None` removes, the override of `maybeStall`.
    ///
    /// See [`MaybeStallOverride`].
    pub fn set_maybe_stall_override(&self, hook: Option<MaybeStallOverride>) {
        *self
            .shared
            .maybe_stall_override
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = hook;
    }

    /// Installs, or with `None` removes, the override of `getMergeThread`.
    ///
    /// See [`GetMergeThreadOverride`].
    pub fn set_get_merge_thread_override(&self, hook: Option<GetMergeThreadOverride>) {
        *self
            .shared
            .get_merge_thread_override
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = hook;
    }

    /// Installs, or with `None` removes, the override of `doStall`.
    ///
    /// See [`DoStallOverride`].
    pub fn set_do_stall_override(&self, hook: Option<DoStallOverride>) {
        *self
            .shared
            .do_stall_override
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = hook;
    }

    /// Installs, or with `None` removes, the override of `close`.
    ///
    /// See [`CloseOverride`].
    pub fn set_close_override(&self, hook: Option<CloseOverride>) {
        *self
            .shared
            .close_override
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = hook;
    }

    /// The inherited body of `ConcurrentMergeScheduler.close()`
    /// (`ConcurrentMergeScheduler.java:467-477`), which a [`CloseOverride`]
    /// replaces.
    ///
    /// # Errors
    ///
    /// The errors of `super.close()`.
    pub fn default_close(&self) -> Result<()> {
        merge_scheduler_close(self)?;
        IOUtils::try_finally(
            &mut (),
            |()| {
                self.sync();
                Ok(())
            },
            |()| {
                if let Some(executor) = self
                    .shared
                    .intra_merge_executor
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_ref()
                {
                    executor.shutdown();
                }
                Ok(())
            },
        )
    }

    /// Installs, or with `None` removes, the override of
    /// `getIntraMergeExecutor`.
    ///
    /// See [`IntraMergeExecutorOverride`].
    pub fn set_intra_merge_executor_override(&self, hook: Option<IntraMergeExecutorOverride>) {
        *self
            .shared
            .intra_merge_executor_override
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = hook;
    }

    /// The protected field `ConcurrentMergeScheduler.intraMergeExecutor`
    /// (`ConcurrentMergeScheduler.java:117`): the executor `initialize`
    /// creates, `None` before it.
    pub fn intra_merge_executor(&self) -> Option<Arc<dyn Executor>> {
        self.shared
            .intra_merge_executor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .map(|executor| executor as Arc<dyn Executor>)
    }

    /// Sets how many merges may run at once and how many may be queued.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.setMaxMergesAndThreads(int, int)`
    /// (`ConcurrentMergeScheduler.java:132-158`). Passing
    /// [`AUTO_DETECT_MERGES_AND_THREADS`] for both arguments resets both counts
    /// to the sentinel, which `initialize` resolves from the machine's core
    /// count.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when only one argument is the
    /// auto-detect sentinel, when either count is below 1, or when
    /// `max_thread_count` exceeds `max_merge_count`.
    pub fn set_max_merges_and_threads(
        &self,
        max_merge_count: i32,
        max_thread_count: i32,
    ) -> Result<()> {
        let mut state = self.lock();
        if max_merge_count == AUTO_DETECT_MERGES_AND_THREADS
            && max_thread_count == AUTO_DETECT_MERGES_AND_THREADS
        {
            // OK
            state.max_merge_count = AUTO_DETECT_MERGES_AND_THREADS;
            state.max_thread_count = AUTO_DETECT_MERGES_AND_THREADS;
        } else if max_merge_count == AUTO_DETECT_MERGES_AND_THREADS
            || max_thread_count == AUTO_DETECT_MERGES_AND_THREADS
        {
            return Err(LuceneError::illegal_argument(
                "both maxMergeCount and maxThreadCount must be AUTO_DETECT_MERGES_AND_THREADS"
                    .to_string(),
            ));
        } else {
            if max_thread_count < 1 {
                return Err(LuceneError::illegal_argument(
                    "maxThreadCount should be at least 1".to_string(),
                ));
            }
            if max_merge_count < 1 {
                return Err(LuceneError::illegal_argument(
                    "maxMergeCount should be at least 1".to_string(),
                ));
            }
            if max_thread_count > max_merge_count {
                return Err(LuceneError::illegal_argument(format!(
                    "maxThreadCount should be <= maxMergeCount (= {max_merge_count})"
                )));
            }
            state.max_thread_count = max_thread_count;
            state.max_merge_count = max_merge_count;
        }
        Ok(())
    }

    /// Sets `max_merge_count`/`max_thread_count` to the defaults appropriate for
    /// the storage kind.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.setDefaultMaxMergesAndThreads(boolean)`
    /// (`ConcurrentMergeScheduler.java:166-194`). `spins` selects the
    /// conservative defaults for rotational storage; `false` derives both
    /// counts from [`available_processors`](crate::util::jvm::available_processors),
    /// Java's `Runtime.availableProcessors()`.
    pub fn set_default_max_merges_and_threads(&self, spins: bool) {
        let mut state = self.lock();
        Self::set_default_max_merges_and_threads_locked(&mut state, spins);
    }

    fn set_default_max_merges_and_threads_locked(state: &mut CmsState, spins: bool) {
        if spins {
            state.max_thread_count = 1;
            state.max_merge_count = DEFAULT_MAX_MERGE_COUNT;
        } else {
            let mut core_count = crate::util::jvm::available_processors();
            // Let tests override this to help reproducing a failure on a
            // machine that has a different core count than the one where the
            // test originally failed (`ConcurrentMergeScheduler.java:173-183`):
            // a value that does not parse is ignored, as Java's `catch
            // (Throwable ignored)` does.
            if let Some(value) = crate::util::system_property(DEFAULT_CPU_CORE_COUNT_PROPERTY) {
                if let Ok(parsed) = value.parse::<i32>() {
                    core_count = usize::try_from(parsed).unwrap_or(0);
                }
            }
            // If you are indexing at full throttle, how many merge threads do
            // you need to keep up? Merging costs about as much as
            // indexing/flushing overall for some data structures (kNN vectors),
            // so half the cores go to merges.
            state.max_thread_count = i32::try_from(core_count / 2).unwrap_or(i32::MAX).max(1);
            state.max_merge_count = state.max_thread_count.saturating_add(5);
        }
    }

    /// Sets the per-merge IO throttle rate for forced merges.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.setForceMergeMBPerSec(double)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when a negative `v` reaches
    /// the rate limiter of a running forced merge, as Java's
    /// `MergeRateLimiter.setMBPerSec` throws from `updateMergeThreads`; `v` is
    /// recorded all the same.
    pub fn set_force_merge_mb_per_sec(&self, v: f64) -> Result<()> {
        let mut state = self.lock();
        state.force_merge_mb_per_sec = v;
        self.update_merge_threads_locked(&mut state)
    }

    /// Returns the per-merge IO throttle rate for forced merges.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.getForceMergeMBPerSec()`.
    pub fn get_force_merge_mb_per_sec(&self) -> f64 {
        self.lock().force_merge_mb_per_sec
    }

    /// Turns on dynamic IO throttling, which rate-limits merge writes to the
    /// lowest rate that keeps merges from falling behind.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.enableAutoIOThrottle()`.
    ///
    /// # Errors
    ///
    /// Propagates what `update_merge_threads` raises.
    pub fn enable_auto_io_throttle(&self) -> Result<()> {
        let mut state = self.lock();
        state.do_auto_io_throttle = true;
        state.target_mb_per_sec = START_MB_PER_SEC;
        self.update_merge_threads_locked(&mut state)
    }

    /// Turns off dynamic IO throttling.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.disableAutoIOThrottle()`.
    ///
    /// # Errors
    ///
    /// Propagates what `update_merge_threads` raises.
    pub fn disable_auto_io_throttle(&self) -> Result<()> {
        let mut state = self.lock();
        state.do_auto_io_throttle = false;
        self.update_merge_threads_locked(&mut state)
    }

    /// Returns whether dynamic IO throttling is on.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.getAutoIOThrottle()`.
    pub fn get_auto_io_throttle(&self) -> bool {
        self.lock().do_auto_io_throttle
    }

    /// Returns the currently active per-merge IO rate limit.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.getIORateLimitMBPerSec()`.
    pub fn get_io_rate_limit_mb_per_sec(&self) -> f64 {
        let state = self.lock();
        if state.do_auto_io_throttle {
            state.target_mb_per_sec
        } else {
            f64::INFINITY
        }
    }

    /// Returns `maxThreadCount`.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.getMaxThreadCount()`.
    pub fn get_max_thread_count(&self) -> i32 {
        self.lock().max_thread_count
    }

    /// Returns `maxMergeCount`.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.getMaxMergeCount()`.
    pub fn get_max_merge_count(&self) -> i32 {
        self.lock().max_merge_count
    }

    /// Returns the number of merge threads that are alive and not aborted,
    /// ignoring the calling thread if it is a merge thread.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.mergeThreadCount()`
    /// (`ConcurrentMergeScheduler.java:520-531`).
    pub fn merge_thread_count(&self) -> usize {
        let state = self.lock();
        Self::merge_thread_count_locked(&state)
    }

    fn merge_thread_count_locked(state: &CmsState) -> usize {
        state
            .merge_threads
            .iter()
            .filter(|t| !t.is_current_thread() && t.is_alive() && !t.merge.is_aborted())
            .count()
    }

    /// Returns the merge threads the scheduler currently tracks.
    ///
    /// Equivalent to reading the protected `ConcurrentMergeScheduler.mergeThreads`.
    pub fn merge_threads(&self) -> Vec<Arc<MergeThread>> {
        self.lock().merge_threads.clone()
    }

    /// `mergeThreads.add(thread)` on the protected list, as
    /// `TestConcurrentMergeScheduler.testIntraMergeThreadPoolIsLimitedByMaxThreads`
    /// does.
    pub fn add_merge_thread(&self, thread: Arc<MergeThread>) {
        self.lock().merge_threads.push(thread);
    }

    /// Removes the calling thread from the active merge threads.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.removeMergeThread()`.
    fn remove_merge_thread_locked(state: &mut CmsState) {
        let index = state
            .merge_threads
            .iter()
            .position(|t| t.is_current_thread());
        debug_assert!(
            index.is_some(),
            "merge thread {} was not found",
            current_thread_to_string()
        );
        if let Some(index) = index {
            state.merge_threads.remove(index);
        }
    }

    /// Re-rates the running merges whenever the set of merges changes.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.updateMergeThreads()`
    /// (`ConcurrentMergeScheduler.java:315-421`): dead threads are pruned, the
    /// rest are sorted largest first, the biggest merges beyond
    /// `maxThreadCount` are stopped (rate `0`), and every other merge is rated
    /// by the throttle in force — so smaller merges are guaranteed to run
    /// before larger ones.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when the rate a merge is given
    /// is negative — only a negative forced-merge rate can be — as Java's
    /// `MergeRateLimiter.setMBPerSec` throws.
    pub fn update_merge_threads(&self) -> Result<()> {
        let mut state = self.lock();
        self.update_merge_threads_locked(&mut state)
    }

    fn update_merge_threads_locked(&self, state: &mut CmsState) -> Result<()> {
        // Only look at threads that are alive & not in the process of stopping
        // (ie have an active merge); prune any dead threads.
        state.merge_threads.retain(|t| t.is_alive());
        let mut active_merges: Vec<Arc<MergeThread>> = state.merge_threads.clone();

        // Sort the merge threads, largest first (a stable sort, as Java's
        // `CollectionUtil.timSort`).
        active_merges.sort_by(|a, b| a.compare_to(b));

        let active_merge_count = active_merges.len();
        let mut big_merge_count = 0usize;
        for thread_idx in (0..active_merge_count).rev() {
            if (active_merges[thread_idx].merge.estimated_merge_bytes as f64)
                > MIN_BIG_MERGE_MB * 1024.0 * 1024.0
            {
                big_merge_count = 1 + thread_idx;
                break;
            }
        }

        let now = now_ns();
        let verbose = self.verbose();
        let mut message = if verbose {
            Some(format!(
                "updateMergeThreads ioThrottle={} targetMBPerSec={:.1} MB/sec",
                state.do_auto_io_throttle, state.target_mb_per_sec
            ))
        } else {
            None
        };

        for (thread_idx, merge_thread) in active_merges.iter().enumerate() {
            let merge = &merge_thread.merge;

            // Pause the thread if maxThreadCount is smaller than the number of
            // merge threads.
            let do_pause =
                (thread_idx as i64) < big_merge_count as i64 - i64::from(state.max_thread_count);

            let new_mb_per_sec = if do_pause {
                0.0
            } else if merge.max_num_segments() != -1 {
                state.force_merge_mb_per_sec
            } else if !state.do_auto_io_throttle {
                f64::INFINITY
            } else if (merge.estimated_merge_bytes as f64) < MIN_BIG_MERGE_MB * 1024.0 * 1024.0 {
                // Don't rate limit small merges.
                f64::INFINITY
            } else {
                state.target_mb_per_sec
            };

            let rate_limiter = &merge_thread.rate_limiter;
            let cur_mb_per_sec = rate_limiter.get_mb_per_sec();

            if let Some(message) = message.as_mut() {
                let mut merge_start_ns = merge.merge_start_ns();
                if merge_start_ns == -1 {
                    // IndexWriter didn't start the merge yet.
                    merge_start_ns = now;
                }
                message.push('\n');
                message.push_str(&format!(
                    "merge thread {} estSize={:.1} MB (written={:.1} MB) runTime={:.1}s (stopped={:.1}s, paused={:.1}s) rate={}\n",
                    merge_thread.get_name(),
                    bytes_to_mb(merge.estimated_merge_bytes),
                    bytes_to_mb(rate_limiter.get_total_bytes_written()),
                    ns_to_sec(now - merge_start_ns),
                    ns_to_sec(rate_limiter.get_total_stopped_ns()),
                    ns_to_sec(rate_limiter.get_total_paused_ns()),
                    rate_to_string(rate_limiter.get_mb_per_sec())
                ));

                if new_mb_per_sec != cur_mb_per_sec {
                    if new_mb_per_sec == 0.0 {
                        message.push_str("  now stop");
                    } else if cur_mb_per_sec == 0.0 {
                        if new_mb_per_sec == f64::INFINITY {
                            message.push_str("  now resume");
                        } else {
                            message
                                .push_str(&format!("  now resume to {new_mb_per_sec:.1} MB/sec"));
                        }
                    } else {
                        message.push_str(&format!(
                            "  now change from {cur_mb_per_sec:.1} MB/sec to {new_mb_per_sec:.1} MB/sec"
                        ));
                    }
                } else if cur_mb_per_sec == 0.0 {
                    message.push_str("  leave stopped");
                } else {
                    message.push_str(&format!("  leave running at {cur_mb_per_sec:.1} MB/sec"));
                }
            }

            rate_limiter.set_mb_per_sec(new_mb_per_sec)?;
        }
        if let Some(message) = message {
            self.message(&message);
        }
        Ok(())
    }

    /// Resolves the thread and merge counts from the machine when they were
    /// left on [`AUTO_DETECT_MERGES_AND_THREADS`].
    ///
    /// Equivalent to `ConcurrentMergeScheduler.initDynamicDefaults(Directory)`
    /// (`ConcurrentMergeScheduler.java:444-455`), whose `Directory` argument
    /// Java does not read.
    pub fn init_dynamic_defaults(&self) {
        let mut state = self.lock();
        if state.max_thread_count == AUTO_DETECT_MERGES_AND_THREADS {
            Self::set_default_max_merges_and_threads_locked(&mut state, false);
            if self.verbose() {
                self.message(&format!(
                    "initDynamicDefaults maxThreadCount={} maxMergeCount={}",
                    state.max_thread_count, state.max_merge_count
                ));
            }
        }
    }

    /// Waits for every running merge thread to finish.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.sync()`
    /// (`ConcurrentMergeScheduler.java:462-499`): joins each live merge thread
    /// in turn, skipping the calling thread, since a merge thread waiting for
    /// itself would never finish.
    pub fn sync(&self) {
        self.sync_matching(|_| true);
    }

    /// [`sync`](Self::sync) restricted to the merge threads `include` selects,
    /// which is how `CombinedMergeScheduler.sync(Directory)` waits for one
    /// index only.
    fn sync_matching(&self, include: impl Fn(&MergeThread) -> bool) {
        loop {
            let to_sync = {
                let state = self.lock();
                state
                    .merge_threads
                    .iter()
                    .find(|t| t.is_alive() && !t.is_current_thread() && include(t))
                    .cloned()
            };
            match to_sync {
                Some(thread) => thread.join(),
                None => break,
            }
        }
    }

    /// Blocks the calling thread while merging has fallen too far behind.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.maybeStall(MergeSource)`
    /// (`ConcurrentMergeScheduler.java:615-646`). Returns `false` to tell the
    /// caller not to start any new merge — what Java answers when the caller
    /// is itself a merge thread, because stalling it would block the very
    /// work the stall is waiting for.
    ///
    /// # Errors
    ///
    /// Propagates what `merge_source.has_pending_merges()` raises — Java's
    /// `IllegalStateException` once the writer hit a tragedy — and returns
    /// [`LuceneErrorKind::ThreadInterrupted`] when the thread is interrupted while
    /// it stalls, as `doStall()` throws `ThreadInterruptedException`.
    pub fn maybe_stall(&self, merge_source: &Arc<dyn MergeSource>) -> Result<bool> {
        self.maybe_stall_locked(&mut self.monitor(), merge_source)
    }

    fn maybe_stall_locked(
        &self,
        state: &mut CmsMonitor<'_>,
        merge_source: &Arc<dyn MergeSource>,
    ) -> Result<bool> {
        let hook = self
            .shared
            .maybe_stall_override
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(hook) = hook {
            return hook(merge_source);
        }
        let mut start_stall_time: i64 = 0;
        while merge_source.has_pending_merges()?
            && Self::merge_thread_count_locked(state) as i64 >= i64::from(state.max_merge_count)
        {
            // This means merging has fallen too far behind: we have already
            // created maxMergeCount threads, and now there's at least one more
            // merge pending. Only maxThreadCount of those threads actually run;
            // the rest are paused (see updateMergeThreads). We stall this
            // producer thread to prevent creation of new segments, until
            // merging has caught up.
            if state.merge_threads.iter().any(|t| t.is_current_thread()) {
                // Never stall a merge thread since this blocks the thread from
                // finishing and calling updateMergeThreads, and blocking it
                // accomplishes nothing anyway (it's not really a segment
                // producer).
                return Ok(false);
            }
            if start_stall_time == 0 {
                start_stall_time = current_time_millis();
                if self.verbose() {
                    self.message("    too many merges; stalling...");
                }
            }
            self.do_stall_locked(state)?;
        }
        if self.verbose() && start_stall_time != 0 {
            self.message(&format!(
                "  stalled for {} ms",
                current_time_millis() - start_stall_time
            ));
        }
        Ok(true)
    }

    /// Pauses the calling thread for a bit, releasing the monitor.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.doStall()`
    /// (`ConcurrentMergeScheduler.java:654-661`), which waits at most 250 ms
    /// defensively, in case a notification is missed, and turns the
    /// `InterruptedException` of an interrupted wait into a
    /// `ThreadInterruptedException`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::ThreadInterrupted`] when the thread is
    /// interrupted ([`InterruptHandle::interrupt`](crate::util::InterruptHandle::interrupt))
    /// before or while it waits.
    fn do_stall_locked(&self, state: &mut CmsMonitor<'_>) -> Result<()> {
        let hook = self
            .shared
            .do_stall_override
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match hook {
            Some(hook) => hook(&mut || self.default_do_stall_locked(state)),
            None => self.default_do_stall_locked(state),
        }
    }

    /// The body of `ConcurrentMergeScheduler.doStall()`, which a
    /// [`DoStallOverride`] calls as `super.doStall()`.
    fn default_do_stall_locked(&self, state: &mut CmsMonitor<'_>) -> Result<()> {
        // Defensively wait for only .25 seconds in case we are missing a
        // .notify/All somewhere.
        state
            .wait(&self.shared.monitor_cond, Duration::from_millis(250))
            .map_err(LuceneError::thread_interrupted)
    }

    /// Runs one merge.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.doMerge(MergeSource, OneMerge)`:
    /// calls the override installed with
    /// [`set_do_merge_override`](Self::set_do_merge_override), if any, else
    /// [`default_do_merge`](Self::default_do_merge).
    ///
    /// # Errors
    ///
    /// Propagates whatever the merge raises.
    pub fn do_merge(&self, merge_source: &Arc<dyn MergeSource>, merge: OneMerge) -> Result<()> {
        let hook = self
            .shared
            .do_merge_override
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match hook {
            Some(hook) => hook(self, merge_source, merge),
            None => self.default_do_merge(merge_source, merge),
        }
    }

    /// The base `doMerge`: calls `merge_source.merge(merge)`.
    ///
    /// Equivalent to `super.doMerge(mergeSource, merge)` in an overriding
    /// subclass (`ConcurrentMergeScheduler.java:668-670`).
    ///
    /// # Errors
    ///
    /// Propagates whatever the merge raises.
    pub fn default_do_merge(
        &self,
        merge_source: &Arc<dyn MergeSource>,
        merge: OneMerge,
    ) -> Result<()> {
        merge_source.merge(merge)
    }

    /// Creates and names a new merge thread.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.getMergeThread(MergeSource, OneMerge)`
    /// (`ConcurrentMergeScheduler.java:668-674`). Java also marks the thread a
    /// daemon; a Rust thread never keeps the process alive, so there is
    /// nothing to set.
    ///
    /// A subclass's override, installed with
    /// [`set_get_merge_thread_override`](Self::set_get_merge_thread_override),
    /// replaces this body.
    fn get_merge_thread_locked(
        &self,
        state: &mut CmsState,
        merge_source: Arc<dyn MergeSource>,
        merge: OneMerge,
    ) -> Result<Arc<MergeThread>> {
        let hook = self
            .shared
            .get_merge_thread_override
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(hook) = hook {
            return hook(
                &mut |merge_source, merge| {
                    Ok(Self::default_get_merge_thread_locked(
                        state,
                        merge_source,
                        merge,
                    ))
                },
                merge_source,
                merge,
            );
        }
        Ok(Self::default_get_merge_thread_locked(
            state,
            merge_source,
            merge,
        ))
    }

    /// The body of `ConcurrentMergeScheduler.getMergeThread(MergeSource,
    /// OneMerge)` (`ConcurrentMergeScheduler.java:668-674`), which a
    /// [`GetMergeThreadOverride`] calls as `super.getMergeThread`.
    fn default_get_merge_thread_locked(
        state: &mut CmsState,
        merge_source: Arc<dyn MergeSource>,
        merge: OneMerge,
    ) -> Arc<MergeThread> {
        let name = format!("Lucene Merge Thread #{}", state.merge_thread_counter);
        state.merge_thread_counter += 1;
        Arc::new(MergeThread::new(merge_source, merge, name))
    }

    /// Starts `thread`: Java's `Thread.start()` on a `MergeThread`.
    ///
    /// `pub` for `TestConcurrentMergeScheduler`, which starts the threads it
    /// added with [`add_merge_thread`](Self::add_merge_thread).
    ///
    /// # Errors
    ///
    /// The I/O error of a thread the OS could not spawn.
    pub fn start_merge_thread(&self, thread: &Arc<MergeThread>) -> Result<()> {
        thread.set_life(ThreadLife::Alive);
        let scheduler = self.handle();
        let body = Arc::clone(thread);
        match std::thread::Builder::new().name(thread.name.clone()).spawn(
            crate::util::concurrent::with_thread_start_context(move || {
                scheduler.run_merge_thread(body)
            }),
        ) {
            Ok(handle) => {
                // The handle is dropped, detaching the thread, as Java's daemon
                // merge threads are never joined except through `sync`.
                let _ = thread.thread_id.set(handle.thread().id());
                Ok(())
            }
            Err(error) => {
                thread.set_life(ThreadLife::Terminated);
                Err(LuceneError::from(LuceneErrorKind::Io(error)))
            }
        }
    }

    /// The body of a merge thread.
    ///
    /// Equivalent to `MergeThread.run()` (`ConcurrentMergeScheduler.java:729-769`):
    /// runs the merge, then [`run_on_merge_finished`](Self::run_on_merge_finished);
    /// an aborted merge is ignored, and any other failure goes to
    /// [`handle_merge_exception`](Self::handle_merge_exception) unless
    /// exceptions are suppressed.
    fn run_merge_thread(&self, thread: Arc<MergeThread>) {
        let _ = thread.thread_id.set(std::thread::current().id());
        CURRENT_MERGE_THREAD.with(|current| *current.borrow_mut() = Some(Arc::clone(&thread)));
        let _terminate = TerminateOnDrop(Arc::clone(&thread));
        let run_override = thread
            .run_override
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(run) = run_override {
            run(&thread);
            return;
        }
        let Some(merge_source) = thread.merge_source() else {
            return;
        };

        // `catch (Throwable exc)` (`ConcurrentMergeScheduler.java:757`): an
        // error, or a panic — this port's carrier of Java's unchecked
        // throwables — goes to `handleMergeException`.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
            if self.verbose() {
                self.message(&format!("merge thread {} start", thread.get_name()));
            }
            self.do_merge(&merge_source, thread.merge.clone())?;
            if self.verbose() {
                let merge = &thread.merge;
                let rate_limiter = &thread.rate_limiter;
                self.message(&format!(
                    "merge thread {} merge segment [{}] done estSize={:.1} MB (written={:.1} MB) runTime={:.1}s (stopped={:.1}s, paused={:.1}s) rate={}",
                    thread.get_name(),
                    Self::get_segment_name(merge),
                    bytes_to_mb(merge.estimated_merge_bytes),
                    bytes_to_mb(rate_limiter.get_total_bytes_written()),
                    ns_to_sec(now_ns() - merge.merge_start_ns()),
                    ns_to_sec(rate_limiter.get_total_stopped_ns()),
                    ns_to_sec(rate_limiter.get_total_paused_ns()),
                    rate_to_string(rate_limiter.get_mb_per_sec())
                ));
            }
            self.run_on_merge_finished(&merge_source, &thread.merge, &thread.rate_limiter)?;
            if self.verbose() {
                self.message(&format!("merge thread {} end", thread.get_name()));
            }
            Ok(())
        }));
        let result = match outcome {
            Ok(result) => result,
            Err(payload) => Err(crate::util::concurrent::panic_to_error(&*payload)),
        };

        drop(merge_source);
        if let Err(exc) = result {
            if matches!(&exc.kind, LuceneErrorKind::MergeAborted(_)) {
                // OK to ignore.
            } else if !self.shared.suppress_exceptions.load(Ordering::Acquire) {
                // suppressExceptions is normally only set during testing.
                self.handle_merge_exception(exc);
            }
        }
    }

    /// Called by a merge thread once its merge is done: lets the scheduler run
    /// new merges, then drops the thread from the active set, re-rates the
    /// rest and wakes any stalled producer.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.runOnMergeFinished(MergeSource, OneMerge, MergeRateLimiter)`
    /// (`ConcurrentMergeScheduler.java:682-708`). The merge call and the
    /// thread bookkeeping run under one hold of the monitor, otherwise a
    /// stalling decision could miss a pending merge.
    ///
    /// # Errors
    ///
    /// Propagates what scheduling the new merges raised, except an
    /// already-closed writer, which Java ignores; an `IOException` is wrapped
    /// in an `UncheckedIOException`, as Java's method declares none.
    pub fn run_on_merge_finished(
        &self,
        merge_source: &Arc<dyn MergeSource>,
        merge: &OneMerge,
        rate_limiter: &MergeRateLimiter,
    ) -> Result<()> {
        let _ = (merge, rate_limiter);
        let mut state = self.monitor();
        debug_assert!(
            state.merge_threads.iter().any(|t| t.is_current_thread()),
            "caller is not a merge thread"
        );
        IOUtils::try_finally(
            &mut state,
            |state| {
                // Let CMS run new merges if necessary.
                match self.merge_locked(state, merge_source, MergeTrigger::MergeFinished) {
                    Err(error) if matches!(error.kind(), LuceneErrorKind::AlreadyClosed { .. }) => {
                        // OK
                        Ok(())
                    }
                    Err(error) if error.is_io_exception() => {
                        Err(LuceneError::unchecked_io_exception(error))
                    }
                    other => other,
                }
            },
            // The `finally` (`ConcurrentMergeScheduler.java:701-708`).
            |state| {
                Self::remove_merge_thread_locked(state);
                self.update_merge_threads_locked(state)?;
                // In case we had stalled indexing, we can now wake up and
                // possibly unstall.
                self.shared.monitor_cond.notify_all();
                Ok(())
            },
        )
    }

    /// Called when an error escapes a merge thread.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.handleMergeException(Throwable)`
    /// (`ConcurrentMergeScheduler.java:770-772`), which throws
    /// `MergePolicy.MergeException` out of the merge thread's `run()`, where
    /// the JVM reports it as an uncaught exception and the thread dies. The
    /// Rust counterpart of an uncaught exception ending a thread is a panic on
    /// that thread, so this panics with the `MergeException` — after the
    /// writer has already recorded the failure (`IndexWriter.merge` turns it
    /// into a tragic event before rethrowing). An override installed with
    /// [`set_handle_merge_exception_override`](Self::set_handle_merge_exception_override)
    /// replaces this, as a subclass's override does.
    ///
    /// **Divergence from Lucene 10.6.1 (user-approved).** An uncaught Java
    /// exception ends only the merge thread. A Rust panic ends only the thread
    /// as well when the crate is built with `panic = "unwind"` (the default),
    /// but under `panic = "abort"` it ends the whole process. An application
    /// built with `panic = "abort"` that must survive a failed merge installs
    /// an override.
    ///
    /// # Panics
    ///
    /// Panics with the merge exception when no override is installed, as Java
    /// throws it. Under `panic = "abort"` this aborts the process.
    pub fn handle_merge_exception(&self, exc: LuceneError) {
        let hook = self
            .shared
            .handle_merge_exception_override
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match hook {
            Some(hook) => hook(exc),
            None => Self::default_handle_merge_exception(exc),
        }
    }

    /// `ConcurrentMergeScheduler.handleMergeException(Throwable)` itself,
    /// which an override reaches as `super.handleMergeException(exc)`:
    /// `throw new MergePolicy.MergeException(exc)`.
    ///
    /// # Panics
    ///
    /// Always, with the merge exception, as Java throws it.
    pub fn default_handle_merge_exception(exc: LuceneError) -> ! {
        // `new MergePolicy.MergeException(exc)`: its message is
        // `exc.toString()`, and the panic carries the exception's own
        // `toString()`, which a runner reads back as that class.
        panic!(
            "org.apache.lucene.index.MergePolicy$MergeException: {}",
            crate::util::concurrent::throwable_to_string(&exc)
        )
    }

    /// Swallows merge failures instead of reporting them.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.setSuppressExceptions()`, which
    /// Lucene exposes to its tests through `TestSecrets`.
    pub fn set_suppress_exceptions(&self) {
        if self.verbose() {
            self.message("will suppress merge exceptions");
        }
        self.shared
            .suppress_exceptions
            .store(true, Ordering::Release);
    }

    /// Reports merge failures again.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.clearSuppressExceptions()`.
    pub fn clear_suppress_exceptions(&self) {
        if self.verbose() {
            self.message("will not suppress merge exceptions");
        }
        self.shared
            .suppress_exceptions
            .store(false, Ordering::Release);
    }

    /// Returns whether a merge of comparable size is already running and has
    /// been running long enough to count as a backlog.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.isBacklog(long, OneMerge)`
    /// (`ConcurrentMergeScheduler.java:802-823`). Java compares the `OneMerge`
    /// objects by identity; a clone here shares its identity with the merge it
    /// was cloned from ([`OneMerge::is_same_merge`]).
    fn is_backlog(state: &CmsState, now: i64, merge: &OneMerge) -> bool {
        let merge_mb = bytes_to_mb(merge.estimated_merge_bytes);
        for merge_thread in &state.merge_threads {
            let merge_start_ns = merge_thread.merge.merge_start_ns();
            if merge_thread.is_alive()
                && !merge_thread.merge.is_same_merge(merge)
                && merge_start_ns != -1
                && (merge_thread.merge.estimated_merge_bytes as f64)
                    >= MIN_BIG_MERGE_MB * 1024.0 * 1024.0
                && ns_to_sec(now - merge_start_ns) > 3.0
            {
                let other_merge_mb = bytes_to_mb(merge_thread.merge.estimated_merge_bytes);
                let ratio = other_merge_mb / merge_mb;
                if ratio > 0.3 && ratio < 3.0 {
                    return true;
                }
            }
        }
        false
    }

    /// Tunes the IO throttle when a new merge starts.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.updateIOThrottle(OneMerge, MergeRateLimiter)`
    /// (`ConcurrentMergeScheduler.java:826-924`): a simple closed loop in
    /// which a new backlog raises the target rate by 20% up to
    /// [`MAX_MERGE_MB_PER_SEC`], no backlog lowers it by 10% down to
    /// [`MIN_MERGE_MB_PER_SEC`], and an existing backlog leaves it alone.
    fn update_io_throttle_locked(
        &self,
        state: &mut CmsState,
        new_merge: &OneMerge,
        rate_limiter: &MergeRateLimiter,
    ) -> Result<()> {
        if !state.do_auto_io_throttle {
            return Ok(());
        }

        let merge_mb = bytes_to_mb(new_merge.estimated_merge_bytes);
        if merge_mb < MIN_BIG_MERGE_MB {
            // Only watch non-trivial merges for throttling; this is safe
            // because the MP must eventually have to do larger merges.
            return Ok(());
        }

        let now = now_ns();

        // Simplistic closed-loop feedback control: if we find any other
        // similarly sized merges running, then we are falling behind, so we
        // bump up the IO throttle, else we lower it.
        let new_backlog = Self::is_backlog(state, now, new_merge);

        let mut cur_backlog = false;

        if !new_backlog {
            if state.merge_threads.len() as i64 > i64::from(state.max_thread_count) {
                // If there are already more than the maximum merge threads
                // allowed, count that as backlog.
                cur_backlog = true;
            } else {
                // Now see if any still-running merges are backlog'd.
                for merge_thread in &state.merge_threads {
                    if Self::is_backlog(state, now, &merge_thread.merge) {
                        cur_backlog = true;
                        break;
                    }
                }
            }
        }

        let cur_mb_per_sec = state.target_mb_per_sec;

        if new_backlog {
            // This new merge adds to the backlog: increase IO throttle by 20%.
            state.target_mb_per_sec *= 1.20;
            if state.target_mb_per_sec > MAX_MERGE_MB_PER_SEC {
                state.target_mb_per_sec = MAX_MERGE_MB_PER_SEC;
            }
            if self.verbose() {
                if cur_mb_per_sec == state.target_mb_per_sec {
                    self.message(&format!(
                        "io throttle: new merge backlog; leave IO rate at ceiling {:.1} MB/sec",
                        state.target_mb_per_sec
                    ));
                } else {
                    self.message(&format!(
                        "io throttle: new merge backlog; increase IO rate to {:.1} MB/sec",
                        state.target_mb_per_sec
                    ));
                }
            }
        } else if cur_backlog {
            // We still have an existing backlog; leave the rate as is.
            if self.verbose() {
                self.message(&format!(
                    "io throttle: current merge backlog; leave IO rate at {:.1} MB/sec",
                    state.target_mb_per_sec
                ));
            }
        } else {
            // We are not falling behind: decrease IO throttle by 10%.
            state.target_mb_per_sec /= 1.10;
            if state.target_mb_per_sec < MIN_MERGE_MB_PER_SEC {
                state.target_mb_per_sec = MIN_MERGE_MB_PER_SEC;
            }
            if self.verbose() {
                if cur_mb_per_sec == state.target_mb_per_sec {
                    self.message(&format!(
                        "io throttle: no merge backlog; leave IO rate at floor {:.1} MB/sec",
                        state.target_mb_per_sec
                    ));
                } else {
                    self.message(&format!(
                        "io throttle: no merge backlog; decrease IO rate to {:.1} MB/sec",
                        state.target_mb_per_sec
                    ));
                }
            }
        }

        let rate = if new_merge.max_num_segments() != -1 {
            state.force_merge_mb_per_sec
        } else {
            state.target_mb_per_sec
        };
        rate_limiter.set_mb_per_sec(rate)?;
        self.target_mb_per_sec_changed();
        Ok(())
    }

    /// Hook called after the auto throttle moved.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.targetMBPerSecChanged()`, whose
    /// body is empty and which exists so a subclass can observe the change.
    pub fn target_mb_per_sec_changed(&self) {}

    /// Returns the segment name of a merge, or `_na_` before the writer has
    /// named it.
    ///
    /// Equivalent to `ConcurrentMergeScheduler.getSegmentName(OneMerge)`.
    pub fn get_segment_name(merge: &OneMerge) -> String {
        merge
            .info()
            .as_ref()
            .map(|info| info.info.name.clone())
            .unwrap_or_else(|| "_na_".to_string())
    }

    /// `merge` under a held monitor.
    ///
    /// Equivalent to the body of the `synchronized`
    /// `ConcurrentMergeScheduler.merge(MergeSource, MergeTrigger)`
    /// (`ConcurrentMergeScheduler.java:545-604`).
    fn merge_locked(
        &self,
        state: &mut CmsMonitor<'_>,
        merge_source: &Arc<dyn MergeSource>,
        trigger: MergeTrigger,
    ) -> Result<()> {
        if trigger == MergeTrigger::Closing {
            // Disable throttling on close.
            state.target_mb_per_sec = MAX_MERGE_MB_PER_SEC;
            self.update_merge_threads_locked(state)?;
        }

        // First, quickly run through the newly proposed merges and add any
        // orthogonal merges (ie a merge not involving segments already pending
        // to be merged) to the queue. If we are way behind on merging, many of
        // these newly proposed merges will likely already be registered.
        if self.verbose() {
            self.message("now merge");
            self.message(&format!("  index(source): {merge_source}"));
        }

        // Iterate, pulling from the IndexWriter's queue of pending merges,
        // until it's empty.
        while self.maybe_stall_locked(state, merge_source)? {
            let Some(merge) = merge_source.get_next_merge()? else {
                if self.verbose() {
                    self.message("  no more merges pending; now return");
                }
                return Ok(());
            };

            let launched = IOUtils::try_block(|| {
                // OK to spawn a new merge thread to handle this merge.
                let new_merge_thread =
                    self.get_merge_thread_locked(state, Arc::clone(merge_source), merge.clone())?;
                state.merge_threads.push(Arc::clone(&new_merge_thread));

                self.update_io_throttle_locked(
                    state,
                    &new_merge_thread.merge,
                    &new_merge_thread.rate_limiter,
                )?;

                if self.verbose() {
                    self.message(&format!(
                        "    launch new thread [{}]",
                        new_merge_thread.get_name()
                    ));
                }

                self.start_merge_thread(&new_merge_thread)?;
                self.update_merge_threads_locked(state)
            });
            // `finally { if (!success) { mergeSource.onMergeFinished(merge); } }`
            // (`ConcurrentMergeScheduler.java:599-603`): whatever fails, a
            // panic included, hands the merge back to its source.
            if let Err(thrown) = launched {
                merge_source.on_merge_finished(&merge);
                return Err(thrown.rethrow());
            }
        }
        Ok(())
    }

    /// Renders the scheduler as Java's `toString()` does, under the simple
    /// class name `simple_name` (`getClass().getSimpleName()`).
    fn to_string_as(&self, simple_name: &str) -> String {
        let state = self.lock();
        format!(
            "{simple_name}: maxThreadCount={}, maxMergeCount={}, ioThrottle={}",
            state.max_thread_count, state.max_merge_count, state.do_auto_io_throttle
        )
    }
}

/// Renders a throttle rate the way the info stream does.
///
/// Equivalent to `ConcurrentMergeScheduler.rateToString(double)`.
pub fn rate_to_string(mb_per_sec: f64) -> String {
    if mb_per_sec == 0.0 {
        "stopped".to_string()
    } else if mb_per_sec == f64::INFINITY {
        "unlimited".to_string()
    } else {
        format!("{mb_per_sec:.1} MB/sec")
    }
}

/// Returns a monotonic nanosecond reading, the counterpart of Java's
/// `System.nanoTime()`.
///
/// `OneMerge::merge_start_ns` and every elapsed-time comparison in this module
/// are taken from this one clock, so they are always comparable.
pub fn now_ns() -> i64 {
    static ORIGIN: std::sync::LazyLock<std::time::Instant> =
        std::sync::LazyLock::new(std::time::Instant::now);
    ORIGIN.elapsed().as_nanos().min(i64::MAX as u128) as i64
}

/// Returns the wall-clock time in milliseconds, Java's
/// `System.currentTimeMillis()`.
pub(crate) fn current_time_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// Converts nanoseconds to seconds.
///
/// Equivalent to `ConcurrentMergeScheduler.nsToSec(long)`.
pub fn ns_to_sec(ns: i64) -> f64 {
    ns as f64 / 1_000_000_000.0
}

/// Converts bytes to megabytes.
///
/// Equivalent to `ConcurrentMergeScheduler.bytesToMB(long)`.
pub fn bytes_to_mb(bytes: i64) -> f64 {
    bytes as f64 / 1024.0 / 1024.0
}

impl fmt::Display for ConcurrentMergeScheduler {
    /// Equivalent to `ConcurrentMergeScheduler.toString()`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_string_as("ConcurrentMergeScheduler"))
    }
}

impl fmt::Debug for ConcurrentMergeScheduler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl MergeScheduler for ConcurrentMergeScheduler {
    /// This scheduler answers with itself: Java's `instanceof
    /// ConcurrentMergeScheduler` on it is `true`.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    /// Equivalent to `ConcurrentMergeScheduler.merge(MergeSource, MergeTrigger)`
    /// (`ConcurrentMergeScheduler.java:545-604`): starts one merge thread per
    /// pending merge, stalling the caller while too many are running, and
    /// returns without waiting for them.
    fn merge(&self, merge_source: Arc<dyn MergeSource>, trigger: MergeTrigger) -> Result<()> {
        self.merge_locked(&mut self.monitor(), &merge_source, trigger)
    }

    /// Equivalent to `ConcurrentMergeScheduler.wrapForMerge(OneMerge, Directory)`
    /// (`ConcurrentMergeScheduler.java:289-312`): every output the merge
    /// creates is rate-limited by the calling merge thread's limiter. The
    /// limiter is per thread, so with several merges running the combined IO
    /// rate can exceed the target.
    fn wrap_for_merge(
        &self,
        merge: &OneMerge,
        directory: Arc<dyn Directory>,
    ) -> Result<Arc<dyn Directory>> {
        let _ = merge;
        let rate_limiter = CURRENT_MERGE_THREAD.with(|current| {
            current
                .borrow()
                .as_ref()
                .map(|thread| Arc::clone(&thread.rate_limiter))
        });
        match rate_limiter {
            Some(rate_limiter) => Ok(Arc::new(RateLimitedMergeDirectory {
                inner: directory,
                rate_limiter,
            })),
            // `throw new AssertionError("wrapForMerge should be called from
            // MergeThread. Current thread: " + mergeThread)`
            // (`ConcurrentMergeScheduler.java:290-293`).
            None => Err(LuceneError::from(LuceneErrorKind::AssertionError(format!(
                "wrapForMerge should be called from MergeThread. Current thread: {}",
                current_thread_to_string()
            )))),
        }
    }

    fn same_thread_executor(&self) -> &Arc<SameThreadExecutorService> {
        &self.shared.executor
    }

    /// Equivalent to `ConcurrentMergeScheduler.getIntraMergeExecutor(OneMerge)`
    /// (`ConcurrentMergeScheduler.java:277-285`): a merge estimated below
    /// `MIN_BIG_MERGE_MB` gets the base same-thread executor, a bigger one
    /// the scheduler's `CachedExecutor`.
    ///
    /// Java asserts `intraMergeExecutor != null` (`scaledExecutor is not
    /// initialized`); the assertion is a `debug_assert!`, the port's form of a
    /// Java `assert`. With assertions off, Java returns the `null` field for a
    /// big merge, which is `None` here.
    ///
    /// # Errors
    ///
    /// Never fails; the `Result` is the base method's.
    fn get_intra_merge_executor(&self, merge: &OneMerge) -> Result<Option<Arc<dyn Executor>>> {
        let hook = self
            .shared
            .intra_merge_executor_override
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(hook) = hook {
            return hook(self, merge);
        }
        let executor = self
            .shared
            .intra_merge_executor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        debug_assert!(executor.is_some(), "scaledExecutor is not initialized");
        // don't do multithreaded merges for small merges
        if (merge.estimated_merge_bytes as f64) < MIN_BIG_MERGE_MB * 1024.0 * 1024.0 {
            return Ok(Some(
                Arc::clone(self.same_thread_executor()) as Arc<dyn Executor>
            ));
        }
        Ok(executor.map(|executor| executor as Arc<dyn Executor>))
    }

    /// Equivalent to `ConcurrentMergeScheduler.close()`
    /// (`ConcurrentMergeScheduler.java:467-477`): `super.close()` shuts the
    /// base executor down, [`sync`](ConcurrentMergeScheduler::sync) waits for
    /// the merge threads, and, even when that fails, the intra-merge executor
    /// is shut down.
    fn close(&self) -> Result<()> {
        let hook = self
            .shared
            .close_override
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match hook {
            Some(hook) => hook(self),
            None => self.default_close(),
        }
    }

    /// Equivalent to `ConcurrentMergeScheduler.initialize(InfoStream, Directory)`
    /// (`ConcurrentMergeScheduler.java:536-543`): records the info stream,
    /// resolves the auto-detected thread and merge counts, and creates the
    /// intra-merge executor once.
    fn initialize(
        &self,
        info_stream: Arc<dyn InfoStream>,
        directory: &Arc<dyn Directory>,
    ) -> Result<()> {
        let _ = directory;
        self.set_info_stream(info_stream);
        self.init_dynamic_defaults();
        let mut executor = self
            .shared
            .intra_merge_executor
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if executor.is_none() {
            *executor = Some(Arc::new(CachedExecutor::new(Arc::downgrade(&self.shared))));
        }
        Ok(())
    }

    fn set_info_stream(&self, info_stream: Arc<dyn InfoStream>) {
        ConcurrentMergeScheduler::set_info_stream(self, info_stream);
    }

    fn get_info_stream(&self) -> Option<Arc<dyn InfoStream>> {
        ConcurrentMergeScheduler::get_info_stream(self)
    }
}

/// `Thread.currentThread().toString()`: `Thread[#id,name,priority,group]`.
///
/// The id is the number of the Rust thread, which, as `Thread.threadId()`,
/// counts the threads of the process from the main thread, 1. A Rust thread
/// has neither a priority nor a group, so they are those of a JVM thread
/// nobody changed: `Thread.NORM_PRIORITY` and the group `main`. A thread
/// without a name gets one of the shape the JVM generates, `Thread-<n>`.
fn current_thread_to_string() -> String {
    let thread = std::thread::current();
    // `ThreadId` shows its number only through `Debug`, `ThreadId(<n>)`.
    let id: String = format!("{:?}", thread.id())
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    match thread.name() {
        Some(name) => format!("Thread[#{id},{name},5,main]"),
        None => format!("Thread[#{id},Thread-{id},5,main]"),
    }
}

/// A pool that hands each command to an idle thread, or starts one, up to a
/// maximum, and lets an idle thread exit after a keep-alive.
///
/// Equivalent to the `java.util.concurrent.ThreadPoolExecutor` that
/// `ConcurrentMergeScheduler.CachedExecutor` constructs
/// (`ConcurrentMergeScheduler.java:960-968`):
/// `new ThreadPoolExecutor(0, 1024, 1L, TimeUnit.MINUTES, new SynchronousQueue<>(),
/// new NamedThreadFactory("CachedExecutor"))`
/// with the default `AbortPolicy`. With no core threads and a
/// `SynchronousQueue`, `execute` hands the command to a thread waiting for
/// work (the most recent one, as the non-fair queue does), otherwise starts a
/// thread while fewer than `maximumPoolSize` exist, and otherwise rejects it;
/// a thread that waits `keepAliveTime` without work exits. After
/// [`shutdown`](Self::shutdown) every command is rejected and the idle threads
/// exit; running commands finish. A command that panics ends its thread, as a
/// Java task that throws ends its worker.
struct CachedThreadPool {
    state: Arc<Mutex<PoolState>>,
    maximum_pool_size: usize,
    keep_alive: Duration,
    /// Names the threads the pool starts, Java's `threadFactory`.
    thread_factory: NamedThreadFactory,
}

/// The pool's bookkeeping, guarded as Java's `mainLock` and `ctl` guard it.
struct PoolState {
    /// The threads waiting for work, each with the slot a command is handed
    /// through; the last one waited most recently.
    idle: Vec<(u64, std::sync::mpsc::SyncSender<crate::search::Command>)>,
    /// The number of live pool threads, Java's `workerCount`.
    pool_size: usize,
    /// Set by `shutdown`, Java's `SHUTDOWN` run state.
    shut_down: bool,
    /// The number of commands that have ended, Java's `completedTaskCount`
    /// with the `completedTasks` of the live workers.
    completed_tasks: u64,
    /// The identity of the next idle slot.
    next_id: u64,
    /// Test hook: the next thread start fails, as `Thread.start` can.
    #[cfg(test)]
    fail_spawn: bool,
    /// Test hook: a thread that has decided to exit after its keep-alive
    /// waits here twice before it returns.
    #[cfg(test)]
    exit_pause: Option<Arc<std::sync::Barrier>>,
}

impl CachedThreadPool {
    /// Equivalent to `new ThreadPoolExecutor(0, maximumPoolSize, keepAlive,
    /// …, new SynchronousQueue<>(), threadFactory)`.
    fn new(
        maximum_pool_size: usize,
        keep_alive: Duration,
        thread_factory: NamedThreadFactory,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(PoolState {
                idle: Vec::new(),
                pool_size: 0,
                shut_down: false,
                completed_tasks: 0,
                next_id: 0,
                #[cfg(test)]
                fail_spawn: false,
                #[cfg(test)]
                exit_pause: None,
            })),
            maximum_pool_size,
            keep_alive,
            thread_factory,
        }
    }

    /// Equivalent to `ThreadPoolExecutor.reject(Runnable)` under the default
    /// `AbortPolicy`, whose message is `"Task " + r + " rejected from " +
    /// executor`.
    ///
    /// The task is rendered as the lambda `CachedExecutor.execute` submits,
    /// `<class>$$Lambda/<address of the hidden class>@<identity hash>`, and the
    /// pool as `ThreadPoolExecutor.toString()` does. The addresses and hashes,
    /// which differ from one JVM run to the next, are those of the Rust code
    /// and values; see
    /// [`java_object_to_string`](crate::index::index_reader::java_object_to_string).
    fn reject(
        &self,
        command: crate::search::Command,
        state: &PoolState,
    ) -> crate::search::RejectedExecutionException {
        use crate::index::index_reader::java_object_to_string;

        let task = java_object_to_string(
            &format!(
                "org.apache.lucene.index.ConcurrentMergeScheduler$CachedExecutor$$Lambda/0x{:016x}",
                <CachedExecutor as Executor>::execute as *const () as usize
            ),
            &*command,
        );
        let executor = java_object_to_string(
            "java.util.concurrent.ThreadPoolExecutor",
            Arc::as_ref(&self.state),
        );
        let run_state = match (state.shut_down, state.pool_size) {
            (false, _) => "Running",
            (true, 0) => "Terminated",
            (true, _) => "Shutting down",
        };
        // A `SynchronousQueue` holds nothing, so no task is ever queued.
        let message = format!(
            "Task {task} rejected from {executor}[{run_state}, pool size = {}, active threads = \
             {}, queued tasks = 0, completed tasks = {}]",
            state.pool_size,
            state.pool_size - state.idle.len(),
            state.completed_tasks
        );
        crate::search::RejectedExecutionException { command, message }
    }

    /// Equivalent to `ThreadPoolExecutor.execute(Runnable)`.
    fn execute(
        &self,
        command: crate::search::Command,
    ) -> std::result::Result<(), crate::search::RejectedExecutionException> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.shut_down {
            return Err(self.reject(command, &state));
        }
        // `SynchronousQueue.offer`: succeeds only when a thread is waiting.
        if let Some((_, slot)) = state.idle.pop() {
            drop(state);
            // The thread was taken off the idle list under the lock, so it
            // still holds its receiver and will take this command.
            if let Err(std::sync::mpsc::TrySendError::Full(command))
            | Err(std::sync::mpsc::TrySendError::Disconnected(command)) = slot.try_send(command)
            {
                // Unreachable: a slot carries at most one command and its
                // thread leaves the idle list before it drops the receiver.
                return Err(crate::search::RejectedExecutionException {
                    command,
                    message: "Task rejected: idle worker vanished".to_string(),
                });
            }
            return Ok(());
        }
        // `addWorker(command, false)`.
        if state.pool_size >= self.maximum_pool_size {
            return Err(self.reject(command, &state));
        }
        state.pool_size += 1;
        #[cfg(test)]
        let fail_spawn = std::mem::take(&mut state.fail_spawn);
        drop(state);
        // Java's factory names the thread before it is started, so a start
        // that fails still consumes a number.
        let name = self.thread_factory.next_thread_name();
        // The first command rides in a slot so that a thread that cannot be
        // started hands it back, as Java's caller still holds it.
        let first = Arc::new(Mutex::new(Some(command)));
        let worker_first = Arc::clone(&first);
        let pool = Arc::clone(&self.state);
        let keep_alive = self.keep_alive;
        let worker = move || {
            let command = worker_first
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(command) = command {
                Self::run_worker(&pool, command, keep_alive);
            }
        };
        #[cfg(test)]
        let started = if fail_spawn {
            drop(worker);
            Err(std::io::Error::other("injected thread start failure"))
        } else {
            std::thread::Builder::new()
                .name(name)
                .spawn(crate::util::concurrent::with_thread_start_context(worker))
        };
        #[cfg(not(test))]
        let started = std::thread::Builder::new()
            .name(name)
            .spawn(crate::util::concurrent::with_thread_start_context(worker));
        if let Err(error) = started {
            // `addWorkerFailed`, then `reject(command)`.
            self.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pool_size -= 1;
            let command = first
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .expect("a thread that never started never took its command");
            return Err(crate::search::RejectedExecutionException {
                command,
                message: format!("Task rejected: a pool thread could not be started: {error}"),
            });
        }
        Ok(())
    }

    /// Equivalent to `ThreadPoolExecutor.runWorker`: runs the first command,
    /// then waits up to `keep_alive` for each next one.
    ///
    /// A thread that decides to exit lowers the pool size in the same
    /// critical section as that decision, as `getTask` does with
    /// `compareAndDecrementWorkerCount`; a panicking command lowers it while
    /// unwinding, as `processWorkerExit` does for a worker that completed
    /// abruptly.
    ///
    /// **Divergence from Lucene 10.6.1.** After a task that throws, Java's
    /// `processWorkerExit` starts a replacement worker with no first task,
    /// which waits out the keep-alive and exits. This port starts none: the
    /// replacement takes no command it would not otherwise have been given a
    /// fresh thread for, so no command runs differently.
    fn run_worker(pool: &Mutex<PoolState>, first: crate::search::Command, keep_alive: Duration) {
        /// Lowers the pool size when a command panics.
        struct AbruptExit<'a>(&'a Mutex<PoolState>);
        impl Drop for AbruptExit<'_> {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
                    state.completed_tasks += 1;
                    state.pool_size -= 1;
                }
            }
        }
        let _abrupt_exit = AbruptExit(pool);
        let mut task = Some(first);
        while let Some(command) = task.take() {
            command();
            // `getTask()`: wait on the queue for the keep-alive time.
            let (slot, receiver) = std::sync::mpsc::sync_channel(1);
            let id = {
                let mut state = pool.lock().unwrap_or_else(PoisonError::into_inner);
                state.completed_tasks += 1;
                if state.shut_down {
                    state.pool_size -= 1;
                    return;
                }
                let id = state.next_id;
                state.next_id += 1;
                state.idle.push((id, slot));
                id
            };
            task = match receiver.recv_timeout(keep_alive) {
                Ok(command) => Some(command),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    // `shutdown` dropped this thread's slot.
                    pool.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .pool_size -= 1;
                    None
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    let mut state = pool.lock().unwrap_or_else(PoisonError::into_inner);
                    match state.idle.iter().position(|(slot_id, _)| *slot_id == id) {
                        Some(position) => {
                            state.idle.remove(position);
                            state.pool_size -= 1;
                            #[cfg(test)]
                            {
                                let pause = state.exit_pause.clone();
                                drop(state);
                                if let Some(pause) = pause {
                                    pause.wait();
                                    pause.wait();
                                }
                            }
                            None
                        }
                        // `execute` took this thread off the idle list and is
                        // handing it a command.
                        None => {
                            drop(state);
                            let next = receiver.recv().ok();
                            if next.is_none() {
                                pool.lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .pool_size -= 1;
                            }
                            next
                        }
                    }
                }
            };
        }
    }

    /// Equivalent to `ThreadPoolExecutor.shutdown()`: no new command is
    /// accepted and the idle threads exit.
    fn shutdown(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.shut_down = true;
        // Dropping the slots wakes every idle thread, as Java's
        // `interruptIdleWorkers` does.
        state.idle.clear();
    }

    /// The number of live pool threads, Java's `getPoolSize()`.
    #[cfg(test)]
    fn pool_size(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pool_size
    }
}

/// The executor a [`ConcurrentMergeScheduler`] gives big merges for their
/// intra-merge work.
///
/// Equivalent to the private `ConcurrentMergeScheduler.CachedExecutor`
/// (`ConcurrentMergeScheduler.java:955-1011`): a command runs on a pool thread
/// while fewer pool threads are active than `maxThreadCount - mergeThreads - 1`,
/// and on the calling thread otherwise. A pool command that fails is handed to
/// `handleMergeException` unless exceptions are suppressed.
///
/// **Divergence from Lucene 10.6.1.** A Java command fails by throwing a
/// `Throwable`, which `CachedExecutor` catches and hands to
/// `handleMergeException`; a Rust command fails by panicking, so the panic is
/// caught and handed on as a [`LuceneErrorKind::Merge`] carrying its message.
/// Rust has no other way for an infallible command to fail.
struct CachedExecutor {
    /// Equivalent to `CachedExecutor.activeCount`.
    active_count: Arc<std::sync::atomic::AtomicI32>,
    /// Equivalent to `CachedExecutor.executor`.
    executor: CachedThreadPool,
    /// The scheduler whose monitor admits a command, as Java synchronises on
    /// `ConcurrentMergeScheduler.this`.
    scheduler: std::sync::Weak<CmsShared>,
}

impl CachedExecutor {
    /// Equivalent to `CachedExecutor()` (`ConcurrentMergeScheduler.java:960-968`):
    /// the pool's threads are named `CachedExecutor-<pool>-thread-<n>`.
    fn new(scheduler: std::sync::Weak<CmsShared>) -> Self {
        Self {
            active_count: Arc::new(std::sync::atomic::AtomicI32::new(0)),
            executor: CachedThreadPool::new(
                1024,
                Duration::from_secs(60),
                NamedThreadFactory::new("CachedExecutor"),
            ),
            scheduler,
        }
    }

    /// Equivalent to `CachedExecutor.shutdown()`.
    fn shutdown(&self) {
        self.executor.shutdown();
    }
}

impl Executor for CachedExecutor {
    /// Equivalent to `CachedExecutor.execute(Runnable)`
    /// (`ConcurrentMergeScheduler.java:977-1009`).
    ///
    /// # Errors
    ///
    /// Returns the pool's [`RejectedExecutionException`](crate::search::RejectedExecutionException)
    /// once the scheduler has shut it down, as Java's `executor.execute`
    /// throws it; as in Java, the admission count taken for the command is
    /// not given back.
    fn execute(
        &self,
        command: crate::search::Command,
    ) -> std::result::Result<(), crate::search::RejectedExecutionException> {
        // **Divergence from Lucene 10.6.1.** Java's inner class holds a strong
        // reference to its `ConcurrentMergeScheduler`, which therefore cannot
        // be gone. The port's scheduler state owns this executor, so the
        // executor refers back through a `Weak` to avoid an `Arc` cycle; once
        // the scheduler is dropped no thread can be admitted against its
        // monitor, and the command runs on the calling thread, as Java's
        // `else` branch runs it when no thread is available.
        let Some(shared) = self.scheduler.upgrade() else {
            command();
            return Ok(());
        };
        // we need to check if a thread is available before submitting the task
        // to the executor; synchronize on CMS to get an accurate count of
        // current threads
        let is_thread_available = {
            let state = shared
                .monitor
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let max = state.max_thread_count - state.merge_threads.len() as i32 - 1;
            let value = self.active_count.load(Ordering::Acquire);
            if value < max {
                self.active_count.fetch_add(1, Ordering::AcqRel);
                debug_assert!(
                    self.active_count.load(Ordering::Acquire) > 0,
                    "active count must be greater than 0 after increment"
                );
                true
            } else {
                false
            }
        };
        if !is_thread_available {
            command();
            return Ok(());
        }
        // The command rides in a slot so that a rejection hands back the
        // caller's own command, which Java's caller still holds.
        let slot = Arc::new(Mutex::new(Some(command)));
        let task_slot = Arc::clone(&slot);
        let active_count = Arc::clone(&self.active_count);
        let scheduler = ConcurrentMergeScheduler { shared };
        let task: crate::search::Command = Box::new(move || {
            /// Java's `finally { activeCount.decrementAndGet(); }`, which runs
            /// even when `handleMergeException` throws.
            struct Release(Arc<std::sync::atomic::AtomicI32>);
            impl Drop for Release {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::AcqRel);
                    debug_assert!(
                        self.0.load(Ordering::Acquire) >= 0,
                        "unexpected negative active count"
                    );
                }
            }
            let _release = Release(active_count);
            let command = task_slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            let Some(command) = command else {
                return;
            };
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(command));
            if let Err(payload) = outcome {
                // suppressExceptions is normally only set during testing.
                if !scheduler.shared.suppress_exceptions.load(Ordering::Acquire) {
                    let message = payload
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_string()))
                        .unwrap_or_else(|| "intra-merge task panicked".to_string());
                    // Panics as Java's `handleMergeException` throws, ending
                    // this pool thread.
                    scheduler
                        .handle_merge_exception(LuceneError::from(LuceneErrorKind::Merge(message)));
                }
            }
        });
        self.executor.execute(task).map_err(|rejected| {
            let command = slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .expect("a rejected command was never run");
            crate::search::RejectedExecutionException {
                command,
                message: rejected.message,
            }
        })
    }
}

/// The directory a [`ConcurrentMergeScheduler`] merge writes through: every
/// output it creates is throttled by the merge thread's rate limiter.
///
/// Equivalent to the anonymous `FilterDirectory` subclass
/// `ConcurrentMergeScheduler.wrapForMerge` returns
/// (`ConcurrentMergeScheduler.java:300-310`), which overrides only
/// `createOutput`.
struct RateLimitedMergeDirectory {
    inner: Arc<dyn Directory>,
    rate_limiter: Arc<MergeRateLimiter>,
}

impl Directory for RateLimitedMergeDirectory {
    fn list_all(&self) -> Result<Vec<String>> {
        self.inner.list_all()
    }

    fn delete_file(&self, name: &str) -> Result<()> {
        self.inner.delete_file(name)
    }

    fn file_length(&self, name: &str) -> Result<i64> {
        self.inner.file_length(name)
    }

    fn create_output(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        self.ensure_open()?;
        // This Directory is only supposed to be used during merging, so all
        // writes should have MERGE context, else there is a bug somewhere that
        // is failing to pass down the right IOContext.
        debug_assert_eq!(
            context.context(),
            crate::store::Context::Merge,
            "got context={:?}",
            context.context()
        );
        let rate_limiter: Arc<dyn crate::store::RateLimiter> = self.rate_limiter.clone();
        Ok(Box::new(RateLimitedIndexOutput::new(
            rate_limiter,
            self.inner.create_output(name, context)?,
        )))
    }

    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        self.inner.create_temp_output(prefix, suffix, context)
    }

    fn sync(&self, names: &[&str]) -> Result<()> {
        self.inner.sync(names)
    }

    fn sync_metadata(&self) -> Result<()> {
        self.inner.sync_metadata()
    }

    fn rename(&self, source: &str, dest: &str) -> Result<()> {
        self.inner.rename(source, dest)
    }

    fn open_input(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
        self.inner.open_input(name, context)
    }

    fn open_checksum_input(&self, name: &str) -> Result<Box<BufferedChecksumIndexInput>> {
        self.inner.open_checksum_input(name)
    }

    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
        self.inner.obtain_lock(name)
    }

    /// A no-op: the wrapper does not own the directory it shares, exactly as
    /// the writer's other shared-directory adapters.
    fn close(&self) -> Result<()> {
        Ok(())
    }

    fn get_pending_deletions(&self) -> Result<std::collections::HashSet<String>> {
        self.inner.get_pending_deletions()
    }

    fn ensure_open(&self) -> Result<()> {
        self.inner.ensure_open()
    }

    /// The `FilterDirectory.toString()` the anonymous class inherits
    /// (`FilterDirectory.java:114-117`): `getClass().getSimpleName() + "(" +
    /// in + ")"`, whose simple name is empty for an anonymous class, so the
    /// delegate is rendered in bare parentheses.
    fn directory_to_string(&self) -> String {
        format!("({})", self.inner.directory_to_string())
    }

    /// The anonymous class extends `FilterDirectory`
    /// (`ConcurrentMergeScheduler.java:300`): over its `in`. It is not an
    /// `FSDirectory`, so [`Directory::as_fs_directory`] keeps its default.
    fn as_filter_directory(&self) -> Option<&dyn Directory> {
        Some(self.inner.as_ref())
    }
}

/// How often the limiter is consulted, in milliseconds, when a rate is set.
///
/// Equivalent to `MergeRateLimiter.MIN_PAUSE_CHECK_MSEC`.
const MIN_PAUSE_CHECK_MSEC: i64 = 25;
/// Shortest pause the rate limiter bothers with.
///
/// Equivalent to `MergeRateLimiter.MIN_PAUSE_NS`.
const MIN_PAUSE: Duration = Duration::from_millis(2);
/// Longest single pause, so an aborted merge is noticed promptly.
///
/// Equivalent to `MergeRateLimiter.MAX_PAUSE_NS`.
const MAX_PAUSE: Duration = Duration::from_millis(250);

/// Why a merge thread was paused.
///
/// Equivalent to `org.apache.lucene.index.MergePolicy.OneMergeProgress.PauseReason`
/// (`MergePolicy.java:81-88`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseReason {
    /// Stopped, because the throughput rate was set to zero.
    Stopped,
    /// Temporarily paused, because the throughput rate was exceeded.
    Paused,
    /// Any other reason.
    Other,
}

impl PauseReason {
    /// Every reason, in declaration order.
    ///
    /// Equivalent to `PauseReason.values()`.
    pub const VALUES: [PauseReason; 3] = [Self::Stopped, Self::Paused, Self::Other];

    /// Returns the constant's name.
    ///
    /// Equivalent to `Enum.name()`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Stopped => "STOPPED",
            Self::Paused => "PAUSED",
            Self::Other => "OTHER",
        }
    }

    /// Returns the constant's position in [`VALUES`](Self::VALUES).
    ///
    /// Equivalent to `Enum.ordinal()`, the key order of the `EnumMap`
    /// `OneMergeProgress.pauseTimesNS` (`MergePolicy.java:94, 108-111`).
    pub fn ordinal(self) -> usize {
        match self {
            Self::Stopped => 0,
            Self::Paused => 1,
            Self::Other => 2,
        }
    }
}

/// The nanoseconds a merge spent paused, one counter per [`PauseReason`],
/// indexed by [`PauseReason::ordinal`].
///
/// Equivalent to `OneMergeProgress.pauseTimesNS`, an
/// `EnumMap<PauseReason, AtomicLong>` filled with one counter per reason when
/// the progress is created (`MergePolicy.java:94, 106-111`).
pub type PauseTimes = [AtomicI64; 3];

/// Throttles the bytes one merge writes, and lets the writer abort it.
///
/// Equivalent to `org.apache.lucene.index.MergeRateLimiter`.
#[derive(Debug)]
pub struct MergeRateLimiter {
    /// Target throughput in MB/s; `f64::INFINITY` means unthrottled.
    mb_per_sec: Mutex<f64>,
    /// How many bytes may pass before the limiter checks again.
    min_pause_check_bytes: AtomicI64,
    total_bytes_written: AtomicI64,
    /// The pause time per reason of the merge this limiter throttles.
    ///
    /// Equivalent to the `OneMergeProgress.pauseTimesNS` Java's limiter
    /// records into through `mergeProgress.pauseNanos` and reads back through
    /// `mergeProgress.getPauseTimes()` (`MergeRateLimiter.java:101-108,
    /// 160-165`). A limiter built with [`for_merge`](Self::for_merge) shares
    /// the merge's own counters, so `OneMerge::get_pause_times` reports them.
    pause_times_ns: Arc<PauseTimes>,
    /// The instant, on [`now_ns`]'s clock, that the merge may next write at.
    ///
    /// Equivalent to `MergeRateLimiter.lastNS`, an `AtomicLong` seeded with
    /// `0` and compared against `System.nanoTime()`.
    last_ns: Mutex<i64>,
    /// Whether the merge was aborted.
    ///
    /// Equivalent to `OneMergeProgress.aborted`, which Java's limiter reads
    /// through `mergeProgress.isAborted()`. A limiter built with
    /// [`for_merge`](Self::for_merge) shares the merge's own flag.
    aborted: Arc<AtomicBool>,
    /// The pause lock and its condition variable.
    ///
    /// Equivalent to `OneMergeProgress.pauseLock` and `pausing`, which Java's
    /// limiter reaches through its `mergeProgress`. `OneMerge` carries no
    /// progress object in this port (see the note on [`OneMerge`]); the lock
    /// and condition are shared with the merge, so that
    /// `OneMerge::set_aborted` wakes a paused merge as
    /// `OneMergeProgress.abort()` does. A waiter sleeps on the
    /// condition until its time expires, the merge is aborted, or the rate
    /// changes.
    pausing: Arc<PauseSignal>,
}

impl Default for MergeRateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl MergeRateLimiter {
    /// Creates an unthrottled limiter with an abort flag and pause counters of
    /// its own.
    pub fn new() -> Self {
        Self::with_progress(
            Arc::new(AtomicBool::new(false)),
            Arc::new(PauseSignal::default()),
            Arc::new(Default::default()),
        )
    }

    /// Creates an unthrottled limiter for `merge`.
    ///
    /// Equivalent to `MergeRateLimiter(OneMergeProgress)`, which
    /// `MergeThread` calls with `merge.getMergeProgress()`
    /// (`ConcurrentMergeScheduler.java:720`): the limiter observes the merge's
    /// abort flag and records its pauses into the merge's pause times.
    pub fn for_merge(merge: &OneMerge) -> Self {
        Self::with_progress(
            merge.aborted_flag(),
            merge.pause_signal(),
            merge.pause_times_ns(),
        )
    }

    fn with_progress(
        aborted: Arc<AtomicBool>,
        pausing: Arc<PauseSignal>,
        pause_times_ns: Arc<PauseTimes>,
    ) -> Self {
        let limiter = Self {
            mb_per_sec: Mutex::new(f64::INFINITY),
            min_pause_check_bytes: AtomicI64::new(0),
            total_bytes_written: AtomicI64::new(0),
            pause_times_ns,
            last_ns: Mutex::new(0),
            aborted,
            pausing,
        };
        // Initially no IO limit; use the setter so `min_pause_check_bytes` is
        // set (`MergeRateLimiter.java:50-52`).
        limiter.store_mb_per_sec(f64::INFINITY);
        limiter
    }

    /// Sets the target throughput.
    ///
    /// Equivalent to `MergeRateLimiter.setMBPerSec(double)`. A rate of `0.0` is
    /// allowed and means the merge is stopped; `f64::INFINITY` means it is not
    /// throttled at all. Java synchronises so that the rate and the check
    /// interval change together, and wakes any thread already pausing so that
    /// it re-evaluates against the new rate; so does this.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] for a negative rate, as Java's
    /// `IllegalArgumentException("mbPerSec must be positive; got: …")`
    /// (`MergeRateLimiter.java:58-62`); the rate is left unchanged.
    pub fn set_mb_per_sec(&self, mb_per_sec: f64) -> Result<()> {
        // 0.0 is allowed: it means the merge is paused.
        if mb_per_sec < 0.0 {
            return Err(LuceneError::illegal_argument(format!(
                "mbPerSec must be positive; got: {}",
                crate::util::java_fmt::double_to_string(mb_per_sec)
            )));
        }
        self.store_mb_per_sec(mb_per_sec);
        Ok(())
    }

    /// Stores a rate already known to be non-negative, with its check
    /// interval, and wakes any pausing thread: the body of
    /// `MergeRateLimiter.setMBPerSec(double)` past its argument check.
    fn store_mb_per_sec(&self, mb_per_sec: f64) {
        debug_assert!(
            mb_per_sec >= 0.0 || mb_per_sec.is_nan(),
            "negative rate {mb_per_sec}"
        );
        {
            // Java holds `synchronized (this)` across both stores so that a
            // reader never sees one without the other.
            let mut guard = match self.mb_per_sec.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            *guard = mb_per_sec;
            // `Math.min(1024 * 1024, (long) ((MIN_PAUSE_CHECK_MSEC / 1000.0) *
            // mbPerSec * 1024 * 1024))`; an infinite rate casts to
            // `Long.MAX_VALUE` in Java, so the minimum picks 1 MB.
            let scaled = (MIN_PAUSE_CHECK_MSEC as f64 / 1000.0) * mb_per_sec * 1024.0 * 1024.0;
            let scaled = if scaled >= i64::MAX as f64 {
                i64::MAX
            } else {
                scaled as i64
            };
            debug_assert!(scaled.min(1024 * 1024) >= 0);
            self.min_pause_check_bytes
                .store(scaled.min(1024 * 1024), Ordering::Relaxed);
        }
        // `mergeProgress.wakeup()`.
        self.wakeup();
    }

    /// Wakes any thread pausing in [`maybe_pause`](Self::maybe_pause).
    ///
    /// Equivalent to `MergePolicy.OneMergeProgress.wakeup()`.
    fn wakeup(&self) {
        let (lock, pausing) = &*self.pausing;
        let _guard = match lock.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        pausing.notify_all();
    }

    /// Returns the target throughput.
    pub fn get_mb_per_sec(&self) -> f64 {
        *self
            .mb_per_sec
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns how many bytes have passed through the limiter.
    pub fn get_total_bytes_written(&self) -> i64 {
        self.total_bytes_written.load(Ordering::Relaxed)
    }

    /// Returns how long the merge spent paused.
    ///
    /// Equivalent to `MergeRateLimiter.getTotalPausedNS()`
    /// (`MergeRateLimiter.java:106-108`), which reads the `PAUSED` entry of
    /// the merge's pause times.
    pub fn get_total_paused_ns(&self) -> i64 {
        self.pause_times_ns[PauseReason::Paused.ordinal()].load(Ordering::Relaxed)
    }

    /// Returns how long the merge spent fully stopped.
    ///
    /// Equivalent to `MergeRateLimiter.getTotalStoppedNS()`
    /// (`MergeRateLimiter.java:101-103`), which reads the `STOPPED` entry of
    /// the merge's pause times.
    pub fn get_total_stopped_ns(&self) -> i64 {
        self.pause_times_ns[PauseReason::Stopped.ordinal()].load(Ordering::Relaxed)
    }

    /// Returns how many bytes may pass before the next check.
    pub fn get_min_pause_check_bytes(&self) -> i64 {
        self.min_pause_check_bytes.load(Ordering::Relaxed)
    }

    /// Returns whether the merge was aborted.
    pub fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Acquire)
    }

    /// Accounts `bytes` and sleeps if the merge is running ahead of its rate.
    ///
    /// Equivalent to `MergeRateLimiter.pause(long)`. Returns the total time
    /// paused, in nanoseconds. The loop re-checks because the rate may be
    /// changed while the caller is pausing.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::MergeAborted`] once the merge has been aborted,
    /// which is Java's `MergePolicy.MergeAbortedException`, and
    /// `ThreadInterruptedException` when the thread is interrupted while it is
    /// paused (`MergeRateLimiter.java:166-168`).
    pub fn pause(&self, bytes: i64) -> Result<i64> {
        self.total_bytes_written.fetch_add(bytes, Ordering::Relaxed);

        // While loop because we may wake up and check again when our rate limit
        // is changed while we were pausing:
        let mut paused = 0i64;
        loop {
            let delta = self.maybe_pause(bytes)?;
            if delta < 0 {
                break;
            }
            paused += delta;
        }
        Ok(paused)
    }

    /// Pauses the calling thread once, if the merge is running ahead of its
    /// rate, and returns how long it paused — or `-1` when no pause applied.
    ///
    /// Equivalent to the private `org.apache.lucene.index.MergeRateLimiter#maybePause`.
    /// Only the calling thread is paused: several intra-merge threads each
    /// pause independently, exactly as in Java.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::MergeAborted`] when the merge has been aborted,
    /// which is where Java throws `MergePolicy.MergeAbortedException`, and
    /// `ThreadInterruptedException` when the thread is interrupted while it is
    /// paused.
    fn maybe_pause(&self, bytes: i64) -> Result<i64> {
        // Now is a good time to abort the merge:
        if self.is_aborted() {
            return Err(LuceneError::from(LuceneErrorKind::MergeAborted(
                "Merge aborted.".to_string(),
            )));
        }

        // Read from the volatile rate once.
        let rate = self.get_mb_per_sec();
        let seconds_to_pause = (bytes as f64 / 1024. / 1024.) / rate;

        // Java folds this into `lastNS.updateAndGet`; the mutex plays the part
        // of the compare-and-set, and the branch that keeps `last` unchanged is
        // the one that reports a pause.
        let cur_pause_ns = {
            let mut last = match self.last_ns.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            let cur_ns = now_ns();
            // Time we should sleep until; this is purely the instantaneous
            // rate, just adding seconds onto the last time we paused to.
            //
            // `last + (long) (1000000000 * secondsToPause)` and
            // `targetNS - curNS` are Java `long` arithmetic, which wraps; a
            // Rust `f64 as i64` cast is Java's `(long)` cast (NaN to 0,
            // infinities and out-of-range values clamped). With the rate at
            // `0` and `bytes > 0` the cast yields `i64::MAX`, the addition
            // wraps and the subtraction wraps back, so the pause is
            // `i64::MAX - (cur_ns - last)`: a full `MAX_PAUSE`, as in Java.
            // With `bytes == 0` the quotient is NaN, the cast yields `0`, and
            // no pause applies.
            let target_ns = last.wrapping_add((1_000_000_000.0 * seconds_to_pause) as i64);
            let cur_pause_ns = target_ns.wrapping_sub(cur_ns);
            if cur_pause_ns <= MIN_PAUSE.as_nanos() as i64 {
                // Set to cur_ns, not target_ns, to enforce the instant rate,
                // not the rate averaged over all history:
                *last = cur_ns;
                0
            } else {
                cur_pause_ns
            }
        };

        if cur_pause_ns == 0 {
            return Ok(-1);
        }
        // Defensive: don't sleep for too long; the loop above will call us
        // again if we should keep sleeping and the rate may be adjusted in
        // between.
        let cur_pause_ns = cur_pause_ns.min(MAX_PAUSE.as_nanos() as i64);

        let start = now_ns();
        let reason = if rate == 0.0 {
            PauseReason::Stopped
        } else {
            PauseReason::Paused
        };
        // `throw new ThreadInterruptedException(ie)` (`MergeRateLimiter.java:166-168`).
        self.pause_nanos(cur_pause_ns, reason, rate)
            .map_err(LuceneError::thread_interrupted)?;
        Ok(now_ns() - start)
    }

    /// Pauses the calling thread for at least `pause_nanos` nanoseconds unless
    /// the merge is aborted or the rate changes.
    ///
    /// Equivalent to `MergePolicy.OneMergeProgress.pauseNanos(long, PauseReason,
    /// BooleanSupplier)`. The condition Java passes from `maybePause` is
    /// `rate == mbPerSec`, so a rate change ends the pause immediately; that is
    /// `expected_rate` here.
    ///
    /// # Errors
    ///
    /// The `InterruptedException` of `pausing.awaitNanos` when the thread is
    /// interrupted; the time paused so far is recorded all the same, as Java
    /// does in its `finally`.
    fn pause_nanos(
        &self,
        pause_nanos: i64,
        reason: PauseReason,
        expected_rate: f64,
    ) -> std::result::Result<(), crate::util::InterruptedException> {
        let start = now_ns();
        let pause = Duration::from_nanos(pause_nanos.max(0) as u64);
        let mut remaining = pause;
        let mut waited = Ok(());
        let (lock, pausing) = &*self.pausing;
        let mut guard = match lock.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        while waited.is_ok()
            && !remaining.is_zero()
            && !self.is_aborted()
            && self.get_mb_per_sec() == expected_rate
        {
            (guard, waited) = wait_interruptibly(
                pausing,
                guard,
                Some(remaining.min(INTERRUPTIBLE_WAIT_STRETCH)),
            )
            .unwrap_or_else(PoisonError::into_inner);
            // `Condition.awaitNanos` returns what is left of the deadline.
            let elapsed = Duration::from_nanos((now_ns() - start).max(0) as u64);
            remaining = pause.saturating_sub(elapsed);
        }
        drop(guard);
        // `timeUpdate.addAndGet(System.nanoTime() - start)`, where `timeUpdate`
        // is `pauseTimesNS.get(reason)` (`MergePolicy.java:142, 150`).
        self.pause_times_ns[reason.ordinal()].fetch_add(now_ns() - start, Ordering::Relaxed);
        waited
    }
}

impl crate::store::RateLimiter for MergeRateLimiter {
    /// Equivalent to `MergeRateLimiter.setMBPerSec(double)`.
    fn set_mb_per_sec(&self, mb_per_sec: f64) -> Result<()> {
        MergeRateLimiter::set_mb_per_sec(self, mb_per_sec)
    }

    /// Equivalent to `MergeRateLimiter.getMBPerSec()`.
    fn get_mb_per_sec(&self) -> f64 {
        MergeRateLimiter::get_mb_per_sec(self)
    }

    /// Equivalent to `MergeRateLimiter.pause(long)`.
    fn pause(&self, bytes: i64) -> Result<i64> {
        MergeRateLimiter::pause(self, bytes)
    }

    /// Equivalent to `MergeRateLimiter.getMinPauseCheckBytes()`.
    fn get_min_pause_check_bytes(&self) -> i64 {
        MergeRateLimiter::get_min_pause_check_bytes(self)
    }
}

/// Multi-index, or multi-tenant, merge scheduling.
///
/// Equivalent to `org.apache.lucene.index.MultiIndexMergeScheduler`: one
/// instance per index, each tagging its index's [`MergeSource`] with the index
/// [`Directory`] ([`TaggedMergeSource`]) and shunting it into a single
/// [`CombinedMergeScheduler`], so the merge threads of every index share one
/// `maxThreadCount`/`maxMergeCount` budget. Closing one index waits only for
/// that index's merge threads.
pub struct MultiIndexMergeScheduler {
    /// Equivalent to `MultiIndexMergeScheduler.directory`.
    directory: Arc<dyn Directory>,
    /// Equivalent to `MultiIndexMergeScheduler.combinedMergeScheduler`.
    combined_merge_scheduler: Arc<CombinedMergeScheduler>,
    /// Equivalent to `MultiIndexMergeScheduler.manageSingleton`.
    manage_singleton: bool,
    /// The protected `MergeScheduler.infoStream` field of this scheduler
    /// itself, which the base `initialize` fills in; the combined scheduler
    /// keeps its own, set through [`set_info_stream`](Self::set_info_stream).
    info_stream: Mutex<Option<Arc<dyn InfoStream>>>,
    /// Equivalent to the inherited `MergeScheduler.executor`.
    executor: Arc<SameThreadExecutorService>,
}

impl MultiIndexMergeScheduler {
    /// Creates the scheduler for the index in `directory`, sharing the
    /// process-wide [`CombinedMergeScheduler`] singleton.
    ///
    /// Equivalent to `MultiIndexMergeScheduler(Directory)`
    /// (`MultiIndexMergeScheduler.java:42-47`); [`close`](MergeScheduler::close)
    /// releases the singleton reference this takes.
    pub fn new(directory: Arc<dyn Directory>) -> Self {
        Self {
            directory,
            combined_merge_scheduler: CombinedMergeScheduler::acquire_singleton(),
            manage_singleton: true,
            info_stream: Mutex::new(None),
            executor: Arc::new(SameThreadExecutorService::new()),
        }
    }

    /// Creates the scheduler for the index in `directory` over the given
    /// combined scheduler, which closing this one does not close.
    ///
    /// Equivalent to the package-private
    /// `MultiIndexMergeScheduler(Directory, CombinedMergeScheduler)`
    /// (`MultiIndexMergeScheduler.java:50-55`), meant for testing or for
    /// partitioning tenants into groups.
    pub fn with_combined_merge_scheduler(
        directory: Arc<dyn Directory>,
        combined_merge_scheduler: Arc<CombinedMergeScheduler>,
    ) -> Self {
        Self {
            directory,
            combined_merge_scheduler,
            manage_singleton: false,
            info_stream: Mutex::new(None),
            executor: Arc::new(SameThreadExecutorService::new()),
        }
    }

    /// Returns the directory of this scheduler's index.
    ///
    /// Equivalent to `MultiIndexMergeScheduler.getDirectory()`.
    pub fn get_directory(&self) -> &Arc<dyn Directory> {
        &self.directory
    }

    /// Returns the scheduler shared with the other indexes.
    ///
    /// Equivalent to `MultiIndexMergeScheduler.getCombinedMergeScheduler()`.
    pub fn get_combined_merge_scheduler(&self) -> &Arc<CombinedMergeScheduler> {
        &self.combined_merge_scheduler
    }

    /// Installs the info stream on the combined scheduler.
    ///
    /// Equivalent to `MultiIndexMergeScheduler.setInfoStream(InfoStream)`
    /// (`MultiIndexMergeScheduler.java:87-89`), which forwards because the
    /// combined scheduler is the one running the merges.
    pub fn set_info_stream(&self, info_stream: Arc<dyn InfoStream>) {
        self.combined_merge_scheduler.set_info_stream(info_stream);
    }
}

impl MergeScheduler for MultiIndexMergeScheduler {
    fn same_thread_executor(&self) -> &Arc<SameThreadExecutorService> {
        &self.executor
    }

    /// Equivalent to `MultiIndexMergeScheduler.merge(MergeSource, MergeTrigger)`
    /// (`MultiIndexMergeScheduler.java:65-70`): tags the source with this
    /// index's directory and hands it to the combined scheduler.
    fn merge(&self, merge_source: Arc<dyn MergeSource>, trigger: MergeTrigger) -> Result<()> {
        let tagged_merge_source: Arc<dyn MergeSource> = Arc::new(TaggedMergeSource::new(
            merge_source,
            Arc::clone(&self.directory),
        ));
        MergeScheduler::merge(
            self.combined_merge_scheduler.as_ref(),
            tagged_merge_source,
            trigger,
        )
    }

    /// Equivalent to `MultiIndexMergeScheduler.wrapForMerge(OneMerge, Directory)`.
    fn wrap_for_merge(
        &self,
        merge: &OneMerge,
        directory: Arc<dyn Directory>,
    ) -> Result<Arc<dyn Directory>> {
        self.combined_merge_scheduler
            .wrap_for_merge(merge, directory)
    }

    /// Equivalent to `MultiIndexMergeScheduler.close()`
    /// (`MultiIndexMergeScheduler.java:75-81`): waits for this index's merge
    /// threads, then releases the singleton reference when this scheduler
    /// took one.
    fn close(&self) -> Result<()> {
        self.combined_merge_scheduler
            .sync_directory(&self.directory);
        if self.manage_singleton {
            CombinedMergeScheduler::release_singleton()?;
        }
        Ok(())
    }

    fn set_info_stream(&self, info_stream: Arc<dyn InfoStream>) {
        *self
            .info_stream
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(info_stream);
    }

    fn get_info_stream(&self) -> Option<Arc<dyn InfoStream>> {
        self.info_stream
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// The [`ConcurrentMergeScheduler`] every [`MultiIndexMergeScheduler`] shunts
/// its tagged merge sources into.
///
/// Equivalent to `MultiIndexMergeScheduler.CombinedMergeScheduler`, a
/// `ConcurrentMergeScheduler` subclass; Rust has no subclassing, so it wraps
/// one and dereferences to it for the inherited API. It should not be handed
/// to an `IndexWriter` directly.
pub struct CombinedMergeScheduler {
    cms: ConcurrentMergeScheduler,
    /// An override of `sync(Directory)`, as an anonymous Java subclass
    /// declares (`TestMultiIndexMergeScheduler`); `None` runs Lucene's.
    sync_override: Mutex<Option<CombinedSyncOverride>>,
}

/// An override of `CombinedMergeScheduler.sync(Directory)`: it receives the
/// scheduler, whose [`CombinedMergeScheduler::super_sync_directory`] is
/// Java's `super.sync(directory)`.
pub type CombinedSyncOverride =
    Arc<dyn Fn(&CombinedMergeScheduler, &Arc<dyn Directory>) + Send + Sync>;

/// The process-wide combined scheduler and its reference count.
///
/// Equivalent to `CombinedMergeScheduler.singleton` and `singletonRefCount`,
/// guarded by the class monitor in Java.
static COMBINED_SINGLETON: Mutex<(Option<Arc<CombinedMergeScheduler>>, usize)> =
    Mutex::new((None, 0));

impl Default for CombinedMergeScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl CombinedMergeScheduler {
    /// Creates a combined scheduler with default settings.
    pub fn new() -> Self {
        Self {
            cms: ConcurrentMergeScheduler::new(),
            sync_override: Mutex::new(None),
        }
    }

    /// Installs (or, with `None`, removes) an override of `sync(Directory)`,
    /// as an anonymous Java subclass overriding it does.
    pub fn set_sync_override(&self, sync_override: Option<CombinedSyncOverride>) {
        *self
            .sync_override
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = sync_override;
    }

    /// Returns the singleton, creating it on first use, and counts the
    /// reference.
    ///
    /// Equivalent to `CombinedMergeScheduler.acquireSingleton()`.
    fn acquire_singleton() -> Arc<Self> {
        let mut singleton = COMBINED_SINGLETON
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let scheduler = Arc::clone(singleton.0.get_or_insert_with(|| Arc::new(Self::new())));
        singleton.1 += 1;
        scheduler
    }

    /// Drops one reference to the singleton, closing it with the last.
    ///
    /// Equivalent to `CombinedMergeScheduler.releaseSingleton()`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`] when called more often than
    /// [`acquire_singleton`](Self::acquire_singleton).
    fn release_singleton() -> Result<()> {
        let closing = {
            let mut singleton = COMBINED_SINGLETON
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if singleton.1 < 1 {
                return Err(LuceneError::illegal_state(
                    "decrementSingletonReference() called too many times".to_string(),
                ));
            }
            singleton.1 -= 1;
            if singleton.1 == 0 {
                singleton.0.take()
            } else {
                None
            }
        };
        // Java closes the singleton while holding the class monitor; closing
        // waits for merge threads, which never take that monitor, so closing
        // after releasing it is equivalent.
        if let Some(scheduler) = closing {
            MergeScheduler::close(scheduler.as_ref())?;
        }
        Ok(())
    }

    /// Returns the singleton, if one exists.
    ///
    /// Equivalent to `CombinedMergeScheduler.peekSingleton()`.
    pub fn peek_singleton() -> Option<Arc<Self>> {
        COMBINED_SINGLETON
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .clone()
    }

    /// Waits for the merge threads of the index in `directory` to finish.
    ///
    /// Equivalent to `CombinedMergeScheduler.sync(Directory)`
    /// (`MultiIndexMergeScheduler.java:160-193`): only threads whose source is
    /// a [`TaggedMergeSource`] for that directory are joined. Java compares
    /// the directories with `equals`, which `Directory` inherits from `Object`
    /// as identity; so does this.
    ///
    /// Runs the override [`set_sync_override`](Self::set_sync_override)
    /// installed, when there is one; otherwise
    /// [`super_sync_directory`](Self::super_sync_directory).
    pub fn sync_directory(&self, directory: &Arc<dyn Directory>) {
        let sync_override = self
            .sync_override
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match sync_override {
            Some(sync_override) => sync_override(self, directory),
            None => self.super_sync_directory(directory),
        }
    }

    /// Lucene's `CombinedMergeScheduler.sync(Directory)`: what an override
    /// reaches as `super.sync(directory)`.
    pub fn super_sync_directory(&self, directory: &Arc<dyn Directory>) {
        self.cms.sync_matching(|thread| {
            thread.merge_source().is_some_and(|source| {
                let source: &dyn Any = source.as_ref();
                source
                    .downcast_ref::<TaggedMergeSource>()
                    .is_some_and(|tagged| {
                        std::ptr::addr_eq(Arc::as_ptr(&tagged.directory), Arc::as_ptr(directory))
                    })
            })
        });
    }
}

impl std::ops::Deref for CombinedMergeScheduler {
    type Target = ConcurrentMergeScheduler;

    fn deref(&self) -> &ConcurrentMergeScheduler {
        &self.cms
    }
}

impl fmt::Display for CombinedMergeScheduler {
    /// The inherited `ConcurrentMergeScheduler.toString()`, which prints
    /// `getClass().getSimpleName()`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.cms.to_string_as("CombinedMergeScheduler"))
    }
}

impl MergeScheduler for CombinedMergeScheduler {
    fn merge(&self, merge_source: Arc<dyn MergeSource>, trigger: MergeTrigger) -> Result<()> {
        MergeScheduler::merge(&self.cms, merge_source, trigger)
    }

    fn wrap_for_merge(
        &self,
        merge: &OneMerge,
        directory: Arc<dyn Directory>,
    ) -> Result<Arc<dyn Directory>> {
        self.cms.wrap_for_merge(merge, directory)
    }

    fn same_thread_executor(&self) -> &Arc<SameThreadExecutorService> {
        MergeScheduler::same_thread_executor(&self.cms)
    }

    fn get_intra_merge_executor(&self, merge: &OneMerge) -> Result<Option<Arc<dyn Executor>>> {
        MergeScheduler::get_intra_merge_executor(&self.cms, merge)
    }

    fn close(&self) -> Result<()> {
        MergeScheduler::close(&self.cms)
    }

    fn initialize(
        &self,
        info_stream: Arc<dyn InfoStream>,
        directory: &Arc<dyn Directory>,
    ) -> Result<()> {
        MergeScheduler::initialize(&self.cms, info_stream, directory)
    }

    fn set_info_stream(&self, info_stream: Arc<dyn InfoStream>) {
        self.cms.set_info_stream(info_stream);
    }

    fn get_info_stream(&self) -> Option<Arc<dyn InfoStream>> {
        self.cms.get_info_stream()
    }
}

/// A [`MergeSource`] tagged with the directory of the index it belongs to.
///
/// Equivalent to `MultiIndexMergeScheduler.CombinedMergeScheduler.TaggedMergeSource`,
/// a filter that forwards every call to the wrapped source.
pub struct TaggedMergeSource {
    /// Equivalent to `TaggedMergeSource.in`.
    inner: Arc<dyn MergeSource>,
    /// Equivalent to `TaggedMergeSource.directory`.
    directory: Arc<dyn Directory>,
}

impl TaggedMergeSource {
    /// Tags `inner` with `directory`.
    pub fn new(inner: Arc<dyn MergeSource>, directory: Arc<dyn Directory>) -> Self {
        Self { inner, directory }
    }

    /// Returns the tag.
    ///
    /// Equivalent to `TaggedMergeSource.getDirectory()`.
    pub fn get_directory(&self) -> &Arc<dyn Directory> {
        &self.directory
    }
}

impl fmt::Display for TaggedMergeSource {
    /// `TaggedMergeSource` declares no `toString()`, so Java falls back to
    /// `Object.toString()`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&crate::index::index_reader::java_object_to_string(
            "org.apache.lucene.index.MultiIndexMergeScheduler$CombinedMergeScheduler$TaggedMergeSource",
            self,
        ))
    }
}

impl MergeSource for TaggedMergeSource {
    fn get_next_merge(&self) -> Result<Option<OneMerge>> {
        self.inner.get_next_merge()
    }

    fn on_merge_finished(&self, merge: &OneMerge) {
        self.inner.on_merge_finished(merge);
    }

    fn has_pending_merges(&self) -> Result<bool> {
        self.inner.has_pending_merges()
    }

    fn merge(&self, merge: OneMerge) -> Result<()> {
        self.inner.merge(merge)
    }
}

impl fmt::Display for SerialMergeScheduler {
    /// `SerialMergeScheduler` declares no `toString()`, so Java falls back to
    /// `Object.toString()` — `getClass().getName() + "@" + hex identity hash`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&crate::index::index_reader::java_object_to_string(
            "org.apache.lucene.index.SerialMergeScheduler",
            self,
        ))
    }
}

impl fmt::Display for NoMergeScheduler {
    /// `NoMergeScheduler` declares no `toString()`, so Java falls back to
    /// `Object.toString()`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&crate::index::index_reader::java_object_to_string(
            "org.apache.lucene.index.NoMergeScheduler",
            self,
        ))
    }
}

impl fmt::Display for MultiIndexMergeScheduler {
    /// `MultiIndexMergeScheduler` declares no `toString()`, so Java falls back
    /// to `Object.toString()`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&crate::index::index_reader::java_object_to_string(
            "org.apache.lucene.index.MultiIndexMergeScheduler",
            self,
        ))
    }
}

// -----------------------------------------------------------------------------
// TestSecrets registration
// -----------------------------------------------------------------------------

/// The [`ConcurrentMergeSchedulerAccess`](crate::internal::tests_hooks::ConcurrentMergeSchedulerAccess)
/// `ConcurrentMergeScheduler` registers with
/// [`TestSecrets`](crate::internal::tests_hooks::TestSecrets): the method
/// reference `ConcurrentMergeScheduler::setSuppressExceptions`.
#[derive(Debug)]
struct ConcurrentMergeSchedulerAccessImpl;

impl crate::internal::tests_hooks::ConcurrentMergeSchedulerAccess
    for ConcurrentMergeSchedulerAccessImpl
{
    fn set_suppress_exceptions(&self, cms: &mut ConcurrentMergeScheduler) {
        cms.set_suppress_exceptions();
    }
}

/// Registers `ConcurrentMergeScheduler`'s accessor with
/// [`TestSecrets`](crate::internal::tests_hooks::TestSecrets), once.
///
/// Equivalent to `ConcurrentMergeScheduler`'s `static {}` block
/// (`ConcurrentMergeScheduler.java:945-947`), which
/// `TestSecrets.ensureInitialized(ConcurrentMergeScheduler.class)` triggers.
pub(crate) fn register_test_secrets() {
    static INITIALIZED: std::sync::Once = std::sync::Once::new();
    INITIALIZED.call_once(|| {
        crate::internal::tests_hooks::TestSecrets::set_concurrent_merge_scheduler_access(Some(
            std::sync::Arc::new(ConcurrentMergeSchedulerAccessImpl),
        ))
        .expect(
            "INVARIANT: ConcurrentMergeScheduler's static initializer runs once, from this file",
        );
    });
}

#[cfg(test)]
mod intra_merge_executor_tests {
    //! `MergeScheduler.getIntraMergeExecutor`/`close` (`MergeScheduler.java:38,60-73`),
    //! `ConcurrentMergeScheduler.getIntraMergeExecutor`/`close`/`CachedExecutor`
    //! (`ConcurrentMergeScheduler.java:277-285,467-477,955-1011`) and the
    //! `ThreadPoolExecutor` the latter constructs.
    use super::*;
    use crate::index::SegmentCommitInfo;
    use crate::util::Version;
    use std::sync::mpsc;

    /// The anonymous `FilterDirectory` subclass `wrapForMerge` returns renders
    /// as `getClass().getSimpleName() + "(" + in + ")"` with an empty simple
    /// name. Java oracle (`oracle9/Probe23.java tostring`, an anonymous
    /// `FilterDirectory` over a `ByteBuffersDirectory`): "filter anon:
    /// (ByteBuffersDirectory@320de594
    /// lockFactory=org.apache.lucene.store.SingleInstanceLockFactory@3dd1dc90)".
    #[test]
    fn the_merge_directory_renders_as_an_anonymous_filter_directory() {
        let inner: Arc<dyn Directory> = Arc::new(crate::store::ByteBuffersDirectory::new());
        let wrapped = RateLimitedMergeDirectory {
            inner: Arc::clone(&inner),
            rate_limiter: Arc::new(MergeRateLimiter::new()),
        };
        assert_eq!(
            wrapped.directory_to_string(),
            format!("({})", inner.directory_to_string())
        );
        assert!(crate::store::matches_java_text(
            &wrapped.directory_to_string(),
            "(ByteBuffersDirectory@{hash} \
             lockFactory=org.apache.lucene.store.SingleInstanceLockFactory@{hash})"
        ));
    }

    fn one_merge(estimated_merge_bytes: i64) -> OneMerge {
        let dir: Arc<dyn Directory> = Arc::new(crate::store::ByteBuffersDirectory::default());
        let info = crate::index::SegmentInfo::new(
            dir,
            Version::LUCENE_10_5_0,
            Some(Version::LUCENE_10_5_0),
            "_0".to_string(),
            1,
            false,
            false,
            Arc::new(crate::codecs::Lucene104Codec::new()),
            std::collections::HashMap::new(),
            [0u8; crate::util::string_helper::ID_LENGTH],
            std::collections::HashMap::new(),
            None,
        )
        .unwrap();
        let commit = SegmentCommitInfo::new(info, 0, 0, -1, -1, -1, [0u8; 16]).unwrap();
        let mut merge = OneMerge::new(vec![commit]).unwrap();
        merge.estimated_merge_bytes = estimated_merge_bytes;
        merge
    }

    const BIG: i64 = (MIN_BIG_MERGE_MB * 1024.0 * 1024.0) as i64;

    /// Runs `command` through `executor`, reporting whether it was accepted.
    fn accepts(executor: &dyn Executor) -> bool {
        let (tx, rx) = mpsc::channel();
        match executor.execute(Box::new(move || tx.send(()).unwrap())) {
            Ok(()) => {
                rx.recv_timeout(Duration::from_secs(10)).unwrap();
                true
            }
            Err(rejected) => {
                assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));
                // The rejection hands the caller's command back.
                (rejected.command)();
                rx.try_recv().unwrap();
                false
            }
        }
    }

    /// Each scheduler owns its `SameThreadExecutorService`, which the base
    /// `close()` shuts down; a shut-down service rejects
    /// (`SameThreadExecutorService.java:34-37,68-72`).
    /// `SerialMergeScheduler.close()` and `NoMergeScheduler.close()` are
    /// empty and leave it running.
    #[test]
    fn each_scheduler_owns_its_executor_and_close_shuts_it_as_lucene_does() {
        let merge = one_merge(0);
        let a = SerialMergeScheduler::new();
        let b = SerialMergeScheduler::new();
        assert!(!Arc::ptr_eq(
            a.same_thread_executor(),
            b.same_thread_executor()
        ));
        let executor = a.get_intra_merge_executor(&merge).unwrap().unwrap();
        assert!(accepts(executor.as_ref()));
        a.close().unwrap();
        assert!(
            accepts(executor.as_ref()),
            "SerialMergeScheduler.close() is empty"
        );

        let cms = ConcurrentMergeScheduler::new();
        cms.initialize(
            Arc::new(crate::util::NoOutputInfoStream),
            &(Arc::new(crate::store::ByteBuffersDirectory::default()) as Arc<dyn Directory>),
        )
        .unwrap();
        let small = cms.get_intra_merge_executor(&merge).unwrap().unwrap();
        assert!(Arc::ptr_eq(
            &(Arc::clone(cms.same_thread_executor()) as Arc<dyn Executor>),
            &small
        ));
        assert!(accepts(small.as_ref()));
        MergeScheduler::close(&cms).unwrap();
        assert!(
            !accepts(small.as_ref()),
            "super.close() shut the base executor"
        );

        // The default close of a scheduler that does not override it.
        let multi = MultiIndexMergeScheduler::with_combined_merge_scheduler(
            Arc::new(crate::store::ByteBuffersDirectory::default()),
            Arc::new(CombinedMergeScheduler::new()),
        );
        assert!(!Arc::ptr_eq(
            multi.same_thread_executor(),
            a.same_thread_executor()
        ));
    }

    /// Runs a command through `executor` and returns the thread it ran on.
    fn thread_of(executor: &dyn Executor) -> std::thread::ThreadId {
        let (tx, rx) = mpsc::channel();
        executor
            .execute(Box::new(move || {
                tx.send(std::thread::current().id()).unwrap();
            }))
            .unwrap();
        rx.recv_timeout(Duration::from_secs(10)).unwrap()
    }

    /// A big merge gets the `CachedExecutor`, which runs an admitted command
    /// on a pool thread (`ConcurrentMergeScheduler.java:991-1003`) and whose
    /// pool rejects once the scheduler is closed (`:467-477`).
    #[test]
    fn a_big_merge_gets_the_cached_executor_which_rejects_after_close() {
        let cms = ConcurrentMergeScheduler::new();
        cms.set_max_merges_and_threads(6, 4).unwrap();
        cms.initialize(
            Arc::new(crate::util::NoOutputInfoStream),
            &(Arc::new(crate::store::ByteBuffersDirectory::default()) as Arc<dyn Directory>),
        )
        .unwrap();
        let big = cms
            .get_intra_merge_executor(&one_merge(BIG))
            .unwrap()
            .unwrap();
        assert!(!Arc::ptr_eq(
            &(Arc::clone(cms.same_thread_executor()) as Arc<dyn Executor>),
            &big
        ));
        assert_ne!(thread_of(big.as_ref()), std::thread::current().id());
        MergeScheduler::close(&cms).unwrap();
        assert!(!accepts(big.as_ref()));
    }

    /// With no thread to spare — `maxThreadCount - mergeThreads - 1` active
    /// pool commands already — the command runs on the calling thread
    /// (`ConcurrentMergeScheduler.java:980-991,1007-1008`).
    #[test]
    fn at_the_thread_limit_the_cached_executor_runs_on_the_caller() {
        let cms = ConcurrentMergeScheduler::new();
        // One thread: `1 - 0 - 1 == 0` pool threads may be active.
        cms.set_max_merges_and_threads(6, 1).unwrap();
        cms.initialize(
            Arc::new(crate::util::NoOutputInfoStream),
            &(Arc::new(crate::store::ByteBuffersDirectory::default()) as Arc<dyn Directory>),
        )
        .unwrap();
        let big = cms
            .get_intra_merge_executor(&one_merge(BIG))
            .unwrap()
            .unwrap();
        assert_eq!(thread_of(big.as_ref()), std::thread::current().id());
        MergeScheduler::close(&cms).unwrap();
    }

    /// A pool command that fails reaches `handleMergeException`
    /// (`ConcurrentMergeScheduler.java:993-1000`).
    #[test]
    fn a_failing_pool_command_reaches_handle_merge_exception() {
        let cms = ConcurrentMergeScheduler::new();
        cms.set_max_merges_and_threads(6, 4).unwrap();
        cms.initialize(
            Arc::new(crate::util::NoOutputInfoStream),
            &(Arc::new(crate::store::ByteBuffersDirectory::default()) as Arc<dyn Directory>),
        )
        .unwrap();
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        cms.set_handle_merge_exception_override(Some(Arc::new(move |error| {
            tx.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .send(error.to_string())
                .unwrap();
        })));
        let big = cms
            .get_intra_merge_executor(&one_merge(BIG))
            .unwrap()
            .unwrap();
        big.execute(Box::new(|| panic!("intra-merge boom")))
            .unwrap();
        let reported = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(reported.contains("intra-merge boom"), "{reported}");
        MergeScheduler::close(&cms).unwrap();
    }

    /// Java asserts the executor exists (`ConcurrentMergeScheduler.java:279`).
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "scaledExecutor is not initialized")]
    fn an_uninitialized_scheduler_trips_the_assertion() {
        let cms = ConcurrentMergeScheduler::new();
        let _ = cms.get_intra_merge_executor(&one_merge(BIG));
    }

    /// `ThreadPoolExecutor(0, max, keepAlive, SynchronousQueue)`: an idle
    /// thread takes the next command, an idle thread exits after the
    /// keep-alive, the pool never grows past its maximum, and a shut-down pool
    /// rejects.
    #[test]
    fn the_cached_pool_reuses_expires_caps_and_rejects_as_java_does() {
        let pool = CachedThreadPool::new(
            1,
            Duration::from_millis(300),
            NamedThreadFactory::new("test"),
        );
        let (tx, rx) = mpsc::channel();
        let first = tx.clone();
        pool.execute(Box::new(move || {
            first.send(std::thread::current().id()).unwrap()
        }))
        .unwrap();
        let first_thread = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        // Wait until the thread waits for work again.
        let started = std::time::Instant::now();
        while pool
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .idle
            .is_empty()
        {
            assert!(started.elapsed() < Duration::from_secs(10));
            std::thread::yield_now();
        }
        let second = tx.clone();
        pool.execute(Box::new(move || {
            second.send(std::thread::current().id()).unwrap()
        }))
        .unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(10)).unwrap(),
            first_thread
        );
        assert_eq!(pool.pool_size(), 1);

        // Hand the only thread a command that blocks, once it waits for work
        // again; `execute` takes it off the idle list, so it is busy and the
        // pool, at its maximum of one, must reject the next command.
        let (release, wait) = mpsc::channel::<()>();
        while pool
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .idle
            .is_empty()
        {
            std::thread::yield_now();
        }
        pool.execute(Box::new(move || wait.recv().unwrap()))
            .unwrap();
        assert!(pool
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .idle
            .is_empty());
        assert!(pool.execute(Box::new(|| {})).is_err());
        release.send(()).unwrap();

        // The idle thread exits after the keep-alive.
        let started = std::time::Instant::now();
        while pool.pool_size() != 0 {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "idle thread never expired"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        pool.shutdown();
        let rejected = pool.execute(Box::new(|| {})).unwrap_err();
        assert!(
            rejected.message.contains("rejected"),
            "{}",
            rejected.message
        );
    }

    /// `shutdown()` wakes an idle thread, which exits at once
    /// (`interruptIdleWorkers`), not after its keep-alive.
    #[test]
    fn shutdown_ends_an_idle_thread_before_its_keep_alive() {
        let keep_alive = Duration::from_secs(60);
        let pool = CachedThreadPool::new(4, keep_alive, NamedThreadFactory::new("test"));
        pool.execute(Box::new(|| {})).unwrap();
        let started = std::time::Instant::now();
        while pool
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .idle
            .is_empty()
        {
            assert!(started.elapsed() < Duration::from_secs(10));
            std::thread::yield_now();
        }
        assert_eq!(pool.pool_size(), 1);
        pool.shutdown();
        let started = std::time::Instant::now();
        while pool.pool_size() != 0 {
            assert!(
                started.elapsed() < keep_alive / 12,
                "the idle thread outlived shutdown"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A thread that cannot be started is given back: `addWorkerFailed`
    /// lowers the worker count and the command is rejected
    /// (`ThreadPoolExecutor.addWorker`, `reject`).
    #[test]
    fn a_thread_that_cannot_start_rejects_and_returns_the_command() {
        let pool =
            CachedThreadPool::new(4, Duration::from_secs(60), NamedThreadFactory::new("test"));
        pool.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .fail_spawn = true;
        let (tx, rx) = mpsc::channel();
        let rejected = pool
            .execute(Box::new(move || tx.send(()).unwrap()))
            .unwrap_err();
        assert_eq!(pool.pool_size(), 0);
        assert!(rx.try_recv().is_err(), "the command must not have run");
        (rejected.command)();
        rx.try_recv().unwrap();
        // The pool is usable afterwards.
        assert!(accepts(&PoolAsExecutor(&pool)));
        pool.shutdown();
    }

    /// A thread that times out lowers the pool size in the same critical
    /// section as its decision to exit (`getTask`,
    /// `compareAndDecrementWorkerCount`), before it returns.
    #[test]
    fn an_expiring_thread_leaves_the_count_when_it_decides_to_exit() {
        let pool = CachedThreadPool::new(
            4,
            Duration::from_millis(50),
            NamedThreadFactory::new("test"),
        );
        let pause = Arc::new(std::sync::Barrier::new(2));
        pool.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .exit_pause = Some(Arc::clone(&pause));
        pool.execute(Box::new(|| {})).unwrap();
        // The thread times out, decides to exit and parks before returning.
        pause.wait();
        assert_eq!(pool.pool_size(), 0);
        pause.wait();
    }

    /// Runs two tasks at once through the `CachedExecutor` of a new scheduler
    /// and answers the names of their threads, in submission order.
    fn names_of_two_concurrent_tasks() -> [String; 2] {
        let cms = ConcurrentMergeScheduler::new();
        cms.set_max_merges_and_threads(8, 8).unwrap();
        cms.initialize(
            Arc::new(crate::util::NoOutputInfoStream),
            &(Arc::new(crate::store::ByteBuffersDirectory::default()) as Arc<dyn Directory>),
        )
        .unwrap();
        let executor = cms
            .get_intra_merge_executor(&one_merge(BIG))
            .unwrap()
            .unwrap();
        // Neither task ends before both run, so each has a thread of its own.
        let both = Arc::new(std::sync::Barrier::new(3));
        let (tx, rx) = mpsc::channel();
        let names = [(); 2].map(|()| {
            let (tx, both) = (tx.clone(), Arc::clone(&both));
            executor
                .execute(Box::new(move || {
                    tx.send(std::thread::current().name().map(str::to_owned))
                        .unwrap();
                    both.wait();
                }))
                .unwrap();
            rx.recv_timeout(Duration::from_secs(10))
                .unwrap()
                .expect("a pool thread is named")
        });
        both.wait();
        MergeScheduler::close(&cms).unwrap();
        names
    }

    /// The pool number of `CachedExecutor-<pool>-thread-<thread>`.
    fn pool_number(name: &str, thread: u32) -> u32 {
        name.strip_prefix("CachedExecutor-")
            .and_then(|rest| rest.strip_suffix(&format!("-thread-{thread}")))
            .and_then(|pool| pool.parse().ok())
            .unwrap_or_else(|| panic!("{name} is not CachedExecutor-<pool>-thread-{thread}"))
    }

    /// `new NamedThreadFactory("CachedExecutor")`
    /// (`ConcurrentMergeScheduler.java:960-968` of 10.6.1): the threads of one
    /// executor share its pool number and are counted from 1; another
    /// scheduler's executor has a pool number of its own. Lucene 10.5.0 left
    /// the JDK's `pool-N-thread-M`, and the port left them unnamed.
    #[test]
    fn intra_merge_threads_are_named_after_their_executor() {
        let [first, second] = names_of_two_concurrent_tasks();
        let pool = pool_number(&first, 1);
        assert_eq!(pool, pool_number(&second, 2));
        let [other, _] = names_of_two_concurrent_tasks();
        assert_ne!(pool, pool_number(&other, 1));
    }

    /// Asserts that `pool` refuses a command with the text of
    /// `ThreadPoolExecutor.AbortPolicy` ending in `state`.
    fn assert_rejects(pool: &CachedThreadPool, state: &str) {
        let Err(rejected) = pool.execute(Box::new(|| {})) else {
            panic!("the pool accepted a command in state {state}");
        };
        let expected = format!(
            "Task org.apache.lucene.index.ConcurrentMergeScheduler$CachedExecutor$$Lambda/0x{{hash}}\
             @{{hash}} rejected from java.util.concurrent.ThreadPoolExecutor@{{hash}}{state}"
        );
        assert!(
            crate::store::matches_java_text(&rejected.message, &expected),
            "{} does not match {expected}",
            rejected.message
        );
    }

    /// `ThreadPoolExecutor.reject` under `AbortPolicy`: `"Task " + r +
    /// " rejected from " + executor`, with the executor's `toString()` in its
    /// three run states.
    #[test]
    fn a_rejection_prints_the_state_of_the_pool() {
        let pool =
            CachedThreadPool::new(1, Duration::from_secs(60), NamedThreadFactory::new("test"));
        assert!(accepts(&PoolAsExecutor(&pool)));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while pool.state.lock().unwrap().idle.is_empty() {
            assert!(std::time::Instant::now() < deadline, "the thread is idle");
            std::thread::yield_now();
        }
        let gate = Arc::new(std::sync::Barrier::new(2));
        let running = Arc::clone(&gate);
        pool.execute(Box::new(move || {
            running.wait();
        }))
        .unwrap();
        assert_rejects(
            &pool,
            "[Running, pool size = 1, active threads = 1, queued tasks = 0, completed tasks = 1]",
        );
        pool.shutdown();
        assert_rejects(
            &pool,
            "[Shutting down, pool size = 1, active threads = 1, queued tasks = 0, \
             completed tasks = 1]",
        );
        gate.wait();
        while pool.pool_size() != 0 {
            assert!(std::time::Instant::now() < deadline, "the thread ends");
            std::thread::yield_now();
        }
        assert_rejects(
            &pool,
            "[Terminated, pool size = 0, active threads = 0, queued tasks = 0, \
             completed tasks = 2]",
        );
    }

    /// `ConcurrentMergeScheduler.wrapForMerge` throws an `AssertionError` off
    /// a merge thread, naming the thread as `Thread.toString()` does.
    #[test]
    fn wrap_for_merge_off_a_merge_thread_is_an_assertion_error() {
        let cms = ConcurrentMergeScheduler::new();
        let error = std::thread::Builder::new()
            .name("not-a-merge-thread".to_string())
            .spawn(move || {
                let dir: Arc<dyn Directory> =
                    Arc::new(crate::store::ByteBuffersDirectory::default());
                cms.wrap_for_merge(&one_merge(0), dir)
                    .map(|_| ())
                    .unwrap_err()
            })
            .unwrap()
            .join()
            .unwrap();
        let LuceneErrorKind::AssertionError(message) = error.kind() else {
            panic!("{error:?} is not an AssertionError");
        };
        let id = message
            .strip_prefix(
                "wrapForMerge should be called from MergeThread. Current thread: Thread[#",
            )
            .and_then(|rest| rest.strip_suffix(",not-a-merge-thread,5,main]"))
            .unwrap_or_else(|| panic!("unexpected message {message}"));
        assert!(id.parse::<u64>().is_ok(), "{id} is a thread id");
    }

    /// The message of a rejection is `"Task " + r + " rejected from " +
    /// executor` (`ThreadPoolExecutor.AbortPolicy`), with the pool's
    /// `toString()`: full, shutting down and terminated, as the JDK's pool
    /// renders itself, and whole for the executor a closed
    /// `ConcurrentMergeScheduler` has handed out.
    #[test]
    fn rejections_read_as_the_jdk_pool_writes_them() {
        use crate::census_gap_tests::{run_index_oracle, without_identities};

        let pool =
            CachedThreadPool::new(1, Duration::from_secs(60), NamedThreadFactory::new("test"));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        pool.execute(Box::new(move || {
            started_tx.send(()).unwrap();
            let _ = release_rx.recv();
        }))
        .unwrap();
        started_rx.recv().unwrap();
        let mut actual = Vec::new();
        let mut reject =
            |outcome: std::result::Result<(), crate::search::RejectedExecutionException>| {
                actual.push(without_identities(
                    &outcome.expect_err("the task was accepted").message,
                ));
            };
        reject(pool.execute(Box::new(|| {})));
        pool.shutdown();
        reject(pool.execute(Box::new(|| {})));
        release_tx.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while pool.pool_size() > 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the pool never terminated"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        reject(pool.execute(Box::new(|| {})));

        let cms = ConcurrentMergeScheduler::new();
        cms.set_max_merges_and_threads(8, 4).unwrap();
        cms.initialize(
            Arc::new(crate::util::NoOutputInfoStream),
            &(Arc::new(crate::store::ByteBuffersDirectory::default()) as Arc<dyn Directory>),
        )
        .unwrap();
        let executor = cms
            .get_intra_merge_executor(&one_merge(1 << 30))
            .unwrap()
            .unwrap();
        MergeScheduler::close(&cms).unwrap();
        reject(executor.execute(Box::new(|| {})));

        // The first three tasks are lambdas of the oracle itself.
        let expected: Vec<String> = run_index_oracle(&["pool"])
            .iter()
            .map(|line| {
                without_identities(&line.replace(
                    "org.apache.lucene.index.RuceneFixIndexOracle$$Lambda",
                    "org.apache.lucene.index.ConcurrentMergeScheduler$CachedExecutor$$Lambda",
                ))
            })
            .collect();
        assert_eq!(actual, expected);
    }

    /// `ConcurrentMergeScheduler.wrapForMerge` asserts that a merge thread
    /// calls it (`ConcurrentMergeScheduler.java:290-293`).
    #[test]
    fn wrap_for_merge_off_a_merge_thread_fails_as_lucene_does() {
        use crate::census_gap_tests::{run_index_oracle, without_identities};

        let message = std::thread::Builder::new()
            .name("not-a-merge".to_string())
            .spawn(|| {
                let dir: Arc<dyn Directory> =
                    Arc::new(crate::store::ByteBuffersDirectory::default());
                let cms = ConcurrentMergeScheduler::new();
                cms.initialize(Arc::new(crate::util::NoOutputInfoStream), &dir)
                    .unwrap();
                let error = cms
                    .wrap_for_merge(&one_merge(1 << 30), dir)
                    .err()
                    .expect("off a merge thread");
                match &error.kind {
                    LuceneErrorKind::AssertionError(message) => message.clone(),
                    other => panic!("not an AssertionError: {other}"),
                }
            })
            .unwrap()
            .join()
            .unwrap();
        let expected: Vec<String> = run_index_oracle(&["wrap"])
            .iter()
            .map(|line| without_identities(line))
            .collect();
        assert_eq!([without_identities(&message)].as_slice(), expected);
    }

    /// Lets a `CachedThreadPool` be driven through [`accepts`].
    struct PoolAsExecutor<'a>(&'a CachedThreadPool);

    impl Executor for PoolAsExecutor<'_> {
        fn execute(
            &self,
            command: crate::search::Command,
        ) -> std::result::Result<(), crate::search::RejectedExecutionException> {
            self.0.execute(command)
        }
    }
}

#[cfg(test)]
mod merge_rate_limiter_tests {
    use super::*;

    /// `getMBPerSec()` reads a volatile field (`MergeRateLimiter.java:75-77`),
    /// which a panic of another thread leaves as it was set.
    #[test]
    fn the_rate_is_kept_despite_a_poisoned_lock() {
        let limiter = MergeRateLimiter::new();
        crate::util::poison(&limiter.mb_per_sec);
        limiter.set_mb_per_sec(12.5).unwrap();
        assert_eq!(limiter.get_mb_per_sec(), 12.5);
    }

    /// `maybePause` turns the `InterruptedException` of the pause into a
    /// `ThreadInterruptedException` (`MergeRateLimiter.java:166-168`), and
    /// `pauseNanos` records the time in its `finally`
    /// (`MergePolicy.java:148-151`). A rate of `0` stops the merge, so only
    /// the interrupt can end the pause.
    #[test]
    fn an_interrupt_ends_the_pause_of_a_merge() {
        use crate::util::InterruptHandle;
        use std::sync::mpsc;
        use std::time::Instant;

        let limiter = Arc::new(MergeRateLimiter::new());
        limiter.set_mb_per_sec(0.0).unwrap();
        let (handle_tx, handle_rx) = mpsc::channel();
        let (outcome_tx, outcome_rx) = mpsc::channel();
        let pausing = Arc::clone(&limiter);
        std::thread::spawn(move || {
            handle_tx.send(InterruptHandle::current()).unwrap();
            let outcome = pausing
                .pause(1024 * 1024)
                .map_err(|error| (error.java_simple_name(), error.to_string()));
            let _ = outcome_tx.send((outcome, InterruptHandle::current().is_interrupted()));
        });
        let handle = handle_rx.recv().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !handle.is_waiting() {
            assert!(Instant::now() < deadline, "the thread never paused");
            std::thread::sleep(Duration::from_millis(1));
        }
        handle.interrupt();
        let outcome = outcome_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("the interrupt did not end the pause");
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
        assert!(limiter.get_total_stopped_ns() > 0, "the pause is recorded");
    }
}

#[cfg(test)]
mod do_stall_interrupt_tests {
    //! `ConcurrentMergeScheduler.doStall()` (`ConcurrentMergeScheduler.java:654-661`)
    //! catches the `InterruptedException` of its `wait(250)` and throws
    //! `ThreadInterruptedException`.
    use super::*;
    use crate::util::InterruptHandle;
    use std::sync::mpsc;
    use std::time::Instant;

    /// Java oracle (`oracle/passG/InterruptOracle.java`, a subclass calling
    /// `doStall()` in a loop, interrupted after 300 ms): "waiting:
    /// class=ThreadInterruptedException message=java.lang.InterruptedException
    /// ... interruptedAfter=false".
    #[test]
    fn interrupting_a_stalled_thread_raises_thread_interrupted_exception() {
        let cms = Arc::new(ConcurrentMergeScheduler::new());
        let (handle_tx, handle_rx) = mpsc::channel();
        let (outcome_tx, outcome_rx) = mpsc::channel();
        let stalling = Arc::clone(&cms);
        std::thread::spawn(move || {
            handle_tx.send(InterruptHandle::current()).unwrap();
            let mut state = stalling.monitor();
            // A stalled producer stalls again after each 250 ms wait, as
            // `maybeStall` loops; bounded so the test cannot hang.
            for _ in 0..40 {
                if let Err(error) = stalling.do_stall_locked(&mut state) {
                    let _ = outcome_tx.send(Some((
                        error.java_simple_name(),
                        error.to_string(),
                        InterruptHandle::current().is_interrupted(),
                    )));
                    return;
                }
            }
            let _ = outcome_tx.send(None);
        });
        let handle = handle_rx.recv().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !handle.is_waiting() {
            assert!(Instant::now() < deadline, "the thread never stalled");
            std::thread::sleep(Duration::from_millis(1));
        }
        handle.interrupt();
        let outcome = outcome_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("the stalled thread did not return");
        assert_eq!(
            outcome,
            Some((
                "ThreadInterruptedException",
                "java.lang.InterruptedException".to_string(),
                false
            ))
        );
    }
}

#[cfg(test)]
mod merge_finally_tests {
    //! The `finally` blocks of `ConcurrentMergeScheduler.merge` and
    //! `runOnMergeFinished` (`ConcurrentMergeScheduler.java:599-603, 701-708`)
    //! run after a panic, the port's unchecked exception.
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// Hands out `merges`, then panics if it is told to.
    struct Source {
        merges: Mutex<Vec<OneMerge>>,
        panics_when_empty: bool,
        finished: AtomicUsize,
    }

    impl Source {
        fn new(merges: usize, panics_when_empty: bool) -> Arc<Self> {
            let merges = (0..merges)
                .map(|n| {
                    OneMerge::new(vec![crate::codecs::tests::test_segment_commit_info(
                        &format!("_{n}"),
                        1,
                    )])
                    .unwrap()
                })
                .collect();
            Arc::new(Self {
                merges: Mutex::new(merges),
                panics_when_empty,
                finished: AtomicUsize::new(0),
            })
        }
    }

    impl fmt::Display for Source {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("source")
        }
    }

    impl MergeSource for Source {
        fn get_next_merge(&self) -> Result<Option<OneMerge>> {
            let merge = self
                .merges
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop();
            assert!(merge.is_some() || !self.panics_when_empty, "no merge left");
            Ok(merge)
        }

        fn on_merge_finished(&self, _merge: &OneMerge) {
            self.finished.fetch_add(1, Ordering::SeqCst);
        }

        fn has_pending_merges(&self) -> Result<bool> {
            Ok(!self
                .merges
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty())
        }

        fn merge(&self, _merge: OneMerge) -> Result<()> {
            Ok(())
        }
    }

    /// A merge whose thread cannot be made is handed back to its source, else
    /// the writer waits for it for ever.
    #[test]
    fn a_merge_whose_thread_panics_on_creation_is_handed_back() {
        let cms = ConcurrentMergeScheduler::new();
        cms.set_max_merges_and_threads(2, 1).unwrap();
        cms.set_get_merge_thread_override(Some(Arc::new(|_, _, _| panic!("no thread"))));
        let source = Source::new(1, false);
        let merged = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            MergeScheduler::merge(
                &cms,
                Arc::clone(&source) as Arc<dyn MergeSource>,
                MergeTrigger::Explicit,
            )
        }));
        assert_eq!(
            merged
                .expect_err("the panic goes on")
                .downcast_ref::<&str>(),
            Some(&"no thread")
        );
        assert_eq!(source.finished.load(Ordering::SeqCst), 1);
        assert!(cms.merge_threads().is_empty());
    }

    /// The thread leaves the list, and the producers stalled on it are woken,
    /// though the source fails when the thread asks it for its next merge; the
    /// failure goes on to `handleMergeException`.
    #[test]
    fn a_merge_thread_leaves_the_list_when_the_next_merge_panics() {
        let cms = ConcurrentMergeScheduler::new();
        cms.set_max_merges_and_threads(2, 1).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        let listed = cms.handle();
        cms.set_handle_merge_exception_override(Some(Arc::new(move |error: LuceneError| {
            tx.lock()
                .unwrap()
                .send((listed.merge_threads().len(), error.to_string()))
                .unwrap();
        })));
        // The caller itself never asks for a second merge: `maybeStall` stops
        // it once the first is under way.
        cms.set_maybe_stall_override(Some(Arc::new({
            let first = AtomicBool::new(true);
            let caller = std::thread::current().id();
            move |_| Ok(std::thread::current().id() != caller || first.swap(false, Ordering::SeqCst))
        })));
        let source = Source::new(1, true);
        MergeScheduler::merge(
            &cms,
            Arc::clone(&source) as Arc<dyn MergeSource>,
            MergeTrigger::Explicit,
        )
        .unwrap();
        let (threads, error) = rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the failure reached handleMergeException");
        assert!(error.contains("no merge left"), "{error}");
        assert_eq!(threads, 0, "the merge thread is still listed");
        cms.sync();
        cms.set_handle_merge_exception_override(None);
    }
}
