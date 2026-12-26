//! The state queries of `IndexWriter`, compared with Apache Lucene Core
//! 10.6.1 (Java oracle `WriterStateFixture`).
//!
//! * `has_uncommitted_changes` is `changeCount != lastCommitChangeCount ||
//!   hasChangesInRam()` (`IndexWriter.java:4270-4277`). In particular a writer
//!   opened with `OpenMode.CREATE` over an existing index has uncommitted
//!   changes from the start, because opening it called `changed()`
//!   (`IndexWriter.java:1022-1024`) — even though its segments still match the
//!   commit it replaces.
//! * `has_deletions` starts with `ensureOpen()` and reads the buffered
//!   packets, the documents writer, the reader pool and the segments
//!   (`IndexWriter.java:1458-1470`).
//!   A pooling writer whose NRT reader applied a delete has deletions that
//!   only its reader pool knows about.
//! * `setLiveCommitData(data)` is a committable change: it advances the
//!   change count and the `SegmentInfos` version; the two-argument overload
//!   with `false` advances only the change count (`IndexWriter.java:4201-4220`).
//! * `rollback` sets `closed` before it releases the write lock
//!   (`IndexWriter.java:2694-2697`), so whoever sees the lock released sees
//!   the writer closed.
//! * A writer dropped without `close` frees its directory, as Java's garbage
//!   collector does.

#[path = "jvm_fixture/mod.rs"]
mod jvm_fixture;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use rucene::codecs::{register_codec, Lucene104Codec};
use rucene::document::{Document, Store, StringField};
use rucene::error::LuceneErrorKind;
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::{IndexWriterConfig, OpenMode};
use rucene::index::merge_policy::NoMergePolicy;
use rucene::index::merge_scheduler::{ConcurrentMergeScheduler, SerialMergeScheduler};
use rucene::index::segment_infos::SegmentInfos;
use rucene::index::terms::Term;
use rucene::search::TermQuery;
use rucene::store::{
    BufferedChecksumIndexInput, ByteBuffersDirectory, Directory, IOContext, IndexInput,
    IndexOutput, Lock,
};

fn ensure_codec() {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
}

fn lucene_jar() -> PathBuf {
    jvm_fixture::jar(jvm_fixture::DEFAULT_LUCENE, "lucene-core")
}

/// Runs `WriterStateFixture` and returns its standard output.
fn run_java() -> String {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join(
        "tests/fixtures/java-codec-harness/src/main/java/org/apache/lucene/rucene/codec/\
         WriterStateFixture.java",
    );
    let output = jvm_fixture::launch(
        Command::new("java")
            .arg("-cp")
            .arg(lucene_jar())
            .arg(fixture),
    )
    .output()
    .expect("a JDK is required to run the Lucene oracle");
    assert!(
        output.status.success(),
        "WriterStateFixture failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// `WriterStateFixture.doc(int)`.
fn doc(id: i32) -> Document {
    let mut d = Document::new();
    d.add(StringField::new("id", id.to_string(), Store::YES).unwrap());
    d
}

/// `WriterStateFixture.config()`.
fn config() -> IndexWriterConfig {
    let config = IndexWriterConfig::new();
    config
        .set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))
        .unwrap();
    config
}

fn term(text: &str) -> Term {
    Term::from_text("id", text)
}

#[test]
fn writer_state_queries_match_lucene() {
    ensure_codec();
    let mut lines = Vec::new();
    {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let w = IndexWriter::new(Arc::clone(&dir), config()).unwrap();
        w.add_document(&doc(0)).unwrap();
        w.commit().unwrap();
        w.close().unwrap();
        let create = config();
        create.set_open_mode(OpenMode::CREATE).unwrap();
        let w = IndexWriter::new(Arc::clone(&dir), create).unwrap();
        lines.push(format!("create={}", w.has_uncommitted_changes().unwrap()));
        w.rollback().unwrap();
    }
    {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let w = IndexWriter::new(Arc::clone(&dir), config()).unwrap();
        w.add_document(&doc(0)).unwrap();
        w.add_document(&doc(1)).unwrap();
        w.commit().unwrap();
        w.close().unwrap();
        let w = IndexWriter::new(Arc::clone(&dir), config()).unwrap();
        let state = |w: &IndexWriter, step: usize| {
            format!(
                " h{step}={} d{step}={}",
                w.has_uncommitted_changes().unwrap(),
                w.has_deletions().unwrap()
            )
        };
        let mut line = String::from("append");
        line.push_str(&state(&w, 0));
        w.delete_documents_by_terms(vec![term("0")]).unwrap();
        line.push_str(&state(&w, 1));
        drop(directory_reader::open_with_writer_flags(w.as_ref(), false, false).unwrap());
        line.push_str(&state(&w, 2));
        w.flush().unwrap();
        line.push_str(&state(&w, 3));
        w.commit().unwrap();
        line.push_str(&state(&w, 4));
        w.delete_documents_by_terms(vec![term("nomatch")]).unwrap();
        w.flush().unwrap();
        line.push_str(&state(&w, 5));
        lines.push(line);
        w.close().unwrap();
        let closed = match w.has_deletions() {
            Ok(_) => "ok",
            Err(ref __lerr) if matches!(&__lerr.kind, LuceneErrorKind::AlreadyClosed { .. }) => {
                "AlreadyClosedException"
            }
            Err(_) => "other",
        };
        lines.push(format!("closed={closed}"));
    }
    {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let pooling = config();
        pooling.set_reader_pooling(true);
        // No merge may fold the deletion away before the question is asked.
        pooling
            .set_merge_policy(Some(NoMergePolicy::instance()))
            .unwrap();
        let w = IndexWriter::new(Arc::clone(&dir), pooling).unwrap();
        w.add_document(&doc(0)).unwrap();
        w.add_document(&doc(1)).unwrap();
        w.commit().unwrap();
        w.delete_documents_by_terms(vec![term("0")]).unwrap();
        let reader = directory_reader::open_with_writer(w.as_ref()).unwrap();
        lines.push(format!(
            "pooled={} numDocs={}",
            w.has_deletions().unwrap(),
            reader.num_docs()
        ));
        drop(reader);
        w.rollback().unwrap();
    }
    {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let w = IndexWriter::new(Arc::clone(&dir), config()).unwrap();
        w.add_document(&doc(0)).unwrap();
        w.add_document(&doc(1)).unwrap();
        w.commit().unwrap();
        w.add_document(&doc(2)).unwrap();
        w.flush().unwrap();
        w.delete_documents_by_terms(vec![term("0")]).unwrap();
        w.flush().unwrap();
        w.rollback().unwrap();
        let reopened = IndexWriter::new(Arc::clone(&dir), config()).unwrap();
        lines.push(format!(
            "reopen={}",
            reopened.has_uncommitted_changes().unwrap()
        ));
        reopened.close().unwrap();
    }
    {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let w = IndexWriter::new(Arc::clone(&dir), config()).unwrap();
        w.add_document(&doc(0)).unwrap();
        w.commit().unwrap();
        let v1 = SegmentInfos::read_latest_commit(Arc::clone(&dir))
            .unwrap()
            .version();
        let mut line = String::from("live");
        w.set_live_commit_data([("k".to_string(), "v".to_string())])
            .unwrap();
        line.push_str(&format!(" huc1={}", w.has_uncommitted_changes().unwrap()));
        w.commit().unwrap();
        let c2 = SegmentInfos::read_latest_commit(Arc::clone(&dir)).unwrap();
        line.push_str(&format!(
            " data1={} dv1={}",
            c2.user_data(),
            c2.version() - v1
        ));
        line.push_str(&format!(" huc1c={}", w.has_uncommitted_changes().unwrap()));
        w.set_live_commit_data_with_increment([("k".to_string(), "w".to_string())], false)
            .unwrap();
        line.push_str(&format!(" huc2={}", w.has_uncommitted_changes().unwrap()));
        w.commit().unwrap();
        let c3 = SegmentInfos::read_latest_commit(Arc::clone(&dir)).unwrap();
        line.push_str(&format!(
            " data2={} dv2={} gen={}",
            c3.user_data(),
            c3.version() - c2.version(),
            c3.generation()
        ));
        lines.push(line);
        w.close().unwrap();
    }
    assert_eq!(lines.join("\n"), run_java().trim());
}

/// Records, when the write lock is released, whether the writer that held it
/// already reported itself closed.
struct ObservingLock {
    inner: Box<dyn Lock>,
    writer: Arc<OnceLock<Weak<IndexWriter>>>,
    closed_at_release: Arc<Mutex<Option<bool>>>,
}

impl Lock for ObservingLock {
    fn close(&self) -> rucene::error::Result<()> {
        let closed = self
            .writer
            .get()
            .and_then(Weak::upgrade)
            .map(|writer| writer.is_closed());
        *self.closed_at_release.lock().unwrap() = closed;
        self.inner.close()
    }
    fn ensure_valid(&self) -> rucene::error::Result<()> {
        self.inner.ensure_valid()
    }
}

/// A directory whose locks are [`ObservingLock`]s.
struct ObservingDirectory {
    inner: Arc<dyn Directory>,
    writer: Arc<OnceLock<Weak<IndexWriter>>>,
    closed_at_release: Arc<Mutex<Option<bool>>>,
}

impl Directory for ObservingDirectory {
    fn list_all(&self) -> rucene::error::Result<Vec<String>> {
        self.inner.list_all()
    }
    fn delete_file(&self, name: &str) -> rucene::error::Result<()> {
        self.inner.delete_file(name)
    }
    fn file_length(&self, name: &str) -> rucene::error::Result<i64> {
        self.inner.file_length(name)
    }
    fn create_output(
        &self,
        name: &str,
        context: &dyn IOContext,
    ) -> rucene::error::Result<Box<dyn IndexOutput>> {
        self.inner.create_output(name, context)
    }
    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> rucene::error::Result<Box<dyn IndexOutput>> {
        self.inner.create_temp_output(prefix, suffix, context)
    }
    fn sync(&self, names: &[&str]) -> rucene::error::Result<()> {
        self.inner.sync(names)
    }
    fn sync_metadata(&self) -> rucene::error::Result<()> {
        self.inner.sync_metadata()
    }
    fn rename(&self, source: &str, dest: &str) -> rucene::error::Result<()> {
        self.inner.rename(source, dest)
    }
    fn open_input(
        &self,
        name: &str,
        context: &dyn IOContext,
    ) -> rucene::error::Result<Box<dyn IndexInput>> {
        self.inner.open_input(name, context)
    }
    fn open_checksum_input(
        &self,
        name: &str,
    ) -> rucene::error::Result<Box<BufferedChecksumIndexInput>> {
        self.inner.open_checksum_input(name)
    }
    fn obtain_lock(&self, name: &str) -> rucene::error::Result<Box<dyn Lock>> {
        Ok(Box::new(ObservingLock {
            inner: self.inner.obtain_lock(name)?,
            writer: Arc::clone(&self.writer),
            closed_at_release: Arc::clone(&self.closed_at_release),
        }))
    }
    fn close(&self) -> rucene::error::Result<()> {
        Ok(())
    }
    fn get_pending_deletions(&self) -> rucene::error::Result<std::collections::HashSet<String>> {
        self.inner.get_pending_deletions()
    }
    fn ensure_open(&self) -> rucene::error::Result<()> {
        self.inner.ensure_open()
    }
}

/// `rollbackInternalNoCommit` sets `closed = true` and only then closes the
/// write lock (`IndexWriter.java:2694-2697`): a process that acquires the
/// released lock can never find the old writer still reporting itself open.
#[test]
fn rollback_closes_the_writer_before_it_releases_the_write_lock() {
    ensure_codec();
    let writer_slot = Arc::new(OnceLock::new());
    let closed_at_release = Arc::new(Mutex::new(None));
    let dir: Arc<dyn Directory> = Arc::new(ObservingDirectory {
        inner: Arc::new(ByteBuffersDirectory::new()),
        writer: Arc::clone(&writer_slot),
        closed_at_release: Arc::clone(&closed_at_release),
    });
    let w = IndexWriter::new(Arc::clone(&dir), config()).unwrap();
    writer_slot.set(Arc::downgrade(&w)).unwrap();
    w.add_document(&doc(0)).unwrap();
    w.rollback().unwrap();
    assert_eq!(
        *closed_at_release.lock().unwrap(),
        Some(true),
        "the write lock was released while the writer still reported itself open"
    );
}

// ---------------------------------------------------------------------------
// A writer dropped without `close`
// ---------------------------------------------------------------------------

/// Three segments, one of them from a merge, and a document in RAM.
fn merge_then_buffer(w: &Arc<IndexWriter>) {
    for id in 0..6 {
        w.add_document(&doc(id)).unwrap();
        w.flush().unwrap();
        if id == 3 {
            w.force_merge(1).unwrap();
        }
    }
    w.add_document(&doc(6)).unwrap();
}

/// Java's garbage collector frees a writer nobody holds, closed or not. A
/// writer dropped here frees its directory in the same way, whatever it was
/// doing, and leaves the files of the directory and the write lock as they
/// were: nothing is committed, rolled back or deleted.
#[test]
fn a_dropped_writer_releases_its_directory() {
    ensure_codec();
    type Work = fn(&Arc<IndexWriter>);
    let works: [(&str, Work); 12] = [
        ("open", |_| {}),
        ("add", |w| {
            w.add_document(&doc(0)).unwrap();
        }),
        ("flush", |w| {
            w.add_document(&doc(0)).unwrap();
            w.flush().unwrap();
        }),
        ("commit", |w| {
            for id in 0..3 {
                w.add_document(&doc(id)).unwrap();
                w.commit().unwrap();
            }
        }),
        ("prepared commit", |w| {
            w.add_document(&doc(0)).unwrap();
            w.prepare_commit().unwrap();
        }),
        ("merge", merge_then_buffer),
        ("merge and commit", |w| {
            merge_then_buffer(w);
            w.commit().unwrap();
        }),
        ("reader", |w| {
            w.add_document(&doc(0)).unwrap();
            let reader = directory_reader::open_with_writer(w.as_ref()).unwrap();
            w.add_document(&doc(1)).unwrap();
            let newer = directory_reader::open_if_changed(Arc::clone(&reader))
                .unwrap()
                .unwrap();
            newer.close().unwrap();
            reader.close().unwrap();
        }),
        ("dropped reader", |w| {
            w.add_document(&doc(0)).unwrap();
            drop(directory_reader::open_with_writer(w.as_ref()).unwrap());
        }),
        ("buffered deletes", |w| {
            w.add_document(&doc(0)).unwrap();
            w.flush().unwrap();
            w.delete_documents_by_terms(vec![term("0")]).unwrap();
        }),
        ("deletes", |w| {
            merge_then_buffer(w);
            w.delete_documents_by_terms(vec![term("0")]).unwrap();
            w.delete_documents_by_queries(vec![Arc::new(TermQuery::new(term("5")))])
                .unwrap();
            drop(directory_reader::open_with_writer(w.as_ref()).unwrap());
            w.commit().unwrap();
        }),
        ("rollback", |w| {
            merge_then_buffer(w);
            w.rollback().unwrap();
        }),
    ];
    let mut held = Vec::new();
    for (name, work) in works {
        for concurrent in [false, true] {
            for existing in [false, true] {
                let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
                if existing {
                    let w = IndexWriter::new(Arc::clone(&dir), config()).unwrap();
                    w.add_document(&doc(100)).unwrap();
                    w.close().unwrap();
                }
                let config = config();
                if concurrent {
                    config
                        .set_merge_scheduler(Some(Arc::new(ConcurrentMergeScheduler::new())))
                        .unwrap();
                }
                let w = IndexWriter::new(Arc::clone(&dir), config).unwrap();
                work(&w);
                let files = dir.list_all().unwrap();
                drop(w);
                // A merge thread ends shortly after the merge it ran.
                let deadline = Instant::now() + Duration::from_secs(2);
                while Arc::strong_count(&dir) > 1 && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(1));
                }
                let count = Arc::strong_count(&dir);
                if count > 1 {
                    held.push(format!(
                        "{name} (concurrent={concurrent}, existing={existing}): {count}"
                    ));
                }
                assert_eq!(dir.list_all().unwrap(), files, "{name}");
                assert_eq!(
                    dir.obtain_lock("write.lock").is_ok(),
                    name == "rollback",
                    "{name}: the write lock"
                );
            }
        }
    }
    assert!(
        held.is_empty(),
        "directories still held:\n{}",
        held.join("\n")
    );
}

/// Fails the abort of a buffered segment while it is armed.
struct FailingAbort(std::sync::atomic::AtomicBool);

impl rucene::util::InfoStream for FailingAbort {
    fn java_class_name(&self) -> &'static str {
        "FailingAbort"
    }

    fn message(&self, component: &str, message: &str) {
        if component == "DWPT"
            && message == "now abort"
            && self.0.load(std::sync::atomic::Ordering::SeqCst)
        {
            std::panic::panic_any(rucene::error::LuceneError::illegal_state("now abort"));
        }
    }

    fn is_enabled(&self, component: &str) -> bool {
        component == "DWPT"
    }

    fn close(&self) {}
}

/// `deleteAll` keeps the writer's threads locked and lets them go on
/// afterwards, whether it completes or fails (`DocumentsWriter.java:266-324`):
/// threads that add documents meanwhile neither fail nor wait forever.
#[test]
fn delete_all_lets_the_adding_threads_go_on() {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

    ensure_codec();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let info_stream = Arc::new(FailingAbort(AtomicBool::new(false)));
        let config = config();
        config
            .set_info_stream(Arc::clone(&info_stream) as Arc<dyn rucene::util::InfoStream>)
            .unwrap();
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let w = IndexWriter::new(dir, config).unwrap();
        let stop = AtomicBool::new(false);
        let added = AtomicI32::new(0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    while !stop.load(Ordering::SeqCst) {
                        w.add_document(&doc(added.fetch_add(1, Ordering::SeqCst)))
                            .unwrap();
                    }
                });
            }
            // Stops the threads even when an assertion below fails.
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                for round in 0..40 {
                    // Something to abort.
                    w.add_document(&doc(-1)).unwrap();
                    let fails = round % 2 == 1;
                    info_stream.0.store(fails, Ordering::SeqCst);
                    let deleted = catch_unwind(AssertUnwindSafe(|| w.delete_all()));
                    info_stream.0.store(false, Ordering::SeqCst);
                    assert_eq!(!matches!(deleted, Ok(Ok(_))), fails, "round {round}");
                    // Every thread goes on.
                    let before = added.load(Ordering::SeqCst);
                    while added.load(Ordering::SeqCst) < before + 8 {
                        std::thread::yield_now();
                    }
                }
            }));
            stop.store(true, Ordering::SeqCst);
            if let Err(payload) = outcome {
                std::panic::resume_unwind(payload);
            }
        });
        w.delete_all().unwrap();
        assert_eq!(w.get_doc_stats().unwrap().max_doc, 0);
        w.close().unwrap();
        sender.send(()).unwrap();
    });
    match receiver.recv_timeout(std::time::Duration::from_secs(60)) {
        Ok(()) => {}
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            panic!("the threads are still waiting after 60 seconds")
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            panic!("the scenario failed; its panic is printed above")
        }
    }
}
