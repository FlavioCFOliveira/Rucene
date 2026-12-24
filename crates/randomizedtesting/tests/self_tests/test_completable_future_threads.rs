//! Port of `com.carrotsearch.randomizedtesting.TestCompletableFutureThreads`
//! (randomized-runner 2.9.2 test sources, Apache-2.0).
//!
//! **Divergence.** The nested test completes a `CompletableFuture` on timeout
//! (`TestCompletableFutureThreads.java:26-42`), which starts the JVM's delay
//! scheduler, a daemon thread that outlives the test:
//! `CompletableFutureDelayScheduler` before JDK 25,
//! `ForkJoinPool.commonPool-delayScheduler` from JDK 25 on. Rust has no
//! `CompletableFuture`: the nested test starts a daemon thread of each name,
//! as the two JVMs do, and the outer test also checks that both still ran
//! when the leak check had passed.

use std::sync::{Arc, LazyLock, Mutex};

use randomizedtesting::annotations::{Action, Scope, ThreadLeakAction, ThreadLeakScope};
use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::jdk::thread::Thread;

use crate::support::{assert_true_msg, cls, nested, test, unit, RANDOMIZED_TEST};
use crate::with_nested_test_class::{
    assume_running_nested, check_tests_output, CLASS as WITH_NESTED,
};

/// The delay scheduler's name before and from JDK 25.
const SCHEDULERS: [&str; 2] = [
    "CompletableFutureDelayScheduler",
    "ForkJoinPool.commonPool-delayScheduler",
];

/// The schedulers the nested test started.
static STARTED: Mutex<Vec<Thread>> = Mutex::new(Vec::new());

/// Takes the schedulers started so far.
fn take_started() -> Vec<Thread> {
    std::mem::take(&mut *STARTED.lock().unwrap_or_else(|e| e.into_inner()))
}

/// A scheduler: a daemon thread that waits for work until interrupted.
fn start_scheduler(name: &str) -> Thread {
    let t = Thread::new(name, || while Thread::try_sleep(1000).is_ok() {});
    t.set_daemon(true);
    t.start();
    t
}

static NESTED: LazyLock<Arc<Class>> = LazyLock::new(|| {
    nested("TestCompletableFutureThreads", "Nested")
        .extends(&RANDOMIZED_TEST)
        .annotate(ThreadLeakScope {
            value: Scope::Suite,
        })
        .annotate(ThreadLeakAction {
            value: vec![Action::Interrupt],
        })
        .constructor(unit())
        .method(test("testMethod1", || {
            assume_running_nested();
            let threads = SCHEDULERS.map(start_scheduler);
            STARTED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(threads);
        }))
        .build()
});

/// `TestCompletableFutureThreads extends WithNestedTestClass`.
pub fn classes() -> Vec<Arc<Class>> {
    vec![cls("TestCompletableFutureThreads")
        .extends(&WITH_NESTED)
        .constructor(unit())
        .method(test("testDelaySchedulerNotReportedAsLeak", || {
            check_tests_output(1, 0, 0, 0, &NESTED);
            // The leak check neither reported nor interrupted them.
            let started = take_started();
            assert_true_msg("both schedulers started", started.len() == 2);
            for t in &started {
                assert_true_msg(&t.name(), t.is_alive() && !t.is_interrupted());
            }
            for t in &started {
                t.interrupt();
                t.join_millis(10_000);
            }
        }))
        .build()]
}
