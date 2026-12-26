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
//! and which failures a [`SegmentReader`](rucene::index::SegmentReader) reports
//! when several occur (rmp #807 and #861); which ones the flush of a segment
//! reports when the postings and the close of the norms fail (rmp #865); what
//! happens when a closed listener adds another
//! one (rmp #808); and what a [`ReferenceManager`] does when a listener
//! refreshes it again (rmp #803). Each is compared with Lucene 10.6.1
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

use rucene::document::{Document, NumericDocValuesField, Store, TextField};
use rucene::error::{LuceneError, Result};
use rucene::index::{
    directory_reader, filter_reader::FilterCodecReader, index_writer::IndexWriter, CacheHelper,
    CacheKey, ClosedListener, IndexReader, IndexReaderContext, IndexReaderCore, IndexWriterConfig,
    StoredFields, Term, TermVectors,
};
use rucene::search::reference_manager::{
    ManagedReference, ReferenceManager, RefreshListener, RefreshSource,
};
use rucene::store::java_nio_file::throw_unchecked;
use rucene::store::{
    BufferedChecksumIndexInput, ByteBuffersDirectory, DataInput, Directory, IOContext, IndexInput,
    IndexOutput, Lock,
};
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

/// Runs `action` and logs how it ended.
fn attempt(name: &str, action: impl FnOnce() -> Result<()>, log: &Log) {
    let error = match catch_unwind(AssertUnwindSafe(action)) {
        Ok(Ok(())) => return log.line(format!("{name} completed")),
        Ok(Err(e)) => e,
        Err(payload) => panic_to_error(payload.as_ref()),
    };
    let thrown = java_throwable(&error);
    log.line(format!("{name} threw {thrown}"));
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
    attempt("decRef", || child.dec_ref(), &log);
    log.line(format!(
        "after: refCount {}, parent {}",
        child.get_ref_count(),
        state(&parent)
    ));
    attempt("decRef", || child.dec_ref(), &log);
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
// SegmentReader.doClose()
// ---------------------------------------------------------------------------

/// Indexes one segment, not compound, with a numeric doc value.
fn index(dir: &Arc<dyn Directory>) {
    let config = IndexWriterConfig::new();
    config.set_use_compound_file(false).unwrap();
    let writer = IndexWriter::new(Arc::clone(dir), config).unwrap();
    let mut document = Document::new();
    document.add(NumericDocValuesField::new("price", 1));
    writer.add_document(&document).unwrap();
    writer.close().unwrap();
}

/// A directory that fails the creation of a file of the postings, and the
/// close of the stored fields, a producer of the core, of the doc values and
/// of the norms.
struct CloseFailingDirectory {
    inner: ByteBuffersDirectory,
    producer: Failure,
    doc_values: Failure,
    postings: Failure,
    norms: Failure,
    log: Log,
}

impl CloseFailingDirectory {
    fn new(log: &Log) -> Self {
        Self {
            inner: ByteBuffersDirectory::new(),
            producer: Failure::None,
            doc_values: Failure::None,
            postings: Failure::None,
            norms: Failure::None,
            log: log.clone(),
        }
    }
}

impl Directory for CloseFailingDirectory {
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
        if name.ends_with(".doc") {
            self.postings.raise("postings")?;
        }
        self.inner.create_output(name, context)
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
        let input = self.inner.open_input(name, context)?;
        let (name, failure) = if name.ends_with(".fdt") {
            ("producer", self.producer)
        } else if name.ends_with(".dvd") {
            ("docValues", self.doc_values)
        } else if name.ends_with(".nvd") {
            ("norms", self.norms)
        } else {
            return Ok(input);
        };
        Ok(Box::new(FailingCloseInput {
            inner: input,
            name,
            failure,
            log: self.log.clone(),
        }))
    }

    fn open_checksum_input(&self, name: &str) -> Result<Box<BufferedChecksumIndexInput>> {
        self.inner.open_checksum_input(name)
    }

    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
        self.inner.obtain_lock(name)
    }

    fn close(&self) -> Result<()> {
        self.inner.close()
    }

    fn get_pending_deletions(&self) -> Result<std::collections::HashSet<String>> {
        self.inner.get_pending_deletions()
    }
}

/// An input that fails once it has closed the one it wraps.
struct FailingCloseInput {
    inner: Box<dyn IndexInput>,
    name: &'static str,
    failure: Failure,
    log: Log,
}

impl DataInput for FailingCloseInput {
    fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
        self.inner.to_java_string()
    }

    fn read_byte(&mut self) -> Result<u8> {
        self.inner.read_byte()
    }

    fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
        self.inner.read_bytes(b, offset, len)
    }

    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
        self.inner.skip_bytes(num_bytes)
    }
}

impl IndexInput for FailingCloseInput {
    fn close(&mut self) -> Result<()> {
        self.inner.close()?;
        self.log.line(format!("{} closed", self.name));
        self.failure.raise(self.name)
    }

    fn file_pointer(&self) -> Result<i64> {
        self.inner.file_pointer()
    }

    fn length(&self) -> i64 {
        self.inner.length()
    }

    fn seek(&mut self, pos: i64) -> Result<()> {
        self.inner.seek(pos)
    }

    fn slice(
        &self,
        slice_description: &str,
        offset: i64,
        length: i64,
    ) -> Result<Box<dyn IndexInput>> {
        self.inner.slice(slice_description, offset, length)
    }

    fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
        self.inner.clone_input()
    }

    fn resource_description(&self) -> &str {
        self.inner.resource_description()
    }
}

/// Closes a segment reader of which a producer of the core, a closed listener
/// of the core, and the doc values fail as given; the lines the oracle prints.
fn close_segment_once(producer: Failure, listener: Failure, doc_values: Failure) -> Vec<String> {
    let log = Log::default();
    log.line(format!(
        "case producer={} listener={} docValues={}",
        producer.name(),
        listener.name(),
        doc_values.name()
    ));
    let dir: Arc<dyn Directory> = Arc::new(CloseFailingDirectory {
        producer,
        doc_values,
        ..CloseFailingDirectory::new(&log)
    });
    index(&dir);
    let reader = directory_reader::open(dir).unwrap();
    let leaf = IndexReader::leaves(reader).unwrap()[0].leaf_reader();
    let listener_log = log.clone();
    leaf.get_core_cache_helper()
        .unwrap()
        .add_closed_listener(Listener::shared("listener", move || {
            listener_log.line("listener runs");
            listener.raise("listener")
        }));
    attempt("decRef", || leaf.as_index_reader().dec_ref(), &log);
    log.lines()
}

#[test]
fn a_doc_values_failure_replaces_the_failure_of_the_core() {
    let lines = close_segment_once(Failure::None, Failure::Io, Failure::Io);
    assert_eq!(
        lines[1..],
        [
            "producer closed",
            "listener runs",
            "docValues closed",
            "decRef threw java.io.IOException: docValues",
        ]
    );
}

#[test]
fn a_panic_in_the_core_still_releases_the_doc_values() {
    let lines = close_segment_once(Failure::None, Failure::Runtime, Failure::None);
    assert_eq!(
        lines[1..],
        [
            "producer closed",
            "listener runs",
            "docValues closed",
            "decRef threw java.lang.IllegalStateException: listener",
        ]
    );
}

/// Every combination of failures of a producer of the core, of a listener of
/// the core and of the doc values.
#[test]
fn closing_a_segment_reader_fails_as_in_lucene() {
    let mut rust = Vec::new();
    for producer in Failure::ALL {
        for listener in Failure::ALL {
            for doc_values in Failure::ALL {
                rust.extend(close_segment_once(producer, listener, doc_values));
            }
        }
    }
    assert_eq!(rust, oracle("segment-close"));
}

// ---------------------------------------------------------------------------
// IndexingChain.flush(): the norms producer
// ---------------------------------------------------------------------------

/// Flushes a segment with norms of which the postings and the close of the
/// norms producer fail as given; the lines the oracle prints.
fn flush_once(postings: Failure, norms: Failure) -> Vec<String> {
    let log = Log::default();
    log.line(format!(
        "case postings={} norms={}",
        postings.name(),
        norms.name()
    ));
    let dir: Arc<dyn Directory> = Arc::new(CloseFailingDirectory {
        postings,
        norms,
        ..CloseFailingDirectory::new(&log)
    });
    let config = IndexWriterConfig::new();
    config.set_use_compound_file(false).unwrap();
    let writer = IndexWriter::new(dir, config).unwrap();
    let mut document = Document::new();
    document.add(TextField::new("text", "a".to_string(), Store::NO).unwrap());
    writer.add_document(&document).unwrap();
    attempt("flush", || writer.flush(), &log);
    writer.rollback().unwrap();
    log.lines()
}

#[test]
fn a_norms_close_failure_is_suppressed_into_the_postings_failure() {
    let lines = flush_once(Failure::Io, Failure::Io);
    assert_eq!(
        lines[1..],
        [
            "norms closed",
            "flush threw java.io.IOException: postings",
            "  suppressed java.io.IOException: norms",
        ]
    );
}

#[test]
fn a_panic_in_the_postings_still_closes_the_norms() {
    let lines = flush_once(Failure::Runtime, Failure::Io);
    assert_eq!(
        lines[1..],
        [
            "norms closed",
            "flush threw java.lang.IllegalStateException: postings",
            "  suppressed java.io.IOException: norms",
        ]
    );
}

/// Every combination of failures of the postings and of the close of the
/// norms.
#[test]
fn flushing_the_postings_fails_as_in_lucene() {
    let rust: Vec<String> = Failure::ALL
        .into_iter()
        .flat_map(|postings| Failure::ALL.map(|norms| flush_once(postings, norms)))
        .flatten()
        .collect();
    assert_eq!(rust, oracle("norms-close"));
}

// ---------------------------------------------------------------------------
// CacheHelper.addClosedListener(ClosedListener) from a listener
// ---------------------------------------------------------------------------

/// A closed listener that runs a closure.
struct Listener {
    name: &'static str,
    action: Step,
}

impl Listener {
    fn shared(
        name: &'static str,
        action: impl Fn() -> Result<()> + Send + Sync + 'static,
    ) -> Arc<dyn ClosedListener> {
        Arc::new(Self {
            name,
            action: Box::new(action),
        })
    }

    /// One that logs its name, then runs `action`.
    fn logging(
        name: &'static str,
        log: &Log,
        action: impl Fn() -> Result<()> + Send + Sync + 'static,
    ) -> Arc<dyn ClosedListener> {
        let log = log.clone();
        Self::shared(name, move || {
            log.line(format!("{name} runs"));
            action()
        })
    }
}

impl Debug for Listener {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name)
    }
}

impl ClosedListener for Listener {
    fn on_close(&self, _key: CacheKey) -> Result<()> {
        (self.action)()
    }
}

/// Whose listeners are notified.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Core,
    Segment,
    Directory,
}

impl Kind {
    const ALL: [Self; 3] = [Self::Core, Self::Segment, Self::Directory];
}

/// What the listeners of a case do.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Case {
    LastAdds,
    FirstAdds,
    FirstAddsAndFails,
    FirstAddsAKnownOne,
    AnotherThreadAdds,
    AddsWhileTheReaderCloses,
}

impl Case {
    const ALL: [Self; 6] = [
        Self::LastAdds,
        Self::FirstAdds,
        Self::FirstAddsAndFails,
        Self::FirstAddsAKnownOne,
        Self::AnotherThreadAdds,
        Self::AddsWhileTheReaderCloses,
    ];
}

/// The name of the Java constant of a Rust variant.
fn constant(variant: impl Debug) -> String {
    let mut name = String::new();
    for c in format!("{variant:?}").chars() {
        if c.is_uppercase() && !name.is_empty() {
            name.push('_');
        }
        name.push(c.to_ascii_uppercase());
    }
    name
}

/// Notifies listeners one of which adds another; the lines the oracle prints.
fn notify_once(kind: Kind, case: Case) -> Vec<String> {
    bounded(move || {
        let log = Log::default();
        log.line(format!("case {} {}", constant(kind), constant(case)));
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        index(&dir);
        let reader = directory_reader::open(dir).unwrap();
        let leaf = IndexReader::leaves(Arc::clone(&reader)).unwrap()[0].leaf_reader();
        let helper: Arc<dyn CacheHelper> = Arc::from(
            match kind {
                Kind::Core => leaf.get_core_cache_helper(),
                Kind::Segment => leaf.get_reader_cache_helper(),
                Kind::Directory => reader.get_reader_cache_helper(),
            }
            .unwrap(),
        );
        let threads: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>> = Arc::default();
        let plain = Listener::logging("plain", &log, || Ok(()));
        let added = Listener::logging("added", &log, || Ok(()));
        let adding = {
            let (log, helper, threads) = (log.clone(), Arc::clone(&helper), Arc::clone(&threads));
            let plain = Arc::clone(&plain);
            Listener::logging("adding", &log.clone(), move || {
                let added = Arc::clone(&added);
                match case {
                    Case::AnotherThreadAdds => {
                        let (sender, receiver) = mpsc::channel();
                        let helper = Arc::clone(&helper);
                        threads.lock().unwrap().push(std::thread::spawn(move || {
                            helper.add_closed_listener(added);
                            let _ = sender.send(());
                        }));
                        let returned = receiver.recv_timeout(Duration::from_secs(1)).is_ok();
                        log.line(format!(
                            "another thread {}",
                            if returned { "returned" } else { "waits" }
                        ));
                    }
                    Case::FirstAddsAKnownOne => helper.add_closed_listener(Arc::clone(&plain)),
                    _ => helper.add_closed_listener(added),
                }
                log.line("adding returned");
                match case {
                    Case::FirstAddsAndFails => Failure::Io.raise("adding"),
                    _ => Ok(()),
                }
            })
        };
        if case == Case::LastAdds {
            helper.add_closed_listener(plain);
            helper.add_closed_listener(adding);
        } else {
            helper.add_closed_listener(adding);
            helper.add_closed_listener(plain);
        }

        let notified = match kind {
            Kind::Directory => reader as Arc<dyn IndexReader>,
            _ => Arc::clone(&leaf).as_index_reader(),
        };
        if case == Case::AddsWhileTheReaderCloses {
            attempt("close", || notified.dec_ref(), &log);
            return log.lines();
        }
        if kind == Kind::Core {
            // Closes the core of a reader that stays open.
            let filter = FilterCodecReader::new(Arc::clone(&leaf).as_codec_reader().unwrap());
            attempt("notify", || filter.dec_ref(), &log);
        } else {
            attempt("notify", || notified.notify_reader_closed_listeners(), &log);
            attempt(
                "notify again",
                || notified.notify_reader_closed_listeners(),
                &log,
            );
        }
        for thread in threads.lock().unwrap().drain(..) {
            thread.join().unwrap();
            log.line("another thread ended");
        }
        log.lines()
    })
}

/// The set of a core is a `LinkedHashSet`: the thread that notifies its
/// listeners may add one, and the iteration goes on only when it was over.
#[test]
fn a_listener_of_a_core_may_add_another_one() {
    assert_eq!(
        notify_once(Kind::Core, Case::LastAdds)[1..],
        [
            "plain runs",
            "adding runs",
            "adding returned",
            "notify completed",
        ]
    );
    assert_eq!(
        notify_once(Kind::Core, Case::FirstAdds)[1..],
        [
            "adding runs",
            "adding returned",
            "notify threw java.util.ConcurrentModificationException",
        ]
    );
}

/// The set of a reader is a `CopyOnWriteArraySet`: a listener added during the
/// notification, by any thread, is called by the next one only.
#[test]
fn a_listener_of_a_reader_may_add_another_one() {
    for kind in [Kind::Segment, Kind::Directory] {
        for case in [Case::FirstAdds, Case::AnotherThreadAdds] {
            let lines = notify_once(kind, case);
            let first = lines
                .iter()
                .position(|line| line == "notify completed")
                .expect("the first notification completes");
            assert!(!lines[..first].contains(&"added runs".to_string()));
            assert!(lines[first..].contains(&"added runs".to_string()));
            assert!(!lines.contains(&"another thread waits".to_string()));
        }
    }
}

/// Every case, for the listeners of a core, of a segment reader and of a
/// directory reader.
#[test]
fn a_listener_adds_another_one_as_in_lucene() {
    let rust: Vec<String> = Kind::ALL
        .into_iter()
        .flat_map(|kind| Case::ALL.map(|case| notify_once(kind, case)))
        .flatten()
        .collect();
    assert_eq!(rust, oracle("listeners"));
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
