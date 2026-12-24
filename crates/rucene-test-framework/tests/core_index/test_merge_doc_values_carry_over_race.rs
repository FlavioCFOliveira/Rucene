//! Port of
//! `lucene/core/src/test/org/apache/lucene/index/TestMergeDocValuesCarryOverRace.java`
//! (Lucene 10.6.1).

use std::fmt::Display;
use std::sync::{Arc, Mutex};

use randomizedtesting::jdk::exception::Throwable;
use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::jdk::thread::Thread;
use randomizedtesting::junit::Assert;
use rucene::document::{Document, NumericDocValuesField, Store, StringField};
use rucene::error::Result;
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::{IndexWriterConfig, MergedSegmentWarmer};
use rucene::index::merge_policy::MergeTrigger;
use rucene::index::merge_scheduler::{MergeScheduler, MergeSource};
use rucene::index::multi_doc_values::MultiDocValues;
use rucene::index::terms::Term;
use rucene::index::{IndexReader, LeafReader};
use rucene::search::term_query::TermQuery;
use rucene::search::IndexSearcher;
use rucene::store::{ByteBuffersDirectory, Directory};
use rucene::util::InfoStream;
use rucene::util::SameThreadExecutorService;
use rucene_test_framework::util::java_exceptions::java_throwable;
use rucene_test_framework::util::TestUtil;

use crate::core_support::{assert_equals, class, test};
use crate::doc_values_updates_support::open_and_close;
use crate::support::{npe, CountDownLatch};

/// `TestMergeDocValuesCarryOverRace`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.index.TestMergeDocValuesCarryOverRace",
        vec![test(
            "testLatestUpdateSurvivesConcurrentMerge",
            test_latest_update_survives_concurrent_merge,
        )],
    )
}

/// `private static void await(CountDownLatch latch)`.
fn await_latch(latch: &CountDownLatch) {
    Assert::assert_true_msg("timed out", latch.await_millis(30_000));
}

/// `run(IOAction)`: an `IOException` leaves the thread as
/// `UncheckedIOException`.
fn run(action: impl FnOnce() -> Result<()>) {
    if let Err(e) = action() {
        Throwable::from_cause("java.io.UncheckedIOException", java_throwable(&e)).throw()
    }
}

/// The anonymous `MergeScheduler`: hands its source to the test.
struct HandOver {
    source: Mutex<Option<Arc<dyn MergeSource>>>,
    executor: Arc<SameThreadExecutorService>,
}

impl Display for HandOver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TestMergeDocValuesCarryOverRace$1")
    }
}

impl MergeScheduler for HandOver {
    fn merge(&self, merge_source: Arc<dyn MergeSource>, _trigger: MergeTrigger) -> Result<()> {
        *self.source.lock().unwrap() = Some(merge_source);
        Ok(())
    }

    fn same_thread_executor(&self) -> &Arc<SameThreadExecutorService> {
        &self.executor
    }

    fn close(&self) -> Result<()> {
        Ok(())
    }
}

/// `reader -> { mergeWarming.countDown(); await(releaseMerge); }`.
struct PausingWarmer {
    merge_warming: Arc<CountDownLatch>,
    release_merge: Arc<CountDownLatch>,
}

impl std::fmt::Debug for PausingWarmer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PausingWarmer")
    }
}

impl Display for PausingWarmer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TestMergeDocValuesCarryOverRace$$Lambda")
    }
}

impl MergedSegmentWarmer for PausingWarmer {
    fn warm(&self, _reader: &Arc<dyn LeafReader>) -> Result<()> {
        self.merge_warming.count_down();
        await_latch(&self.release_merge);
        Ok(())
    }
}

/// The anonymous `InfoStream`: pauses `pauseThread` after it applied its
/// packet.
struct PausingInfoStream {
    pause_thread: Mutex<Option<Thread>>,
    packet_applied: CountDownLatch,
    release_packet: CountDownLatch,
}

impl InfoStream for PausingInfoStream {
    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.index.TestMergeDocValuesCarryOverRace$2"
    }

    fn message(&self, _component: &str, message: &str) {
        if !message.starts_with("applyDocValuesUpdates") {
            return;
        }
        // `pauseThread.compareAndSet(Thread.currentThread(), null)`
        let paused = {
            let mut pause = self.pause_thread.lock().unwrap();
            let is_current = pause.as_ref().is_some_and(Thread::is_current);
            if is_current {
                *pause = None;
            }
            is_current
        };
        if paused {
            self.packet_applied.count_down();
            await_latch(&self.release_packet);
        }
    }

    fn is_enabled(&self, component: &str) -> bool {
        "BD" == component
    }

    fn close(&self) {}
}

/// `private static Document doc(String key)`.
fn doc(key: &str) -> Result<Document> {
    let mut doc = Document::new();
    doc.add(StringField::new("key", key.to_string(), Store::NO)?);
    doc.add(NumericDocValuesField::new("n", 0));
    Ok(doc)
}

/// `new Term("key", key)`.
fn key(key: &str) -> Term {
    Term::from_text("key", key)
}

/// Port of `testLatestUpdateSurvivesConcurrentMerge`.
fn test_latest_update_survives_concurrent_merge() -> Result<()> {
    let merge_warming = Arc::new(CountDownLatch::new(1));
    let release_merge = Arc::new(CountDownLatch::new(1));
    let scheduler = Arc::new(HandOver {
        source: Mutex::new(None),
        executor: Arc::new(SameThreadExecutorService::new()),
    });
    let stream = Arc::new(PausingInfoStream {
        pause_thread: Mutex::new(None),
        packet_applied: CountDownLatch::new(1),
        release_packet: CountDownLatch::new(1),
    });
    let iwc = IndexWriterConfig::new();
    iwc.set_codec(TestUtil::get_default_codec())?;
    // With overlays enabled, updates resolved during a merge are carried over from the on-disk
    // columns, the path this test exercises.
    iwc.set_max_doc_values_overlays(16)?;
    iwc.set_merge_scheduler(Some(Arc::clone(&scheduler) as Arc<dyn MergeScheduler>))?;
    iwc.set_merged_segment_warmer(Some(Arc::new(PausingWarmer {
        merge_warming: Arc::clone(&merge_warming),
        release_merge: Arc::clone(&release_merge),
    })))?;
    iwc.set_info_stream(Arc::clone(&stream) as Arc<dyn InfoStream>)?;

    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let w = IndexWriter::new(Arc::clone(&dir), iwc)?;
    w.add_document(&doc("k0")?)?;
    w.add_document(&doc("k1")?)?;
    w.flush()?;
    w.add_document(&doc("k1")?)?;
    w.flush()?;
    w.force_merge_with(1, false)?;
    let source = scheduler
        .source
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| npe("source.get()"));
    let merge = source
        .get_next_merge()?
        .unwrap_or_else(|| npe("getNextMerge()"));
    let merger = {
        let source = Arc::clone(&source);
        Thread::unnamed(move || run(|| source.merge(merge)))
    };
    merger.start();
    await_latch(&merge_warming);

    w.get_config().set_ram_buffer_size_mb(0.00001)?;
    w.update_numeric_doc_value(key("k0"), "n", 1)?;
    open_and_close(&w)?;
    let updater = {
        let w = Arc::clone(&w);
        Thread::unnamed(move || {
            run(|| w.update_numeric_doc_value(key("k0"), "n", 2).map(|_| ()));
        })
    };
    *stream.pause_thread.lock().unwrap() = Some(updater.clone());
    updater.start();
    await_latch(&stream.packet_applied);
    w.update_numeric_doc_value(key("none"), "n", 7)?;
    w.update_numeric_doc_value(key("k1"), "n", 9)?;
    release_merge.count_down();
    merger.join().expect("the merger thread");
    stream.release_packet.count_down();
    updater.join().expect("the updater thread");
    w.commit()?;

    let r = directory_reader::open(Arc::clone(&dir))?;
    let ir = Arc::clone(&r) as Arc<dyn IndexReader>;
    let doc = IndexSearcher::new(Arc::clone(&ir))?
        .search(Arc::new(TermQuery::new(key("k0"))), 1)?
        .score_docs[0]
        .doc;
    let mut n = MultiDocValues::get_numeric_values(&ir, "n")?
        .unwrap_or_else(|| npe("MultiDocValues.getNumericValues"));
    Assert::assert_true(n.advance_exact(doc)?);
    // The last acknowledged update to k0 (n=2) must survive the merge.
    assert_equals(&2, &n.long_value()?);
    drop(n);
    drop(ir);
    r.close()?;
    w.close()?;
    dir.close()
}
