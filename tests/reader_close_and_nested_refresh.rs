/*
 * Licensed to the Apache Software Foundation (ASF) under one or more
 * contributor license agreements.  See the NOTICE file distributed with
 * this work for additional information regarding copyright ownership.
 * The ASF licenses this file to You under the Apache License, Version 2.0
 * (the "License"); you may not use this file except in compliance with
 * the License.  You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! What [`IndexReader::dec_ref`] raises and runs when closing fails (rmp #804),
//! and what a [`ReferenceManager`] does when a listener refreshes it again (rmp
//! #803), each compared with Lucene 10.6.1
//! (`tests/fixtures/sprint25-oracle/ReaderCloseAndRefreshOracle.java`, which
//! prints the same lines).

mod jvm_fixture;

use std::fmt::{Debug, Display, Formatter};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use rucene::error::{LuceneError, Result};
use rucene::index::{
    CacheHelper, IndexReader, IndexReaderContext, IndexReaderCore, StoredFields, Term, TermVectors,
};
use rucene::search::reference_manager::{
    ManagedReference, ReferenceManager, RefreshListener, RefreshSource,
};
use rucene::store::java_nio_file::throw_unchecked;
use rucene::util::concurrent::panic_to_error;
use rucene_test_framework::util::java_exceptions::java_throwable;

/// The lines one mode of the Java oracle prints.
fn oracle(mode: &str) -> Vec<String> {
    let output = jvm_fixture::launch(
        Command::new("java")
            .arg("-ea")
            .arg("-cp")
            .arg(jvm_fixture::jar(jvm_fixture::LUCENE_10_6_1, "lucene-core"))
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/sprint25-oracle/ReaderCloseAndRefreshOracle.java"),
            )
            .arg(mode),
    )
    .output()
    .expect("a JDK 25 is required to run the oracle");
    assert!(
        output.status.success(),
        "ReaderCloseAndRefreshOracle {mode} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("UTF-8")
        .lines()
        .map(str::to_string)
        .collect()
}

/// The lines a scenario prints, shared with its hooks.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<String>>>);

impl Log {
    fn line(&self, line: impl Into<String>) {
        self.0.lock().unwrap().push(line.into());
    }

    fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

// ---------------------------------------------------------------------------
// IndexReader.decRef()
// ---------------------------------------------------------------------------

/// What a step of the close raises.
#[derive(Clone, Copy, Debug)]
enum Failure {
    None,
    Io,
    /// An unchecked exception, raised as a panic.
    Runtime,
}

impl Failure {
    const ALL: [Self; 3] = [Self::None, Self::Io, Self::Runtime];

    /// The name of the Java constant.
    fn name(self) -> &'static str {
        match self {
            Self::None => "NONE",
            Self::Io => "IO",
            Self::Runtime => "RUNTIME",
        }
    }

    fn raise(self, message: &str) -> Result<()> {
        match self {
            Self::None => Ok(()),
            Self::Io => Err(std::io::Error::other(message.to_string()).into()),
            // The payload that keeps the exceptions suppressed into it.
            Self::Runtime => std::panic::panic_any(LuceneError::illegal_state(message)),
        }
    }
}

type Step = Box<dyn Fn() -> Result<()> + Send + Sync>;

/// A reader whose two overridable steps of the close are given.
struct HookedReader {
    core: IndexReaderCore,
    do_close: Step,
    listeners: Step,
}

impl HookedReader {
    fn new(
        do_close: impl Fn() -> Result<()> + Send + Sync + 'static,
        listeners: impl Fn() -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            core: IndexReaderCore::new(),
            do_close: Box::new(do_close),
            listeners: Box::new(listeners),
        }
    }
}

impl Debug for HookedReader {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HookedReader").finish_non_exhaustive()
    }
}

impl Display for HookedReader {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("HookedReader")
    }
}

/// Only the close is read; the reader has no document and no term.
impl IndexReader for HookedReader {
    fn core(&self) -> &IndexReaderCore {
        &self.core
    }

    fn do_close(&self) -> Result<()> {
        (self.do_close)()
    }

    fn notify_reader_closed_listeners(&self) -> Result<()> {
        (self.listeners)()
    }

    fn term_vectors(&self) -> Result<Box<dyn TermVectors>> {
        Err(LuceneError::unsupported_operation("termVectors"))
    }

    fn num_docs(&self) -> i32 {
        0
    }

    fn max_doc(&self) -> i32 {
        0
    }

    fn stored_fields(&self) -> Result<Box<dyn StoredFields>> {
        Err(LuceneError::unsupported_operation("storedFields"))
    }

    fn get_reader_cache_helper(&self) -> Option<Box<dyn CacheHelper>> {
        None
    }

    fn doc_freq(&self, _term: &Term) -> Result<i32> {
        Ok(0)
    }

    fn total_term_freq(&self, _term: &Term) -> Result<i64> {
        Ok(0)
    }

    fn get_sum_doc_freq(&self, _field: &str) -> Result<i64> {
        Ok(0)
    }

    fn get_doc_count(&self, _field: &str) -> Result<i32> {
        Ok(0)
    }

    fn get_sum_total_term_freq(&self, _field: &str) -> Result<i64> {
        Ok(0)
    }

    fn build_context(
        self: Arc<Self>,
        _parent: Option<Weak<dyn IndexReaderContext>>,
        _ord_in_parent: i32,
        _doc_base_in_parent: i32,
        _leaf_ord: i32,
        _leaf_doc_base: i32,
    ) -> Arc<dyn IndexReaderContext> {
        unreachable!("no test asks for the context of this reader")
    }
}

/// Whether `ensureOpen()` passes.
fn state(reader: &IndexReaderCore) -> String {
    match reader.ensure_open() {
        Ok(()) => "open".to_string(),
        Err(e) => java_throwable(&e).to_string(),
    }
}

fn dec_ref(reader: &HookedReader, log: &Log) {
    let error = match catch_unwind(AssertUnwindSafe(|| reader.dec_ref())) {
        Ok(Ok(())) => return log.line("decRef completed"),
        Ok(Err(e)) => e,
        Err(payload) => panic_to_error(payload.as_ref()),
    };
    let thrown = java_throwable(&error);
    log.line(format!("decRef threw {thrown}"));
    for suppressed in thrown.suppressed() {
        log.line(format!("  suppressed {suppressed}"));
    }
}

/// Closes a reader with a registered parent; the lines the oracle prints.
fn close_once(do_close: Failure, listeners: Failure) -> Vec<String> {
    let log = Log::default();
    log.line(format!(
        "case doClose={} listeners={}",
        do_close.name(),
        listeners.name()
    ));
    let parent = Arc::new(IndexReaderCore::new());
    let step = |name: &'static str, failure: Failure| {
        let (log, parent) = (log.clone(), Arc::clone(&parent));
        move || {
            log.line(format!("{name}: parent {}", state(&parent)));
            failure.raise(name)
        }
    };
    let child = HookedReader::new(step("doClose", do_close), step("listeners", listeners));
    child.core().register_parent_core(&parent).unwrap();
    log.line(format!("before: parent {}", state(&parent)));
    dec_ref(&child, &log);
    log.line(format!(
        "after: refCount {}, parent {}",
        child.get_ref_count(),
        state(&parent)
    ));
    dec_ref(&child, &log);
    log.lines()
}

/// `parent.ensureOpen()` once a child is closed.
const PARENT_CLOSED: &str = "after: refCount 0, parent \
    org.apache.lucene.store.AlreadyClosedException: this IndexReader cannot be used anymore as \
    one of its child readers was closed";

#[test]
fn a_listener_failure_is_suppressed_into_the_close_failure() {
    let lines = close_once(Failure::Io, Failure::Io);
    assert_eq!(
        lines[2..7],
        [
            "doClose: parent open",
            "listeners: parent open",
            "decRef threw java.io.IOException: doClose",
            "  suppressed java.io.IOException: listeners",
            PARENT_CLOSED,
        ]
    );
}

#[test]
fn a_listener_failure_alone_is_returned() {
    let lines = close_once(Failure::None, Failure::Io);
    assert_eq!(
        lines[2..6],
        [
            "doClose: parent open",
            "listeners: parent open",
            "decRef threw java.io.IOException: listeners",
            PARENT_CLOSED,
        ]
    );
}

/// A panic in `do_close` with the text payload of a Java exception, the form
/// the crate raises it in: it goes on once the listeners and the parents were
/// told.
#[test]
fn a_panic_in_do_close_still_tells_the_listeners_and_the_parents() {
    let parent = IndexReaderCore::new();
    let notified = Arc::new(AtomicBool::new(false));
    let listener = Arc::clone(&notified);
    let child = HookedReader::new(
        || throw_unchecked("java.lang.IllegalStateException", Some("doClose")),
        move || {
            listener.store(true, Ordering::SeqCst);
            Ok(())
        },
    );
    child.core().register_parent_core(&parent).unwrap();

    let payload = catch_unwind(AssertUnwindSafe(|| child.dec_ref())).unwrap_err();
    assert_eq!(
        java_throwable(&panic_to_error(payload.as_ref())).to_string(),
        "java.lang.IllegalStateException: doClose"
    );
    assert!(notified.load(Ordering::SeqCst));
    assert!(parent.is_closed_by_child());
}

/// Every combination of failures of the two steps.
#[test]
fn closing_a_reader_fails_as_in_lucene() {
    let rust: Vec<String> = Failure::ALL
        .into_iter()
        .flat_map(|do_close| Failure::ALL.map(|listeners| close_once(do_close, listeners)))
        .flatten()
        .collect();
    assert_eq!(rust, oracle("close"));
}

// ---------------------------------------------------------------------------
// ReferenceManager
// ---------------------------------------------------------------------------

/// Runs `scenario` on a thread of its own and fails when it does not end: a
/// refresh that waits for the lock of its own thread never does.
fn bounded<T: Send + 'static>(scenario: impl FnOnce() -> T + Send + 'static) -> T {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(scenario());
    });
    receiver
        .recv_timeout(Duration::from_secs(30))
        .unwrap_or_else(|e| panic!("the scenario hung (Timeout) or panicked (Disconnected): {e:?}"))
}

/// A counted reference.
struct Reference {
    id: usize,
    count: AtomicI32,
}

impl ManagedReference for Reference {
    fn release_ref(&self) -> Result<()> {
        self.count.fetch_sub(1, Ordering::SeqCst);
        Ok(())
    }

    fn try_acquire_ref(&self) -> bool {
        self.count
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                (count > 0).then_some(count + 1)
            })
            .is_ok()
    }

    fn ref_count(&self) -> i32 {
        self.count.load(Ordering::SeqCst)
    }
}

type Manager = ReferenceManager<Reference>;

/// Gives a new reference at every refresh.
struct Source {
    all: Mutex<Vec<Arc<Reference>>>,
    log: Log,
}

impl Source {
    fn next(&self) -> Arc<Reference> {
        let mut all = self.all.lock().unwrap();
        let reference = Arc::new(Reference {
            id: all.len(),
            count: AtomicI32::new(1),
        });
        all.push(Arc::clone(&reference));
        reference
    }

    fn print_counts(&self) {
        let all = self.all.lock().unwrap();
        let counts: Vec<String> = all.iter().map(|r| r.ref_count().to_string()).collect();
        self.log.line(format!("counts {}", counts.join(" ")));
    }
}

impl RefreshSource<Reference> for Source {
    fn refresh_if_needed(&self, current: &Arc<Reference>) -> Result<Option<Arc<Reference>>> {
        let fresh = self.next();
        self.log
            .line(format!("refreshIfNeeded {} -> {}", current.id, fresh.id));
        Ok(Some(fresh))
    }

    fn after_maybe_refresh(&self) -> Result<()> {
        self.log.line("afterMaybeRefresh");
        Ok(())
    }
}

fn method(blocking: bool) -> &'static str {
    if blocking {
        "maybeRefreshBlocking"
    } else {
        "maybeRefresh"
    }
}

fn call(manager: &Manager, blocking: bool) -> Result<String> {
    if blocking {
        manager.maybe_refresh_blocking()?;
        Ok("returned".to_string())
    } else {
        Ok(format!("returned {}", manager.maybe_refresh()?))
    }
}

fn on_another_thread(manager: &Manager) -> Result<String> {
    let result = std::thread::scope(|scope| scope.spawn(|| call(manager, false)).join().unwrap())?;
    Ok(format!("another thread {result}"))
}

/// Refreshes the manager again from its first `before_refresh`.
struct NestedRefresh {
    manager: OnceLock<Weak<Manager>>,
    blocking: bool,
    entered: AtomicBool,
    log: Log,
}

impl NestedRefresh {
    fn manager(&self) -> Arc<Manager> {
        self.manager.get().and_then(Weak::upgrade).unwrap()
    }
}

impl RefreshListener for NestedRefresh {
    fn before_refresh(&self) -> Result<()> {
        self.log.line("beforeRefresh");
        if !self.entered.swap(true, Ordering::SeqCst) {
            let manager = self.manager();
            self.log.line(on_another_thread(&manager)?);
            self.log
                .line(format!("inner {}", call(&manager, self.blocking)?));
            // The outer refresh still holds the lock.
            self.log.line(on_another_thread(&manager)?);
        }
        Ok(())
    }

    fn after_refresh(&self, did_refresh: bool) -> Result<()> {
        let manager = self.manager();
        let current = manager.acquire()?;
        self.log.line(format!(
            "afterRefresh {did_refresh}, current {}",
            current.id
        ));
        manager.release(current)
    }
}

/// Refreshes a manager whose listener refreshes it again; the lines the oracle
/// prints.
fn refresh_once(outer_blocking: bool, inner_blocking: bool) -> Vec<String> {
    bounded(move || {
        let log = Log::default();
        log.line(format!(
            "case outer={} inner={}",
            method(outer_blocking),
            method(inner_blocking)
        ));
        let source = Arc::new(Source {
            all: Mutex::default(),
            log: log.clone(),
        });
        let manager = Arc::new(ReferenceManager::new(
            source.next(),
            Arc::clone(&source) as Arc<dyn RefreshSource<Reference>>,
        ));
        let listener = Arc::new(NestedRefresh {
            manager: OnceLock::from(Arc::downgrade(&manager)),
            blocking: inner_blocking,
            entered: AtomicBool::new(false),
            log: log.clone(),
        });
        manager.add_listener(listener);

        let outer = call(&manager, outer_blocking).unwrap();
        log.line(format!("outer {outer}"));
        let other = on_another_thread(&manager).unwrap();
        log.line(other);
        source.print_counts();
        manager.close().unwrap();
        source.print_counts();
        log.lines()
    })
}

/// What the two refreshes print, given what the inner call returned.
fn nested_refresh(inner: &str) -> Vec<String> {
    [
        "beforeRefresh",
        "another thread returned false",
        "beforeRefresh",
        "refreshIfNeeded 0 -> 1",
        "afterRefresh true, current 1",
        "afterMaybeRefresh",
        inner,
        "another thread returned false",
        "refreshIfNeeded 0 -> 2",
        "afterRefresh true, current 2",
        "afterMaybeRefresh",
    ]
    .map(str::to_string)
    .to_vec()
}

#[test]
fn a_listener_may_call_maybe_refresh_blocking_on_the_refreshing_thread() {
    let lines = refresh_once(true, true);
    assert_eq!(lines[1..12], nested_refresh("inner returned"));
}

#[test]
fn an_inner_maybe_refresh_returns_true_and_one_of_another_thread_false() {
    let lines = refresh_once(true, false);
    assert_eq!(lines[1..12], nested_refresh("inner returned true"));
}

/// Every combination of the two refresh methods, outer and inner.
#[test]
fn a_nested_refresh_runs_as_in_lucene() {
    let rust: Vec<String> = [(false, false), (false, true), (true, false), (true, true)]
        .into_iter()
        .flat_map(|(outer, inner)| refresh_once(outer, inner))
        .collect();
    assert_eq!(rust, oracle("refresh"));
}
