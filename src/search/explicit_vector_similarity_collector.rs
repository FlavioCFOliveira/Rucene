//! Similarity-based kNN collection with an explicit traversal threshold, ported
//! from `org.apache.lucene.search.ExplicitVectorSimilarityCollector`.

#![deny(unsafe_code)]
// This module defines the deprecated `ExplicitVectorSimilarityCollector`.
#![allow(deprecated)]

use crate::error::{LuceneError, Result};
use crate::index::LeafReaderContext;
use crate::internal::vectorization::default_vector_util_support::{java_math_max, java_math_min};
use crate::search::abstract_knn_collector::{AbstractKnnCollector, AbstractKnnCollectorState};
use crate::search::abstract_vector_similarity_query::default_similarity_strategy;
use crate::search::knn::knn_collector_manager::KnnCollectorManager;
use crate::search::knn::{KnnCollector, KnnSearchStrategy, TopDocs};
use crate::search::score_doc::ScoreDoc;
use crate::search::total_hits::{TotalHits, TotalHitsRelation};

/// Checks the two thresholds of an explicit similarity search, as the
/// constructors of `ExplicitVectorSimilarityCollector` and of the two
/// `Explicit` queries do.
pub(crate) fn check_traversal_similarity(
    traversal_similarity: f32,
    result_similarity: f32,
) -> Result<()> {
    if traversal_similarity > result_similarity {
        return Err(LuceneError::illegal_argument(
            "traversalSimilarity should be <= resultSimilarity".to_string(),
        ));
    }
    Ok(())
}

/// Performs a similarity-based graph search with an explicit threshold for
/// walking the graph.
///
/// The graph is walked until no better scoring node is available, or the best
/// candidate is below the traversal similarity. Every visited node at or above
/// the result similarity is collected.
///
/// Equivalent to the package-private
/// `org.apache.lucene.search.ExplicitVectorSimilarityCollector`; it is `pub`
/// here because the port has no package visibility.
#[deprecated(note = "Use VectorSimilarityCollector for a more performant version.")]
#[derive(Debug, Clone)]
pub struct ExplicitVectorSimilarityCollector {
    base: AbstractKnnCollectorState,
    traversal_similarity: f32,
    result_similarity: f32,
    max_similarity: f32,
    score_doc_list: Vec<ScoreDoc>,
}

impl ExplicitVectorSimilarityCollector {
    /// Creates a collector.
    ///
    /// Equivalent to
    /// `new ExplicitVectorSimilarityCollector(float, float, long)`.
    ///
    /// * `traversal_similarity` — the (lower) similarity for walking the graph;
    /// * `result_similarity` — the (higher) similarity for collecting results;
    /// * `visit_limit` — the limit on the number of nodes to visit.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument)
    /// when `traversal_similarity` is greater than `result_similarity`.
    pub fn new(
        traversal_similarity: f32,
        result_similarity: f32,
        visit_limit: i64,
    ) -> Result<Self> {
        check_traversal_similarity(traversal_similarity, result_similarity)?;
        Ok(Self {
            base: AbstractKnnCollectorState::new(
                1,
                visit_limit,
                Some(default_similarity_strategy()),
            ),
            traversal_similarity,
            result_similarity,
            max_similarity: f32::NEG_INFINITY,
            score_doc_list: Vec::new(),
        })
    }
}

impl KnnCollector for ExplicitVectorSimilarityCollector {
    fn early_terminated(&self) -> bool {
        self.base.early_terminated()
    }

    fn inc_visited_count(&mut self, count: i32) {
        self.base.inc_visited_count(count);
    }

    fn visited_count(&self) -> i64 {
        self.base.visited_count()
    }

    fn visit_limit(&self) -> i64 {
        self.base.visit_limit()
    }

    fn k(&self) -> i32 {
        self.base.k()
    }

    fn collect(&mut self, doc_id: i32, similarity: f32) -> bool {
        self.max_similarity = java_math_max(self.max_similarity, similarity);
        if similarity >= self.result_similarity {
            self.score_doc_list.push(ScoreDoc::new(doc_id, similarity));
        }
        true
    }

    fn min_competitive_similarity(&self) -> f32 {
        java_math_min(self.traversal_similarity, self.max_similarity)
    }

    fn top_docs(&mut self) -> Result<TopDocs> {
        // The results are not returned in sorted order, to avoid unnecessary
        // calculations: there is no top-k to maintain.
        let relation = if self.early_terminated() {
            TotalHitsRelation::GREATER_THAN_OR_EQUAL_TO
        } else {
            TotalHitsRelation::EQUAL_TO
        };
        Ok(TopDocs {
            total_hits: TotalHits::new(self.visited_count(), relation)?,
            score_docs: self.score_doc_list.clone(),
        })
    }

    fn get_search_strategy(&self) -> Option<&KnnSearchStrategy> {
        self.base.get_search_strategy()
    }
}

impl AbstractKnnCollector for ExplicitVectorSimilarityCollector {
    fn num_collected(&self) -> i32 {
        self.score_doc_list.len() as i32
    }
}

/// The manager the `getKnnCollectorManager()` of the two `Explicit` queries
/// returns.
///
/// Equivalent to the lambda implementing `KnnCollectorManager` there; Rust has
/// no closure that also carries a `Debug` implementation, so it is a struct.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExplicitVectorSimilarityCollectorManager {
    traversal_similarity: f32,
    result_similarity: f32,
}

impl ExplicitVectorSimilarityCollectorManager {
    pub(crate) fn new(traversal_similarity: f32, result_similarity: f32) -> Self {
        Self {
            traversal_similarity,
            result_similarity,
        }
    }
}

impl KnnCollectorManager for ExplicitVectorSimilarityCollectorManager {
    /// Ignores the strategy it is given, as Java's lambda does.
    fn new_collector(
        &self,
        visited_limit: i32,
        _search_strategy: Option<&KnnSearchStrategy>,
        _context: &LeafReaderContext,
    ) -> Result<Option<Box<dyn KnnCollector>>> {
        Ok(Some(Box::new(ExplicitVectorSimilarityCollector::new(
            self.traversal_similarity,
            self.result_similarity,
            i64::from(visited_limit),
        )?)))
    }
}
