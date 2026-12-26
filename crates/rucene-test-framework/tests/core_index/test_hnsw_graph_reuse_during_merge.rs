//! Port of
//! `lucene/core/src/test/org/apache/lucene/index/TestHnswGraphReuseDuringMerge.java`.
//!
//! Merges under the default codec must reuse the HNSW graphs of the merged
//! segments instead of rebuilding the merged graph from scratch.

use std::sync::{Arc, Mutex};

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::document::{Document, KnnFloatVectorField, Store, StringField};
use rucene::error::Result;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::NoMergePolicy;
use rucene::index::terms::Term;
use rucene::index::{directory_reader, IndexReader};
use rucene::util::InfoStream;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use crate::core_support::{assert_equals_msg, class, random, test};

const DIM: usize = 8;
const SEGMENTS: i32 = 2;

/// Above the tiny-segment cutoff of `Lucene99HnswVectorsWriter#shouldCreateGraph`
/// (about 650 vectors at the default threshold), so graphs are built at both
/// flush and merge time.
const DOCS_PER_SEGMENT: i32 = 1500;

/// The declaration of `TestHnswGraphReuseDuringMerge`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.index.TestHnswGraphReuseDuringMerge",
        vec![
            test(
                "testMergeReusesGraphsUnderDefaultCodec",
                test_merge_reuses_graphs_under_default_codec,
            ),
            test(
                "testMergeReusesBaseGraphWithDeletions",
                test_merge_reuses_base_graph_with_deletions,
            ),
        ],
    )
}

fn test_merge_reuses_graphs_under_default_codec() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let cfg = IndexWriterConfig::new();
    cfg.set_codec(TestUtil::get_default_codec())?;
    cfg.set_merge_policy(Some(NoMergePolicy::instance()))?;
    let w = IndexWriter::new(dir.as_directory(), cfg)?;
    for _ in 0..SEGMENTS {
        add_vector_docs(&w, DOCS_PER_SEGMENT, None)?;
        w.flush()?;
    }
    w.close()?;
    drop(w);

    let sink = Arc::new(HnswInfoStream::default());
    let cfg2 = IndexWriterConfig::new();
    cfg2.set_codec(TestUtil::get_default_codec())?;
    cfg2.set_info_stream(Arc::clone(&sink) as Arc<dyn InfoStream>)?;
    let w2 = IndexWriter::new(dir.as_directory(), cfg2)?;
    w2.force_merge(1)?;
    w2.close()?;
    drop(w2);

    let messages = sink.messages();
    Assert::assert_true_msg(
        &format!(
            "expected the merged graph to be built by joining the {SEGMENTS} deletion-free source graphs, but HNSW messages were: {messages:?}"
        ),
        messages
            .iter()
            .any(|m| m.starts_with(&format!("build graph from merging {SEGMENTS} graphs"))),
    );
    dir.close()
}

/// A graph with deletions below the delete percentage threshold of
/// `IncrementalHnswGraphMerger` is still selected as the base graph, so the
/// merged graph is built by joining both source graphs rather than rebuilding
/// from scratch.
fn test_merge_reuses_base_graph_with_deletions() -> Result<()> {
    // enough docs that the base segment's live count after the deletions still exceeds the
    // other segment's, keeping it the base graph
    let base_segment_docs = 2000;
    let dir = LuceneTestCase::new_directory();
    let cfg = IndexWriterConfig::new();
    cfg.set_codec(TestUtil::get_default_codec())?;
    cfg.set_merge_policy(Some(NoMergePolicy::instance()))?;
    let w = IndexWriter::new(dir.as_directory(), cfg)?;
    add_vector_docs(&w, base_segment_docs, Some("d"))?;
    w.flush()?;
    add_vector_docs(&w, DOCS_PER_SEGMENT, None)?;
    w.flush()?;
    w.close()?;
    drop(w);

    let sink = Arc::new(HnswInfoStream::default());
    let cfg2 = IndexWriterConfig::new();
    cfg2.set_codec(TestUtil::get_default_codec())?;
    cfg2.set_info_stream(Arc::clone(&sink) as Arc<dyn InfoStream>)?;
    let w2 = IndexWriter::new(dir.as_directory(), cfg2)?;
    // delete 20% of the base segment, below the 40% delete percentage threshold
    for i in (0..base_segment_docs).step_by(5) {
        w2.delete_documents_by_terms(vec![Term::from_text("id", &format!("d{i}"))])?;
    }
    w2.force_merge(1)?;
    w2.close()?;
    drop(w2);

    // ensure the deletions actually applied, otherwise this degenerates into the clean case
    let reader = directory_reader::open(dir.as_directory())?;
    assert_equals_msg(
        Some("deletions were not applied"),
        &(base_segment_docs - base_segment_docs / 5 + DOCS_PER_SEGMENT),
        &reader.num_docs(),
    );
    (Arc::clone(&reader) as Arc<dyn IndexReader>).close()?;
    drop(reader);

    let messages = sink.messages();
    Assert::assert_true_msg(
        &format!(
            "expected the merged graph to be built by joining the base graph with deletions and the clean graph, but HNSW messages were: {messages:?}"
        ),
        messages
            .iter()
            .any(|m| m.starts_with("build graph from merging 2 graphs")),
    );
    dir.close()
}

fn add_vector_docs(w: &IndexWriter, num_docs: i32, id_prefix: Option<&str>) -> Result<()> {
    let r = random();
    for i in 0..num_docs {
        let mut doc = Document::new();
        let v: [f32; DIM] = std::array::from_fn(|_| r.next_float());
        doc.add(KnnFloatVectorField::with_euclidean("v", v)?);
        if let Some(prefix) = id_prefix {
            doc.add(StringField::new("id", format!("{prefix}{i}"), Store::NO)?);
        }
        w.add_document(&doc)?;
    }
    Ok(())
}

/// `hnswInfoStream(sink)`.
#[derive(Default)]
struct HnswInfoStream(Mutex<Vec<String>>);

impl HnswInfoStream {
    fn messages(&self) -> Vec<String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl InfoStream for HnswInfoStream {
    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.index.TestHnswGraphReuseDuringMerge$1"
    }

    fn message(&self, component: &str, message: &str) {
        if component == "HNSW" {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(message.to_string());
        }
    }

    fn is_enabled(&self, component: &str) -> bool {
        component == "HNSW"
    }

    fn close(&self) {}
}
