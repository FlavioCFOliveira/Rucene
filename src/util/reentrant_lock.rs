//! A mutual-exclusion lock the thread holding it may take again.
//!
//! Java's monitors (`synchronized`) and its
//! `java.util.concurrent.locks.ReentrantLock` are reentrant, and
//! `std::sync::Mutex` is not. [`ReentrantLock`] stands for both wherever Lucene
//! relies on that: `IndexWriter.commitLock` and `ReferenceManager.refreshLock`
//! (`ReferenceManager.java:43`).

#![deny(unsafe_code)]

use std::marker::PhantomData;
use std::sync::{Condvar, Mutex, PoisonError};
use std::thread::ThreadId;

/// A mutual-exclusion lock the thread holding it may take again.
///
/// Equivalent to a Java monitor, or to a `new ReentrantLock()`, whose default
/// is not fair. Each hold is a [`ReentrantGuard`]; another thread can take the
/// lock once the owner has dropped all of its guards. A guard dropped by a
/// panic releases its hold, as `unlock()` in a `finally` block does, and leaves
/// the lock usable.
#[derive(Default)]
pub(crate) struct ReentrantLock {
    /// The owning thread and how many times it holds the lock.
    owner: Mutex<(Option<ThreadId>, usize)>,
    /// Signalled when the owner releases the lock for the last time.
    released: Condvar,
}

impl ReentrantLock {
    /// Takes the lock, waiting while another thread holds it.
    ///
    /// Equivalent to `ReentrantLock.lock()`.
    pub(crate) fn lock(&self) -> ReentrantGuard<'_> {
        let mut owner = self.owner.lock().unwrap_or_else(PoisonError::into_inner);
        while !Self::take(&mut owner) {
            owner = self
                .released
                .wait(owner)
                .unwrap_or_else(PoisonError::into_inner);
        }
        ReentrantGuard::new(self)
    }

    /// Takes the lock unless another thread holds it, without waiting; `None`
    /// when one does.
    ///
    /// Equivalent to `ReentrantLock.tryLock()`, which also succeeds for the
    /// thread that already holds the lock.
    pub(crate) fn try_lock(&self) -> Option<ReentrantGuard<'_>> {
        let mut owner = self.owner.lock().unwrap_or_else(PoisonError::into_inner);
        Self::take(&mut owner).then(|| ReentrantGuard::new(self))
    }

    /// Records one more hold of the calling thread, unless another thread owns
    /// the lock; returns whether it did.
    fn take(owner: &mut (Option<ThreadId>, usize)) -> bool {
        let me = std::thread::current().id();
        match owner.0 {
            None => {
                *owner = (Some(me), 1);
                true
            }
            Some(holder) if holder == me => {
                owner.1 += 1;
                true
            }
            Some(_) => false,
        }
    }
}

/// One hold of a [`ReentrantLock`], released when dropped.
///
/// The hold belongs to the thread that took it, as a Java monitor's does, so
/// the guard is `!Send`: dropping it on another thread would release a lock
/// that thread does not own.
#[must_use = "the hold is released when the guard is dropped"]
pub(crate) struct ReentrantGuard<'a> {
    lock: &'a ReentrantLock,
    _not_send: PhantomData<*const ()>,
}

impl<'a> ReentrantGuard<'a> {
    /// The guard of a hold already recorded in `lock`.
    fn new(lock: &'a ReentrantLock) -> Self {
        Self {
            lock,
            _not_send: PhantomData,
        }
    }
}

impl Drop for ReentrantGuard<'_> {
    fn drop(&mut self) {
        let mut owner = self
            .lock
            .owner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        owner.1 -= 1;
        if owner.1 == 0 {
            owner.0 = None;
            self.lock.released.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    /// Whether a thread that does not hold `lock` can take it now.
    fn free_for_another_thread(lock: &ReentrantLock) -> bool {
        std::thread::scope(|scope| {
            scope
                .spawn(|| lock.try_lock().is_some())
                .join()
                .expect("try_lock does not panic")
        })
    }

    /// The hold belongs to the thread that took it, as a Java monitor's does:
    /// [`ReentrantGuard`] must not be `Send`. The assertion is
    /// `static_assertions::assert_not_impl_any!`'s: were the guard `Send`, both
    /// blanket impls would apply and the item reference below would be
    /// ambiguous, failing to compile.
    #[test]
    fn the_guard_is_not_send() {
        trait AmbiguousIfSend<A> {
            fn some_item() {}
        }
        impl<T: ?Sized> AmbiguousIfSend<()> for T {}
        impl<T: ?Sized + Send> AmbiguousIfSend<u8> for T {}
        let _ = <ReentrantGuard<'static> as AmbiguousIfSend<_>>::some_item;
    }

    /// `tryLock()` succeeds for the owner, and the lock is free for another
    /// thread only after as many releases as holds.
    #[test]
    fn the_owner_holds_the_lock_until_its_last_release() {
        let lock = ReentrantLock::default();
        let first = lock.try_lock().expect("a free lock");
        let second = lock.try_lock().expect("the owner takes it again");
        let third = lock.lock();
        for guard in [first, third, second] {
            assert!(!free_for_another_thread(&lock));
            drop(guard);
        }
        assert!(free_for_another_thread(&lock));
    }

    /// A panic releases the holds it unwinds through, and no others.
    #[test]
    fn a_panic_releases_its_holds() {
        let lock = ReentrantLock::default();
        let outer = lock.lock();
        let unwound = catch_unwind(AssertUnwindSafe(|| {
            let _inner = lock.lock();
            panic!("while holding the lock");
        }));
        assert!(unwound.is_err());
        assert!(!free_for_another_thread(&lock));
        drop(outer);
        assert!(free_for_another_thread(&lock));
    }
}
