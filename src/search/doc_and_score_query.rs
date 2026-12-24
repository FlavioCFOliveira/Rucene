//! Precomputed hits, ported from `org.apache.lucene.search.DocAndScoreQuery`.

#![deny(unsafe_code)]

use std::any::Any;
use std::sync::Arc;

use crate::error::{LuceneError, Result};
use crate::index::multi_reader::get_top_level_context;
use crate::index::{IndexReaderContext, LeafReaderContext};
use crate::search::doc_id_set_iterator::{DocIdSetIterator, NO_MORE_DOCS};
use crate::search::index_searcher::IndexSearcher;
use crate::search::query::Query;
use crate::search::query_visitor::QueryVisitor;
use crate::search::scorable::Scorable;
use crate::search::score_mode::ScoreMode;
use crate::search::scorer::Scorer;
use crate::search::scorer_supplier::ScorerSupplier;
use crate::search::segment_cacheable::SegmentCacheable;
use crate::search::similarities::Explanation;
use crate::search::top_docs::TopDocs;
use crate::search::weight::{DefaultScorerSupplier, Weight};

/// An optional hook to explain why a document is missing from the hits.
///
/// Equivalent to the package-private functional interface
/// `DocAndScoreQuery.NoMatchExplainer`.
pub trait NoMatchExplainer: Send + Sync + std::fmt::Debug {
    /// Explains why `doc`, relative to `context`, is not one of the `top_n`
    /// hits; `None` selects the generic message.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the document.
    fn explain(
        &self,
        context: &LeafReaderContext,
        doc: i32,
        top_n: i32,
    ) -> Result<Option<Explanation>>;
}

/// A query that wraps precomputed documents and scores.
///
/// Equivalent to the package-private
/// `org.apache.lucene.search.DocAndScoreQuery`, which
/// [`AbstractKnnVectorQuery`](crate::search::AbstractKnnVectorQuery) rewrites
/// to. It is `pub` here because the port has no package visibility.
#[derive(Debug, Clone)]
pub struct DocAndScoreQuery {
    /// The global doc IDs of the matching documents, in ascending order.
    docs: Arc<Vec<i32>>,
    /// The scores of the matching documents.
    scores: Arc<Vec<f32>>,
    max_score: f32,
    /// The indexes in `docs` and `scores` of the first matching document of
    /// each segment. A segment with no matching document is assigned the index
    /// of the next segment that has one; the final entry is `docs.len()`.
    segment_starts: Arc<Vec<i32>>,
    /// The number of graph nodes that were visited and scored.
    visited: i64,
    /// Identifies the reader context this query was built against.
    ///
    /// Equivalent to the `Object contextIdentity` field, which Java compares by
    /// reference; this port compares the
    /// [`IndexReaderContext::id`](crate::index::IndexReaderContext::id) that
    /// stands for the same identity.
    context_identity: usize,
    /// Only used to explain a document that does not match; it takes no part
    /// in equality and hash.
    no_match_explainer: Option<Arc<dyn NoMatchExplainer>>,
}

impl DocAndScoreQuery {
    /// Creates a query over precomputed hits.
    ///
    /// Equivalent to the package-private
    /// `DocAndScoreQuery(int[], float[], float, int[], long, Object)`.
    pub fn new(
        docs: Vec<i32>,
        scores: Vec<f32>,
        max_score: f32,
        segment_starts: Vec<i32>,
        visited: i64,
        context_identity: usize,
    ) -> Self {
        Self::with_explainer(
            docs,
            scores,
            max_score,
            segment_starts,
            visited,
            context_identity,
            None,
        )
    }

    /// Creates a query over precomputed hits, with a hook that explains the
    /// documents that are not among them.
    ///
    /// Equivalent to the package-private `DocAndScoreQuery(int[], float[],
    /// float, int[], long, Object, NoMatchExplainer)`.
    pub fn with_explainer(
        docs: Vec<i32>,
        scores: Vec<f32>,
        max_score: f32,
        segment_starts: Vec<i32>,
        visited: i64,
        context_identity: usize,
        no_match_explainer: Option<Arc<dyn NoMatchExplainer>>,
    ) -> Self {
        Self {
            docs: Arc::new(docs),
            scores: Arc::new(scores),
            max_score,
            segment_starts: Arc::new(segment_starts),
            visited,
            context_identity,
            no_match_explainer,
        }
    }

    /// Returns the number of graph nodes that were visited and scored.
    ///
    /// Equivalent to `DocAndScoreQuery.visited()`.
    pub fn visited(&self) -> i64 {
        self.visited
    }

    /// Builds the query that answers a merged kNN result.
    ///
    /// Equivalent to the static
    /// `DocAndScoreQuery.createDocAndScoreQuery(IndexReader, TopDocs)`.
    ///
    /// **Divergence from Lucene 10.6.1.** Java takes the `IndexReader` and
    /// reads `reader.getContext()`, a field the reader builds once and keeps.
    /// [`IndexReader::get_context`](crate::index::IndexReader::get_context)
    /// keeps it weakly in this port, so the identity comes from the context the
    /// searcher holds, which is the same object as
    /// `searcher.getIndexReader().getContext()` in Java. A second searcher over
    /// the same reader is accepted, as in Java, while something holds that
    /// context, such as the first searcher; once nothing does, the reader
    /// builds a context with a new identity and
    /// [`create_weight`](Query::create_weight) refuses this query, which Java
    /// accepts.
    ///
    /// `top_k` must hold at least one hit, which Java only asserts; an empty
    /// one panics on the first hit, as Java's `ArrayIndexOutOfBoundsException`.
    ///
    /// # Errors
    ///
    /// Propagates the errors of building the query.
    pub fn create_doc_and_score_query(
        searcher: &IndexSearcher,
        top_k: TopDocs,
    ) -> Result<Arc<dyn Query>> {
        Self::create_doc_and_score_query_with_explainer(searcher, top_k, None)
    }

    /// Builds the query that answers a merged kNN result, with a hook that
    /// explains the documents that are not in it.
    ///
    /// Equivalent to the static `DocAndScoreQuery.createDocAndScoreQuery(
    /// IndexReader, TopDocs, NoMatchExplainer)`; it takes the searcher for the
    /// reason given on
    /// [`create_doc_and_score_query`](Self::create_doc_and_score_query).
    ///
    /// # Errors
    ///
    /// Propagates the errors of building the query.
    pub fn create_doc_and_score_query_with_explainer(
        searcher: &IndexSearcher,
        mut top_k: TopDocs,
        no_match_explainer: Option<Arc<dyn NoMatchExplainer>>,
    ) -> Result<Arc<dyn Query>> {
        let len = top_k.score_docs.len();

        debug_assert!(len > 0);
        let max_score = top_k.score_docs[0].score;

        top_k.score_docs.sort_by_key(|hit| hit.doc);
        let mut docs = Vec::with_capacity(len);
        let mut scores = Vec::with_capacity(len);
        for hit in &top_k.score_docs {
            docs.push(hit.doc);
            scores.push(hit.score);
        }
        let segment_starts = find_segment_starts(searcher.get_leaf_contexts(), &docs);
        Ok(Arc::new(DocAndScoreQuery::with_explainer(
            docs,
            scores,
            max_score,
            segment_starts,
            top_k.total_hits.value(),
            searcher.get_top_reader_context().id(),
            no_match_explainer,
        )))
    }
}

/// Locates the first matching document of every leaf.
///
/// Equivalent to the static
/// `DocAndScoreQuery.findSegmentStarts(List<LeafReaderContext>, int[])`.
pub fn find_segment_starts(leaves: &[Arc<LeafReaderContext>], docs: &[i32]) -> Vec<i32> {
    let mut starts = vec![0i32; leaves.len() + 1];
    let last = starts.len() - 1;
    starts[last] = docs.len() as i32;
    if starts.len() == 2 {
        return starts;
    }
    let mut result_index = 0usize;
    for (i, start) in starts.iter_mut().enumerate().take(last).skip(1) {
        let upper = leaves[i].doc_base();
        result_index = match docs[result_index..].binary_search(&upper) {
            // Java's `Arrays.binarySearch` may return any matching index; the
            // doc IDs are strictly increasing, so there is at most one.
            Ok(found) => result_index + found,
            Err(insertion) => result_index + insertion,
        };
        *start = result_index as i32;
    }
    starts
}

impl Query for DocAndScoreQuery {
    fn to_query_string(&self, _field: &str) -> String {
        // String concatenation renders the float with `Float.toString`.
        format!(
            "DocAndScoreQuery[{} doc(s), maxScore={}]",
            self.docs.len(),
            crate::util::java_fmt::float_to_string(self.max_score)
        )
    }

    fn visit(&self, visitor: &mut dyn QueryVisitor) {
        visitor.visit_leaf(self);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn create_weight(
        &self,
        searcher: &IndexSearcher,
        _score_mode: ScoreMode,
        boost: f32,
    ) -> Result<Arc<dyn Weight>> {
        if searcher.get_top_reader_context().id() != self.context_identity {
            return Err(LuceneError::illegal_state(
                "This DocAndScore query was created by a different reader".to_string(),
            ));
        }
        Ok(Arc::new(DocAndScoreWeight {
            query: Arc::new(self.clone()),
            docs: Arc::clone(&self.docs),
            scores: Arc::clone(&self.scores),
            segment_starts: Arc::clone(&self.segment_starts),
            max_score: self.max_score,
            boost,
            context_identity: self.context_identity,
            no_match_explainer: self.no_match_explainer.clone(),
        }))
    }

    fn query_eq(&self, other: &dyn Query) -> bool {
        match other.as_any().downcast_ref::<DocAndScoreQuery>() {
            Some(other) => {
                self.context_identity == other.context_identity
                    && self.docs == other.docs
                    && crate::util::java_collections::java_arrays_equals_floats(
                        &self.scores,
                        &other.scores,
                    )
            }
            None => false,
        }
    }

    /// `getClass().getName()` of `org.apache.lucene.search.DocAndScoreQuery`.
    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.search.DocAndScoreQuery"
    }

    fn query_hash(&self) -> i32 {
        use crate::util::java_collections::{
            java_arrays_hash_code_floats, java_arrays_hash_code_ints,
            java_identity_hash_code_stand_in,
        };
        // `Objects.hash(classHash(), contextIdentity, Arrays.hashCode(docs),
        // Arrays.hashCode(scores))` (`DocAndScoreQuery.java`). The context
        // identity is a plain `Object` whose hash is a JVM identity hash,
        // replaced by the stable stand-in of `java_identity_hash_code_stand_in`.
        java_arrays_hash_code_ints(&[
            self.class_hash(),
            java_identity_hash_code_stand_in("java.lang.Object"),
            java_arrays_hash_code_ints(&self.docs),
            java_arrays_hash_code_floats(&self.scores),
        ])
    }
}

/// The weight [`DocAndScoreQuery`] creates.
///
/// Equivalent to the anonymous `Weight` of `DocAndScoreQuery.createWeight`.
#[derive(Debug)]
struct DocAndScoreWeight {
    query: Arc<dyn Query>,
    docs: Arc<Vec<i32>>,
    scores: Arc<Vec<f32>>,
    segment_starts: Arc<Vec<i32>>,
    max_score: f32,
    boost: f32,
    context_identity: usize,
    no_match_explainer: Option<Arc<dyn NoMatchExplainer>>,
}

/// Equivalent to `ReaderUtil.getTopLevelContext(context).id()`.
fn top_level_context_id(context: &LeafReaderContext) -> usize {
    match IndexReaderContext::parent(context).and_then(|parent| parent.upgrade()) {
        None => context.id(),
        Some(parent) => get_top_level_context(parent).id(),
    }
}

impl SegmentCacheable for DocAndScoreWeight {
    fn is_cacheable(&self, _ctx: &LeafReaderContext) -> bool {
        true
    }
}

impl Weight for DocAndScoreWeight {
    fn get_query(&self) -> Arc<dyn Query> {
        Arc::clone(&self.query)
    }

    fn explain(&self, context: &LeafReaderContext, doc: i32) -> Result<Explanation> {
        match self.docs.binary_search(&(doc + context.doc_base())) {
            Err(_) => {
                // Ask the query these hits come from for a more precise
                // reason, but only when this leaf belongs to the reader the
                // query was built against.
                if let Some(explainer) = &self.no_match_explainer {
                    if top_level_context_id(context) == self.context_identity {
                        let enriched = explainer.explain(context, doc, self.docs.len() as i32)?;
                        if let Some(enriched) = enriched {
                            return Ok(enriched);
                        }
                    }
                }
                Ok(Explanation::no_match(
                    format!("Not in top {} doc(s)", self.docs.len()),
                    Vec::new(),
                ))
            }
            Ok(found) => Ok(Explanation::matched(
                self.scores[found] * self.boost,
                format!("Within top {} doc(s)", self.docs.len()),
                Vec::new(),
            )),
        }
    }

    fn count(&self, context: &LeafReaderContext) -> Result<i32> {
        let ord = context.ord() as usize;
        Ok(self.segment_starts[ord + 1] - self.segment_starts[ord])
    }

    fn scorer_supplier(
        &self,
        context: &LeafReaderContext,
    ) -> Result<Option<Box<dyn ScorerSupplier>>> {
        let ord = context.ord() as usize;
        if self.segment_starts[ord] == self.segment_starts[ord + 1] {
            return Ok(None);
        }
        let scorer = DocAndScoreScorer {
            scores: Arc::clone(&self.scores),
            max_score: self.max_score,
            boost: self.boost,
            iterator: DocAndScoreIterator {
                docs: Arc::clone(&self.docs),
                lower: self.segment_starts[ord],
                upper: self.segment_starts[ord + 1],
                up_to: -1,
                doc_base: context.doc_base(),
            },
        };
        Ok(Some(Box::new(DefaultScorerSupplier::new(Box::new(scorer)))))
    }
}

/// The iteration state of a [`DocAndScoreScorer`].
///
/// Equivalent to the anonymous `DocIdSetIterator` of the scorer Java builds,
/// which reads the enclosing scorer's `upTo`, `lower` and `upper` fields; this
/// port makes those fields the iterator's own, so that
/// [`Scorer::iterator`] can hand out a borrow of them.
#[derive(Debug)]
struct DocAndScoreIterator {
    docs: Arc<Vec<i32>>,
    lower: i32,
    upper: i32,
    up_to: i32,
    doc_base: i32,
}

impl DocAndScoreIterator {
    /// Equivalent to the private `docIdNoShadow()` of the anonymous scorer.
    fn doc_id_no_shadow(&self) -> i32 {
        if self.up_to == -1 {
            return -1;
        }
        if self.up_to >= self.upper {
            return NO_MORE_DOCS;
        }
        self.docs[self.up_to as usize] - self.doc_base
    }
}

impl DocIdSetIterator for DocAndScoreIterator {
    fn doc_id(&self) -> i32 {
        self.doc_id_no_shadow()
    }

    fn next_doc(&mut self) -> Result<i32> {
        if self.up_to == -1 {
            self.up_to = self.lower;
        } else {
            self.up_to += 1;
        }
        Ok(self.doc_id_no_shadow())
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.slow_advance(target)
    }

    fn cost(&self) -> i64 {
        (self.upper - self.lower) as i64
    }
}

/// The scorer [`DocAndScoreWeight`] builds.
///
/// Equivalent to the anonymous `Scorer` of
/// `DocAndScoreQuery.createWeight(..).scorerSupplier(..)`.
#[derive(Debug)]
struct DocAndScoreScorer {
    scores: Arc<Vec<f32>>,
    max_score: f32,
    boost: f32,
    iterator: DocAndScoreIterator,
}

impl Scorable for DocAndScoreScorer {
    fn score(&mut self) -> Result<f32> {
        // `scores[upTo] * boost` (`DocAndScoreQuery.java:136-138`): before
        // the iterator moves, `upTo` is `-1` and the array access throws.
        let up_to = self.iterator.up_to;
        match usize::try_from(up_to).ok().and_then(|i| self.scores.get(i)) {
            Some(score) => Ok(score * self.boost),
            None => crate::store::java_nio_file::throw_unchecked(
                "java.lang.ArrayIndexOutOfBoundsException",
                Some(&format!(
                    "Index {up_to} out of bounds for length {}",
                    self.scores.len()
                )),
            ),
        }
    }
}

impl Scorer for DocAndScoreScorer {
    fn doc_id(&self) -> i32 {
        self.iterator.doc_id_no_shadow()
    }

    fn iterator(&mut self) -> &mut dyn DocIdSetIterator {
        &mut self.iterator
    }

    fn get_max_score(&mut self, _up_to: i32) -> Result<f32> {
        Ok(self.max_score * self.boost)
    }
}
