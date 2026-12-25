//! `ReferenceManager` ported from `org.apache.lucene.search.ReferenceManager`.
//!
//! Utility that safely shares instances of a certain reference type across
//! multiple threads while periodically refreshing them. Each reference is
//! closed only once every thread has finished using it.
//!
//! This is the generic abstraction. The concrete [`crate::index::ReaderManager`]
//! binds it to [`crate::index::DirectoryReader`].
//!
//! Concurrency model (mirrors the Java source at
//! `lucene/core/src/java/org/apache/lucene/search/ReferenceManager.java`):
//!
//! * `current` is the volatile slot holding the managed reference. In Rust it
//!   lives behind an `RwLock<Option<Arc<G>>>`; reads (`acquire`) take a read
//!   lock only long enough to clone the `Arc`, while swaps (`swap_reference`,
//!   `close`) take a brief write lock.
//! * `refresh_lock` serializes refresh attempts. `maybe_refresh` uses
//!   `try_lock` so that at most one thread refreshes and others return
//!   immediately; `maybe_refresh_blocking` uses a blocking `lock`. The lock is
//!   reentrant, as Java's `ReentrantLock` is: a listener or a refresh source
//!   may refresh the same manager again on the refreshing thread. As in Java,
//!   nothing bounds that recursion.
//! * No other lock of the manager is held while a listener, the refresh source
//!   or the release of a reference runs.
//! * `acquire` loops: read `current`, `try_inc_ref`; on failure (the reference
//!   was closed concurrently) re-read `current` and retry. It never returns a
//!   closed reference.
//! * Listeners are snapshotted before notification (mirroring Java's
//!   `CopyOnWriteArrayList`), so a listener may add/remove listeners without
//!   deadlocking.

#![deny(unsafe_code)]

use std::sync::{Arc, RwLock};

use crate::error::{LuceneError, Result};
use crate::util::reentrant_lock::ReentrantLock;
use crate::util::IOUtils;

/// Message used when an operation is attempted on a closed manager.
///
/// Equivalent to `ReferenceManager.REFERENCE_MANAGER_IS_CLOSED_MSG`.
const REFERENCE_MANAGER_CLOSED_MSG: &str = "this ReferenceManager is closed";

/// Ref-counting contract that a managed reference type must satisfy.
///
/// Equivalent to the four abstract ref-counting methods on Java's
/// `ReferenceManager<G>` (`decRef`, `tryIncRef`, `getRefCount`). The method
/// names differ from [`crate::index::IndexReader`] to avoid ambiguity when
/// implementing this trait for `dyn DirectoryReader`, but the semantics are
/// identical: `release_ref` decrements and may close, `try_acquire_ref`
/// increments only if still open, `ref_count` reads the live count.
pub trait ManagedReference: Send + Sync {
    /// Decrements the reference count, closing the resource when it reaches
    /// zero.
    ///
    /// Equivalent to `ReferenceManager.decRef(G)`.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying decrement fails (for example, I/O
    /// during close).
    fn release_ref(&self) -> Result<()>;

    /// Attempts to increment the reference count, returning `false` if the
    /// reference is already closed.
    ///
    /// Equivalent to `ReferenceManager.tryIncRef(G)`.
    fn try_acquire_ref(&self) -> bool;

    /// Returns the current reference count.
    ///
    /// Equivalent to `ReferenceManager.getRefCount(G)`.
    fn ref_count(&self) -> i32;
}

/// Produces fresh references and provides subclass-specific lifecycle hooks.
///
/// Equivalent to the abstract method `refreshIfNeeded` and the overridable
/// `afterClose` / `afterMaybeRefresh` hooks on `ReferenceManager<G>`. Splitting
/// them onto a separate trait keeps `ReferenceManager` generic over the
/// reference type while allowing each concrete manager to supply its own
/// refresh strategy.
pub trait RefreshSource<G: ManagedReference + ?Sized>: Send + Sync {
    /// Returns a fresh reference if a refresh is needed, otherwise `None`.
    ///
    /// Implementations must never return the same reference passed in; return
    /// `None` instead when nothing changed.
    ///
    /// Equivalent to `ReferenceManager.refreshIfNeeded(G)`.
    ///
    /// # Errors
    ///
    /// Returns an error if the refresh operation fails.
    fn refresh_if_needed(&self, current: &Arc<G>) -> Result<Option<Arc<G>>>;

    /// Called after the manager is closed. Default is a no-op.
    ///
    /// Equivalent to `ReferenceManager.afterClose()`.
    ///
    /// # Errors
    ///
    /// Implementations may return an error from cleanup work.
    fn after_close(&self) -> Result<()> {
        Ok(())
    }

    /// Called after a refresh was attempted, regardless of whether a new
    /// reference was produced. Default is a no-op.
    ///
    /// Equivalent to `ReferenceManager.afterMaybeRefresh()`.
    ///
    /// # Errors
    ///
    /// Implementations may return an error from post-refresh work.
    fn after_maybe_refresh(&self) -> Result<()> {
        Ok(())
    }
}

/// Listener notified before and after a refresh attempt.
///
/// Equivalent to `ReferenceManager.RefreshListener`.
pub trait RefreshListener: Send + Sync {
    /// Called right before a refresh attempt starts.
    ///
    /// Equivalent to `RefreshListener.beforeRefresh()`.
    ///
    /// # Errors
    ///
    /// Implementations may return an error; it propagates out of the refresh
    /// call.
    fn before_refresh(&self) -> Result<()>;

    /// Called after the attempted refresh. If `did_refresh` is `true`, a new
    /// reference was installed and [`ReferenceManager::acquire`] will return it.
    ///
    /// Equivalent to `RefreshListener.afterRefresh(boolean)`.
    ///
    /// # Errors
    ///
    /// Implementations may return an error; it propagates out of the refresh
    /// call.
    fn after_refresh(&self, did_refresh: bool) -> Result<()>;
}

/// Generic near-real-time reference manager.
///
/// Equivalent to `org.apache.lucene.search.ReferenceManager<G>`.
///
/// Create a manager with [`ReferenceManager::new`], passing the initial
/// reference (the manager steals its ref count) and a [`RefreshSource`] that
/// knows how to produce a fresh reference. Call [`ReferenceManager::acquire`]
/// to obtain a reference (match each `acquire` with [`ReferenceManager::release`])
/// and [`ReferenceManager::maybe_refresh`] periodically to swap in a fresh
/// reference when the underlying index has changed.
pub struct ReferenceManager<G: ManagedReference + ?Sized + 'static> {
    /// The current managed reference, or `None` once the manager is closed.
    ///
    /// Mirrors the `volatile G current` field in Java.
    current: RwLock<Option<Arc<G>>>,
    /// Serializes refresh attempts. Mirrors `refreshLock` in Java, a
    /// `ReentrantLock` (`ReferenceManager.java:43`).
    refresh_lock: ReentrantLock,
    /// Listeners notified on refresh. Mirrors the `CopyOnWriteArrayList`.
    listeners: RwLock<Vec<Arc<dyn RefreshListener>>>,
    /// Refresh strategy and lifecycle hooks.
    source: Arc<dyn RefreshSource<G>>,
}

impl<G: ManagedReference + ?Sized + 'static> ReferenceManager<G> {
    /// Creates a new manager that steals the given reference.
    ///
    /// The caller transfers one reference count to the manager (matching
    /// Java's `ReaderManager(DirectoryReader)` which assigns `current`
    /// without incrementing).
    ///
    /// Equivalent to constructing a `ReferenceManager` subclass and assigning
    /// `current`.
    pub fn new(current: Arc<G>, source: Arc<dyn RefreshSource<G>>) -> Self {
        Self {
            current: RwLock::new(Some(current)),
            refresh_lock: ReentrantLock::default(),
            listeners: RwLock::new(Vec::new()),
            source,
        }
    }

    /// Returns `true` if the manager has been closed.
    pub fn is_closed(&self) -> bool {
        self.current
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
    }

    /// Obtains the current reference.
    ///
    /// Every `acquire` must be matched by [`release`]. The returned reference is
    /// guaranteed to be open (its ref count was successfully incremented).
    ///
    /// Equivalent to `ReferenceManager.acquire()`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::AlreadyClosed`](crate::error::LuceneErrorKind::AlreadyClosed)
    /// if the manager is closed.
    ///
    /// [`release`]: ReferenceManager::release
    pub fn acquire(&self) -> Result<Arc<G>> {
        loop {
            let ref_arc = {
                let guard = self
                    .current
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match guard.as_ref() {
                    Some(r) => Arc::clone(r),
                    None => {
                        return Err(LuceneError::already_closed(
                            REFERENCE_MANAGER_CLOSED_MSG.to_string(),
                        ))
                    }
                }
            };
            if self.try_inc_ref(&ref_arc) {
                return Ok(ref_arc);
            }
            // `tryIncRef` failed: the reference was closed concurrently.
            // If it is still the current reference, the manager is in an
            // illegal state (someone decremented outside the manager).
            if ref_arc.ref_count() == 0 {
                let still_current = {
                    let guard = self
                        .current
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.as_ref().is_some_and(|c| Arc::ptr_eq(c, &ref_arc))
                };
                if still_current {
                    return Err(LuceneError::illegal_state(
                        "The managed reference has already closed - this is likely a bug when the reference count is modified outside of the ReferenceManager"
                            .to_string(),
                    ));
                }
            }
            // Re-read `current` and retry.
        }
    }

    /// Releases a reference previously obtained via [`acquire`].
    ///
    /// Consumes the reference (the caller can no longer use it), mirroring the
    /// Java idiom of setting the reference to `null` in a `finally` clause.
    /// It is safe to call after the manager has been closed.
    ///
    /// Equivalent to `ReferenceManager.release(G)`.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying decrement fails.
    ///
    /// [`acquire`]: ReferenceManager::acquire
    pub fn release(&self, reference: Arc<G>) -> Result<()> {
        self.dec_ref(&reference)
    }

    /// Decrements the reference count of the given reference.
    ///
    /// Equivalent to the `protected abstract ReferenceManager.decRef(G)`, which
    /// [`release`](Self::release) calls. Java leaves it to the subclass; this
    /// port takes it from the [`ManagedReference`] contract the reference type
    /// itself implements, so the manager stays generic over `G`. It is `pub`
    /// because Rust has no `protected`.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying decrement fails (for example, I/O
    /// during close).
    pub fn dec_ref(&self, reference: &G) -> Result<()> {
        reference.release_ref()
    }

    /// Attempts to increment the reference count of the given reference,
    /// returning `true` when it succeeded.
    ///
    /// Equivalent to the `protected abstract ReferenceManager.tryIncRef(G)`,
    /// which [`acquire`](Self::acquire) calls. See [`dec_ref`](Self::dec_ref)
    /// for why it delegates to [`ManagedReference`] and why it is `pub`.
    pub fn try_inc_ref(&self, reference: &G) -> bool {
        reference.try_acquire_ref()
    }

    /// Periodically refreshes the managed reference if another thread is not
    /// already doing so.
    ///
    /// Returns `true` if the calling thread attempted the refresh (whether or
    /// not anything changed), and `false` if another thread is currently
    /// refreshing. A call made by the thread that is refreshing, from a
    /// [`RefreshListener`] for example, refreshes again.
    ///
    /// Equivalent to `ReferenceManager.maybeRefresh()`.
    ///
    /// # Errors
    ///
    /// Returns an error if refreshing fails, or
    /// [`LuceneErrorKind::AlreadyClosed`](crate::error::LuceneErrorKind::AlreadyClosed)
    /// if the manager is closed.
    pub fn maybe_refresh(&self) -> Result<bool> {
        self.ensure_open()?;
        // The guard unlocks after a panic too, as Java's `finally` does.
        let Some(_guard) = self.refresh_lock.try_lock() else {
            return Ok(false);
        };
        self.do_maybe_refresh()?;
        Ok(true)
    }

    /// Refreshes the managed reference, blocking if another thread is currently
    /// refreshing. A call made by the thread that is refreshing, from a
    /// [`RefreshListener`] for example, does not block: it refreshes again.
    ///
    /// Equivalent to `ReferenceManager.maybeRefreshBlocking()`.
    ///
    /// # Errors
    ///
    /// Returns an error if refreshing fails, or
    /// [`LuceneErrorKind::AlreadyClosed`](crate::error::LuceneErrorKind::AlreadyClosed)
    /// if the manager is closed.
    pub fn maybe_refresh_blocking(&self) -> Result<()> {
        self.ensure_open()?;
        let _guard = self.refresh_lock.lock();
        self.do_maybe_refresh()
    }

    /// Closes the manager to prevent future [`acquire`](Self::acquire) calls.
    ///
    /// The current reference is released; if other threads still hold acquired
    /// references, the underlying resource is only freed once the last one is
    /// released. Calling `close` more than once has no effect.
    ///
    /// Equivalent to `ReferenceManager.close()`.
    ///
    /// # Errors
    ///
    /// Returns an error if releasing the current reference or
    /// [`RefreshSource::after_close`] fails.
    pub fn close(&self) -> Result<()> {
        let old = self
            .current
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        match old {
            // `if (current != null) { swapReference(null); afterClose(); }`.
            Some(old) => {
                self.release(old)?;
                self.source.after_close()
            }
            None => Ok(()),
        }
    }

    /// Adds a listener to be notified when a reference is refreshed or swapped.
    ///
    /// Equivalent to `ReferenceManager.addListener(RefreshListener)`.
    pub fn add_listener(&self, listener: Arc<dyn RefreshListener>) {
        let mut listeners = self
            .listeners
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        listeners.push(listener);
    }

    /// Removes a listener previously added with [`add_listener`].
    ///
    /// Equivalent to `ReferenceManager.removeListener(RefreshListener)`.
    ///
    /// [`add_listener`]: ReferenceManager::add_listener
    pub fn remove_listener(&self, listener: &Arc<dyn RefreshListener>) {
        let mut listeners = self
            .listeners
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        listeners.retain(|x| !Arc::ptr_eq(x, listener));
    }

    // -- internals -----------------------------------------------------------

    /// Throws `AlreadyClosed` if the manager is closed.
    fn ensure_open(&self) -> Result<()> {
        if self
            .current
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
        {
            Err(LuceneError::already_closed(
                REFERENCE_MANAGER_CLOSED_MSG.to_string(),
            ))
        } else {
            Ok(())
        }
    }

    /// Atomically swaps the current reference, releasing the old one.
    ///
    /// The old reference is released *after* dropping the write lock so that a
    /// potentially slow `do_close` does not block concurrent `acquire` reads.
    /// A failure of that release is returned with the new reference already
    /// installed, as in Java.
    ///
    /// Equivalent to `ReferenceManager.swapReference(G)`; `close`, which passes
    /// `null` in Java, empties the slot itself.
    fn swap_reference(&self, new_ref: Arc<G>) -> Result<()> {
        let old = self
            .current
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
            .map(|current| std::mem::replace(current, new_ref));
        match old {
            Some(old) => self.release(old),
            None => Err(LuceneError::already_closed(
                REFERENCE_MANAGER_CLOSED_MSG.to_string(),
            )),
        }
    }

    /// Core refresh logic. It takes `refresh_lock` itself, which its callers
    /// already hold: Java does so to protect the refresh from a call made
    /// outside the scope of the lock (`ReferenceManager.java:155-161`).
    ///
    /// Equivalent to `ReferenceManager.doMaybeRefresh()`
    /// (`ReferenceManager.java:154-188`). Its `finally` blocks run after a
    /// panic too, and what one of them raises replaces what the block before
    /// it raised: a failing release of the reference also skips the listeners.
    fn do_maybe_refresh(&self) -> Result<()> {
        let _guard = self.refresh_lock.lock();
        let reference = self.acquire()?;
        let mut refreshed = false;
        IOUtils::try_finally(
            &mut refreshed,
            |refreshed| {
                self.notify_refresh_listeners_before()?;
                let Some(new_reference) = self.source.refresh_if_needed(&reference)? else {
                    return Ok(());
                };
                debug_assert!(
                    !Arc::ptr_eq(&new_reference, &reference),
                    "refreshIfNeeded should return null if refresh wasn't needed"
                );
                IOUtils::try_finally(
                    refreshed,
                    |refreshed| {
                        self.swap_reference(Arc::clone(&new_reference))?;
                        *refreshed = true;
                        Ok(())
                    },
                    |refreshed| {
                        if *refreshed {
                            Ok(())
                        } else {
                            self.release(Arc::clone(&new_reference))
                        }
                    },
                )
            },
            |refreshed| {
                self.release(Arc::clone(&reference))?;
                self.notify_refresh_listeners_refreshed(*refreshed)
            },
        )?;
        self.source.after_maybe_refresh()
    }

    /// Snapshots the listeners and calls `before_refresh` on each.
    ///
    /// Equivalent to the private
    /// `ReferenceManager.notifyRefreshListenersBefore()`. Java iterates the
    /// `CopyOnWriteArrayList` directly; the snapshot taken here is what makes
    /// the `RwLock` behave like one, so a listener may add or remove listeners
    /// without deadlocking.
    fn notify_refresh_listeners_before(&self) -> Result<()> {
        let snapshot: Vec<Arc<dyn RefreshListener>> = self
            .listeners
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for listener in &snapshot {
            listener.before_refresh()?;
        }
        Ok(())
    }

    /// Snapshots the listeners and calls `after_refresh` on each.
    ///
    /// Equivalent to the private
    /// `ReferenceManager.notifyRefreshListenersRefreshed(boolean)`; see
    /// [`notify_refresh_listeners_before`](Self::notify_refresh_listeners_before)
    /// for why the listeners are snapshotted.
    fn notify_refresh_listeners_refreshed(&self, did_refresh: bool) -> Result<()> {
        let snapshot: Vec<Arc<dyn RefreshListener>> = self
            .listeners
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for listener in &snapshot {
            listener.after_refresh(did_refresh)?;
        }
        Ok(())
    }
}

impl<G: ManagedReference + ?Sized + 'static> Drop for ReferenceManager<G> {
    /// Best-effort cleanup if the manager is dropped without calling
    /// [`close`](Self::close).
    ///
    /// Java does not define a finalizer; in Rust the `Drop` impl ensures the
    /// current reference is released so its ref count does not leak. Errors
    /// from `release_ref` are swallowed (there is no caller to report them
    /// to); callers should invoke [`close`](Self::close) explicitly to observe
    /// errors.
    fn drop(&mut self) {
        let old = self
            .current
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(old) = old {
            let _ = old.release_ref();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::LuceneErrorKind;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::Mutex;

    /// A reference whose release fails with `failure`, once it is counted.
    struct Reference {
        count: AtomicI32,
        failure: Option<&'static str>,
    }

    impl Reference {
        fn new(failure: Option<&'static str>) -> Arc<Self> {
            Arc::new(Self {
                count: AtomicI32::new(1),
                failure,
            })
        }
    }

    impl ManagedReference for Reference {
        fn release_ref(&self) -> Result<()> {
            self.count.fetch_sub(1, Ordering::SeqCst);
            self.failure
                .map_or(Ok(()), |message| Err(LuceneError::illegal_state(message)))
        }

        fn try_acquire_ref(&self) -> bool {
            self.count.fetch_add(1, Ordering::SeqCst);
            true
        }

        fn ref_count(&self) -> i32 {
            self.count.load(Ordering::SeqCst)
        }
    }

    /// The manager is shared between threads, whatever its lock is made of.
    const _: fn() = || {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ReferenceManager<Reference>>();
    };

    type Refresh = dyn Fn() -> Result<Option<Arc<Reference>>> + Send + Sync;

    struct Source(Box<Refresh>);

    impl RefreshSource<Reference> for Source {
        fn refresh_if_needed(&self, _: &Arc<Reference>) -> Result<Option<Arc<Reference>>> {
            (self.0)()
        }
    }

    /// Records the `did_refresh` of each notification, and fails with
    /// `failure`.
    #[derive(Default)]
    struct Listener {
        refreshed: Mutex<Vec<bool>>,
        failure: Option<&'static str>,
    }

    impl RefreshListener for Listener {
        fn before_refresh(&self) -> Result<()> {
            Ok(())
        }

        fn after_refresh(&self, did_refresh: bool) -> Result<()> {
            self.refreshed.lock().unwrap().push(did_refresh);
            self.failure
                .map_or(Ok(()), |message| Err(LuceneError::illegal_state(message)))
        }
    }

    fn manager(
        current: &Arc<Reference>,
        listener: &Arc<Listener>,
        refresh: impl Fn() -> Result<Option<Arc<Reference>>> + Send + Sync + 'static,
    ) -> ReferenceManager<Reference> {
        let manager = ReferenceManager::new(
            Arc::clone(current),
            Arc::new(Source(Box::new(refresh))) as Arc<dyn RefreshSource<Reference>>,
        );
        manager.add_listener(Arc::clone(listener) as Arc<dyn RefreshListener>);
        manager
    }

    fn message(outcome: Result<bool>) -> String {
        match outcome.unwrap_err().kind() {
            LuceneErrorKind::IllegalState { message, .. } => message.clone(),
            kind => panic!("{kind:?}"),
        }
    }

    /// `doMaybeRefresh` releases the reference and notifies the listeners in
    /// its `finally`, and `maybeRefresh` unlocks `refreshLock` in its own
    /// (`ReferenceManager.java:154-221`): a refresh that panicked leaves a
    /// manager that refreshes again.
    #[test]
    fn a_panicking_refresh_leaves_the_manager_able_to_refresh() {
        let current = Reference::new(None);
        let next = Reference::new(None);
        let listener = Arc::new(Listener::default());
        let calls = AtomicI32::new(0);
        let fresh = Arc::clone(&next);
        let manager = manager(&current, &listener, move || {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            assert!(call > 0, "first refresh");
            // Never the reference passed in (`ReferenceManager.java:167`).
            Ok((call == 1).then(|| Arc::clone(&fresh)))
        });

        assert!(catch_unwind(AssertUnwindSafe(|| manager.maybe_refresh())).is_err());
        assert_eq!(current.ref_count(), 1);
        assert_eq!(*listener.refreshed.lock().unwrap(), [false]);

        assert!(manager.maybe_refresh().unwrap());
        assert_eq!((current.ref_count(), next.ref_count()), (0, 1));
        assert_eq!(*listener.refreshed.lock().unwrap(), [false, true]);
        manager.maybe_refresh_blocking().unwrap();
        assert_eq!(*listener.refreshed.lock().unwrap(), [false, true, false]);
    }

    /// `maybeRefresh` returns `false` only while another thread holds
    /// `refreshLock`: the thread that holds it refreshes.
    #[test]
    fn maybe_refresh_returns_false_while_another_thread_refreshes() {
        let manager = manager(
            &Reference::new(None),
            &Arc::new(Listener::default()),
            || Ok(None),
        );
        let on_another_thread =
            || std::thread::scope(|scope| scope.spawn(|| manager.maybe_refresh()).join().unwrap());
        let guard = manager.refresh_lock.lock();
        assert!(!on_another_thread().unwrap());
        assert!(manager.maybe_refresh().unwrap());
        assert!(!on_another_thread().unwrap());
        drop(guard);
        assert!(on_another_thread().unwrap());
    }

    /// What `release(reference)` throws in the `finally` replaces what the
    /// refresh threw, and skips the listeners.
    #[test]
    fn a_failing_release_replaces_the_refresh_failure() {
        let current = Reference::new(Some("release"));
        let listener = Arc::new(Listener::default());
        let manager = manager(&current, &listener, || {
            Err(LuceneError::illegal_state("refresh"))
        });
        assert_eq!(message(manager.maybe_refresh()), "release");
        assert!(listener.refreshed.lock().unwrap().is_empty());
    }

    /// What a listener throws in the `finally` replaces what the refresh
    /// threw.
    #[test]
    fn a_failing_listener_replaces_the_refresh_failure() {
        let listener = Arc::new(Listener {
            failure: Some("listener"),
            ..Listener::default()
        });
        let current = Reference::new(None);
        let manager = manager(&current, &listener, || {
            Err(LuceneError::illegal_state("refresh"))
        });
        assert_eq!(message(manager.maybe_refresh()), "listener");
        assert_eq!(current.ref_count(), 1);
    }

    /// `swapReference` installs the new reference before it releases the old
    /// one: when that release fails, `refreshed` stays `false`, the new
    /// reference is released, and what that release throws is thrown.
    #[test]
    fn a_failing_swap_releases_the_new_reference() {
        let current = Reference::new(None);
        let old_failing = Reference::new(Some("old"));
        for (reference, expected) in [(old_failing, "old"), (current, "new")] {
            let listener = Arc::new(Listener::default());
            let next = Reference::new(Some("new"));
            let fresh = Arc::clone(&next);
            let calls = AtomicI32::new(0);
            let manager = manager(&reference, &listener, move || {
                Ok((calls.fetch_add(1, Ordering::SeqCst) == 0).then(|| Arc::clone(&fresh)))
            });
            if expected == "old" {
                // The failure of the swap, then of `release(newReference)`,
                // then of `release(reference)`: the last one is thrown.
                assert_eq!(message(manager.maybe_refresh()), "old");
                assert_eq!((reference.ref_count(), next.ref_count()), (0, 0));
                assert!(listener.refreshed.lock().unwrap().is_empty());
            } else {
                assert!(manager.maybe_refresh().unwrap());
                // The new reference is current now, and its release fails.
                assert_eq!(message(manager.maybe_refresh()), "new");
                assert_eq!((reference.ref_count(), next.ref_count()), (0, 1));
            }
        }
    }
}
