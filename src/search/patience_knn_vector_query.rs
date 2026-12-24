//! Patience-based early-exit nearest-neighbour search, ported from
//! `org.apache.lucene.search.PatienceKnnVectorQuery`.

#![deny(unsafe_code)]

use std::any::Any;
use std::sync::{Arc, PoisonError, RwLock};

use crate::error::Result;
use crate::index::{FieldInfo, LeafReaderContext, QueryTimeout};
use crate::search::abstract_knn_vector_query::{
    knn_vector_query_rewrite, AbstractKnnVectorQuery, AbstractKnnVectorQueryImpl,
};
use crate::search::doc_id_set_iterator::{AcceptDocs, DocIdSetIterator};
use crate::search::hnsw_queue_saturation_collector::HnswQueueSaturationCollector;
use crate::search::index_searcher::IndexSearcher;
use crate::search::knn::knn_collector_manager::KnnCollectorManager;
use crate::search::knn::{KnnCollector, KnnSearchStrategy, TopDocs};
use crate::search::query::Query;
use crate::search::query_visitor::QueryVisitor;
use crate::search::seeded_knn_vector_query::SeededKnnVectorQuery;
use crate::search::vector_scorer::VectorScorer;

/// The default saturation threshold.
///
/// Equivalent to `PatienceKnnVectorQuery.DEFAULT_SATURATION_THRESHOLD`.
const DEFAULT_SATURATION_THRESHOLD: f64 = 0.995;

/// A kNN vector query that exits early when the HNSW queue saturates over a
/// saturation threshold for more than `patience` consecutive candidate visits.
///
/// Equivalent to `org.apache.lucene.search.PatienceKnnVectorQuery`.
///
/// See ["Patience in Proximity: A Simple Early Termination Strategy for HNSW
/// Graph Traversal in Approximate k-Nearest Neighbor
/// Search"](https://cs.uwaterloo.ca/~jimmylin/publications/Teofili_Lin_ECIR2025.pdf)
/// (Teofili and Lin), ECIR '25.
///
/// As in Java, [`rewrite`](Query::rewrite) replaces the wrapped query when it
/// is a seeded one, and equality, hash and `toString` see the replacement. A
/// clone is another handle onto the same query.
#[derive(Debug, Clone)]
pub struct PatienceKnnVectorQuery {
    base: AbstractKnnVectorQuery,
    patience: i32,
    saturation_threshold: f64,
    /// The `private AbstractKnnVectorQuery delegate` field, the only one that
    /// is not `final`: `rewrite` assigns it.
    delegate: Arc<RwLock<Arc<dyn AbstractKnnVectorQueryImpl>>>,
}

impl PatienceKnnVectorQuery {
    /// Wraps a kNN query with an explicit saturation threshold and patience.
    ///
    /// Equivalent to the package-private
    /// `PatienceKnnVectorQuery(AbstractKnnVectorQuery, String, int, Query, KnnSearchStrategy, double, int)`
    /// and to the three public constructors, which all read the wrapped query's
    /// own fields.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument)
    /// when the wrapped query's `k` is less than 1.
    pub fn new(
        knn_query: Arc<dyn AbstractKnnVectorQueryImpl>,
        saturation_threshold: f64,
        patience: i32,
    ) -> Result<Self> {
        let base = knn_query.knn_base().clone();
        Ok(Self {
            base: AbstractKnnVectorQuery::new(
                base.get_field(),
                base.get_k(),
                base.get_filter().cloned(),
                base.get_search_strategy().cloned(),
            )?,
            patience,
            saturation_threshold,
            delegate: Arc::new(RwLock::new(knn_query)),
        })
    }

    /// Wraps a kNN query with the default saturation threshold and patience.
    ///
    /// Equivalent to the `fromFloatQuery(KnnFloatVectorQuery)`,
    /// `fromByteQuery(KnnByteVectorQuery)` and
    /// `fromSeededQuery(SeededKnnVectorQuery)` factories, which differ only in
    /// the static type they accept.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new).
    pub fn from_query(knn_query: Arc<dyn AbstractKnnVectorQueryImpl>) -> Result<Self> {
        let patience = default_patience(knn_query.knn_base());
        Self::new(knn_query, DEFAULT_SATURATION_THRESHOLD, patience)
    }

    /// Wraps a float-vector kNN query with an explicit saturation threshold
    /// and patience.
    ///
    /// Equivalent to `PatienceKnnVectorQuery.fromFloatQuery(KnnFloatVectorQuery,
    /// double, int)`.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new).
    pub fn from_float_query(
        knn_query: Arc<dyn AbstractKnnVectorQueryImpl>,
        saturation_threshold: f64,
        patience: i32,
    ) -> Result<Self> {
        Self::new(knn_query, saturation_threshold, patience)
    }

    /// Wraps a byte-vector kNN query with an explicit saturation threshold and
    /// patience.
    ///
    /// Equivalent to `PatienceKnnVectorQuery.fromByteQuery(KnnByteVectorQuery,
    /// double, int)`.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new).
    pub fn from_byte_query(
        knn_query: Arc<dyn AbstractKnnVectorQueryImpl>,
        saturation_threshold: f64,
        patience: i32,
    ) -> Result<Self> {
        Self::new(knn_query, saturation_threshold, patience)
    }

    /// Wraps a seeded kNN query with an explicit saturation threshold and
    /// patience.
    ///
    /// Equivalent to
    /// `PatienceKnnVectorQuery.fromSeededQuery(SeededKnnVectorQuery, double,
    /// int)`.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new).
    pub fn from_seeded_query(
        knn_query: Arc<dyn AbstractKnnVectorQueryImpl>,
        saturation_threshold: f64,
        patience: i32,
    ) -> Result<Self> {
        Self::new(knn_query, saturation_threshold, patience)
    }

    /// Returns the wrapped kNN query, which [`rewrite`](Query::rewrite) may
    /// have replaced.
    pub fn delegate(&self) -> Arc<dyn AbstractKnnVectorQueryImpl> {
        Arc::clone(&self.delegate.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// Returns the patience parameter.
    pub fn patience(&self) -> i32 {
        self.patience
    }

    /// Returns the saturation threshold.
    pub fn saturation_threshold(&self) -> f64 {
        self.saturation_threshold
    }

    /// Returns the kNN vector field the search runs on.
    ///
    /// Equivalent to `PatienceKnnVectorQuery.getField()`, which delegates.
    pub fn get_field(&self) -> String {
        self.delegate().knn_base().get_field().to_string()
    }

    /// Returns the maximum number of results the search returns.
    ///
    /// Equivalent to `PatienceKnnVectorQuery.getK()`, which delegates.
    pub fn get_k(&self) -> i32 {
        self.delegate().knn_base().get_k()
    }

    /// Returns the filter executed before the vector search.
    ///
    /// Equivalent to `PatienceKnnVectorQuery.getFilter()`, which delegates.
    pub fn get_filter(&self) -> Option<Arc<dyn Query>> {
        self.delegate().knn_base().get_filter().cloned()
    }
}

/// Equivalent to the private
/// `PatienceKnnVectorQuery.defaultPatience(AbstractKnnVectorQuery)`.
fn default_patience(delegate: &AbstractKnnVectorQuery) -> i32 {
    7.max((delegate.get_k() as f64 * 0.3) as i32)
}

impl AbstractKnnVectorQueryImpl for PatienceKnnVectorQuery {
    fn knn_base(&self) -> &AbstractKnnVectorQuery {
        &self.base
    }

    fn clone_knn_query(&self) -> Arc<dyn AbstractKnnVectorQueryImpl> {
        Arc::new(self.clone())
    }

    fn approximate_search(
        &self,
        context: &LeafReaderContext,
        accept_docs: &mut dyn AcceptDocs,
        visited_limit: i32,
        knn_collector_manager: &dyn KnnCollectorManager,
    ) -> Result<TopDocs> {
        self.delegate().approximate_search(
            context,
            accept_docs,
            visited_limit,
            knn_collector_manager,
        )
    }

    fn create_vector_scorer(
        &self,
        context: &LeafReaderContext,
        field_info: &FieldInfo,
    ) -> Result<Option<Box<dyn VectorScorer>>> {
        self.delegate().create_vector_scorer(context, field_info)
    }

    fn get_knn_collector_manager(
        &self,
        k: i32,
        searcher: &IndexSearcher,
    ) -> Arc<dyn KnnCollectorManager> {
        Arc::new(PatienceCollectorManager {
            knn_collector_manager: self.delegate().get_knn_collector_manager(k, searcher),
            saturation_threshold: self.saturation_threshold,
            patience: self.patience,
        })
    }

    fn exact_search(
        &self,
        context: &LeafReaderContext,
        accept_iterator: Box<dyn DocIdSetIterator>,
        query_timeout: Option<&Arc<dyn QueryTimeout>>,
    ) -> Result<TopDocs> {
        self.delegate()
            .exact_search(context, accept_iterator, query_timeout)
    }

    fn merge_leaf_results(&self, per_leaf_results: &[TopDocs]) -> Result<TopDocs> {
        self.delegate().merge_leaf_results(per_leaf_results)
    }
}

impl Query for PatienceKnnVectorQuery {
    fn to_query_string(&self, _field: &str) -> String {
        format!(
            "PatienceKnnVectorQuery{{saturationThreshold={}, patience={}, delegate={}}}",
            crate::util::java_fmt::double_to_string(self.saturation_threshold),
            self.patience,
            crate::search::query_to_string(&*self.delegate() as &dyn Query)
        )
    }

    fn visit(&self, visitor: &mut dyn QueryVisitor) {
        self.delegate().visit(visitor);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn rewrite(&self, index_searcher: &IndexSearcher) -> Result<Option<Arc<dyn Query>>> {
        let delegate = self.delegate();
        if let Some(seeded) = delegate.as_any().downcast_ref::<SeededKnnVectorQuery>() {
            // This is required because SeededKnnVectorQuery now has its own
            // rewriting logic, to create the seed weight.
            let base = delegate.knn_base();
            let reseeded = SeededKnnVectorQuery::new(
                Arc::clone(seeded.delegate()),
                Arc::clone(seeded.seed()),
                Some(seeded.create_seed_weight(index_searcher)?),
                base.get_field(),
                base.get_k(),
                base.get_filter().cloned(),
                base.get_search_strategy().cloned(),
            )?;
            *self
                .delegate
                .write()
                .unwrap_or_else(PoisonError::into_inner) = Arc::new(reseeded);
        }
        knn_vector_query_rewrite(self.clone_knn_query(), index_searcher)
    }

    fn query_eq(&self, other: &dyn Query) -> bool {
        match other.as_any().downcast_ref::<PatienceKnnVectorQuery>() {
            Some(other) => {
                self.base.base_eq(&other.base)
                    && self.saturation_threshold == other.saturation_threshold
                    && self.patience == other.patience
                    && self.delegate().query_eq(&*other.delegate() as &dyn Query)
            }
            None => false,
        }
    }

    /// `getClass().getName()` of `org.apache.lucene.search.PatienceKnnVectorQuery`.
    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.search.PatienceKnnVectorQuery"
    }

    fn query_hash(&self) -> i32 {
        // `Objects.hash(super.hashCode(), saturationThreshold, patience,
        // delegate)`.
        crate::util::java_collections::java_arrays_hash_code_ints(&[
            self.base.base_hash(),
            crate::util::java_collections::java_double_hash_code(self.saturation_threshold),
            self.patience,
            self.delegate().query_hash(),
        ])
    }
}

/// A collector manager that wraps every collector with a patience-based early
/// exit.
///
/// Equivalent to the inner class
/// `PatienceKnnVectorQuery.PatienceCollectorManager`.
#[derive(Debug)]
struct PatienceCollectorManager {
    knn_collector_manager: Arc<dyn KnnCollectorManager>,
    saturation_threshold: f64,
    patience: i32,
}

impl KnnCollectorManager for PatienceCollectorManager {
    fn new_collector(
        &self,
        visit_limit: i32,
        search_strategy: Option<&KnnSearchStrategy>,
        ctx: &LeafReaderContext,
    ) -> Result<Option<Box<dyn KnnCollector>>> {
        let collector =
            self.knn_collector_manager
                .new_collector(visit_limit, search_strategy, ctx)?;
        Ok(collector.map(|collector| {
            Box::new(HnswQueueSaturationCollector::new(
                collector,
                self.saturation_threshold,
                self.patience,
            )) as Box<dyn KnnCollector>
        }))
    }

    fn new_optimistic_collector(
        &self,
        visit_limit: i32,
        search_strategy: Option<&KnnSearchStrategy>,
        ctx: &LeafReaderContext,
        k: i32,
    ) -> Result<Option<Box<dyn KnnCollector>>> {
        if !self.knn_collector_manager.is_optimistic() {
            return Ok(None);
        }
        match self.knn_collector_manager.new_optimistic_collector(
            visit_limit,
            search_strategy,
            ctx,
            k,
        )? {
            None => Ok(None),
            Some(collector) => Ok(Some(Box::new(HnswQueueSaturationCollector::new(
                collector,
                self.saturation_threshold,
                self.patience,
            )))),
        }
    }

    fn is_optimistic(&self) -> bool {
        self.knn_collector_manager.is_optimistic()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Document;
    use crate::index::index_writer::IndexWriter;
    use crate::index::index_writer_config::IndexWriterConfig;
    use crate::index::{directory_reader, IndexReader};
    use crate::search::knn::TopKnnCollector;
    use crate::store::{ByteBuffersDirectory, Directory};

    /// An optimistic manager that answers `null`, or a collector, from both
    /// methods.
    #[derive(Debug)]
    struct Delegate {
        null: bool,
    }

    impl Delegate {
        fn collector(&self) -> Result<Option<Box<dyn KnnCollector>>> {
            Ok((!self.null).then(|| {
                Box::new(TopKnnCollector::new(1, i64::from(i32::MAX))) as Box<dyn KnnCollector>
            }))
        }
    }

    impl KnnCollectorManager for Delegate {
        fn new_collector(
            &self,
            _visit_limit: i32,
            _search_strategy: Option<&KnnSearchStrategy>,
            _ctx: &LeafReaderContext,
        ) -> Result<Option<Box<dyn KnnCollector>>> {
            self.collector()
        }

        fn new_optimistic_collector(
            &self,
            _visit_limit: i32,
            _search_strategy: Option<&KnnSearchStrategy>,
            _ctx: &LeafReaderContext,
            _k: i32,
        ) -> Result<Option<Box<dyn KnnCollector>>> {
            self.collector()
        }

        fn is_optimistic(&self) -> bool {
            true
        }
    }

    /// `PatienceCollectorManager` of 10.6.1 answers `null` when its delegate
    /// does, from `newCollector` as from `newOptimisticCollector`
    /// (`PatienceKnnVectorQuery.java`); it wraps every other collector.
    #[test]
    fn a_null_collector_of_the_delegate_is_passed_through() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let writer = IndexWriter::new(Arc::clone(&dir), IndexWriterConfig::new()).unwrap();
        writer.add_document(&Document::new()).unwrap();
        writer.close().unwrap();
        let reader = directory_reader::open(dir).unwrap();
        let leaves = (Arc::clone(&reader) as Arc<dyn IndexReader>)
            .leaves()
            .unwrap();
        for null in [true, false] {
            let manager = PatienceCollectorManager {
                knn_collector_manager: Arc::new(Delegate { null }),
                saturation_threshold: 0.995,
                patience: 7,
            };
            let plain = manager.new_collector(i32::MAX, None, &leaves[0]).unwrap();
            assert_eq!(plain.is_none(), null);
            let optimistic = manager
                .new_optimistic_collector(i32::MAX, None, &leaves[0], 1)
                .unwrap();
            assert_eq!(optimistic.is_none(), null);
        }
        drop(leaves);
        reader.close().unwrap();
    }
}
