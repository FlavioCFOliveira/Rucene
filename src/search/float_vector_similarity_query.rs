//! Float-vector similarity search, ported from
//! `org.apache.lucene.search.FloatVectorSimilarityQuery`.
//!
//! Java's `FloatVectorSimilarityQuery` is an abstract, sealed class with two
//! nested kinds, and a caller names the one it wants: [`Adaptive`], whose
//! threshold for walking the graph adapts during the search, and [`Explicit`],
//! deprecated, whose threshold is given. The crate re-exports them as
//! [`FloatVectorSimilarityQueryAdaptive`](crate::search::FloatVectorSimilarityQueryAdaptive)
//! and
//! [`FloatVectorSimilarityQueryExplicit`](crate::search::FloatVectorSimilarityQueryExplicit).

#![deny(unsafe_code)]
// This module defines the deprecated `Explicit`.
#![allow(deprecated)]

use std::any::Any;
use std::sync::Arc;

use crate::error::{LuceneError, Result};
use crate::index::LeafReaderContext;
use crate::search::abstract_vector_similarity_query::{
    default_similarity_strategy, vector_similarity_create_weight, vector_similarity_query_visit,
    AbstractVectorSimilarityQuery, AbstractVectorSimilarityQueryImpl, DEFAULT_DECAY,
};
use crate::search::doc_id_set_iterator::AcceptDocs;
use crate::search::explicit_vector_similarity_collector::{
    check_traversal_similarity, ExplicitVectorSimilarityCollectorManager,
};
use crate::search::index_searcher::IndexSearcher;
use crate::search::knn::knn_collector_manager::KnnCollectorManager;
use crate::search::knn::{KnnSearchStrategy, TopDocs};
use crate::search::query::Query;
use crate::search::query_visitor::QueryVisitor;
use crate::search::score_mode::ScoreMode;
use crate::search::vector_scorer::VectorScorer;
use crate::search::weight::Weight;
use crate::util::java_collections::{java_arrays_hash_code_floats, java_float_hash_code};
use crate::util::java_fmt::format_fixed;
use crate::util::vector_util;

/// What both kinds of query share: the outer class
/// `org.apache.lucene.search.FloatVectorSimilarityQuery` itself.
///
/// It is private: Java's outer class cannot be created either, its constructor
/// is private.
#[derive(Debug, Clone)]
struct FloatVectorSimilarityQuery {
    base: AbstractVectorSimilarityQuery,
    target: Vec<f32>,
}

impl FloatVectorSimilarityQuery {
    /// Equivalent to the private `FloatVectorSimilarityQuery(String, float[],
    /// float, float, Query, KnnSearchStrategy)`.
    fn new(
        field: impl Into<String>,
        target: Vec<f32>,
        result_similarity: f32,
        decay: f32,
        filter: Option<Arc<dyn Query>>,
        search_strategy: Option<KnnSearchStrategy>,
    ) -> Result<Self> {
        let base = AbstractVectorSimilarityQuery::new(
            field,
            result_similarity,
            decay,
            filter,
            search_strategy,
        )?;
        vector_util::check_finite(&target)?;
        Ok(Self { base, target })
    }

    /// Equivalent to
    /// `FloatVectorSimilarityQuery.createVectorScorer(LeafReaderContext)`.
    fn create_vector_scorer(
        &self,
        context: &LeafReaderContext,
    ) -> Result<Option<Box<dyn VectorScorer>>> {
        let Some(vector_values) = context
            .leaf_reader()
            .get_float_vector_values(self.base.get_field())?
        else {
            return Ok(None);
        };
        vector_values.scorer(&self.target)
    }

    /// Equivalent to `FloatVectorSimilarityQuery.approximateSearch(
    /// LeafReaderContext, AcceptDocs, int, KnnCollectorManager)`.
    fn approximate_search(
        &self,
        context: &LeafReaderContext,
        accept_docs: &mut dyn AcceptDocs,
        visit_limit: i32,
        knn_collector_manager: &dyn KnnCollectorManager,
    ) -> Result<TopDocs> {
        // Java does not test the collector for `null`: a manager that returns
        // none fails, at the latest, at `collector.topDocs()`.
        let mut collector = knn_collector_manager
            .new_collector(visit_limit, Some(self.base.get_search_strategy()), context)?
            .ok_or_else(LuceneError::null_pointer)?;
        context.leaf_reader().search_nearest_vectors(
            self.base.get_field(),
            &self.target,
            collector.as_mut(),
            accept_docs,
        )?;
        collector.top_docs()
    }

    /// Equivalent to `FloatVectorSimilarityQuery.equals(Object)`, minus the
    /// class check each kind performs itself.
    fn outer_eq(&self, other: &Self) -> bool {
        self.base.base_eq(&other.base)
            && crate::util::java_collections::java_arrays_equals_floats(&self.target, &other.target)
    }

    /// Equivalent to `FloatVectorSimilarityQuery.hashCode()`:
    /// `31 * super.hashCode() + Arrays.hashCode(target)`.
    fn outer_hash(&self) -> i32 {
        31i32
            .wrapping_mul(self.base.base_hash())
            .wrapping_add(java_arrays_hash_code_floats(&self.target))
    }

    /// The first component of the target, `target[0]`, as `toString` prints it.
    ///
    /// # Panics
    ///
    /// With Java's `ArrayIndexOutOfBoundsException` when the target is empty.
    fn first_component(&self) -> String {
        let Some(&first) = self.target.first() else {
            crate::store::java_nio_file::throw_unchecked(
                "java.lang.ArrayIndexOutOfBoundsException",
                Some("Index 0 out of bounds for length 0"),
            )
        };
        fixed(first)
    }

    /// The filter as `%s` prints it.
    fn filter_string(&self) -> String {
        match self.base.get_filter() {
            None => "null".to_string(),
            Some(filter) => crate::search::query_to_string(filter.as_ref()),
        }
    }
}

/// `%f` of a `float`.
fn fixed(value: f32) -> String {
    format_fixed(f64::from(value), 6)
}

/// Searches for every (approximate) float vector above a similarity threshold,
/// with an adaptive threshold for walking the graph.
///
/// Equivalent to
/// `org.apache.lucene.search.FloatVectorSimilarityQuery.Adaptive`. It collects
/// with a
/// [`VectorSimilarityCollector`](crate::search::VectorSimilarityCollector).
///
/// When a filter is applied, the search visits as many nodes as the cost of the
/// filter, and then falls back to an exact search if the results are
/// incomplete.
#[derive(Debug, Clone)]
pub struct Adaptive {
    outer: FloatVectorSimilarityQuery,
}

impl Adaptive {
    /// Searches with an explicit decay factor, filter and search strategy.
    ///
    /// Equivalent to `new FloatVectorSimilarityQuery.Adaptive(String, float[],
    /// float, float, Query, KnnSearchStrategy)`. A `None` strategy selects this
    /// query's own default — an `Hnsw` with a filtered-search threshold of 0,
    /// which preserves the query's filter handling. The underlying format may
    /// not support all strategies and is free to ignore the requested one.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument)
    /// when `result_similarity` or `decay` is `NaN`, when `decay` is outside
    /// `[0, 1]`, or when `target` holds a non-finite value.
    pub fn with_strategy(
        field: impl Into<String>,
        target: Vec<f32>,
        result_similarity: f32,
        decay: f32,
        filter: Option<Arc<dyn Query>>,
        search_strategy: Option<KnnSearchStrategy>,
    ) -> Result<Self> {
        Ok(Self {
            outer: FloatVectorSimilarityQuery::new(
                field,
                target,
                result_similarity,
                decay,
                filter,
                search_strategy,
            )?,
        })
    }

    /// Searches with an explicit decay factor and filter.
    ///
    /// Equivalent to `new FloatVectorSimilarityQuery.Adaptive(String, float[],
    /// float, float, Query)`.
    ///
    /// # Errors
    ///
    /// As [`with_strategy`](Self::with_strategy).
    pub fn with_decay(
        field: impl Into<String>,
        target: Vec<f32>,
        result_similarity: f32,
        decay: f32,
        filter: Option<Arc<dyn Query>>,
    ) -> Result<Self> {
        Self::with_strategy(
            field,
            target,
            result_similarity,
            decay,
            filter,
            Some(default_similarity_strategy()),
        )
    }

    /// Searches with the default decay factor and a filter.
    ///
    /// Equivalent to `new FloatVectorSimilarityQuery.Adaptive(String, float[],
    /// float, Query)`.
    ///
    /// # Errors
    ///
    /// As [`with_strategy`](Self::with_strategy).
    pub fn with_filter(
        field: impl Into<String>,
        target: Vec<f32>,
        result_similarity: f32,
        filter: Option<Arc<dyn Query>>,
    ) -> Result<Self> {
        Self::with_decay(field, target, result_similarity, DEFAULT_DECAY, filter)
    }

    /// Searches with the default decay factor and no filter.
    ///
    /// Equivalent to `new FloatVectorSimilarityQuery.Adaptive(String, float[],
    /// float)`.
    ///
    /// # Errors
    ///
    /// As [`with_strategy`](Self::with_strategy).
    pub fn new(field: impl Into<String>, target: Vec<f32>, result_similarity: f32) -> Result<Self> {
        Self::with_filter(field, target, result_similarity, None)
    }

    /// Returns the search strategy used during graph search.
    ///
    /// Equivalent to the inherited
    /// `AbstractVectorSimilarityQuery.getSearchStrategy()`.
    pub fn get_search_strategy(&self) -> &KnnSearchStrategy {
        self.outer.base.get_search_strategy()
    }
}

impl AbstractVectorSimilarityQueryImpl for Adaptive {
    fn similarity_base(&self) -> &AbstractVectorSimilarityQuery {
        &self.outer.base
    }

    fn clone_similarity_query(&self) -> Arc<dyn AbstractVectorSimilarityQueryImpl> {
        Arc::new(self.clone())
    }

    fn create_vector_scorer(
        &self,
        context: &LeafReaderContext,
    ) -> Result<Option<Box<dyn VectorScorer>>> {
        self.outer.create_vector_scorer(context)
    }

    fn approximate_search(
        &self,
        context: &LeafReaderContext,
        accept_docs: &mut dyn AcceptDocs,
        visit_limit: i32,
        knn_collector_manager: &dyn KnnCollectorManager,
    ) -> Result<TopDocs> {
        self.outer
            .approximate_search(context, accept_docs, visit_limit, knn_collector_manager)
    }
}

impl Query for Adaptive {
    /// Equivalent to `Adaptive.toString(String)`.
    fn to_query_string(&self, field: &str) -> String {
        format!(
            "FloatVectorSimilarityQuery.Adaptive[field={} target=[{}...] resultSimilarity={} decay={} filter={}]",
            field,
            self.outer.first_component(),
            fixed(self.outer.base.result_similarity()),
            fixed(self.outer.base.decay()),
            self.outer.filter_string(),
        )
    }

    fn visit(&self, visitor: &mut dyn QueryVisitor) {
        vector_similarity_query_visit(&self.outer.base, self, visitor);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn create_weight(
        &self,
        searcher: &IndexSearcher,
        score_mode: ScoreMode,
        boost: f32,
    ) -> Result<Arc<dyn Weight>> {
        vector_similarity_create_weight(self.clone_similarity_query(), searcher, score_mode, boost)
    }

    fn query_eq(&self, other: &dyn Query) -> bool {
        match other.as_any().downcast_ref::<Adaptive>() {
            Some(other) => self.outer.outer_eq(&other.outer),
            None => false,
        }
    }

    /// `getClass().getName()` of the nested class.
    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.search.FloatVectorSimilarityQuery$Adaptive"
    }

    fn query_hash(&self) -> i32 {
        self.outer.outer_hash()
    }
}

/// Searches for every (approximate) float vector above a similarity threshold,
/// with an explicit threshold for walking the graph.
///
/// Equivalent to
/// `org.apache.lucene.search.FloatVectorSimilarityQuery.Explicit`. It collects
/// with an
/// [`ExplicitVectorSimilarityCollector`](crate::search::explicit_vector_similarity_collector::ExplicitVectorSimilarityCollector).
///
/// When a filter is applied, the search visits as many nodes as the cost of the
/// filter, and then falls back to an exact search if the results are
/// incomplete.
#[deprecated(
    note = "Equivalent to the FloatVectorSimilarityQuery constructors in Lucene 10.4 and earlier, use Adaptive for a more performant version."
)]
#[derive(Debug, Clone)]
pub struct Explicit {
    outer: FloatVectorSimilarityQuery,
    traversal_similarity: f32,
}

impl Explicit {
    /// Searches with separate similarities for walking the graph and for
    /// collecting results, and a filter.
    ///
    /// Equivalent to `new FloatVectorSimilarityQuery.Explicit(String, float[],
    /// float, float, Query)`. `traversal_similarity` is the lower of the two.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument)
    /// when `result_similarity` is `NaN`, when `target` holds a non-finite
    /// value, or when `traversal_similarity` is greater than
    /// `result_similarity`.
    pub fn with_traversal_similarity_and_filter(
        field: impl Into<String>,
        target: Vec<f32>,
        traversal_similarity: f32,
        result_similarity: f32,
        filter: Option<Arc<dyn Query>>,
    ) -> Result<Self> {
        let outer = FloatVectorSimilarityQuery::new(
            field,
            target,
            result_similarity,
            0.0,
            filter,
            Some(default_similarity_strategy()),
        )?;
        check_traversal_similarity(traversal_similarity, result_similarity)?;
        Ok(Self {
            outer,
            traversal_similarity,
        })
    }

    /// Searches with separate similarities for walking the graph and for
    /// collecting results, and no filter.
    ///
    /// Equivalent to `new FloatVectorSimilarityQuery.Explicit(String, float[],
    /// float, float)`.
    ///
    /// # Errors
    ///
    /// As [`with_traversal_similarity_and_filter`](Self::with_traversal_similarity_and_filter).
    pub fn with_traversal_similarity(
        field: impl Into<String>,
        target: Vec<f32>,
        traversal_similarity: f32,
        result_similarity: f32,
    ) -> Result<Self> {
        Self::with_traversal_similarity_and_filter(
            field,
            target,
            traversal_similarity,
            result_similarity,
            None,
        )
    }

    /// Searches with one similarity for walking the graph and for collecting
    /// results, and a filter.
    ///
    /// Equivalent to `new FloatVectorSimilarityQuery.Explicit(String, float[],
    /// float, Query)`.
    ///
    /// # Errors
    ///
    /// As [`with_traversal_similarity_and_filter`](Self::with_traversal_similarity_and_filter).
    pub fn with_filter(
        field: impl Into<String>,
        target: Vec<f32>,
        result_similarity: f32,
        filter: Option<Arc<dyn Query>>,
    ) -> Result<Self> {
        Self::with_traversal_similarity_and_filter(
            field,
            target,
            result_similarity,
            result_similarity,
            filter,
        )
    }

    /// Searches with one similarity for walking the graph and for collecting
    /// results, and no filter.
    ///
    /// Equivalent to `new FloatVectorSimilarityQuery.Explicit(String, float[],
    /// float)`.
    ///
    /// # Errors
    ///
    /// As [`with_traversal_similarity_and_filter`](Self::with_traversal_similarity_and_filter).
    pub fn new(field: impl Into<String>, target: Vec<f32>, result_similarity: f32) -> Result<Self> {
        Self::with_filter(field, target, result_similarity, None)
    }

    /// Returns the search strategy used during graph search.
    ///
    /// Equivalent to the inherited
    /// `AbstractVectorSimilarityQuery.getSearchStrategy()`.
    pub fn get_search_strategy(&self) -> &KnnSearchStrategy {
        self.outer.base.get_search_strategy()
    }
}

impl AbstractVectorSimilarityQueryImpl for Explicit {
    fn similarity_base(&self) -> &AbstractVectorSimilarityQuery {
        &self.outer.base
    }

    fn clone_similarity_query(&self) -> Arc<dyn AbstractVectorSimilarityQueryImpl> {
        Arc::new(self.clone())
    }

    fn create_vector_scorer(
        &self,
        context: &LeafReaderContext,
    ) -> Result<Option<Box<dyn VectorScorer>>> {
        self.outer.create_vector_scorer(context)
    }

    fn approximate_search(
        &self,
        context: &LeafReaderContext,
        accept_docs: &mut dyn AcceptDocs,
        visit_limit: i32,
        knn_collector_manager: &dyn KnnCollectorManager,
    ) -> Result<TopDocs> {
        self.outer
            .approximate_search(context, accept_docs, visit_limit, knn_collector_manager)
    }

    /// Equivalent to `Explicit.getKnnCollectorManager()`.
    fn get_knn_collector_manager(&self) -> Arc<dyn KnnCollectorManager> {
        Arc::new(ExplicitVectorSimilarityCollectorManager::new(
            self.traversal_similarity,
            self.outer.base.result_similarity(),
        ))
    }
}

impl Query for Explicit {
    /// Equivalent to `Explicit.toString(String)`.
    fn to_query_string(&self, field: &str) -> String {
        format!(
            "FloatVectorSimilarityQuery.Explicit[field={} target=[{}...] traversalSimilarity={} resultSimilarity={} filter={}]",
            field,
            self.outer.first_component(),
            fixed(self.traversal_similarity),
            fixed(self.outer.base.result_similarity()),
            self.outer.filter_string(),
        )
    }

    fn visit(&self, visitor: &mut dyn QueryVisitor) {
        vector_similarity_query_visit(&self.outer.base, self, visitor);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn create_weight(
        &self,
        searcher: &IndexSearcher,
        score_mode: ScoreMode,
        boost: f32,
    ) -> Result<Arc<dyn Weight>> {
        vector_similarity_create_weight(self.clone_similarity_query(), searcher, score_mode, boost)
    }

    fn query_eq(&self, other: &dyn Query) -> bool {
        match other.as_any().downcast_ref::<Explicit>() {
            // `Float.compare(...) == 0`: every `NaN` is equal, and `-0.0` is
            // not equal to `0.0`.
            Some(other) => {
                self.outer.outer_eq(&other.outer)
                    && java_float_hash_code(self.traversal_similarity)
                        == java_float_hash_code(other.traversal_similarity)
            }
            None => false,
        }
    }

    /// `getClass().getName()` of the nested class.
    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.search.FloatVectorSimilarityQuery$Explicit"
    }

    fn query_hash(&self) -> i32 {
        // `31 * super.hashCode() + Float.hashCode(traversalSimilarity)`.
        31i32
            .wrapping_mul(self.outer.outer_hash())
            .wrapping_add(java_float_hash_code(self.traversal_similarity))
    }
}
