//! Port of `org.apache.lucene.util.hnsw.HnswConcurrentMergeBuilder`.

use std::sync::atomic::{AtomicI32, AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;

use crate::error::{LuceneError, Result};
use crate::index::merge_scheduler::now_ns;
use crate::internal::hppc::IntHashSet;
use crate::search::TaskExecutor;
use crate::util::{FixedBitSet, InfoStream};

use super::builder::{
    abort_check_already_set, check_params, AbortCheck, HnswBuilder, HnswGraphBuilder,
    HNSW_COMPONENT,
};
use super::initialized_builder::PrunedGraph;
use super::on_heap::OnHeapHnswGraph;
use super::scorer::RandomVectorScorerSupplier;
use super::HnswLock;

/// Number of vectors a worker handles sequentially in one batch.
///
/// Equivalent to `HnswConcurrentMergeBuilder.DEFAULT_BATCH_SIZE`.
const DEFAULT_BATCH_SIZE: i32 = 2048;

/// Number of disconnected nodes a repair worker claims at a time.
///
/// Equivalent to `HnswConcurrentMergeBuilder.REPAIR_BATCH_SIZE`.
const REPAIR_BATCH_SIZE: usize = 64;

/// The message of the exception `workers[0]` throws on an empty array.
const NO_WORKER_MESSAGE: &str = "Index 0 out of bounds for length 0";

/// A task handed to the [`TaskExecutor`], a `Callable<Void>` in Java.
type WorkerTask = Box<dyn FnOnce() -> Result<()> + Send + 'static>;

/// A graph builder that manages multiple workers; it only supports adding the whole
/// graph at once.
///
/// Equivalent to `org.apache.lucene.util.hnsw.HnswConcurrentMergeBuilder`.
/// [`build`](HnswBuilder::build) hands one task per worker to the
/// [`TaskExecutor`], exactly as Java's `taskExecutor.invokeAll(futures)` does;
/// each worker reserves batches of `batch_size` ordinals by atomically
/// advancing a shared counter and inserts them into the one shared graph, so
/// the workers finish at about the same time. As in Lucene, the workers share
/// the graph through one [`HnswLock`], created with the builder, and the
/// graph a concurrent merge produces depends on how the threads interleave.
/// When the reused graph had deletes, `build` first repairs its disconnected
/// nodes across the same workers and rebalances it on the calling thread.
///
/// # Divergence from Lucene 10.6.1
///
/// Java builds the `ConcurrentMergeWorker`s in the constructor, each from its
/// own `scorerSupplier.copy()`, and runs them later. A worker's scorer is not
/// required to be [`Send`], so a worker cannot be moved onto a pool thread;
/// the constructor takes the supplier copies, as Java does, and each task
/// builds its worker from its own copy on the thread that runs it. A worker is
/// used by exactly one `build`, so its state — a fresh level generator seeded
/// with `randSeed`, a fresh searcher, the shared graph and lock, the info
/// stream and the batch size this builder holds — is the state Java's worker
/// has when its `run` starts. The repair of a reused graph runs on workers of
/// its own, built the same way from further copies for each level: repairing
/// draws nothing from a worker's level generator, so the insertion workers
/// start in the same state as Java's. A scorer the supplier cannot create is
/// reported by `build` rather than by the constructor.
pub struct HnswConcurrentMergeBuilder {
    /// Runs the workers.
    ///
    /// Equivalent to `HnswConcurrentMergeBuilder.taskExecutor`.
    task_executor: Arc<TaskExecutor>,
    /// One scorer supplier per worker, each a `copy()` of the merge's supplier,
    /// consumed by the `build` that runs the workers.
    worker_suppliers: Vec<Box<dyn RandomVectorScorerSupplier>>,
    m: i32,
    beam_width: i32,
    /// The graph every worker inserts into.
    hnsw: Arc<OnHeapHnswGraph>,
    /// The striped locks every worker shares the graph through.
    ///
    /// Equivalent to `HnswConcurrentMergeBuilder.hnswLock`.
    hnsw_lock: Arc<HnswLock>,
    /// A common counter shared among all workers, tracking the next vector to add.
    work_progress: Arc<AtomicI32>,
    initialized_nodes: Option<Arc<FixedBitSet>>,
    batch_size: i32,
    num_worker: i32,
    /// `HnswGraphBuilder.randSeed` as the constructor read it, the seed
    /// Java hands each worker it constructs
    /// (`HnswConcurrentMergeBuilder.java:91-100`).
    rand_seed: u64,
    /// The deferred repair state, or `None` when the reused graph had no
    /// deletes or no graph was reused.
    ///
    /// Equivalent to `HnswConcurrentMergeBuilder.prunedGraph`.
    pruned_graph: Option<PrunedGraph>,
    /// The check every worker is given.
    abort_check: Option<AbortCheck>,
    /// Where this builder reports the merge as a whole.
    ///
    /// Equivalent to `HnswConcurrentMergeBuilder.infoStream`, which defaults
    /// to `InfoStream.getDefault()`; [`set_info_stream`](HnswBuilder::set_info_stream)
    /// also forwards it to the workers, as Java's does.
    info_stream: Arc<dyn InfoStream>,
    frozen: bool,
}

impl HnswConcurrentMergeBuilder {
    /// Creates a merge builder driving `num_worker` workers over `hnsw`, on
    /// `task_executor`.
    ///
    /// Equivalent to `HnswConcurrentMergeBuilder(TaskExecutor, int,
    /// RandomVectorScorerSupplier, int, int, OnHeapHnswGraph, BitSet)`.
    ///
    /// # Errors
    ///
    /// Returns Java's `NegativeArraySizeException` for a negative `num_worker`,
    /// an error if `m` or `beam_width` is not positive, which Java's worker
    /// constructors reject, or if copying the scorer supplier fails. As in
    /// Java, `0` workers are accepted here and
    /// [`build`](HnswBuilder::build) fails with
    /// `ArrayIndexOutOfBoundsException`.
    pub fn new(
        task_executor: Arc<TaskExecutor>,
        num_worker: i32,
        scorer_supplier: &dyn RandomVectorScorerSupplier,
        m: i32,
        beam_width: i32,
        hnsw: OnHeapHnswGraph,
        initialized_nodes: Option<FixedBitSet>,
    ) -> Result<Self> {
        Self::with_pruned_graph(
            task_executor,
            num_worker,
            scorer_supplier,
            m,
            beam_width,
            Arc::new(hnsw),
            initialized_nodes,
            None,
        )
    }

    /// Creates a builder that, when the pruned source graph had deletes,
    /// repairs its disconnected nodes across the workers and rebalances it
    /// before inserting the remaining vectors.
    ///
    /// Equivalent to the package-private `HnswConcurrentMergeBuilder`
    /// constructor that takes a `PrunedGraph`; `hnsw` is that pruned graph's
    /// [`graph`](PrunedGraph::graph) when there is one.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new).
    #[doc(hidden)]
    #[allow(clippy::too_many_arguments)]
    pub fn with_pruned_graph(
        task_executor: Arc<TaskExecutor>,
        num_worker: i32,
        scorer_supplier: &dyn RandomVectorScorerSupplier,
        m: i32,
        beam_width: i32,
        hnsw: Arc<OnHeapHnswGraph>,
        initialized_nodes: Option<FixedBitSet>,
        pruned_graph: Option<PrunedGraph>,
    ) -> Result<Self> {
        if num_worker < 0 {
            // `new ConcurrentMergeWorker[numWorker]`.
            return Err(LuceneError::unchecked(
                "java.lang.NegativeArraySizeException",
                num_worker.to_string(),
            ));
        }
        if num_worker > 0 {
            // Each worker's constructor checks them; without a worker nothing
            // does.
            check_params(m, beam_width)?;
        }
        let worker_suppliers = (0..num_worker)
            .map(|_| scorer_supplier.copy())
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            task_executor,
            worker_suppliers,
            m,
            beam_width,
            hnsw,
            // `hnswLock = new HnswLock()` (`HnswConcurrentMergeBuilder.java:88`).
            hnsw_lock: Arc::new(HnswLock::new()),
            work_progress: Arc::new(AtomicI32::new(0)),
            initialized_nodes: initialized_nodes.map(Arc::new),
            batch_size: DEFAULT_BATCH_SIZE,
            num_worker,
            rand_seed: HnswGraphBuilder::rand_seed(),
            pruned_graph,
            abort_check: None,
            info_stream: crate::util::default_info_stream(),
            frozen: false,
        })
    }

    /// Sets the batch size; test-only, as in Lucene.
    pub fn set_batch_size(&mut self, new_size: i32) {
        self.batch_size = new_size;
    }

    /// The striped locks the workers share the graph through.
    #[cfg(test)]
    pub(crate) fn hnsw_lock(&self) -> &Arc<HnswLock> {
        &self.hnsw_lock
    }

    /// Freezes the workers' builders.
    ///
    /// Equivalent to the private `HnswConcurrentMergeBuilder.finish()`
    /// (`HnswConcurrentMergeBuilder.java:243-245`), which calls
    /// `workers[0].finish()`. That only marks worker 0 frozen — Lucene 10.6.1
    /// has the component repair commented out of `HnswGraphBuilder.finish()` —
    /// and the workers here live only for the `build` that runs them, so there
    /// is no worker left to mark; `frozen` on this builder is the state that
    /// refuses further work.
    ///
    /// # Errors
    ///
    /// Java's `ArrayIndexOutOfBoundsException` when there is no worker.
    fn finish(&mut self) -> Result<()> {
        if self.num_worker == 0 {
            return Err(LuceneError::unchecked(
                "java.lang.ArrayIndexOutOfBoundsException",
                NO_WORKER_MESSAGE,
            ));
        }
        Ok(())
    }

    /// Everything a task needs to build the graph builder of one worker on the
    /// thread that runs it.
    fn worker_spec(&self, scorer_supplier: Box<dyn RandomVectorScorerSupplier>) -> WorkerSpec {
        WorkerSpec {
            scorer_supplier,
            m: self.m,
            beam_width: self.beam_width,
            rand_seed: self.rand_seed,
            hnsw: Arc::clone(&self.hnsw),
            hnsw_lock: Arc::clone(&self.hnsw_lock),
            info_stream: Arc::clone(&self.info_stream),
            abort_check: self.abort_check.clone(),
        }
    }

    /// Repairs and rebalances the reused graph, when it had deletes.
    ///
    /// Equivalent to the `prunedGraph != null` block of
    /// `HnswConcurrentMergeBuilder.build(int)`.
    fn repair_pruned_graph(&mut self) -> Result<()> {
        let Some(mut pruned_graph) = self.pruned_graph.take() else {
            return Ok(());
        };
        let repair_start_ns = now_ns();
        let repaired_nodes = self.repair_disconnected_nodes(&pruned_graph)?;
        let rebalance_start_ns = now_ns();
        // Promoting a node grows its level array, which needs exclusive access
        // to the graph: this builder gives up its handle while the pruned
        // graph's builder rebalances, and takes the graph over afterwards.
        self.hnsw = Arc::new(OnHeapHnswGraph::new(self.m, 0));
        let rebalanced = pruned_graph.builder.rebalance_graph();
        self.hnsw = pruned_graph.builder.into_shared_graph();
        rebalanced?;
        let rebalance_end_ns = now_ns();
        if self.info_stream.is_enabled(HNSW_COMPONENT) {
            self.info_stream.message(
                HNSW_COMPONENT,
                &format!(
                    "repaired reused graph: {repaired_nodes} nodes in {:.2} ms with {} workers, \
                     {:.2} ms rebalance",
                    (rebalance_start_ns - repair_start_ns) as f64 / 1_000_000.0,
                    self.num_worker,
                    (rebalance_end_ns - rebalance_start_ns) as f64 / 1_000_000.0
                ),
            );
        }
        Ok(())
    }

    /// Repairs the pruned graph's disconnected nodes across the workers, one
    /// level at a time from the top down, and returns how many were repaired,
    /// counting a node once per level it was repaired on.
    ///
    /// Equivalent to the private
    /// `HnswConcurrentMergeBuilder.repairDisconnectedNodes()`.
    fn repair_disconnected_nodes(&self, pruned_graph: &PrunedGraph) -> Result<usize> {
        let mut repaired_nodes = 0;
        for level in (0..pruned_graph.num_levels()).rev() {
            let Some(disconnected_nodes) = &pruned_graph.disconnected_nodes_by_level[level] else {
                continue;
            };
            let total = disconnected_nodes.len();
            repaired_nodes += total;
            // Use at most one task per worker and no more tasks than repair
            // batches; each task dynamically claims batches below.
            let task_count = total.div_ceil(REPAIR_BATCH_SIZE);
            let repair_progress = Arc::new(AtomicUsize::new(0));
            let tasks = self
                .worker_suppliers
                .iter()
                .take(task_count)
                .map(|scorer_supplier| {
                    let worker = self.worker_spec(scorer_supplier.copy()?);
                    let disconnected_nodes = Arc::clone(disconnected_nodes);
                    let repair_progress = Arc::clone(&repair_progress);
                    Ok(Box::new(move || {
                        let mut builder = worker.builder()?;
                        loop {
                            // Only the atomicity of the increment matters: the
                            // counter hands out disjoint ranges and orders
                            // nothing else.
                            let from =
                                repair_progress.fetch_add(REPAIR_BATCH_SIZE, Ordering::Relaxed);
                            if from >= total {
                                return Ok(());
                            }
                            let to = total.min(from + REPAIR_BATCH_SIZE);
                            builder.fix_disconnected_nodes(
                                &disconnected_nodes[from..to],
                                level as i32,
                            )?;
                        }
                    }) as WorkerTask)
                })
                .collect::<Result<Vec<_>>>()?;
            // Finish every repair task at this level before repairing the next
            // lower level, because `add_connections` descends through the
            // already-repaired upper levels.
            self.task_executor.invoke_all(tasks)?;
        }
        Ok(repaired_nodes)
    }
}

/// What the constructor of one `ConcurrentMergeWorker` takes, moved into the
/// task that runs the worker (see the divergence of
/// [`HnswConcurrentMergeBuilder`]).
struct WorkerSpec {
    scorer_supplier: Box<dyn RandomVectorScorerSupplier>,
    m: i32,
    beam_width: i32,
    rand_seed: u64,
    hnsw: Arc<OnHeapHnswGraph>,
    hnsw_lock: Arc<HnswLock>,
    info_stream: Arc<dyn InfoStream>,
    abort_check: Option<AbortCheck>,
}

impl WorkerSpec {
    /// Builds the worker's graph builder over the shared graph and lock.
    fn builder(self) -> Result<HnswGraphBuilder> {
        let mut builder = HnswGraphBuilder::with_shared_graph(
            self.scorer_supplier.scorer()?,
            self.m,
            self.beam_width,
            self.rand_seed,
            self.hnsw,
            Some(self.hnsw_lock),
        )?;
        builder.set_info_stream(self.info_stream);
        if let Some(abort_check) = self.abort_check {
            builder.set_abort_check(abort_check)?;
        }
        Ok(builder)
    }
}

/// One worker of a concurrent merge.
///
/// Equivalent to the private
/// `HnswConcurrentMergeBuilder.ConcurrentMergeWorker`, which extends
/// `HnswGraphBuilder`; this port holds one instead, because Rust has no
/// implementation inheritance. Its `addGraphNode` override, which skips a node
/// the initializer graph already placed, is the `skip` argument of
/// [`HnswGraphBuilder::add_vectors_skipping`], so progress is still reported on
/// the inherited `addVectors` path.
struct ConcurrentMergeWorker {
    builder: HnswGraphBuilder,
    /// A common counter shared among all workers, tracking the next vector to add.
    work_progress: Arc<AtomicI32>,
    initialized_nodes: Option<Arc<FixedBitSet>>,
    batch_size: i32,
}

impl ConcurrentMergeWorker {
    /// Reserves batches of work and adds their nodes until none is left.
    ///
    /// Equivalent to `ConcurrentMergeWorker.run(int)`.
    fn run(&mut self, max_ord: i32) -> Result<()> {
        let mut start = self.get_start_pos(max_ord);
        while start != -1 {
            let end = max_ord.min(start + self.batch_size);
            self.builder
                .add_vectors_skipping(start, end, self.initialized_nodes.as_deref())?;
            start = self.get_start_pos(max_ord);
        }
        Ok(())
    }

    /// Reserves a batch of work by atomically advancing the shared counter.
    ///
    /// Equivalent to `ConcurrentMergeWorker.getStartPos`.
    fn get_start_pos(&self, max_ord: i32) -> i32 {
        // Only the atomicity of the increment matters: the counter hands out
        // disjoint ranges and orders nothing else.
        let start = self
            .work_progress
            .fetch_add(self.batch_size, Ordering::Relaxed);
        if start < max_ord {
            start
        } else {
            -1
        }
    }
}

impl HnswBuilder for HnswConcurrentMergeBuilder {
    fn build(&mut self, max_ord: i32) -> Result<&OnHeapHnswGraph> {
        if self.frozen {
            return Err(LuceneError::illegal_state(
                "graph has already been built".to_string(),
            ));
        }
        let merge_start_time_ns = now_ns();
        if self.info_stream.is_enabled(HNSW_COMPONENT) {
            self.info_stream.message(
                HNSW_COMPONENT,
                &format!(
                    "build graph from {max_ord} vectors, with {} workers",
                    self.num_worker
                ),
            );
        }
        let cumulative_work_time_ns = Arc::new(AtomicI64::new(0));
        self.repair_pruned_graph()?;
        let tasks: Vec<WorkerTask> = std::mem::take(&mut self.worker_suppliers)
            .into_iter()
            .map(|scorer_supplier| {
                let worker = self.worker_spec(scorer_supplier);
                let work_progress = Arc::clone(&self.work_progress);
                let initialized_nodes = self.initialized_nodes.clone();
                let cumulative_work_time_ns = Arc::clone(&cumulative_work_time_ns);
                let batch_size = self.batch_size;
                Box::new(move || {
                    let mut builder = worker.builder()?;
                    builder.set_merge_start_time_ns(merge_start_time_ns);
                    builder.set_cumulative_work_time_ns(Some(cumulative_work_time_ns));
                    ConcurrentMergeWorker {
                        builder,
                        work_progress,
                        initialized_nodes,
                        batch_size,
                    }
                    .run(max_ord)
                }) as WorkerTask
            })
            .collect();
        self.task_executor.invoke_all(tasks)?;
        if self.info_stream.is_enabled(HNSW_COMPONENT) {
            let wall_clock_ms = (now_ns() - merge_start_time_ns) as f64 / 1_000_000.0;
            let total_worker_ms =
                cumulative_work_time_ns.load(Ordering::Relaxed) as f64 / 1_000_000.0;
            let effective_concurrency = if wall_clock_ms > 0.0 {
                total_worker_ms / wall_clock_ms
            } else {
                0.0
            };
            self.info_stream.message(
                HNSW_COMPONENT,
                &format!(
                    "merge completed: {max_ord} vectors, {wall_clock_ms:.2} ms wall clock, \
                     {total_worker_ms:.2} ms cumulative worker time, \
                     {effective_concurrency:.2}x effective concurrency"
                ),
            );
        }
        self.get_completed_graph()
    }

    fn add_graph_node(&mut self, _node: i32) -> Result<()> {
        Err(LuceneError::unsupported_operation(
            "This builder is for merge only".to_string(),
        ))
    }

    fn add_graph_node_with_eps(&mut self, _node: i32, _eps: &IntHashSet) -> Result<()> {
        Err(LuceneError::unsupported_operation(
            "This builder is for merge only".to_string(),
        ))
    }

    /// Equivalent to `HnswConcurrentMergeBuilder.getGraph()`, which returns
    /// `workers[0].getGraph()`.
    ///
    /// # Panics
    ///
    /// With Java's `ArrayIndexOutOfBoundsException` when there is no worker.
    fn get_graph(&self) -> &OnHeapHnswGraph {
        if self.num_worker == 0 {
            crate::store::java_nio_file::throw_unchecked(
                "java.lang.ArrayIndexOutOfBoundsException",
                Some(NO_WORKER_MESSAGE),
            );
        }
        &self.hnsw
    }

    /// Equivalent to `HnswConcurrentMergeBuilder.setInfoStream`, which also
    /// forwards the stream to every worker: each worker is handed this
    /// builder's stream when its task builds it.
    fn set_info_stream(&mut self, info_stream: Arc<dyn InfoStream>) {
        self.info_stream = info_stream;
    }

    /// Equivalent to `HnswConcurrentMergeBuilder.setAbortCheck`, which forwards
    /// the check to every worker: each worker is handed it when its task builds
    /// it, and a second check is refused here as Java's workers refuse it —
    /// when there is a worker to refuse it.
    fn set_abort_check(&mut self, abort_check: AbortCheck) -> Result<()> {
        if self.num_worker > 0 && self.abort_check.is_some() {
            return Err(abort_check_already_set());
        }
        self.abort_check = Some(abort_check);
        Ok(())
    }

    fn get_completed_graph(&mut self) -> Result<&OnHeapHnswGraph> {
        if !self.frozen {
            // Should already have been done in build(), but just in case.
            self.finish()?;
            self.frozen = true;
        }
        Ok(&self.hnsw)
    }

    fn into_completed_graph(mut self: Box<Self>) -> Result<OnHeapHnswGraph> {
        self.get_completed_graph()?;
        Ok(Arc::try_unwrap(self.hnsw).unwrap_or_else(|_| {
            panic!("INVARIANT: the merge workers have released the graph once it is complete")
        }))
    }
}
