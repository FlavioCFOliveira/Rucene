//! Port of `lucene/core/src/test/org/apache/lucene/util/hnsw/TestHnswFloatVectorGraph.java`:
//! tests HNSW KNN graphs over `float[]` vectors, and
//! `HnswGraphTestCase.CircularFloatVectorValues`.

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

use randomizedtesting::jdk::random::JdkRandom;
use randomizedtesting::jdk::reflect::{Class, Method};
use randomizedtesting::junit::Assert;
use randomizedtesting::RandomizedTest;
use rucene::codecs::hnsw::flat_vectors::{DefaultFlatVectorScorer, FlatVectorsScorer};
use rucene::codecs::lucene99::hnsw_vectors_format::Lucene99HnswVectorsFormat;
use rucene::document::{Document, KnnFloatVectorField, Store, StringField};
use rucene::error::{LuceneError, LuceneErrorKind, Result};
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::merge_policy::NoMergePolicy;
use rucene::index::{
    FloatVectorValues, IndexableField, KnnVectorValues, LeafReader, VectorEncoding,
    VectorSimilarityFunction,
};
use rucene::search::{
    Executor, KnnCollector, KnnFloatVectorQuery, Query, TaskExecutor, VectorScorer, NO_MORE_DOCS,
};
use rucene::util::hnsw::builder::AbortCheck;
use rucene::util::hnsw::incremental_merger::DELETE_PCT_THRESHOLD;
use rucene::util::hnsw::{
    HnswBuilder, HnswConcurrentMergeBuilder, HnswGraph, HnswGraphBuilder, HnswGraphSearcher,
    HnswUtil, InitializedHnswGraphBuilder, OnHeapHnswGraph, RandomVectorScorer,
    RandomVectorScorerSupplier, UpdateableRandomVectorScorer,
};
use rucene::util::{FixedBitSet, InfoStream};
use rucene_test_framework::index::base_field_info_format_test_case::VECTOR_SIMILARITY_FUNCTION_VALUES;
use rucene_test_framework::jdk::thread_pool_executor::ThreadPoolExecutor;
use rucene_test_framework::util::java_exceptions::expect_throws;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use crate::core_support::{assert_array_equals_delta_msg, assert_equals_msg, random};
use crate::hnsw_graph_test_case::{
    class_of, create_random_float_vectors, create_random_float_vectors_with, hnsw_config, id_term,
    new_fixed_thread_pool, random_vector, ti, unit_vector2d_into, vector_reader, CopyMock, Fixture,
    HnswCase,
};
use crate::mock_vector_values::{MockVectorValues, SharedFloatValues};

/// `TestHnswFloatVectorGraph extends HnswGraphTestCase<float[]>`.
pub struct FloatCase;

impl CopyMock for MockVectorValues {
    fn copy_mock_values(&self) -> Self {
        self.copy_mock()
    }
}

impl HnswCase for FloatCase {
    type V = Vec<f32>;
    type Values = dyn FloatVectorValues;
    type Mock = MockVectorValues;

    const CLASS_NAME: &'static str = "org.apache.lucene.util.hnsw.TestHnswFloatVectorGraph";

    fn get_vector_encoding() -> VectorEncoding {
        VectorEncoding::FLOAT32
    }

    fn knn_query(field: &str, vector: &Vec<f32>, k: i32) -> Result<Arc<dyn Query>> {
        Ok(Arc::new(KnnFloatVectorQuery::new(
            field,
            vector.clone(),
            k,
        )?))
    }

    fn random_vector(dim: i32) -> Vec<f32> {
        random_vector(dim)
    }

    fn vector_values(size: i32, dimension: i32) -> Arc<MockVectorValues> {
        Arc::new(MockVectorValues::from_values(create_random_float_vectors(
            size, dimension,
        )))
    }

    fn vector_values_from(values: &[Vec<f32>]) -> Arc<MockVectorValues> {
        Arc::new(MockVectorValues::from_values(
            values.iter().cloned().map(Some).collect(),
        ))
    }

    fn vector_values_reader(
        reader: &dyn LeafReader,
        field_name: &str,
    ) -> Result<Arc<MockVectorValues>> {
        let vector_values = reader
            .get_float_vector_values(field_name)?
            .ok_or_else(|| LuceneError::null_pointer_with_message("null FloatVectorValues"))?;
        let mut vectors: Vec<Option<Vec<f32>>> = vec![None; reader.max_doc() as usize];
        for i in 0..vector_values.size() {
            let value = vector_values.vector_value(i)?;
            vectors[vector_values.ord_to_doc(i) as usize] =
                Some(value[..vector_values.dimension() as usize].to_vec());
        }
        Ok(Arc::new(MockVectorValues::from_values(vectors)))
    }

    fn vector_values_pregen(
        size: i32,
        dimension: i32,
        pregenerated_vector_values: &MockVectorValues,
        pregenerated_offset: i32,
    ) -> Arc<MockVectorValues> {
        let pvv = pregenerated_vector_values;
        let mut vectors: Vec<Option<Vec<f32>>> = vec![None; size as usize];
        let random_vectors = create_random_float_vectors(size - pvv.values.len() as i32, dimension);

        vectors[..pregenerated_offset as usize]
            .clone_from_slice(&random_vectors[..pregenerated_offset as usize]);

        for current_ord in 0..pvv.size() as usize {
            vectors[pregenerated_offset as usize + current_ord] = pvv.values[current_ord].clone();
        }

        for i in pregenerated_offset as usize + pvv.values.len()..vectors.len() {
            vectors[i] = random_vectors[i - pvv.values.len()].clone();
        }

        Arc::new(MockVectorValues::from_values(vectors))
    }

    fn knn_vector_field(
        name: &str,
        vector: &Vec<f32>,
        similarity_function: VectorSimilarityFunction,
    ) -> Result<Box<dyn IndexableField>> {
        Ok(Box::new(KnnFloatVectorField::new(
            name.to_string(),
            vector,
            similarity_function,
        )?))
    }

    fn circular_vector_values(n_doc: i32) -> Arc<dyn FloatVectorValues> {
        Arc::new(CircularFloatVectorValues::new(n_doc))
    }

    fn get_target_vector() -> Vec<f32> {
        vec![1f32, 0f32]
    }

    fn mock_values(mock: Arc<MockVectorValues>) -> Arc<dyn FloatVectorValues> {
        mock
    }

    fn value_of(vectors: &dyn FloatVectorValues, ord: i32) -> Result<Vec<f32>> {
        vectors.vector_value(ord)
    }

    fn copy_values(vectors: &dyn FloatVectorValues) -> Result<Box<dyn FloatVectorValues>> {
        vectors.copy_float()
    }

    fn share(vectors: &Arc<dyn FloatVectorValues>) -> Box<dyn FloatVectorValues> {
        Box::new(SharedFloatValues(Arc::clone(vectors)))
    }

    fn as_knn(vectors: &dyn FloatVectorValues) -> &dyn KnnVectorValues {
        vectors
    }

    fn compare(sim: VectorSimilarityFunction, a: &Vec<f32>, b: &Vec<f32>) -> Result<f32> {
        sim.compare_f32(a, b)
    }

    fn supplier(
        flat: &DefaultFlatVectorScorer,
        sim: VectorSimilarityFunction,
        vectors: Box<dyn FloatVectorValues>,
    ) -> Result<Box<dyn RandomVectorScorerSupplier>> {
        flat.get_random_vector_scorer_supplier_float(sim, vectors)
    }

    fn scorer(
        flat: &DefaultFlatVectorScorer,
        sim: VectorSimilarityFunction,
        vectors: Box<dyn FloatVectorValues>,
        query: &Vec<f32>,
    ) -> Result<Box<dyn RandomVectorScorer>> {
        flat.get_random_vector_scorer_float(sim, vectors, query)
    }

    fn assert_vector_equals(message: &str, expected: &Vec<f32>, actual: &Vec<f32>) {
        let e: Vec<f64> = expected.iter().map(|&v| v as f64).collect();
        let a: Vec<f64> = actual.iter().map(|&v| v as f64).collect();
        assert_array_equals_delta_msg(Some(message), &e, &a, 1e-4f32 as f64);
    }
}

/// Returns vectors evenly distributed around the upper unit semicircle.
///
/// `HnswGraphTestCase.CircularFloatVectorValues`; `docID()`, `nextDoc()`
/// and `advance(int)` are its own public methods (not overrides), kept as
/// inherent methods over `&mut self`.
// Java declares `docID()`, `nextDoc()`, `advance()` and `vectorValue()`,
// which no test calls.
#[allow(dead_code)]
#[derive(Debug)]
pub struct CircularFloatVectorValues {
    size: i32,
    value: Mutex<Vec<f32>>,
    doc: i32,
}

#[allow(dead_code)]
impl CircularFloatVectorValues {
    /// `CircularFloatVectorValues(int size)`.
    pub fn new(size: i32) -> Self {
        CircularFloatVectorValues {
            size,
            value: Mutex::new(vec![0f32; 2]),
            doc: -1,
        }
    }

    /// `vectorValue()`.
    pub fn vector_value_current(&self) -> Result<Vec<f32>> {
        self.vector_value(self.doc)
    }

    /// `docID()`.
    pub fn doc_id(&self) -> i32 {
        self.doc
    }

    /// `nextDoc()`.
    pub fn next_doc(&mut self) -> i32 {
        self.advance(self.doc + 1)
    }

    /// `advance(target)`.
    pub fn advance(&mut self, target: i32) -> i32 {
        if target >= 0 && target < self.size {
            self.doc = target;
        } else {
            self.doc = NO_MORE_DOCS;
        }
        self.doc
    }
}

impl KnnVectorValues for CircularFloatVectorValues {
    fn dimension(&self) -> i32 {
        2
    }

    fn size(&self) -> i32 {
        self.size
    }

    fn copy(&self) -> Result<Box<dyn KnnVectorValues>> {
        Ok(Box::new(CircularFloatVectorValues::new(self.size)))
    }

    fn encoding(&self) -> VectorEncoding {
        VectorEncoding::FLOAT32
    }
}

impl FloatVectorValues for CircularFloatVectorValues {
    fn vector_value(&self, ord: i32) -> Result<Vec<f32>> {
        let mut value = self.value.lock().unwrap_or_else(|e| e.into_inner());
        unit_vector2d_into(ord as f64 / self.size as f64, &mut value);
        Ok(value.clone())
    }

    fn copy_float(&self) -> Result<Box<dyn FloatVectorValues>> {
        Ok(Box::new(CircularFloatVectorValues::new(self.size)))
    }

    fn scorer(&self, _target: &[f32]) -> Result<Option<Box<dyn VectorScorer>>> {
        Err(LuceneError::unsupported_operation(String::new()))
    }
}

/// `TestHnswFloatVectorGraph`.
pub fn class_def() -> Arc<Class> {
    let own: Vec<Method> = vec![
        ti::<FloatCase>(
            "testSearchWithSkewedAcceptOrds",
            test_search_with_skewed_accept_ords,
        ),
        ti::<FloatCase>(
            "testReconnectsNodeDecayedBelowFloorDuringMerge",
            test_reconnects_node_decayed_below_floor_during_merge,
        ),
        ti::<FloatCase>(
            "testAbortCheckInterruptsGraphInitAndRepair",
            test_abort_check_interrupts_graph_init_and_repair,
        ),
        ti::<FloatCase>(
            "testRepairAddsNoDuplicateNeighbor",
            test_repair_adds_no_duplicate_neighbor,
        ),
        ti::<FloatCase>(
            "testSingleWorkerRepairMatchesSerial",
            test_single_worker_repair_matches_serial,
        ),
        ti::<FloatCase>(
            "testConcurrentRepairIsThreadSafeAndRepairsFlaggedNodes",
            test_concurrent_repair_is_thread_safe_and_repairs_flagged_nodes,
        ),
        ti::<FloatCase>(
            "testConcurrentMergeReuseWithDeletesEndToEnd",
            test_concurrent_merge_reuse_with_deletes_end_to_end,
        ),
    ];
    class_of::<FloatCase>(own)
}

fn test_search_with_skewed_accept_ords(this: &mut Fixture<FloatCase>) -> Result<()> {
    let n_doc = 1000;
    this.similarity_function = Some(VectorSimilarityFunction::EUCLIDEAN);
    let vectors = FloatCase::circular_vector_values(n_doc);
    let scorer_supplier = this.build_scorer_supplier(&vectors)?;
    let mut builder = rucene::util::hnsw::HnswGraphBuilder::create(
        &*scorer_supplier,
        16,
        100,
        random().next_int() as i64 as u64,
        -1,
    )?;
    builder.build(vectors.size())?;
    let hnsw = builder.into_graph()?;

    // Skip over half of the documents that are closest to the query vector
    let mut accept_ords = FixedBitSet::new(n_doc as usize);
    for i in 500..n_doc as usize {
        accept_ords.set(i);
    }
    let mut nn = HnswGraphSearcher::search_on_heap(
        this.build_scorer(&*vectors, &FloatCase::get_target_vector())?
            .as_mut(),
        10,
        &hnsw,
        Some(&accept_ords),
        i32::MAX as i64,
    )?;

    let nodes = nn.top_docs()?;
    assert_equals_msg(
        Some("Number of found results is not equal to [10]."),
        &10,
        &nodes.score_docs.len(),
    );
    let mut sum = 0;
    for node in &nodes.score_docs {
        Assert::assert_true_msg(
            &format!("the results include a deleted document: {node}"),
            accept_ords.get(node.doc as usize),
        );
        sum += node.doc;
    }
    // We still expect to get reasonable recall. The lowest non-skipped docIds
    // are closest to the query vector: sum(500,509) = 5045
    Assert::assert_true_msg(&format!("sum(result docs)={sum}"), sum < 5100);
    Ok(())
}

/// Restores `HnswGraphBuilder.randSeed`, Java's `finally`.
struct SavedRandSeed(u64);

impl SavedRandSeed {
    /// Saves the seed and pins it to 42.
    fn pin() -> Self {
        let saved = SavedRandSeed(HnswGraphBuilder::rand_seed());
        HnswGraphBuilder::set_rand_seed(42);
        saved
    }
}

impl Drop for SavedRandSeed {
    fn drop(&mut self) {
        HnswGraphBuilder::set_rand_seed(self.0);
    }
}

/// `buildScorerSupplier(MockVectorValues.fromValues(createRandomFloatVectors(
/// size, dim, new Random(42))))` under `EUCLIDEAN`.
fn pinned_supplier(
    this: &mut Fixture<FloatCase>,
    size: i32,
    dim: i32,
) -> Result<Box<dyn RandomVectorScorerSupplier>> {
    this.similarity_function = Some(VectorSimilarityFunction::EUCLIDEAN);
    let vectors: Arc<dyn FloatVectorValues> = Arc::new(MockVectorValues::from_values(
        create_random_float_vectors_with(size, dim, &JdkRandom::new(42)),
    ));
    this.build_scorer_supplier(&vectors)
}

/// `HnswGraphBuilder.create(supplier, M, beamWidth, 42).build(size)`.
fn pinned_graph(
    supplier: &dyn RandomVectorScorerSupplier,
    m: i32,
    beam_width: i32,
    size: i32,
) -> Result<OnHeapHnswGraph> {
    let mut builder = HnswGraphBuilder::create(supplier, m, beam_width, 42, -1)?;
    builder.build(size)?;
    builder.into_graph()
}

fn test_reconnects_node_decayed_below_floor_during_merge(
    this: &mut Fixture<FloatCase>,
) -> Result<()> {
    // Pin vectors, both graph seeds, and similarity so the merged graph is identical every run.
    let _saved = SavedRandSeed::pin();
    let m = 16;
    let beam_width = 100;
    let size = 128;
    let supplier = pinned_supplier(this, size, 16)?;
    let mut graph = pinned_graph(&*supplier, m, beam_width, size)?;

    let entry = graph.entry_node()?;
    let target = if entry == 0 { 1 } else { 0 };

    // Degree 10, below the floor (0.5 * 2M = 16). Deleting one neighbor leaves 9: too small a
    // loss for the per-merge check, but below the floor, so only the cumulative check flags it.
    let degree_before = 10;
    let deleted = {
        let target_neighbors = graph.get_neighbors(0, target)?;
        target_neighbors.clear();
        let mut added = 0;
        let mut node = 0;
        while added < degree_before {
            if node != target && node != entry {
                target_neighbors.add_out_of_order(node, f32::NAN)?;
                added += 1;
            }
            node += 1;
        }
        target_neighbors.node(0)
    };
    let mut new_ord_map: Vec<i32> = (0..size).collect();
    new_ord_map[deleted as usize] = -1;

    let merged = InitializedHnswGraphBuilder::init_graph(
        &mut graph,
        &new_ord_map,
        size,
        beam_width,
        &*supplier,
    )?;

    // Old per-merge-only check leaves the target at 9; the cumulative check reconnects it.
    Assert::assert_true_msg(
        "target below the cumulative floor should be reconnected during merge",
        merged.get_neighbors(0, target)?.size() >= degree_before,
    );
    Ok(())
}

/// A cancelled merge must be able to abort HNSW graph construction during the
/// graph-join initialization and disconnected-node repair phases, not only
/// during the subsequent incremental node insertion.
fn test_abort_check_interrupts_graph_init_and_repair(this: &mut Fixture<FloatCase>) -> Result<()> {
    // Pin vectors, both graph seeds, and similarity so the merged graph is identical every run.
    let _saved = SavedRandSeed::pin();
    let m = 16;
    let beam_width = 100;
    let size = 256;
    let supplier = pinned_supplier(this, size, 16)?;
    let mut graph = pinned_graph(&*supplier, m, beam_width, size)?;

    // Delete every other document (never the entry node) so the merge takes the graph-join path
    // with deletes: many survivors lose neighbors and get repaired by fixDisconnectedNodes.
    let entry = graph.entry_node()?;
    let new_ord_map: Vec<i32> = (0..size)
        .map(|i| if i == entry || i & 1 == 0 { i } else { -1 })
        .collect();

    // copyAndPruneGraphStructure polls the abort check exactly once per source node across every
    // level.
    let mut copy_loop_checks = 0;
    for level in 0..graph.num_levels()? {
        copy_loop_checks += graph.get_nodes_on_level(level)?.size();
    }

    // Test that aborting on the very first check stops the graph initialization immediately
    let mut abort = |abort_check: AbortCheck| {
        InitializedHnswGraphBuilder::init_graph_with_abort_check(
            &mut graph,
            &new_ord_map,
            size,
            beam_width,
            &*supplier,
            Some(abort_check),
        )
        .map(drop)
    };
    let aborted = "org.apache.lucene.index.MergePolicy$MergeAbortedException";
    expect_throws(aborted, || {
        abort(Arc::new(|| {
            Err(LuceneError::from(LuceneErrorKind::MergeAborted(
                "aborted before init".to_string(),
            )))
        }))
    });

    // Test that aborting during repair stops the graph initialization immediately
    let checks_until_abort = Arc::new(AtomicI32::new(copy_loop_checks + 1));
    let remaining = Arc::clone(&checks_until_abort);
    expect_throws(aborted, || {
        abort(Arc::new(move || {
            if remaining.fetch_sub(1, Ordering::SeqCst) == 1 {
                return Err(LuceneError::from(LuceneErrorKind::MergeAborted(
                    "aborted mid-repair".to_string(),
                )));
            }
            Ok(())
        }))
    });
    assert_equals_msg(
        Some("the repair's first check aborted it"),
        &0,
        &checks_until_abort.load(Ordering::SeqCst),
    );

    // Test that the graph can be correctly initialized
    InitializedHnswGraphBuilder::init_graph_with_abort_check(
        &mut graph,
        &new_ord_map,
        size,
        beam_width,
        &*supplier,
        None,
    )?;
    Ok(())
}

/// Deletes ~33%, compacting survivors into a dense ordinal space so the merged
/// graph has no holes, and returns the map and the live count.
fn delete_a_third(size: i32) -> (Vec<i32>, i32) {
    let mut live_count = 0;
    let new_ord_map = (0..size)
        .map(|old| {
            if old % 3 == 1 {
                -1
            } else {
                live_count += 1;
                live_count - 1
            }
        })
        .collect();
    (new_ord_map, live_count)
}

/// Every live node, pre-populated: no extra inserts in `build()`.
fn all_initialized(live_count: i32) -> FixedBitSet {
    let mut initialized = FixedBitSet::new(live_count as usize);
    for i in 0..live_count as usize {
        initialized.set(i);
    }
    initialized
}

/// Scores as its delegate does, except that a node scored against itself gets
/// the lowest score: an estimated score, as a quantized one may be, under which
/// other nodes rank above the node itself.
struct LowSelfScore {
    inner: Box<dyn UpdateableRandomVectorScorer>,
    scoring_ordinal: i32,
}

impl RandomVectorScorer for LowSelfScore {
    fn score(&mut self, node: i32) -> Result<f32> {
        if node == self.scoring_ordinal {
            return Ok(0.0);
        }
        self.inner.score(node)
    }

    fn max_ord(&self) -> i32 {
        self.inner.max_ord()
    }
}

impl UpdateableRandomVectorScorer for LowSelfScore {
    fn set_scoring_ordinal(&mut self, node: i32) -> Result<()> {
        self.scoring_ordinal = node;
        self.inner.set_scoring_ordinal(node)
    }
}

struct LowSelfScoreSupplier(Box<dyn RandomVectorScorerSupplier>);

impl RandomVectorScorerSupplier for LowSelfScoreSupplier {
    fn scorer(&self) -> Result<Box<dyn UpdateableRandomVectorScorer>> {
        Ok(Box::new(LowSelfScore {
            inner: self.0.scorer()?,
            scoring_ordinal: -1,
        }))
    }

    fn copy(&self) -> Result<Box<dyn RandomVectorScorerSupplier>> {
        Ok(Box::new(Self(self.0.copy()?)))
    }
}

/// Beyond Java: a repair starts from nodes that keep neighbours, and the search
/// finds those again. With exact scores the diversity check drops them, because
/// nothing is closer to a node than the node itself; with estimated scores only
/// the duplicate checks of `HnswGraphBuilder.selectAndLinkDiverse` and
/// `updateNeighbor` do.
fn test_repair_adds_no_duplicate_neighbor(this: &mut Fixture<FloatCase>) -> Result<()> {
    let _saved = SavedRandSeed::pin();
    let size = 512;
    let supplier = pinned_supplier(this, size, 16)?;
    let mut base = pinned_graph(&*supplier, 16, 100, size)?;
    let (new_ord_map, live_count) = delete_a_third(size);
    let repaired = InitializedHnswGraphBuilder::init_graph(
        &mut base,
        &new_ord_map,
        live_count,
        100,
        &LowSelfScoreSupplier(supplier),
    )?;
    assert_no_duplicate_neighbors(&repaired, live_count)
}

/// No node of `graph` is linked to itself, or twice to another.
fn assert_no_duplicate_neighbors(graph: &OnHeapHnswGraph, size: i32) -> Result<()> {
    for level in 0..graph.num_levels()? {
        for node in 0..size {
            if !graph.node_exists_at_level(level, node) {
                continue;
            }
            let neighbors = sorted_neighbors(graph, level, node)?;
            Assert::assert_true_msg(
                &format!("node {node} on level {level} has a duplicate or itself: {neighbors:?}"),
                neighbors.windows(2).all(|w| w[0] < w[1]) && !neighbors.contains(&node),
            );
        }
    }
    Ok(())
}

/// With a single worker, `HnswConcurrentMergeBuilder`'s locked repair branch
/// (non-null `hnswLock`) must produce the same graph as the serial
/// `InitializedHnswGraphBuilder#initGraph` path (null `hnswLock`). Copy, repair
/// and the seeded rebalance are all deterministic, and one worker repairs in
/// the same order as the serial loop, so every level must match.
fn test_single_worker_repair_matches_serial(this: &mut Fixture<FloatCase>) -> Result<()> {
    let _saved = SavedRandSeed::pin();
    let exec = new_fixed_thread_pool(1, "hnswRepair1");
    let m = 16;
    let beam_width = 100;
    let size = 512;
    let supplier = pinned_supplier(this, size, 16)?;
    let mut base = pinned_graph(&*supplier, m, beam_width, size)?;

    // pruneGraph is called directly here, so the merger's reuse threshold does not apply.
    let (new_ord_map, live_count) = delete_a_third(size);

    let serial = InitializedHnswGraphBuilder::init_graph(
        &mut base,
        &new_ord_map,
        live_count,
        beam_width,
        &*supplier,
    )?;

    let pruned_graph = InitializedHnswGraphBuilder::prune_graph(
        &*supplier,
        beam_width,
        &mut base,
        &new_ord_map,
        live_count,
        None,
    )?;
    Assert::assert_true_msg(
        "deletes must trigger repair for this test to be meaningful",
        pruned_graph.has_deletes,
    );
    let flagged_at_level0 = pruned_graph.disconnected_nodes_by_level[0]
        .as_ref()
        .expect("level 0 must have flagged nodes");
    Assert::assert_false_msg(
        "level 0 must have flagged nodes, else the equality is vacuous",
        flagged_at_level0.is_empty(),
    );
    let mut builder = HnswConcurrentMergeBuilder::with_pruned_graph(
        Arc::new(TaskExecutor::new(
            Arc::new(exec.clone()) as Arc<dyn Executor>
        )),
        1,
        &*supplier,
        m,
        beam_width,
        pruned_graph.graph(),
        Some(all_initialized(live_count)),
        Some(pruned_graph),
    )?;
    builder.build(live_count)?;
    {
        let concurrent = builder.get_completed_graph()?;

        assert_equals_msg(Some("size"), &serial.size(), &concurrent.size());
        assert_equals_msg(
            Some("numLevels"),
            &serial.num_levels()?,
            &concurrent.num_levels()?,
        );
        assert_equals_msg(
            Some("entryNode"),
            &serial.entry_node()?,
            &concurrent.entry_node()?,
        );
        for level in 0..serial.num_levels()? {
            for node in 0..live_count {
                assert_equals_msg(
                    Some(&format!(
                        "node existence differs at level {level} for node {node}"
                    )),
                    &serial.node_exists_at_level(level, node),
                    &concurrent.node_exists_at_level(level, node),
                );
                if serial.node_exists_at_level(level, node) {
                    assert_equals_msg(
                        Some(&format!(
                            "neighbors differ at level {level} for node {node}"
                        )),
                        &sorted_neighbors(&serial, level, node)?,
                        &sorted_neighbors(concurrent, level, node)?,
                    );
                }
            }
        }
    }
    exec.shutdown_now();
    Ok(())
}

/// Multi-worker repair must be thread-safe and correct: no exception or
/// deadlock, the merged graph has the right size and a single rooted level-0
/// component, and every flagged node is repaired (gains at least one neighbor
/// and never drops below its pre-repair degree). The graph data is pinned so
/// the flagged set is deterministic; the real thread pool supplies the
/// interleaving. Assertions are floors/invariants only, never full-graph
/// equality.
///
/// It runs with Java's 2 workers and, beyond Java, with 4, and also asserts
/// that no node is linked to itself or twice to another.
fn test_concurrent_repair_is_thread_safe_and_repairs_flagged_nodes(
    this: &mut Fixture<FloatCase>,
) -> Result<()> {
    let _saved = SavedRandSeed::pin();
    for workers in [2, 4] {
        let exec = new_fixed_thread_pool(workers, "hnswRepair2");
        concurrent_repair(this, workers, &exec)?;
        exec.shutdown_now();
    }
    Ok(())
}

fn concurrent_repair(
    this: &mut Fixture<FloatCase>,
    workers: i32,
    exec: &ThreadPoolExecutor,
) -> Result<()> {
    let m = 16;
    let beam_width = 100;
    let size = 512;
    let supplier = pinned_supplier(this, size, 16)?;
    let mut base = pinned_graph(&*supplier, m, beam_width, size)?;
    let (new_ord_map, live_count) = delete_a_third(size);

    let pruned_graph = InitializedHnswGraphBuilder::prune_graph(
        &*supplier,
        beam_width,
        &mut base,
        &new_ord_map,
        live_count,
        None,
    )?;
    Assert::assert_true_msg("deletes must trigger repair", pruned_graph.has_deletes);

    // Snapshot the flagged nodes and their pre-repair degrees, and confirm repair partitions
    // across >= 2 levels so the top-down per-level barrier is actually exercised.
    let mut flagged_before = Vec::new(); // {level, node, degreeBeforeRepair}
    let mut levels_with_flags = 0;
    let mut max_flagged_on_any_level = 0;
    for (level, nodes) in pruned_graph.disconnected_nodes_by_level.iter().enumerate() {
        let Some(nodes) = nodes else { continue };
        levels_with_flags += 1;
        max_flagged_on_any_level = max_flagged_on_any_level.max(nodes.len());
        for &node in nodes.iter() {
            let level = level as i32;
            let degree = pruned_graph.graph().get_neighbors(level, node)?.size();
            flagged_before.push((level, node, degree));
        }
    }
    Assert::assert_true_msg(
        &format!("expected flagged nodes on >= 2 levels, got {levels_with_flags}"),
        levels_with_flags >= 2,
    );
    Assert::assert_false_msg("expected some flagged nodes", flagged_before.is_empty());
    Assert::assert_true_msg(
        &format!(
            "need > 64 flagged nodes on some level to submit multiple same-level repair tasks, \
             got {max_flagged_on_any_level}"
        ),
        max_flagged_on_any_level > 64,
    );

    let mut builder = HnswConcurrentMergeBuilder::with_pruned_graph(
        Arc::new(TaskExecutor::new(
            Arc::new(exec.clone()) as Arc<dyn Executor>
        )),
        workers,
        &*supplier,
        m,
        beam_width,
        pruned_graph.graph(),
        Some(all_initialized(live_count)),
        Some(pruned_graph),
    )?;
    builder.build(live_count)?;
    let mut merged = Box::new(builder).into_completed_graph()?;

    assert_equals_msg(
        Some("merged graph should contain every live node"),
        &live_count,
        &merged.size(),
    );
    // No isolated nodes: level 0 is a single rooted component after concurrent repair.
    assert_equals_msg(
        Some("graph should be a single rooted component after repair"),
        &1,
        &HnswUtil::component_sizes(&mut merged, 0)?.len(),
    );

    // Every flagged node gained >= 1 neighbor and never lost neighbors during repair.
    for (level, node, before) in flagged_before {
        let after = merged.get_neighbors(level, node)?.size();
        Assert::assert_true_msg(
            &format!("flagged node {node} lost neighbors on level {level}: {before} -> {after}"),
            after >= before,
        );
        Assert::assert_true_msg(
            &format!("flagged node {node} has no neighbors after repair on level {level}"),
            after > 0,
        );
    }

    assert_no_duplicate_neighbors(&merged, live_count)
}

/// The `PrintStreamInfoStream` over a byte array: keeps every message.
#[derive(Default)]
struct Messages(Mutex<Vec<String>>);

impl InfoStream for Messages {
    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.util.PrintStreamInfoStream"
    }

    fn message(&self, _component: &str, message: &str) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(message.to_string());
    }

    fn is_enabled(&self, _component: &str) -> bool {
        true
    }

    fn close(&self) {}
}

/// End-to-end: a real force-merge with 2 merge workers over an index whose
/// largest segment carries deletes (below
/// `IncrementalHnswGraphMerger.DELETE_PCT_THRESHOLD`, so its graph is reused as
/// the merge base) drives `ConcurrentHnswMerger` through `pruneGraph` and the
/// concurrent repair path. The merged graph must be sized correctly, rooted,
/// and searchable.
///
/// Beyond Java, the message is asserted to come exactly once, and not at all
/// when the base segment has no deletes.
fn test_concurrent_merge_reuse_with_deletes_end_to_end(
    this: &mut Fixture<FloatCase>,
) -> Result<()> {
    this.similarity_function = Some(*RandomizedTest::random_from(
        &VECTOR_SIMILARITY_FUNCTION_VALUES,
    ));
    let base_size = LuceneTestCase::at_least(1200);
    // Delete under the merger's reuse threshold, so the base segment is still chosen as the
    // reuse base, but carrying deletes so repair runs.
    let delete_pct = TestUtil::next_int(&*random(), 1, DELETE_PCT_THRESHOLD - 1);
    concurrent_merge_reuse(this, base_size, base_size * delete_pct / 100)?;
    concurrent_merge_reuse(this, base_size, 0)
}

fn concurrent_merge_reuse(
    this: &mut Fixture<FloatCase>,
    base_size: i32,
    to_delete: i32,
) -> Result<()> {
    let m = 16;
    let beam_width = 100;
    let dim = 16;
    let field = "vec";
    let add_size = 300;
    let total = base_size + add_size;
    let vectors = MockVectorValues::from_values(create_random_float_vectors(total, dim));
    let merge_exec = new_fixed_thread_pool(2, "hnsw-merge-worker");
    let dir = LuceneTestCase::new_directory();
    let config = || {
        // 2 merge workers + always build a graph (tinySegmentsThreshold = 0)
        hnsw_config(Lucene99HnswVectorsFormat::with_merge_exec_and_threshold(
            m,
            beam_width,
            2,
            Some(Arc::new(merge_exec.clone()) as Arc<dyn Executor>),
            0,
        ))
    };
    // ingest with merging off, so the force-merge below sees exactly these two segments
    let iwc = config()?;
    iwc.set_merge_policy(Some(NoMergePolicy::instance()))?;
    let w = IndexWriter::new(dir.as_directory(), iwc)?;
    for i in 0..total {
        if i == base_size {
            w.flush()?; // segment 1 = the base graph
        }
        let mut doc = Document::new();
        doc.add(KnnFloatVectorField::new(
            field,
            &vectors.vector_value(i)?,
            this.sim(),
        )?);
        doc.add(StringField::new("id", i.to_string(), Store::NO)?);
        w.add_document(&doc)?;
    }
    w.flush()?; // segment 2, deletion-free
    for d in 0..to_delete {
        w.delete_documents_by_terms(vec![id_term(d)])?;
    }
    w.commit()?;
    w.close()?;

    let messages = Arc::new(Messages::default());
    let iwc = config()?;
    iwc.set_info_stream(Arc::clone(&messages) as Arc<dyn InfoStream>)?;
    let w = IndexWriter::new(dir.as_directory(), iwc)?;
    w.force_merge(1)?;
    w.close()?;
    let repaired = messages
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|message| message.contains("repaired reused graph"))
        .count();
    assert_equals_msg(
        Some("the concurrent reuse+repair path runs once, and only with deletes"),
        &usize::from(to_delete > 0),
        &repaired,
    );

    let reader = directory_reader::open(dir.as_directory())?;
    let live_count = reader.num_docs();
    assert_equals_msg(Some("live docs"), &(total - to_delete), &live_count);
    for ctx in Arc::clone(&reader).leaves()? {
        let vectors_reader = vector_reader(ctx.leaf_reader())?.expect("the leaf has vectors");
        let mut graph = vectors_reader
            .get_field_reader(field)
            .expect("a per-field reader")
            .as_hnsw_graph_provider()
            .expect("the reader provides graphs")
            .get_graph(field)?;
        assert_equals_msg(Some("graph size"), &live_count, &graph.size());
        for node in 0..graph.size() {
            graph.seek(0, node)?;
            Assert::assert_true_msg(
                &format!("node {node} has no level-0 neighbors after repair"),
                graph.next_neighbor()? != NO_MORE_DOCS,
            );
        }
    }

    let td = LuceneTestCase::new_searcher(Arc::clone(&reader))
        .search(FloatCase::knn_query(field, &random_vector(dim), 10)?, 10)?;
    assert_equals_msg(
        Some("KNN search should return k results"),
        &10,
        &td.score_docs.len(),
    );
    reader.close()?;
    merge_exec.shutdown_now();
    dir.close()
}

fn sorted_neighbors(graph: &OnHeapHnswGraph, level: i32, node: i32) -> Result<Vec<i32>> {
    let neighbors = graph.get_neighbors(level, node)?;
    let mut nodes: Vec<i32> = (0..neighbors.size()).map(|i| neighbors.node(i)).collect();
    nodes.sort_unstable();
    Ok(nodes)
}
