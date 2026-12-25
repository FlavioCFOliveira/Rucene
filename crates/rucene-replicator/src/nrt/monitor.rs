//! The Java monitor: `synchronized`, `wait`, `notify`, `notifyAll` and
//! `Thread.holdsLock`.
//!
//! The classes of the package lock themselves and each other, enter monitors
//! they already hold (`CopyJob.transferAndCancel` calls
//! `_transferAndCancel`), and wait on them. `std::sync::Mutex` is not
//! reentrant and poisons on a panic; Java's monitor is reentrant and is
//! released when an exception leaves the block.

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
