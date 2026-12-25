//! Port of `lucene/core/src/test/org/apache/lucene/index/TestHnswMergeAbort.java`.
//!
//! `IndexWriter#rollback` during an HNSW merge must not wait for the graph
//! build to run to completion. The merge thread is parked on the first graph
//! message until the merge is marked aborted, so the abort always lands while
//! the graph is being built and the test does not depend on the machine's
//! speed or on the graph's size.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::jdk::thread::Thread;
use randomizedtesting::junit::Assert;
use rucene::codecs::knn_vectors::KnnVectorsFormat;
use rucene::codecs::lucene104::scalar_quantized_vectors::Lucene104HnswScalarQuantizedVectorsFormat;
use rucene::codecs::lucene99::hnsw_vectors_format::Lucene99HnswVectorsFormat;
use rucene::document::{Document, KnnFloatVectorField, Store, StringField};
use rucene::error::Result;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::NoMergePolicy;
use rucene::index::merge_scheduler::ConcurrentMergeScheduler;
use rucene::index::terms::Term;
use rucene::store::Directory;
use rucene::util::quantization::ScalarEncoding;
use rucene::util::{InfoStream, NamedThreadFactory};
use rucene_test_framework::jdk::executor_service::ExecutorService;
use rucene_test_framework::jdk::thread_pool_executor::ThreadPoolExecutor;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use crate::core_support::{class, random, test};
use crate::support::CountDownLatch;

const DIM: usize = 96;
const SEGMENTS: i32 = 4;
const DOCS_PER_SEGMENT: i32 = 1_000;
const BEAM_WIDTH: i32 = 100;
// always build a graph, no matter how small the segment is
const TINY_SEGMENTS_THRESHOLD: i32 = 0;
const LIVE_DOCS_AFTER_DELETES: i32 = SEGMENTS * DOCS_PER_SEGMENT / 2;

/// The declaration of `TestHnswMergeAbort`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.index.TestHnswMergeAbort",
        vec![
            test(
                "testRollbackDuringFullRebuildMerge",
                test_rollback_during_full_rebuild_merge,
            ),
            test(
                "testRollbackDuringGraphJoinMerge",
                test_rollback_during_graph_join_merge,
            ),
            test(
                "testRollbackDuringConcurrentMerge",
                test_rollback_during_concurrent_merge,
            ),
            test(
                "testRollbackDuringQuantizedMerge",
                test_rollback_during_quantized_merge,
            ),
        ],
    )
}

fn hnsw_format() -> Arc<dyn KnnVectorsFormat> {
    Arc::new(Lucene99HnswVectorsFormat::with_merge_exec_and_threshold(
        16,
        BEAM_WIDTH,
        1,
        None,
        TINY_SEGMENTS_THRESHOLD,
    ))
}

/// Every segment carries more than
/// `IncrementalHnswGraphMerger#DELETE_PCT_THRESHOLD` deletions, so no source
/// graph is eligible as a base and the merged graph is rebuilt from scratch
/// via `HnswGraphBuilder#addVectors`.
fn test_rollback_during_full_rebuild_merge() -> Result<()> {
    do_test_rollback_during_merge(
        true,
        hnsw_format(),
        false,
        &format!("build graph from {LIVE_DOCS_AFTER_DELETES} vectors"),
    )
}

/// All segments are deletion-free, so the merged graph is produced by joining
/// the source graphs via `MergingHnswGraphBuilder`.
fn test_rollback_during_graph_join_merge() -> Result<()> {
    do_test_rollback_during_merge(
        false,
        hnsw_format(),
        false,
        &format!("build graph from merging {SEGMENTS} graphs"),
    )
}

/// The merged graph is built by `HnswConcurrentMergeBuilder` workers
/// (`numMergeWorkers > 1`), which must forward the abort check to every worker.
/// The first worker to insert a node trips the forwarded check.
fn test_rollback_during_concurrent_merge() -> Result<()> {
    let merge_exec = ThreadPoolExecutor::new(
        2,
        2,
        Duration::ZERO,
        NamedThreadFactory::new("hnsw-merge-worker"),
    );
    let result = do_test_rollback_during_merge(
        true,
        Arc::new(Lucene99HnswVectorsFormat::with_merge_exec_and_threshold(
            16,
            BEAM_WIDTH,
            2,
            Some(Arc::new(merge_exec.clone())),
            TINY_SEGMENTS_THRESHOLD,
        )),
        false,
        &format!("build graph from {LIVE_DOCS_AFTER_DELETES} vectors, with 2 workers"),
    );
    merge_exec.shutdown();
    Assert::assert_true(
        merge_exec
            .await_termination(Duration::from_secs(30))
            .unwrap_or(false),
    );
    result
}

/// Verifies that aborting an asymmetric scalar merge releases the query-side
/// temporary file prepared for its graph scorer.
fn test_rollback_during_quantized_merge() -> Result<()> {
    do_test_rollback_during_merge(
        true,
        Arc::new(Lucene104HnswScalarQuantizedVectorsFormat::with_merge_exec(
            ScalarEncoding::SingleBitQueryNibble,
            16,
            BEAM_WIDTH,
            1,
            None,
            TINY_SEGMENTS_THRESHOLD,
        )?),
        true,
        &format!("build graph from {LIVE_DOCS_AFTER_DELETES} vectors"),
    )
}

/// The anonymous `InfoStream` `latching`.
struct Latching {
    build_started: CountDownLatch,
    merge_aborted: CountDownLatch,
    released_after_abort: AtomicBool,
    hnsw_messages: Mutex<Vec<String>>,
}

impl InfoStream for Latching {
    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.index.TestHnswMergeAbort$1"
    }

    fn message(&self, component: &str, message: &str) {
        if component == "HNSW" {
            self.hnsw_messages
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(message.to_string());
            if message.starts_with("build graph") && self.build_started.get_count() > 0 {
                self.build_started.count_down();
                // hold the merge thread until the merge is marked aborted, so the abort
                // always lands mid-build
                self.released_after_abort
                    .store(self.merge_aborted.await_millis(120_000), Ordering::SeqCst);
            }
        } else if component == "IW" && message.starts_with("now wait for") {
            // IndexWriter#abortMerges emits this after marking every running merge aborted
            self.merge_aborted.count_down();
        }
    }

    fn is_enabled(&self, component: &str) -> bool {
        component == "HNSW" || component == "IW"
    }

    fn close(&self) {}
}

fn do_test_rollback_during_merge(
    with_deletes: bool,
    format: Arc<dyn KnnVectorsFormat>,
    quantized: bool,
    expected_build_start: &str,
) -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let cfg = IndexWriterConfig::new();
    cfg.set_codec(TestUtil::always_knn_vectors_format(Arc::clone(&format)))?;
    cfg.set_merge_policy(Some(NoMergePolicy::instance()))?;
    let w = IndexWriter::new(dir.as_directory(), cfg)?;
    let r = random();
    let mut id = 0;
    for _ in 0..SEGMENTS {
        for _ in 0..DOCS_PER_SEGMENT {
            let mut doc = Document::new();
            doc.add(StringField::new("id", id.to_string(), Store::NO)?);
            let v: [f32; DIM] = std::array::from_fn(|_| r.next_float());
            doc.add(KnnFloatVectorField::with_euclidean("v", v)?);
            w.add_document(&doc)?;
            id += 1;
        }
        w.flush()?;
    }
    if with_deletes {
        // delete half of every segment, above the 40% base-graph eligibility threshold
        for d in (0..id).step_by(2) {
            w.delete_documents_by_terms(vec![Term::from_text("id", &d.to_string())])?;
        }
    }
    w.commit()?;
    w.close()?;
    drop(w);

    let latching = Arc::new(Latching {
        build_started: CountDownLatch::new(1),
        merge_aborted: CountDownLatch::new(1),
        released_after_abort: AtomicBool::new(false),
        hnsw_messages: Mutex::new(Vec::new()),
    });

    let cfg2 = IndexWriterConfig::new();
    cfg2.set_codec(TestUtil::always_knn_vectors_format(format))?;
    cfg2.set_merge_scheduler(Some(Arc::new(ConcurrentMergeScheduler::new())))?;
    cfg2.set_info_stream(Arc::clone(&latching) as Arc<dyn InfoStream>)?;
    let w2 = IndexWriter::new(dir.as_directory(), cfg2)?;
    let merging = Arc::clone(&w2);
    let merger = Thread::new("merger", move || {
        // `mergeFailure` keeps what `forceMerge` throws; no test reads it.
        let _ = merging.force_merge(1);
    });
    merger.start();
    let mut mid_merge = Vec::new();
    let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
        Assert::assert_true_msg(
            "HNSW graph construction never started",
            latching.build_started.await_millis(120_000),
        );
        // Capture the handoff while the graph build is parked. If no tragedy is recorded,
        // rollback can delete an unreferenced temporary file, so the final listing alone cannot
        // prove cleanup. MockDirectoryWrapper also fails on close if the handoff remains open.
        mid_merge = temp_files(&*dir.as_directory())?;
        if quantized {
            Assert::assert_false_msg(
                "the quantized merge wrote no hand-off file for the abort to release",
                mid_merge.is_empty(),
            );
        }
        w2.rollback()?;
        Assert::assert_true_msg(
            "merge thread was not released by the abort signal",
            latching.released_after_abort.load(Ordering::SeqCst),
        );
        let messages = latching
            .hnsw_messages
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(build_start) = messages.iter().find(|m| m.starts_with("build graph")) else {
            Assert::fail("no graph build started");
        };
        Assert::assert_true_msg(
            &format!("merge took an unexpected graph build path: {build_start}"),
            build_start.starts_with(expected_build_start),
        );
        for message in messages.iter() {
            Assert::assert_false_msg(
                &format!("HNSW graph build ran to completion despite the aborted merge: {message}"),
                message.starts_with("addVectors [") || message.starts_with("merge completed:"),
            );
        }
        Ok(())
    }));
    merger.join_millis(300_000);
    Assert::assert_false_msg("merge thread did not terminate", merger.is_alive());
    match checked {
        Ok(result) => result?,
        Err(payload) => std::panic::resume_unwind(payload),
    }
    drop(w2);
    let left = temp_files(&*dir.as_directory())?;
    Assert::assert_true_msg(
        &format!(
            "a temporary file outlived the aborted merge, which had {mid_merge:?} mid-build: {left:?}"
        ),
        left.is_empty(),
    );
    dir.close()
}

fn temp_files(dir: &dyn Directory) -> Result<Vec<String>> {
    let mut files = dir.list_all()?;
    files.retain(|file| file.ends_with(".tmp"));
    Ok(files)
}
