//! Port of `org.apache.lucene.util.hnsw.InitializedHnswGraphBuilder`.

use std::sync::Arc;

use crate::error::Result;
use crate::internal::hppc::IntHashSet;
use crate::search::NO_MORE_DOCS;
use crate::util::{java_math, FixedBitSet};

use super::builder::{AbortCheck, HnswBuilder, HnswGraphBuilder, SplittableRandom};
use super::on_heap::OnHeapHnswGraph;
use super::scorer::RandomVectorScorerSupplier;
use super::HnswGraph;

/// The threshold factor for deciding whether a node is disconnected.
///
/// Equivalent to `InitializedHnswGraphBuilder.DISCONNECTED_NODE_FACTOR`. A node is
/// considered disconnected if its new neighbour count is less than
/// `old neighbour count * DISCONNECTED_NODE_FACTOR`.
const DISCONNECTED_NODE_FACTOR: f64 = 0.85;

/// The cumulative disconnection threshold.
///
/// Equivalent to `InitializedHnswGraphBuilder.CUMULATIVE_DEGREE_FLOOR_FACTOR`. A
/// node that lost neighbours is disconnected when its out-degree falls below
/// this fraction of the level's connection budget (`M` on upper levels, `2*M` at
/// level 0). Because the budget is fixed, the check holds a node to the same
/// target on every merge, so it catches out-degree that drifts down gradually
/// across many merges rather than in a single one.
const CUMULATIVE_DEGREE_FLOOR_FACTOR: f64 = 0.5;

/// A graph builder initialized with the structure of an existing [`HnswGraph`].
///
/// Equivalent to `org.apache.lucene.util.hnsw.InitializedHnswGraphBuilder`. This is
/// useful for merging HNSW graphs from multiple segments. The builder copies the
/// graph structure with ordinal remapping, repairs nodes that lost a portion of
/// their neighbours to deletions, rebalances the level hierarchy, and then allows
/// incremental addition of new nodes while preserving the initialized ones.
///
/// # Divergence from Lucene 10.6.1
///
/// Java derives this class from `HnswGraphBuilder`; this port holds one instead,
/// because Rust has no implementation inheritance.
pub struct InitializedHnswGraphBuilder {
    inner: HnswGraphBuilder,
    /// Tracks which nodes have already been initialized from the source graph.
    initialized_nodes: Option<FixedBitSet>,
    /// Maps each level to the node ordinals present at that level.
    level_to_nodes: Vec<Vec<i32>>,
    /// Tracks whether the source graph had deletions.
    has_deletes: bool,
    /// Seed for the random promotions in [`Self::rebalance_graph`].
    seed: u64,
}

/// A pruned graph and the state needed to repair and rebalance it.
///
/// Equivalent to `InitializedHnswGraphBuilder.PrunedGraph`, what
/// [`InitializedHnswGraphBuilder::prune_graph`] produces. Repair and rebalance
/// are deferred so a caller can parallelize the repair phase; the builder is
/// retained because the serial rebalance runs on it.
#[doc(hidden)]
pub struct PrunedGraph {
    pub(crate) builder: InitializedHnswGraphBuilder,
    /// The nodes to repair by level, shared with the repair tasks; `None`
    /// means no node needs repair at that level.
    pub disconnected_nodes_by_level: Vec<Option<Arc<Vec<i32>>>>,
    /// Equivalent to `PrunedGraph.hasDeletes()`.
    pub has_deletes: bool,
}

impl PrunedGraph {
    /// The pruned graph, shared with the builder that keeps it.
    ///
    /// Equivalent to `PrunedGraph.graph()`.
    pub fn graph(&self) -> Arc<OnHeapHnswGraph> {
        Arc::clone(&self.builder.inner.hnsw)
    }

    /// Equivalent to `PrunedGraph.numLevels()`.
    pub(crate) fn num_levels(&self) -> usize {
        self.disconnected_nodes_by_level.len()
    }
}

impl InitializedHnswGraphBuilder {
    /// Creates a builder initialized with the structure of `initializer_graph`.
    ///
    /// `new_ord_map` maps old ordinals in the initializer graph to new ordinals in
    /// the merged graph; `-1` marks a deleted document that should be skipped.
    ///
    /// # Errors
    ///
    /// Returns an error if reading the initializer graph or scoring fails.
    pub fn from_graph(
        scorer_supplier: &dyn RandomVectorScorerSupplier,
        beam_width: i32,
        seed: u64,
        initializer_graph: &mut dyn HnswGraph,
        new_ord_map: &[i32],
        initialized_nodes: Option<FixedBitSet>,
        total_number_of_vectors: i32,
    ) -> Result<Self> {
        Self::from_graph_with_abort_check(
            scorer_supplier,
            beam_width,
            seed,
            initializer_graph,
            new_ord_map,
            initialized_nodes,
            total_number_of_vectors,
            None,
        )
    }

    /// Same as [`from_graph`](Self::from_graph), with a check polled while
    /// copying, repairing and rebalancing the initializer graph and before each
    /// node insertion.
    ///
    /// Equivalent to the `InitializedHnswGraphBuilder.fromGraph` overload that
    /// takes an `IORunnable abortCheck`.
    ///
    /// # Errors
    ///
    /// Returns an error if the abort check, reading the initializer graph or
    /// scoring fails.
    #[allow(clippy::too_many_arguments)]
    pub fn from_graph_with_abort_check(
        scorer_supplier: &dyn RandomVectorScorerSupplier,
        beam_width: i32,
        seed: u64,
        initializer_graph: &mut dyn HnswGraph,
        new_ord_map: &[i32],
        initialized_nodes: Option<FixedBitSet>,
        total_number_of_vectors: i32,
        abort_check: Option<AbortCheck>,
    ) -> Result<Self> {
        let mut builder = Self::new(
            scorer_supplier,
            beam_width,
            seed,
            initializer_graph,
            initialized_nodes,
            total_number_of_vectors,
            abort_check,
        )?;
        builder.initialize_from_graph(initializer_graph, new_ord_map)?;
        Ok(builder)
    }

    /// Creates the builder over an empty graph shaped after
    /// `initializer_graph`, with the abort check already installed.
    ///
    /// Equivalent to the private `InitializedHnswGraphBuilder` constructor and
    /// the `setAbortCheck` its callers follow it with.
    fn new(
        scorer_supplier: &dyn RandomVectorScorerSupplier,
        beam_width: i32,
        seed: u64,
        initializer_graph: &dyn HnswGraph,
        initialized_nodes: Option<FixedBitSet>,
        total_number_of_vectors: i32,
        abort_check: Option<AbortCheck>,
    ) -> Result<Self> {
        let graph = OnHeapHnswGraph::new(initializer_graph.max_conn(), total_number_of_vectors);
        let m = HnswGraph::max_conn(&graph);
        let mut inner =
            HnswGraphBuilder::with_graph(scorer_supplier.scorer()?, m, beam_width, seed, graph)?;
        if let Some(abort_check) = abort_check {
            inner.set_abort_check(abort_check)?;
        }
        Ok(Self {
            inner,
            initialized_nodes,
            level_to_nodes: Vec::new(),
            has_deletes: false,
            seed,
        })
    }

    /// Builds a fully initialized on-heap graph without tracking initialized nodes.
    ///
    /// Equivalent to `InitializedHnswGraphBuilder.initGraph`.
    ///
    /// # Errors
    ///
    /// Returns an error if reading the initializer graph or scoring fails.
    pub fn init_graph(
        initializer_graph: &mut dyn HnswGraph,
        new_ord_map: &[i32],
        total_number_of_vectors: i32,
        beam_width: i32,
        scorer_supplier: &dyn RandomVectorScorerSupplier,
    ) -> Result<OnHeapHnswGraph> {
        Self::init_graph_with_abort_check(
            initializer_graph,
            new_ord_map,
            total_number_of_vectors,
            beam_width,
            scorer_supplier,
            None,
        )
    }

    /// Same as [`init_graph`](Self::init_graph), with a check polled while
    /// copying, repairing and rebalancing the initializer graph.
    ///
    /// Equivalent to the `InitializedHnswGraphBuilder.initGraph` overload that
    /// takes an `IORunnable abortCheck`.
    ///
    /// # Errors
    ///
    /// Returns an error if the abort check, reading the initializer graph or
    /// scoring fails.
    pub fn init_graph_with_abort_check(
        initializer_graph: &mut dyn HnswGraph,
        new_ord_map: &[i32],
        total_number_of_vectors: i32,
        beam_width: i32,
        scorer_supplier: &dyn RandomVectorScorerSupplier,
        abort_check: Option<AbortCheck>,
    ) -> Result<OnHeapHnswGraph> {
        let builder = Self::from_graph_with_abort_check(
            scorer_supplier,
            beam_width,
            HnswGraphBuilder::rand_seed(),
            initializer_graph,
            new_ord_map,
            None,
            total_number_of_vectors,
            abort_check,
        )?;
        builder.inner.into_graph()
    }

    /// Hands back the graph and drops the builder.
    pub(crate) fn into_shared_graph(self) -> Arc<OnHeapHnswGraph> {
        self.inner.hnsw
    }

    /// Prunes deleted nodes and edges from `initializer_graph` without
    /// repairing or rebalancing it, and returns the pruned graph plus the state
    /// a caller needs to run those phases itself.
    ///
    /// Equivalent to `InitializedHnswGraphBuilder.pruneGraph`.
    ///
    /// # Errors
    ///
    /// Returns an error if the abort check, reading the initializer graph or
    /// scoring fails.
    #[doc(hidden)]
    pub fn prune_graph(
        scorer_supplier: &dyn RandomVectorScorerSupplier,
        beam_width: i32,
        initializer_graph: &mut dyn HnswGraph,
        new_ord_map: &[i32],
        total_number_of_vectors: i32,
        abort_check: Option<AbortCheck>,
    ) -> Result<PrunedGraph> {
        let mut builder = Self::new(
            scorer_supplier,
            beam_width,
            HnswGraphBuilder::rand_seed(),
            initializer_graph,
            None,
            total_number_of_vectors,
            abort_check,
        )?;
        let disconnected_nodes_by_level =
            builder.copy_and_prune_graph_structure(initializer_graph, new_ord_map)?;
        let has_deletes = builder.has_deletes;
        Ok(PrunedGraph {
            builder,
            disconnected_nodes_by_level: disconnected_nodes_by_level
                .into_iter()
                .map(|nodes| nodes.map(Arc::new))
                .collect(),
            has_deletes,
        })
    }

    fn initialize_from_graph(
        &mut self,
        initializer_graph: &mut dyn HnswGraph,
        new_ord_map: &[i32],
    ) -> Result<()> {
        self.has_deletes = false;
        // Phase 1: copy the structure and identify nodes that lost too many
        // neighbours.
        let disconnected_nodes_by_level =
            self.copy_and_prune_graph_structure(initializer_graph, new_ord_map)?;

        // Repair the graph if it has deletes.
        if self.has_deletes {
            // Phase 2: repair nodes with insufficient connections.
            self.repair_disconnected_nodes(&disconnected_nodes_by_level)?;

            // Phase 3: rebalance the graph to maintain a proper level distribution.
            self.rebalance_graph()?;
        }
        Ok(())
    }

    /// Copies the surviving graph structure while pruning deleted nodes and
    /// edges and applying the ordinal remapping, and returns the nodes to
    /// repair by level; `None` means no node needs repair at that level.
    ///
    /// Equivalent to
    /// `InitializedHnswGraphBuilder.copyAndPruneGraphStructure(HnswGraph, int[])`.
    /// A node that loses neighbours is flagged when it crosses one of the two
    /// thresholds, [`DISCONNECTED_NODE_FACTOR`] and
    /// [`CUMULATIVE_DEGREE_FLOOR_FACTOR`].
    fn copy_and_prune_graph_structure(
        &mut self,
        initializer_graph: &mut dyn HnswGraph,
        new_ord_map: &[i32],
    ) -> Result<Vec<Option<Vec<i32>>>> {
        let num_levels = initializer_graph.num_levels()?;
        self.level_to_nodes = vec![Vec::new(); num_levels.max(0) as usize];
        let mut disconnected_nodes_by_level: Vec<Option<Vec<i32>>> =
            vec![None; num_levels.max(0) as usize];

        for level in (0..num_levels).rev() {
            let mut disconnected_nodes: Option<Vec<i32>> = None;
            let mut it = initializer_graph.get_nodes_on_level(level)?;

            while it.has_next() {
                self.inner.maybe_abort()?;
                let old_ord = it.next_int();
                let new_ord = new_ord_map[old_ord as usize];

                // Skip deleted documents (mapped to -1).
                if new_ord == -1 {
                    self.has_deletes = true;
                    continue;
                }

                self.inner.add_node_to_graph(level, new_ord)?;
                self.level_to_nodes[level as usize].push(new_ord);
                self.inner.hnsw.try_set_new_entry_node(new_ord, level);
                self.inner.scorer.set_scoring_ordinal(new_ord)?;

                // Copy neighbours.
                let new_neighbors = self.inner.hnsw.get_neighbors(level, new_ord)?;
                initializer_graph.seek(level, old_ord)?;
                let mut old_neighbour_count = 0i32;
                loop {
                    let old_neighbor = initializer_graph.next_neighbor()?;
                    if old_neighbor == NO_MORE_DOCS {
                        break;
                    }
                    old_neighbour_count += 1;
                    let new_neighbor = new_ord_map[old_neighbor as usize];

                    // Only add neighbours that weren't deleted.
                    if new_neighbor != -1 {
                        new_neighbors.add_out_of_order(new_neighbor, f32::NAN)?;
                    }
                }

                // Flag a node that lost neighbours and crossed either
                // disconnection threshold.
                let kept = new_neighbors.size();
                // M on upper levels, 2*M on level 0.
                let max_conn_on_level = new_neighbors.max_size() - 1;
                if f64::from(kept) < f64::from(old_neighbour_count) * DISCONNECTED_NODE_FACTOR
                    || (kept < old_neighbour_count
                        && f64::from(kept)
                            < f64::from(max_conn_on_level) * CUMULATIVE_DEGREE_FLOOR_FACTOR)
                {
                    disconnected_nodes.get_or_insert_default().push(new_ord);
                }
            }
            disconnected_nodes_by_level[level as usize] = disconnected_nodes;
        }
        Ok(disconnected_nodes_by_level)
    }

    /// Repairs the disconnected nodes of every level, from the top down.
    ///
    /// Equivalent to `InitializedHnswGraphBuilder.repairDisconnectedNodes`.
    fn repair_disconnected_nodes(
        &mut self,
        disconnected_nodes_by_level: &[Option<Vec<i32>>],
    ) -> Result<()> {
        for (level, nodes) in disconnected_nodes_by_level.iter().enumerate().rev() {
            if let Some(nodes) = nodes {
                self.inner.fix_disconnected_nodes(nodes, level as i32)?;
            }
        }
        Ok(())
    }

    /// Rebalances the graph hierarchy by promoting nodes to higher levels, to
    /// maintain the expected exponential decay in level sizes.
    ///
    /// Equivalent to `InitializedHnswGraphBuilder.rebalanceGraph()`: a level
    /// holding fewer than `totalNodes * (1/M)^level` nodes takes nodes of the
    /// level below, each with probability `1/M`, until it holds that many. The
    /// draws come from a generator seeded with the builder's seed.
    ///
    /// # Errors
    ///
    /// Returns an error if the abort check, scoring or reading the graph fails.
    pub(crate) fn rebalance_graph(&mut self) -> Result<()> {
        let mut random = SplittableRandom::new(self.seed);
        let size = self.inner.hnsw.size();
        let inv_max_conn = 1.0 / f64::from(self.inner.m);

        // Process each level starting from level 1 (level 0 always holds all nodes).
        let mut level = 1i32;
        loop {
            // Expected number of nodes at this level.
            let max_nodes_at_level =
                (f64::from(size) * java_math::pow(inv_max_conn, f64::from(level))) as i32;
            if max_nodes_at_level <= 0 {
                break;
            }

            let mut current_nodes_at_level = 0i32;

            if level as usize >= self.level_to_nodes.len() {
                self.level_to_nodes.resize(level as usize + 1, Vec::new());
            } else {
                current_nodes_at_level = self.level_to_nodes[level as usize].len() as i32;
            }

            if current_nodes_at_level >= max_nodes_at_level {
                level += 1;
                continue;
            }

            // Randomly promote nodes from the level below.
            let below: Vec<i32> = self.level_to_nodes[level as usize - 1].clone();
            for node in below {
                if current_nodes_at_level >= max_nodes_at_level {
                    break;
                }
                // Promote with probability 1/M, matching HNSW's level distribution.
                if random.next_f64() < inv_max_conn
                    && !self.inner.hnsw.node_exists_at_level(level, node)
                {
                    self.inner.maybe_abort()?;
                    self.inner.scorer.set_scoring_ordinal(node)?;
                    self.inner.add_node_to_graph(level, node)?;

                    if current_nodes_at_level == 0 {
                        let num_levels = self.inner.hnsw.num_levels()?;
                        self.inner
                            .hnsw
                            .try_promote_new_entry_node(node, level, num_levels - 1);
                    } else {
                        self.inner.add_connections(node, level)?;
                    }

                    self.level_to_nodes[level as usize].push(node);
                    current_nodes_at_level += 1;
                }
            }
            level += 1;
        }
        Ok(())
    }
}

impl HnswBuilder for InitializedHnswGraphBuilder {
    fn set_info_stream(&mut self, info_stream: std::sync::Arc<dyn crate::util::InfoStream>) {
        self.inner.set_info_stream(info_stream);
    }

    /// Equivalent to the inherited `HnswGraphBuilder.setAbortCheck(IORunnable)`.
    fn set_abort_check(&mut self, abort_check: AbortCheck) -> Result<()> {
        self.inner.set_abort_check(abort_check)
    }

    /// Equivalent to the inherited `HnswGraphBuilder.build(int)`, whose
    /// `addVectors` loop calls this class's `addGraphNode(int)` override and
    /// so skips the initialized nodes.
    fn build(&mut self, max_ord: i32) -> Result<&OnHeapHnswGraph> {
        self.inner
            .build_skipping(max_ord, self.initialized_nodes.as_ref())
    }

    /// Equivalent to `InitializedHnswGraphBuilder.addGraphNode(int)`
    /// (`InitializedHnswGraphBuilder.java:486-492`): a node the initializer
    /// graph already placed is not added again. Java dereferences
    /// `initializedNodes` unconditionally; the builder `initGraph` creates has
    /// none and never adds a node, and here an absent set skips nothing.
    fn add_graph_node(&mut self, node: i32) -> Result<()> {
        if let Some(initialized) = &self.initialized_nodes {
            if initialized.get(node as usize) {
                return Ok(());
            }
        }
        self.inner.add_graph_node(node)
    }

    /// Equivalent to the inherited `HnswGraphBuilder.addGraphNode(int,
    /// IntHashSet)`, which Java's class does not override: it adds the node
    /// whether or not it was initialized.
    fn add_graph_node_with_eps(&mut self, node: i32, eps: &IntHashSet) -> Result<()> {
        self.inner.add_graph_node_with_eps(node, eps)
    }

    fn get_graph(&self) -> &OnHeapHnswGraph {
        self.inner.get_graph()
    }

    fn get_completed_graph(&mut self) -> Result<&OnHeapHnswGraph> {
        self.inner.get_completed_graph()
    }

    fn into_completed_graph(mut self: Box<Self>) -> Result<OnHeapHnswGraph> {
        self.inner.get_completed_graph()?;
        self.inner.into_graph()
    }
}
