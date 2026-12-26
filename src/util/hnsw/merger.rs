//! Graph merging, ported from `org.apache.lucene.util.hnsw.HnswGraphMerger` and
//! `org.apache.lucene.util.hnsw.ConcurrentHnswMerger`.

#![deny(unsafe_code)]

use std::collections::HashMap;
use std::sync::Arc;

use crate::codecs::knn_vectors::KnnVectorsReader;
use crate::error::{LuceneError, Result};
use crate::index::field_infos::FieldInfo;
use crate::index::merge::DocMap;
use crate::index::vector_values::KnnVectorValues;
use crate::index::VectorEncoding;
use crate::search::{TaskExecutor, NO_MORE_DOCS};
use crate::util::{Bits, FixedBitSet, InfoStream};

use super::builder::{AbortCheck, HnswBuilder, DEFAULT_RAND_SEED};
use super::concurrent_merge_builder::HnswConcurrentMergeBuilder;
use super::incremental_merger::IncrementalHnswGraphMerger;
use super::initialized_builder::{InitializedHnswGraphBuilder, PrunedGraph};
use super::on_heap::OnHeapHnswGraph;
use super::scorer::RandomVectorScorerSupplier;

/// Abstraction of merging multiple graphs into one on-heap graph.
///
/// Equivalent to `org.apache.lucene.util.hnsw.HnswGraphMerger`.
pub trait HnswGraphMerger {
    /// Adds a reader to the graph merger, recording its state.
    ///
    /// # Errors
    ///
    /// Returns an error if reading from the merge state fails.
    fn add_reader(
        &mut self,
        reader: Arc<dyn KnnVectorsReader>,
        doc_map: Arc<DocMap>,
        live_docs: Option<&dyn Bits>,
    ) -> Result<()>;

    /// Merges the added readers and produces the on-heap graph.
    ///
    /// `merged_vector_values` is the view of the vectors in the merged segment,
    /// `info_stream` receives the builder's progress messages (Java's
    /// `HnswBuilder.setInfoStream`) and `max_ord` is the number of vectors that
    /// will be added to the graph.
    ///
    /// # Errors
    ///
    /// Returns an error if the merge fails.
    fn merge(
        &mut self,
        merged_vector_values: &dyn KnnVectorValues,
        info_stream: Arc<dyn InfoStream>,
        max_ord: i32,
    ) -> Result<OnHeapHnswGraph>;
}

/// Merges graphs by handing the work to [`HnswConcurrentMergeBuilder`].
///
/// Equivalent to `org.apache.lucene.util.hnsw.ConcurrentHnswMerger`, which extends
/// `IncrementalHnswGraphMerger`; this port holds one instead, because Rust has no
/// implementation inheritance. The builder runs its workers on the merger's
/// [`TaskExecutor`].
pub struct ConcurrentHnswMerger {
    inner: IncrementalHnswGraphMerger,
    /// Equivalent to `ConcurrentHnswMerger.taskExecutor`.
    task_executor: Arc<TaskExecutor>,
    num_worker: i32,
}

impl ConcurrentHnswMerger {
    /// The base graph reader chosen so far, a field Java inherits from
    /// `IncrementalHnswGraphMerger`.
    #[doc(hidden)]
    pub fn largest_graph_reader(&self) -> Option<&super::GraphReader> {
        self.inner.largest_graph_reader.as_ref()
    }

    /// Creates a merger driving `num_worker` merge workers on `task_executor`.
    ///
    /// Equivalent to `ConcurrentHnswMerger(FieldInfo, RandomVectorScorerSupplier,
    /// int, int, TaskExecutor, int)`.
    pub fn new(
        field_info: FieldInfo,
        scorer_supplier: Arc<dyn RandomVectorScorerSupplier>,
        m: i32,
        beam_width: i32,
        task_executor: Arc<TaskExecutor>,
        num_worker: i32,
    ) -> Self {
        Self::with_abort_check(
            field_info,
            scorer_supplier,
            m,
            beam_width,
            task_executor,
            num_worker,
            None,
        )
    }

    /// Creates a merger driving `num_worker` merge workers on `task_executor`,
    /// with a check that may fail to abort the build when the surrounding merge
    /// has been aborted.
    ///
    /// Equivalent to the `ConcurrentHnswMerger` constructor that takes an
    /// `IORunnable abortCheck`.
    pub fn with_abort_check(
        field_info: FieldInfo,
        scorer_supplier: Arc<dyn RandomVectorScorerSupplier>,
        m: i32,
        beam_width: i32,
        task_executor: Arc<TaskExecutor>,
        num_worker: i32,
        abort_check: Option<AbortCheck>,
    ) -> Self {
        Self {
            inner: IncrementalHnswGraphMerger::with_abort_check(
                field_info,
                scorer_supplier,
                m,
                beam_width,
                abort_check,
            ),
            task_executor,
            num_worker,
        }
    }

    /// Builds the graph builder that produces the merged graph.
    ///
    /// Equivalent to `ConcurrentHnswMerger.createBuilder`.
    ///
    /// # Errors
    ///
    /// Returns an error if reading a source graph fails.
    pub fn create_builder(
        &mut self,
        merged_vector_values: &dyn KnnVectorValues,
        max_ord: i32,
    ) -> Result<Box<dyn HnswBuilder>> {
        let m = self.inner.m();
        let beam_width = self.inner.beam_width();
        let mut initialized_nodes: Option<FixedBitSet> = None;
        let mut pruned_graph: Option<PrunedGraph> = None;

        let graph = match self.inner.largest_graph_reader.clone() {
            None => Arc::new(OnHeapHnswGraph::new(m, max_ord)),
            Some(largest) => {
                // `((HnswGraphProvider) initReader).getGraph(fieldInfo.name)`.
                let mut initializer_graph = largest
                    .graph_provider()
                    .get_graph(&self.inner.field_info().name)?;
                if initializer_graph.size() == 0 {
                    Arc::new(OnHeapHnswGraph::new(m, max_ord))
                } else {
                    let mut nodes = FixedBitSet::new(max_ord.max(0) as usize);
                    let old_to_new_ordinal_map = Self::get_new_ord_mapping(
                        self.inner.field_info(),
                        largest.field_reader(),
                        largest.init_doc_map.as_ref(),
                        largest.graph_size,
                        merged_vector_values,
                        &mut nodes,
                    )?;
                    initialized_nodes = Some(nodes);
                    // The deletes' repair and rebalance are left to the builder,
                    // which repairs across its workers.
                    let result = InitializedHnswGraphBuilder::prune_graph(
                        self.inner.scorer_supplier().as_ref(),
                        beam_width,
                        initializer_graph.as_mut(),
                        &old_to_new_ordinal_map,
                        max_ord,
                        self.inner.abort_check().cloned(),
                    )?;
                    let graph = result.graph();
                    if result.has_deletes {
                        pruned_graph = Some(result);
                    }
                    graph
                }
            }
        };
        Ok(Box::new(HnswConcurrentMergeBuilder::with_pruned_graph(
            Arc::clone(&self.task_executor),
            self.num_worker,
            self.inner.scorer_supplier().as_ref(),
            m,
            beam_width,
            graph,
            initialized_nodes,
            pruned_graph,
        )?))
    }

    /// Creates a new mapping from old ordinals to new ordinals.
    ///
    /// Equivalent to `ConcurrentHnswMerger.getNewOrdMapping`.
    fn get_new_ord_mapping(
        field_info: &FieldInfo,
        init_reader: &dyn KnnVectorsReader,
        init_doc_map: &DocMap,
        init_graph_size: i32,
        merged_vector_values: &dyn KnnVectorValues,
        initialized_nodes: &mut FixedBitSet,
    ) -> Result<Vec<i32>> {
        // Java dereferences the answer without a `null` check.
        let values: Box<dyn KnnVectorValues> = match field_info.get_vector_encoding() {
            VectorEncoding::BYTE => init_reader
                .get_byte_vector_values(&field_info.name)?
                .map(|values| values as Box<dyn KnnVectorValues>),
            VectorEncoding::FLOAT32 => init_reader
                .get_float_vector_values(&field_info.name)?
                .map(|values| values as Box<dyn KnnVectorValues>),
        }
        .ok_or_else(|| {
            // `initReader.get{Byte,Float}VectorValues(fieldInfo.name).iterator()`
            // (`ConcurrentHnswMerger.java:141-145`).
            vector_values_iterator_npe(field_info.get_vector_encoding())
        })?;
        let mut initializer_iterator = values.iterator()?;

        let mut new_id_to_old_ordinal: HashMap<i32, i32> =
            HashMap::with_capacity(init_graph_size.max(0) as usize);
        let mut max_new_doc_id = -1i32;
        loop {
            let doc_id = initializer_iterator.next_doc()?;
            if doc_id == NO_MORE_DOCS {
                break;
            }
            let new_id = init_doc_map(doc_id);
            if new_id == -1 {
                continue;
            }
            max_new_doc_id = max_new_doc_id.max(new_id);
            debug_assert!(!new_id_to_old_ordinal.contains_key(&new_id));
            new_id_to_old_ordinal.insert(new_id, initializer_iterator.index());
        }

        if max_new_doc_id == -1 {
            return Ok(Vec::new());
        }
        let mut old_to_new_ordinal_map = vec![-1i32; init_graph_size.max(0) as usize];
        let mut merged_vector_iterator = merged_vector_values.iterator()?;
        loop {
            let new_doc_id = merged_vector_iterator.next_doc()?;
            if new_doc_id > max_new_doc_id {
                break;
            }
            let old_ord = new_id_to_old_ordinal
                .get(&new_doc_id)
                .copied()
                .unwrap_or(-1);
            if old_ord != -1 {
                let new_ord = merged_vector_iterator.index();
                initialized_nodes.set(new_ord as usize);
                old_to_new_ordinal_map[old_ord as usize] = new_ord;
            }
        }
        Ok(old_to_new_ordinal_map)
    }
}

impl HnswGraphMerger for ConcurrentHnswMerger {
    fn add_reader(
        &mut self,
        reader: Arc<dyn KnnVectorsReader>,
        doc_map: Arc<DocMap>,
        live_docs: Option<&dyn Bits>,
    ) -> Result<()> {
        self.inner.add_reader(reader, doc_map, live_docs)
    }

    fn merge(
        &mut self,
        merged_vector_values: &dyn KnnVectorValues,
        info_stream: Arc<dyn InfoStream>,
        max_ord: i32,
    ) -> Result<OnHeapHnswGraph> {
        let mut builder = self.create_builder(merged_vector_values, max_ord)?;
        builder.set_info_stream(info_stream);
        if let Some(abort_check) = self.inner.abort_check() {
            builder.set_abort_check(Arc::clone(abort_check))?;
        }
        builder.build(max_ord)?;
        builder.into_completed_graph()
    }
}

/// Keeps the default seed reachable from this module, as Lucene reaches
/// `HnswGraphBuilder.randSeed` from its mergers.
pub const RAND_SEED: u64 = DEFAULT_RAND_SEED;

/// The `NullPointerException` of `reader.get{Byte,Float}VectorValues(name).iterator()`
/// on a `KnnVectorsReader` that returns `null` for the field: the JDK's
/// helpful message for the dereference of that return value.
pub(crate) fn vector_values_iterator_npe(encoding: VectorEncoding) -> LuceneError {
    let (values, getter) = match encoding {
        VectorEncoding::BYTE => ("ByteVectorValues", "getByteVectorValues"),
        VectorEncoding::FLOAT32 => ("FloatVectorValues", "getFloatVectorValues"),
    };
    LuceneError::null_pointer_with_message(format!(
        "Cannot invoke \"org.apache.lucene.index.{values}.iterator()\" because the return \
         value of \"org.apache.lucene.codecs.KnnVectorsReader.{getter}(String)\" is null"
    ))
}
