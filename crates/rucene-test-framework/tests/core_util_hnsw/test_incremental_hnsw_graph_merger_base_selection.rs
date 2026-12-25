//! Port of
//! `lucene/core/src/test/org/apache/lucene/util/hnsw/TestIncrementalHnswGraphMergerBaseSelection.java`.
//!
//! Tests which source graph `IncrementalHnswGraphMerger` picks as the base
//! graph when some candidates carry deletions.
//!
//! Java hands the mergers a `null` scorer supplier and a `null` task executor,
//! which choosing the base never touches; the port hands them ones that refuse
//! to work. [`test_base_graph_is_the_first_of_equal_ones`] and
//! [`test_delete_percentage_overflows`] are beyond Java.

use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::codecs::hnsw::graph_provider::HnswGraphProvider;
use rucene::codecs::knn_vectors::KnnVectorsReader;
use rucene::codecs::lucene99::hnsw_vectors_format::Lucene99HnswVectorsFormat;
use rucene::document::{Document, KnnFloatVectorField, Store, StringField};
use rucene::error::{LuceneError, Result};
use rucene::index::index_writer::IndexWriter;
use rucene::index::merge::DocMap;
use rucene::index::merge_policy::NoMergePolicy;
use rucene::index::terms::Term;
use rucene::index::{
    directory_reader, ByteVectorValues, CodecReader, FieldInfo, FloatVectorValues, IndexReader,
    KnnVectorValues, VectorEncoding,
};
use rucene::search::{
    AcceptDocs, Executor, KnnCollector, RejectedExecutionException, TaskExecutor,
};
use rucene::store::Directory;
use rucene::util::hnsw::incremental_merger::DELETE_PCT_THRESHOLD;
use rucene::util::hnsw::{
    ConcurrentHnswMerger, HnswGraph, HnswGraphMerger, IncrementalHnswGraphMerger, NodesIterator,
    RandomVectorScorerSupplier, UpdateableRandomVectorScorer,
};
use rucene::util::BytesRef;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use crate::core_support::{assert_equals_msg, class, random, shuffle, test};
use crate::hnsw_graph_test_case::hnsw_config;

const DIM: usize = 16;
const M: i32 = 16;
const BEAM_WIDTH: i32 = 100;
const VECTOR_FIELD: &str = "v";
const ID_FIELD: &str = "id";

/// A deletes half of what the threshold allows, so it stays eligible as a base.
const A_DOCS: i32 = 1000;
const A_DELETES: i32 = A_DOCS * DELETE_PCT_THRESHOLD / 200;
/// B has no deletions and falls strictly between A's live count and A's total
/// node count.
const B_DOCS: i32 = A_DOCS - A_DELETES / 2;

const _: () = assert!(A_DELETES > 0);
const _: () = assert!(A_DOCS - A_DELETES < B_DOCS && B_DOCS < A_DOCS);

/// The declaration of `TestIncrementalHnswGraphMergerBaseSelection`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.util.hnsw.TestIncrementalHnswGraphMergerBaseSelection",
        vec![
            test(
                "testBaseGraphChosenByLiveCount",
                test_base_graph_chosen_by_live_count,
            ),
            test(
                "testBaseGraphHasMostLiveVectorsAmongEligible",
                test_base_graph_has_most_live_vectors_among_eligible,
            ),
            test(
                "testBaseGraphIsTheFirstOfEqualOnes",
                test_base_graph_is_the_first_of_equal_ones,
            ),
            test(
                "testDeletePercentageOverflows",
                test_delete_percentage_overflows,
            ),
        ],
    )
}

/// The `null` scorer supplier.
#[derive(Debug, Clone)]
struct NoSupplier;

impl RandomVectorScorerSupplier for NoSupplier {
    fn scorer(&self) -> Result<Box<dyn UpdateableRandomVectorScorer>> {
        Err(LuceneError::null_pointer_with_message("scorerSupplier"))
    }

    fn copy(&self) -> Result<Box<dyn RandomVectorScorerSupplier>> {
        Err(LuceneError::null_pointer_with_message("scorerSupplier"))
    }
}

/// The `null` task executor.
struct NoExecutor;

impl Executor for NoExecutor {
    fn execute(
        &self,
        command: Box<dyn FnOnce() + Send + 'static>,
    ) -> std::result::Result<(), RejectedExecutionException> {
        Err(RejectedExecutionException {
            command,
            message: "taskExecutor is null".to_string(),
        })
    }
}

/// Segment A carries deletions under the threshold; segment B has none. B holds
/// more live vectors than A but fewer nodes, so it must be chosen as the base
/// regardless of the order in which the readers are added.
fn test_base_graph_chosen_by_live_count() -> Result<()> {
    with_segments(&[A_DOCS, B_DOCS], &[A_DELETES, 0], |segments| {
        let (a, b) = (&segments[0], &segments[1]);
        assert_equals_msg(None, &A_DOCS, &a.max_doc());
        assert_equals_msg(None, &(A_DOCS - A_DELETES), &a.num_docs());
        assert_equals_msg(None, &B_DOCS, &b.num_docs());

        for a_first in [true, false] {
            for concurrent in [false, true] {
                let order = if a_first { [a, b] } else { [b, a] }.map(Arc::clone);
                assert_equals_msg(
                    Some(&format!("aFirst={a_first} concurrent={concurrent}")),
                    &Some(if a_first { 1 } else { 0 }),
                    &base(&order, concurrent)?,
                );
            }
        }
        Ok(())
    })
}

/// Segments of random sizes and deletion counts, added in random order. The
/// base must be a graph within the deletion threshold that has the most live
/// vectors, or none if no graph is within the threshold.
fn test_base_graph_has_most_live_vectors_among_eligible() -> Result<()> {
    let num_segments = TestUtil::next_int(&*random(), 2, 6) as usize;
    let mut docs = vec![0; num_segments];
    let mut deletes = vec![0; num_segments];
    for s in 0..num_segments {
        docs[s] = TestUtil::next_int(&*random(), 10, 200);
        // half of the segments stay within the threshold; at least one doc stays live, otherwise
        // the segment is dropped
        let max_deletes = if random().next_boolean() {
            docs[s] * DELETE_PCT_THRESHOLD / 100
        } else {
            docs[s] - 1
        };
        deletes[s] = TestUtil::next_int(&*random(), 0, max_deletes);
    }
    with_segments(&docs, &deletes, |segments| {
        let mut segments = segments.to_vec();
        let mut expected_live = None;
        for segment in &segments {
            let (total, live) = (segment.max_doc(), segment.num_docs());
            if (total - live) * 100 / total <= DELETE_PCT_THRESHOLD {
                expected_live = expected_live.max(Some(live));
            }
        }

        for _ in 0..5 {
            shuffle(&mut segments, &*random());
            for concurrent in [false, true] {
                assert_equals_msg(
                    Some(&format!("concurrent={concurrent}")),
                    &expected_live,
                    &base(&segments, concurrent)?.map(|i| segments[i].num_docs()),
                );
            }
        }
        Ok(())
    })
}

/// Among three equal segments, the first one added is the base.
fn test_base_graph_is_the_first_of_equal_ones() -> Result<()> {
    with_segments(&[50, 50, 50], &[0, 0, 0], |segments| {
        for concurrent in [false, true] {
            assert_equals_msg(
                Some(&format!("concurrent={concurrent}")),
                &Some(0),
                &base(segments, concurrent)?,
            );
        }
        Ok(())
    })
}

/// A reader that reports a graph of `graph_size` nodes and `live` vectors, and
/// holds neither.
#[derive(Debug)]
struct HugeReader {
    graph_size: i32,
    live: i32,
}

/// A graph of which only the size is asked.
struct HugeGraph(i32);

impl HnswGraph for HugeGraph {
    fn seek(&mut self, _level: i32, _target: i32) -> Result<()> {
        unreachable!("only the size is read")
    }

    fn size(&self) -> i32 {
        self.0
    }

    fn next_neighbor(&mut self) -> Result<i32> {
        unreachable!("only the size is read")
    }

    fn num_levels(&self) -> Result<i32> {
        unreachable!("only the size is read")
    }

    fn max_conn(&self) -> i32 {
        unreachable!("only the size is read")
    }

    fn entry_node(&self) -> Result<i32> {
        unreachable!("only the size is read")
    }

    fn get_nodes_on_level(&self, _level: i32) -> Result<Box<dyn NodesIterator>> {
        unreachable!("only the size is read")
    }

    fn neighbor_count(&self) -> i32 {
        unreachable!("only the size is read")
    }
}

/// Values of which only the size is asked.
struct HugeValues(i32);

impl KnnVectorValues for HugeValues {
    fn dimension(&self) -> i32 {
        1
    }

    fn size(&self) -> i32 {
        self.0
    }

    fn copy(&self) -> Result<Box<dyn KnnVectorValues>> {
        Ok(Box::new(HugeValues(self.0)))
    }

    fn encoding(&self) -> VectorEncoding {
        VectorEncoding::FLOAT32
    }
}

impl FloatVectorValues for HugeValues {
    fn vector_value(&self, _ord: i32) -> Result<Vec<f32>> {
        unreachable!("only the size is read")
    }

    fn copy_float(&self) -> Result<Box<dyn FloatVectorValues>> {
        Ok(Box::new(HugeValues(self.0)))
    }
}

impl HnswGraphProvider for HugeReader {
    fn get_graph(&self, _field: &str) -> Result<Box<dyn HnswGraph>> {
        Ok(Box::new(HugeGraph(self.graph_size)))
    }
}

impl KnnVectorsReader for HugeReader {
    fn check_integrity(&self) -> Result<()> {
        Ok(())
    }

    fn get_float_vector_values(&self, _field: &str) -> Result<Option<Box<dyn FloatVectorValues>>> {
        Ok(Some(Box::new(HugeValues(self.live))))
    }

    fn get_byte_vector_values(&self, _field: &str) -> Result<Option<Box<dyn ByteVectorValues>>> {
        Ok(None)
    }

    fn search(
        &self,
        _field: &str,
        _target: &[f32],
        _knn_collector: &mut dyn KnnCollector,
        _accept_docs: &mut dyn AcceptDocs,
    ) -> Result<()> {
        unreachable!("the merger does not search")
    }

    fn search_byte(
        &self,
        _field: &str,
        _target: &[u8],
        _knn_collector: &mut dyn KnnCollector,
        _accept_docs: &mut dyn AcceptDocs,
    ) -> Result<()> {
        unreachable!("the merger does not search")
    }

    fn as_hnsw_graph_provider(&self) -> Option<&dyn HnswGraphProvider> {
        Some(self)
    }

    fn get_merge_instance(&self) -> Result<Box<dyn KnnVectorsReader>> {
        unreachable!("the merger is handed merge instances")
    }

    fn close(&self) -> Result<()> {
        Ok(())
    }
}

/// `((graphSize - candidateVectorCount) * 100) / graphSize` is `int`
/// arithmetic (`IncrementalHnswGraphMerger.java:138`): from 21,474,837 deleted
/// nodes on it overflows. With 42,949,673 of 100 million nodes deleted, 42 %,
/// it is 0, so the graph is the base; with 20,000,000 of 40 million, 50 %, it
/// does not overflow and the graph is not.
fn test_delete_percentage_overflows() -> Result<()> {
    assert_equals_msg(None, &40, &DELETE_PCT_THRESHOLD);
    for (graph_size, live, chosen) in [
        (100_000_000, 100_000_000 - 42_949_673, true),
        (40_000_000, 20_000_000, false),
    ] {
        let mut field_info = FieldInfo::new(VECTOR_FIELD, 0);
        field_info.vector_dimension = 1;
        field_info.vector_encoding = VectorEncoding::FLOAT32;
        let mut merger =
            IncrementalHnswGraphMerger::new(field_info, Arc::new(NoSupplier), M, BEAM_WIDTH);
        merger.add_reader(
            Arc::new(HugeReader { graph_size, live }),
            Arc::new(Arc::new(|doc| doc)),
            None,
        )?;
        assert_equals_msg(
            Some(&format!("{live} live of {graph_size}")),
            &chosen,
            &merger.largest_graph_reader.is_some(),
        );
    }
    Ok(())
}

/// `addReaders(segments, concurrent)`, then the position in `segments` of the
/// owner of `merger.largestGraphReader`.
fn base(segments: &[Arc<dyn CodecReader>], concurrent: bool) -> Result<Option<usize>> {
    let field_info = segments[0]
        .get_field_infos()
        .field_info(VECTOR_FIELD)
        .expect("the vector field")
        .clone();
    let add_readers = |merger: &mut dyn HnswGraphMerger| -> Result<()> {
        for segment in segments {
            let reader = segment.get_vector_reader()?.expect("a vectors reader");
            let doc_map: Arc<DocMap> = Arc::new(Arc::new(|doc| doc));
            merger.add_reader(reader, doc_map, segment.get_live_docs().as_deref())?;
        }
        Ok(())
    };
    let largest = if concurrent {
        let mut merger = ConcurrentHnswMerger::new(
            field_info,
            Arc::new(NoSupplier),
            M,
            BEAM_WIDTH,
            Arc::new(TaskExecutor::new(Arc::new(NoExecutor))),
            2,
        );
        add_readers(&mut merger)?;
        merger.largest_graph_reader().cloned()
    } else {
        let mut merger =
            IncrementalHnswGraphMerger::new(field_info, Arc::new(NoSupplier), M, BEAM_WIDTH);
        add_readers(&mut merger)?;
        merger.largest_graph_reader
    };
    let Some(largest) = largest else {
        return Ok(None);
    };
    for (i, segment) in segments.iter().enumerate() {
        // The merger unwraps the per-field reader, so compare against the unwrapped reader.
        let per_field = segment.get_vector_reader()?.expect("a vectors reader");
        let field_reader: &dyn KnnVectorsReader = per_field
            .get_field_reader(VECTOR_FIELD)
            .expect("the field's reader");
        if std::ptr::addr_eq(field_reader, largest.field_reader()) {
            return Ok(Some(i));
        }
    }
    Assert::fail("base graph reader does not belong to any segment");
}

/// `buildIndex(dir, docs, deletes)`, then `body` on `segments(reader)`.
fn with_segments(
    docs: &[i32],
    deletes: &[i32],
    body: impl FnOnce(&[Arc<dyn CodecReader>]) -> Result<()>,
) -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    build_index(dir.as_directory(), docs, deletes)?;
    let reader: Arc<dyn IndexReader> = directory_reader::open(dir.as_directory())?;
    let segments: Vec<Arc<dyn CodecReader>> = Arc::clone(&reader)
        .leaves()?
        .iter()
        .map(|ctx| {
            ctx.leaf_reader()
                .as_codec_reader()
                .expect("the leaf is a codec reader")
        })
        .collect();
    assert_equals_msg(Some("segments"), &docs.len(), &segments.len());
    body(&segments)?;
    drop(segments);
    reader.close()?;
    drop(reader);
    dir.close()
}

/// Flushes one segment per entry of `docs`, then deletes the first docs of each
/// segment.
fn build_index(dir: Arc<dyn Directory>, docs: &[i32], deletes: &[i32]) -> Result<()> {
    let cfg = hnsw_config(
        Lucene99HnswVectorsFormat::with_max_conn_beam_width_threshold(M, BEAM_WIDTH, 0),
    )?;
    cfg.set_merge_policy(Some(NoMergePolicy::instance()))?;
    let w = IndexWriter::new(dir, cfg)?;
    for (s, &docs) in docs.iter().enumerate() {
        for i in 0..docs {
            let mut doc = Document::new();
            doc.add(StringField::new(ID_FIELD, format!("{s}_{i}"), Store::NO)?);
            let v: [f32; DIM] = std::array::from_fn(|_| random().next_float());
            doc.add(KnnFloatVectorField::with_euclidean(VECTOR_FIELD, v)?);
            w.add_document(&doc)?;
        }
        w.flush()?;
    }
    for (s, &deletes) in deletes.iter().enumerate() {
        for i in 0..deletes {
            w.delete_documents_by_terms(vec![Term::new(
                ID_FIELD,
                BytesRef::new(format!("{s}_{i}").into_bytes()),
            )])?;
        }
    }
    w.commit()?;
    w.close()
}
