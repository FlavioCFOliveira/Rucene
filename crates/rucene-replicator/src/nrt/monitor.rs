//! The Java monitor: `synchronized`, `wait`, `notify`, `notifyAll` and
//! `Thread.holdsLock`.
//!
//! The classes of the package lock themselves and each other, enter monitors
//! they already hold (`CopyJob.transferAndCancel` calls
//! `_transferAndCancel`), and wait on them. `std::sync::Mutex` is not
//! reentrant and poisons on a panic; Java's monitor is reentrant and is
//! released when an exception leaves the block.
//!
//! **Divergence from Lucene 10.6.1 (the JDK).** `Thread.interrupt()` wakes a
//! thread in `Object.wait` at once. Here the wait is made of stretches of at
//! most 10 ms, and the thread looks for an interruption after each, because an
//! interrupter does not hold the monitor and its notification can be lost just
//! before the wait begins (see [`wait_interruptibly`]). In that case the
//! interruption arrives at most 10 ms late. A wait without a limit also returns
//! after each stretch, as the spurious wake-up `Object.wait` allows: every
//! caller re-checks its condition.

use std::marker::PhantomData;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;
use std::time::Duration;

use rucene::util::concurrent::{enter_thread_wait, ThreadWaitState};
use rucene::util::{wait_interruptibly, InterruptedException};

/// The owner of a monitor and how many times it entered it.
#[derive(Debug, Default)]
struct Ownership {
    owner: Option<ThreadId>,
    holds: usize,
}

/// The monitor of a Java object.
///
/// A panic while a thread holds the monitor releases it and does not poison
/// it, as Java releases a monitor when an exception leaves it.
#[derive(Debug, Default)]
pub struct Monitor {
    /// Locked only inside the methods, never while the monitor is merely
    /// held.
    ownership: Mutex<Ownership>,
    /// Threads waiting to enter the monitor.
    entry: Condvar,
    /// Threads in `Object.wait`.
    waiters: Arc<Condvar>,
}

impl Monitor {
    /// A monitor no thread holds.
    pub fn new() -> Self {
        Self::default()
    }

    fn ownership(&self) -> MutexGuard<'_, Ownership> {
        self.ownership
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until no thread owns the monitor, then makes the current thread
    /// its owner, `holds` times.
    fn acquire<'a>(&'a self, mut state: MutexGuard<'a, Ownership>, holds: usize) {
        while state.owner.is_some() {
            state = self
                .entry
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state.owner = Some(std::thread::current().id());
        state.holds = holds;
    }

    /// Enters the monitor, waiting while another thread holds it; the monitor
    /// is left when the guard drops. A thread may enter a monitor it holds.
    ///
    /// Equivalent to `synchronized (this) { … }`.
    pub fn synchronized(&self) -> MonitorGuard<'_> {
        let mut state = self.ownership();
        if state.owner == Some(std::thread::current().id()) {
            state.holds += 1;
        } else {
            self.acquire(state, 1);
        }
        MonitorGuard {
            monitor: self,
            not_send: PhantomData,
        }
    }

    /// Whether the current thread holds the monitor.
    ///
    /// Equivalent to `Thread.holdsLock(Object)`.
    pub fn holds_lock(&self) -> bool {
        self.ownership().owner == Some(std::thread::current().id())
    }
}

/// One entry of the current thread into a [`Monitor`], left on drop.
///
/// It cannot be sent to another thread: a monitor belongs to the thread that
/// entered it.
#[must_use = "the monitor is left when the guard drops"]
#[derive(Debug)]
pub struct MonitorGuard<'a> {
    monitor: &'a Monitor,
    not_send: PhantomData<*const ()>,
}

impl MonitorGuard<'_> {
    /// Waits until another thread notifies the monitor or this thread is
    /// interrupted. Every hold of the thread is released during the wait and
    /// restored before the return. It may return spuriously, as Java's: the
    /// caller re-checks its condition.
    ///
    /// Equivalent to `Object.wait()`.
    ///
    /// # Errors
    ///
    /// [`InterruptedException`] when the thread is, or becomes, interrupted;
    /// its interrupt status is then cleared.
    pub fn wait(&self) -> Result<(), InterruptedException> {
        self.wait_for(None)
    }

    /// Waits as [`wait`](Self::wait) does, for at most `timeout_millis`
    /// milliseconds; `0` waits without a limit.
    ///
    /// Equivalent to `Object.wait(long)`.
    ///
    /// # Errors
    ///
    /// As [`wait`](Self::wait).
    pub fn wait_millis(&self, timeout_millis: u64) -> Result<(), InterruptedException> {
        self.wait_for((timeout_millis != 0).then(|| Duration::from_millis(timeout_millis)))
    }

    fn wait_for(&self, timeout: Option<Duration>) -> Result<(), InterruptedException> {
        let monitor = self.monitor;
        let mut state = monitor.ownership();
        let holds = std::mem::take(&mut state.holds);
        state.owner = None;
        monitor.entry.notify_one();
        let (state, outcome) = {
            let _waiting = enter_thread_wait(match timeout {
                None => ThreadWaitState::Waiting,
                Some(_) => ThreadWaitState::TimedWaiting,
            });
            wait_interruptibly(&monitor.waiters, state, timeout)
                .unwrap_or_else(PoisonError::into_inner)
        };
        monitor.acquire(state, holds);
        outcome
    }

    /// Wakes one thread that waits on the monitor.
    ///
    /// Equivalent to `Object.notify()`.
    pub fn notify(&self) {
        self.monitor.waiters.notify_one();
    }

    /// Wakes every thread that waits on the monitor.
    ///
    /// Equivalent to `Object.notifyAll()`.
    pub fn notify_all(&self) {
        self.monitor.waiters.notify_all();
    }
}

impl Drop for MonitorGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.monitor.ownership();
        state.holds -= 1;
        if state.holds == 0 {
            state.owner = None;
            drop(state);
            self.monitor.entry.notify_one();
        }
    }
}

/// A collection whose every call runs under one monitor, which a caller may
/// hold across several calls, as it does to iterate.
///
/// Equivalent to `Collections.synchronizedSet(Set)` and
/// `Collections.synchronizedList(List)`, whose mutex is the wrapper itself.
#[derive(Debug, Default)]
pub struct Synchronized<C> {
    monitor: Monitor,
    collection: Mutex<C>,
}

impl<C> Synchronized<C> {
    /// Wraps `collection`.
    pub fn new(collection: C) -> Self {
        Self {
            monitor: Monitor::new(),
            collection: Mutex::new(collection),
        }
    }

    /// Locks the wrapper, as Java's `synchronized (set) { … }`; the calls the
    /// thread makes to [`with`](Self::with) meanwhile re-enter it.
    pub fn synchronized(&self) -> MonitorGuard<'_> {
        self.monitor.synchronized()
    }

    /// Runs one call on the collection under the monitor.
    ///
    /// `call` must not reach this wrapper again.
    pub fn with<R>(&self, call: impl FnOnce(&mut C) -> R) -> R {
        let _guard = self.monitor.synchronized();
        call(
            &mut self
                .collection
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{channel, RecvTimeoutError};
    use std::time::Instant;

    use rucene::util::InterruptHandle;

    use super::*;

    /// Far longer than any step of the test, and shorter than the waits that
    /// must end before their timeout.
    const LIMIT: Duration = Duration::from_secs(30);
    const LONG_WAIT_MILLIS: u64 = 120_000;

    /// The contract of the Java monitor (`Object.wait`, `Object.notify`, JLS
    /// 17.1 and 17.2), which `std::sync::Mutex` and `Condvar` do not give:
    /// reentrancy, a wait that releases every hold and restores it,
    /// notification, timeout, interruption, and no poison after a panic.
    #[test]
    fn behaves_as_a_java_monitor() {
        let monitor = &Monitor::new();
        let holds = || monitor.ownership().holds;

        // Reentrancy: the last guard to drop leaves the monitor.
        std::thread::scope(|scope| {
            let outer = monitor.synchronized();
            let inner = monitor.synchronized();
            assert_eq!(holds(), 2);
            let (entered, entries) = channel();
            scope.spawn(move || {
                assert!(!monitor.holds_lock(), "another thread holds it");
                let _guard = monitor.synchronized();
                assert!(monitor.holds_lock());
                entered.send(()).unwrap();
            });
            let blocked = || {
                assert!(monitor.holds_lock());
                assert_eq!(
                    entries.recv_timeout(Duration::from_millis(50)),
                    Err(RecvTimeoutError::Timeout),
                    "a held monitor admits no other thread"
                );
            };
            blocked();
            drop(inner);
            blocked();
            drop(outer);
            entries.recv_timeout(LIMIT).expect("the monitor was left");
        });
        assert!(!monitor.holds_lock());

        // Notification: the wait releases both holds, or this thread could not
        // enter, ends before its timeout, and restores them.
        for notify in [MonitorGuard::notify, MonitorGuard::notify_all] {
            let notified = &AtomicBool::new(false);
            std::thread::scope(|scope| {
                let (holding, held) = channel();
                let waiter = scope.spawn(move || {
                    let _outer = monitor.synchronized();
                    let inner = monitor.synchronized();
                    holding.send(()).unwrap();
                    let start = Instant::now();
                    while !notified.load(Ordering::SeqCst) {
                        inner.wait_millis(LONG_WAIT_MILLIS).unwrap();
                    }
                    assert!(monitor.holds_lock());
                    assert_eq!(monitor.ownership().holds, 2);
                    start.elapsed()
                });
                held.recv_timeout(LIMIT).unwrap();
                // Repeated: `wait_interruptibly` may miss one notification,
                // its declared divergence.
                while !waiter.is_finished() {
                    let guard = monitor.synchronized();
                    notified.store(true, Ordering::SeqCst);
                    notify(&guard);
                    drop(guard);
                    std::thread::sleep(Duration::from_millis(1));
                }
                assert!(waiter.join().unwrap() < LIMIT, "woken, not timed out");
            });
            assert_eq!(holds(), 0);
        }

        // Timeout.
        {
            let _outer = monitor.synchronized();
            let inner = monitor.synchronized();
            let start = Instant::now();
            inner.wait_millis(20).unwrap();
            assert!(start.elapsed() >= Duration::from_millis(20));
            assert!(monitor.holds_lock());
            assert_eq!(holds(), 2);
        }

        // Interruption, before and during the wait: the holds are restored and
        // the interrupt status is cleared.
        std::thread::scope(|scope| {
            let (holding, held) = channel();
            let waiter = scope.spawn(move || {
                let _outer = monitor.synchronized();
                let inner = monitor.synchronized();
                let start = Instant::now();
                let interrupted = |outcome: Result<(), InterruptedException>| {
                    assert!(outcome.is_err());
                    assert!(!InterruptHandle::interrupted(), "the status is cleared");
                    assert!(monitor.holds_lock());
                    assert_eq!(monitor.ownership().holds, 2);
                };
                InterruptHandle::current().interrupt();
                interrupted(inner.wait_millis(LONG_WAIT_MILLIS));
                holding.send(InterruptHandle::current()).unwrap();
                interrupted(inner.wait_millis(LONG_WAIT_MILLIS));
                start.elapsed()
            });
            let handle = held.recv_timeout(LIMIT).unwrap();
            // Entered only once the other thread waits.
            drop(monitor.synchronized());
            handle.interrupt();
            assert!(waiter.join().unwrap() < LIMIT, "interrupted, not timed out");
        });
        assert_eq!(holds(), 0);

        // A panic releases every hold and poisons neither the monitor nor the
        // collection a `Synchronized` wraps.
        let collection = &Synchronized::new(vec![1]);
        let panicked = std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    let _outer = monitor.synchronized();
                    let _inner = monitor.synchronized();
                    collection.with(|_| panic!("expected by the test"));
                })
                .join()
        });
        assert!(panicked.is_err());
        assert_eq!(holds(), 0);
        let guard = monitor.synchronized();
        assert!(monitor.holds_lock());
        drop(guard);
        assert_eq!(collection.with(|elements| elements.len()), 1);
    }
}
