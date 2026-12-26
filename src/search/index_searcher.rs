//! Search entry point, ported from `org.apache.lucene.search.IndexSearcher`.

#![deny(unsafe_code)]

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, RwLock};

use crate::error::{LuceneError, LuceneErrorKind, Result};
use crate::index::{
    sub_index_from_leaves, IndexReader, IndexReaderContext, LeafReaderContext, QueryTimeout,
    StoredFields, Term,
};
use crate::search::boolean_clause::Occur;
use crate::search::boolean_query::BooleanQuery;
use crate::search::collection_terminated_exception::CollectionError;
use crate::search::collector::{Collector, CollectorManager};
use crate::search::constant_score_query::ConstantScoreQuery;
use crate::search::doc_id_set_iterator::NO_MORE_DOCS;
use crate::search::field_doc::FieldDoc;
use crate::search::lru_query_cache::LRUQueryCache;
use crate::search::query::Query;
use crate::search::query_cache::{QueryCache, QueryCachingPolicy};
use crate::search::query_visitor::QueryVisitor;
use crate::search::score_doc::ScoreDoc;
use crate::search::score_mode::ScoreMode;
use crate::search::scorer_util::{LikelyLiveDocs, ScorerUtil};
use crate::search::similarities::{
    BM25Similarity, CollectionStatistics, Explanation, Similarity, TermStatistics,
};
use crate::search::sort::Sort;
use crate::search::task_executor::{Executor, TaskExecutor};
use crate::search::time_limiting_bulk_scorer::TimeLimitingBulkScorer;
use crate::search::top_docs::TopDocs;
use crate::search::top_field_collector::TopFieldCollector;
use crate::search::top_field_collector_manager::TopFieldCollectorManager;
use crate::search::top_field_docs::TopFieldDocs;
use crate::search::top_score_doc_collector_manager::TopScoreDocCollectorManager;
use crate::search::total_hit_count_collector::TotalHitCountCollectorManager;
use crate::search::usage_tracking_query_caching_policy::UsageTrackingQueryCachingPolicy;
use crate::search::weight::Weight;
use crate::util::ByteRunAutomaton;

/// The maximum number of clauses permitted per query.
///
/// Equivalent to the mutable static `IndexSearcher.maxClauseCount` field,
/// which starts at 1024.
static MAX_CLAUSE_COUNT: AtomicI32 = AtomicI32::new(1024);

/// How many queries the default query cache holds.
///
/// Equivalent to the `maxCachedQueries` local of `IndexSearcher`'s static
/// initialiser (`IndexSearcher.java:95-100`).
const DEFAULT_MAX_CACHED_QUERIES: i32 = 1000;

/// How many bytes the default query cache may use.
///
/// Equivalent to the `maxRamBytesUsed` local of `IndexSearcher`'s static
/// initialiser (`IndexSearcher.java:97-98`).
///
/// **Divergence from Lucene 10.6.1.** Java takes
/// `Math.min(1L << 25, Runtime.getRuntime().maxMemory() / 20)`: 32 MB, or 5% of
/// the JVM heap when that is smaller (a heap under 640 MB). A Rust process has
/// no managed heap to interrogate, so this port keeps the 32 MB cap alone —
/// Java's value for any heap of 640 MB or more — as `OfflineSorter`'s
/// automatic buffer size already does for the same reason.
const DEFAULT_MAX_RAM_BYTES_USED: i64 = 1 << 25;

/// The process-wide default query cache.
///
/// Equivalent to the mutable static `IndexSearcher.DEFAULT_QUERY_CACHE`, which
/// Java seeds with `new LRUQueryCache(maxCachedQueries, maxRamBytesUsed)`
/// (`IndexSearcher.java:83, 95-100`).
static DEFAULT_QUERY_CACHE: LazyLock<RwLock<Option<Arc<dyn QueryCache>>>> = LazyLock::new(|| {
    RwLock::new(Some(Arc::new(
        LRUQueryCache::new(DEFAULT_MAX_CACHED_QUERIES, DEFAULT_MAX_RAM_BYTES_USED)
            .expect("INVARIANT: the default cache sizes are positive"),
    )))
});

/// The process-wide default query caching policy.
///
/// Equivalent to the mutable static `IndexSearcher.DEFAULT_CACHING_POLICY`,
/// which Java seeds with a `UsageTrackingQueryCachingPolicy`
/// (`IndexSearcher.java:86`).
static DEFAULT_CACHING_POLICY: LazyLock<RwLock<Option<Arc<dyn QueryCachingPolicy>>>> =
    LazyLock::new(|| RwLock::new(Some(Arc::new(UsageTrackingQueryCachingPolicy::default()))));

/// The default similarity, shared by every searcher that does not set its own.
///
/// Equivalent to the `private static final Similarity defaultSimilarity`
/// field.
static DEFAULT_SIMILARITY: LazyLock<Arc<dyn Similarity>> =
    LazyLock::new(|| Arc::new(BM25Similarity::new()));

/// Hit counts are accurate up to this many hits by default, so that most of the
/// time is not spent computing them.
///
/// Equivalent to `IndexSearcher.TOTAL_HITS_THRESHOLD`.
const TOTAL_HITS_THRESHOLD: i32 = 1000;

/// Threshold for the index-slice allocation logic.
///
/// Equivalent to `IndexSearcher.MAX_DOCS_PER_SLICE`.
const MAX_DOCS_PER_SLICE: i32 = 250_000;

/// Threshold for the index-slice allocation logic.
///
/// Equivalent to `IndexSearcher.MAX_SEGMENTS_PER_SLICE`.
const MAX_SEGMENTS_PER_SLICE: usize = 5;

/// Raised when an attempt is made to add more than
/// [`IndexSearcher::get_max_clause_count`] clauses.
///
/// Equivalent to `org.apache.lucene.search.IndexSearcher.TooManyClauses`, a
/// `RuntimeException`. This typically happens when a prefix, fuzzy, wildcard or
/// term-range query is expanded to many terms during search.
///
/// **Divergence from Lucene 10.6.1.** Rust has no exceptions, so this is a
/// value. Where Java throws it, this port returns
/// [`LuceneErrorKind::TooManyClauses`] carrying it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TooManyClauses {
    message: String,
    max_clause_count: i32,
}

impl Default for TooManyClauses {
    fn default() -> Self {
        Self::new()
    }
}

impl TooManyClauses {
    /// Builds the error with Java's default message.
    ///
    /// Equivalent to `new TooManyClauses()`.
    pub fn new() -> Self {
        let max_clause_count = IndexSearcher::get_max_clause_count();
        Self {
            message: format!("maxClauseCount is set to {max_clause_count}"),
            max_clause_count,
        }
    }

    /// Builds the error with a custom message.
    ///
    /// Equivalent to `new TooManyClauses(String)`.
    pub fn with_message(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            max_clause_count: IndexSearcher::get_max_clause_count(),
        }
    }

    /// The value of [`IndexSearcher::get_max_clause_count`] when this error was
    /// created.
    ///
    /// Equivalent to `TooManyClauses.getMaxClauseCount()`.
    pub fn get_max_clause_count(&self) -> i32 {
        self.max_clause_count
    }
}

impl fmt::Display for TooManyClauses {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TooManyClauses {}

impl From<TooManyClauses> for LuceneError {
    fn from(err: TooManyClauses) -> Self {
        LuceneError::from(LuceneErrorKind::TooManyClauses(err))
    }
}

/// Raised when a query has more than [`IndexSearcher::get_max_clause_count`]
/// clauses cumulatively across all of its children.
///
/// Equivalent to
/// `org.apache.lucene.search.IndexSearcher.TooManyNestedClauses`, which
/// `extends TooManyClauses` in Java. Rust has no inheritance, so this type
/// holds the parent error rather than deriving from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TooManyNestedClauses {
    inner: TooManyClauses,
}

impl Default for TooManyNestedClauses {
    fn default() -> Self {
        Self::new()
    }
}

impl TooManyNestedClauses {
    /// Builds the error with Java's message.
    ///
    /// Equivalent to `new TooManyNestedClauses()`.
    pub fn new() -> Self {
        let max_clause_count = IndexSearcher::get_max_clause_count();
        Self {
            inner: TooManyClauses::with_message(format!(
                "Query contains too many nested clauses; maxClauseCount is set to {max_clause_count}"
            )),
        }
    }

    /// This error viewed as its parent type.
    ///
    /// The Rust stand-in for Java's `extends TooManyClauses`.
    pub fn as_too_many_clauses(&self) -> &TooManyClauses {
        &self.inner
    }
}

impl fmt::Display for TooManyNestedClauses {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.inner, f)
    }
}

impl std::error::Error for TooManyNestedClauses {}

impl From<TooManyNestedClauses> for LuceneError {
    fn from(err: TooManyNestedClauses) -> Self {
        LuceneError::from(LuceneErrorKind::TooManyNestedClauses(err))
    }
}

/// Holds a specific leaf context and the range of doc IDs to search within it.
///
/// Equivalent to the `final
/// org.apache.lucene.search.IndexSearcher.LeafReaderContextPartition`, used to
/// optionally search across partitions of the same segment concurrently.
///
/// Build one with [`create_for_entire_segment`](Self::create_for_entire_segment)
/// to target the whole leaf, or with
/// [`create_from_and_to`](Self::create_from_and_to) for a true partition.
#[derive(Debug, Clone)]
pub struct LeafReaderContextPartition {
    /// The lowest doc ID to search, included.
    pub min_doc_id: i32,
    /// The highest doc ID to search, excluded.
    pub max_doc_id: i32,
    /// The leaf being searched.
    pub ctx: Arc<LeafReaderContext>,
    /// The number of docs this partition targets.
    ///
    /// Tracked separately because [`NO_MORE_DOCS`] is used as the upper bound
    /// when the partition targets the entire segment.
    max_docs: i32,
}

impl LeafReaderContextPartition {
    fn new(
        leaf_reader_context: Arc<LeafReaderContext>,
        min_doc_id: i32,
        max_doc_id: i32,
        max_docs: i32,
    ) -> Result<Self> {
        if min_doc_id >= max_doc_id {
            return Err(LuceneError::illegal_argument(format!(
                "minDocId is greater than or equal to maxDocId: [{min_doc_id}] > [{max_doc_id}]"
            )));
        }
        if min_doc_id < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "minDocId is lower than 0: [{min_doc_id}]"
            )));
        }
        let leaf_max_doc = leaf_reader_context.leaf_reader().max_doc();
        if min_doc_id >= leaf_max_doc {
            return Err(LuceneError::illegal_argument(format!(
                "minDocId is greater than than maxDoc: [{min_doc_id}] > [{leaf_max_doc}]"
            )));
        }

        Ok(Self {
            ctx: leaf_reader_context,
            min_doc_id,
            max_doc_id,
            max_docs,
        })
    }

    /// Creates a partition of the provided leaf context targeting the entire
    /// segment.
    ///
    /// Equivalent to
    /// `LeafReaderContextPartition.createForEntireSegment(LeafReaderContext)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] for an empty leaf, which Java
    /// rejects with the same `minDocId >= maxDocId` check.
    pub fn create_for_entire_segment(ctx: Arc<LeafReaderContext>) -> Result<Self> {
        let max_docs = ctx.leaf_reader().max_doc();
        Self::new(ctx, 0, NO_MORE_DOCS, max_docs)
    }

    /// Creates a partition of the provided leaf context targeting a subset of
    /// the segment, from `min_doc_id` included to `max_doc_id` excluded.
    ///
    /// Equivalent to
    /// `LeafReaderContextPartition.createFromAndTo(LeafReaderContext, int, int)`.
    ///
    /// # Errors
    ///
    /// As [`create_for_entire_segment`](Self::create_for_entire_segment).
    pub fn create_from_and_to(
        ctx: Arc<LeafReaderContext>,
        min_doc_id: i32,
        max_doc_id: i32,
    ) -> Result<Self> {
        debug_assert!(max_doc_id != NO_MORE_DOCS);
        Self::new(ctx, min_doc_id, max_doc_id, max_doc_id - min_doc_id)
    }

    /// The number of docs this partition targets.
    pub fn max_docs(&self) -> i32 {
        self.max_docs
    }
}

/// A subset of an [`IndexSearcher`]'s leaf contexts, to be executed within a
/// single thread.
///
/// Equivalent to `org.apache.lucene.search.IndexSearcher.LeafSlice`. A slice
/// holds one or more [`LeafReaderContextPartition`]s, each targeting a specific
/// doc ID range of a leaf.
#[derive(Debug, Clone)]
pub struct LeafSlice {
    partitions: Vec<LeafReaderContextPartition>,
    max_docs: i32,
}

impl LeafSlice {
    /// Creates a slice over the given partitions, ordering them by doc base and
    /// then by lowest doc ID.
    ///
    /// Equivalent to `new LeafSlice(List<LeafReaderContextPartition>)`, which
    /// sorts with `LeafSlice.COMPARATOR`.
    pub fn new(mut partitions: Vec<LeafReaderContextPartition>) -> Self {
        partitions.sort_by(|a, b| {
            a.ctx
                .doc_base()
                .cmp(&b.ctx.doc_base())
                .then_with(|| a.min_doc_id.cmp(&b.min_doc_id))
        });
        let max_docs = partitions
            .iter()
            .fold(0i32, |acc, partition| acc.wrapping_add(partition.max_docs));
        Self {
            partitions,
            max_docs,
        }
    }

    /// Creates a slice targeting each of the given leaves entirely.
    ///
    /// Equivalent to the private
    /// `LeafSlice.entireSegments(List<LeafReaderContext>)`.
    ///
    /// # Errors
    ///
    /// Propagates the partition construction error for an empty leaf.
    pub fn entire_segments(contexts: &[Arc<LeafReaderContext>]) -> Result<Self> {
        let mut parts = Vec::with_capacity(contexts.len());
        for ctx in contexts {
            parts.push(LeafReaderContextPartition::create_for_entire_segment(
                Arc::clone(ctx),
            )?);
        }
        Ok(Self::new(parts))
    }

    /// The leaf partitions that make up this slice.
    ///
    /// Equivalent to the `public final LeafReaderContextPartition[] partitions`
    /// field.
    pub fn partitions(&self) -> &[LeafReaderContextPartition] {
        &self.partitions
    }

    /// The total number of docs this slice targets, the sum over its
    /// partitions.
    ///
    /// Equivalent to `LeafSlice.getMaxDocs()`.
    pub fn get_max_docs(&self) -> i32 {
        self.max_docs
    }
}

/// Counts the clauses of a query tree and reports when the total exceeds
/// [`IndexSearcher::get_max_clause_count`].
///
/// Equivalent to the anonymous visitor returned by the private
/// `IndexSearcher.getNumClausesCheckVisitor()`.
///
/// **Divergence from Lucene 10.6.1.** Java aborts the traversal by throwing
/// `TooManyNestedClauses` from the visiting methods. A Rust visitor method
/// cannot fail, so the violation is recorded and checked once the traversal
/// finishes; the outcome is the same error, only reached after visiting the
/// remaining nodes.
#[derive(Debug, Default)]
struct NumClausesCheckVisitor {
    num_clauses: i32,
    exceeded: bool,
}

impl NumClausesCheckVisitor {
    fn count_one(&mut self) {
        if self.num_clauses > IndexSearcher::get_max_clause_count() {
            self.exceeded = true;
            return;
        }
        self.num_clauses += 1;
    }

    fn check(&self) -> Result<()> {
        if self.exceeded {
            return Err(TooManyNestedClauses::new().into());
        }
        Ok(())
    }
}

impl QueryVisitor for NumClausesCheckVisitor {
    fn get_sub_visitor<'a>(
        &'a mut self,
        _occur: Occur,
        _parent: &dyn Query,
    ) -> Box<dyn QueryVisitor + 'a>
    where
        Self: 'a,
    {
        // Return this instance even for MUST_NOT, and not the empty visitor.
        Box::new(self)
    }

    fn visit_leaf(&mut self, _query: &dyn Query) {
        self.count_one();
    }

    fn consume_terms(&mut self, _query: &dyn Query, _terms: &[Term]) {
        self.count_one();
    }

    fn consume_terms_matching(
        &mut self,
        _query: &dyn Query,
        _field: &str,
        _automaton: &dyn Fn() -> Option<Arc<ByteRunAutomaton>>,
    ) {
        self.count_one();
    }
}

/// The overridable methods of `org.apache.lucene.search.IndexSearcher` that a
/// subclass replaces.
///
/// **Adaptation of Java subclassing.** A Java subclass of `IndexSearcher`
/// overrides `createWeight`, `rewrite`, the `protected search(
/// LeafReaderContextPartition[], Weight, Collector)`, the `protected
/// searchLeaf`, the `protected slices`, `search(Query, int)`,
/// `searchAfter(ScoreDoc, Query, int)`, the sorted `search` and `searchAfter`
/// methods, `termStatistics`, `collectionStatistics` or `toString`, and calls
/// `super.…` for the inherited body. An
/// implementation of this trait, installed with
/// [`IndexSearcher::set_overrides`], receives the searcher in place of `this`;
/// each provided method is the inherited body, which an implementation reaches
/// through the `super_…` methods of [`IndexSearcher`].
pub trait IndexSearcherOverrides: Send + Sync + fmt::Debug {
    /// `IndexSearcher.createWeight(Query, ScoreMode, float)`.
    ///
    /// # Errors
    ///
    /// As [`IndexSearcher::super_create_weight`].
    fn create_weight(
        &self,
        searcher: &IndexSearcher,
        query: Arc<dyn Query>,
        score_mode: ScoreMode,
        boost: f32,
    ) -> Result<Arc<dyn Weight>> {
        searcher.super_create_weight(query, score_mode, boost)
    }

    /// `IndexSearcher.rewrite(Query)`.
    ///
    /// # Errors
    ///
    /// As [`IndexSearcher::super_rewrite`].
    fn rewrite(
        &self,
        searcher: &IndexSearcher,
        original: Arc<dyn Query>,
    ) -> Result<Arc<dyn Query>> {
        searcher.super_rewrite(original)
    }

    /// The `protected IndexSearcher.search(LeafReaderContextPartition[],
    /// Weight, Collector)`.
    ///
    /// # Errors
    ///
    /// As [`IndexSearcher::super_search_partitions`].
    fn search_partitions(
        &self,
        searcher: &IndexSearcher,
        partitions: &[LeafReaderContextPartition],
        weight: &Arc<dyn Weight>,
        collector: &mut dyn Collector,
    ) -> Result<()> {
        searcher.super_search_partitions(partitions, weight, collector)
    }

    /// The `protected IndexSearcher.searchLeaf(LeafReaderContext, int, int,
    /// Weight, Collector)`.
    ///
    /// # Errors
    ///
    /// As [`IndexSearcher::super_search_leaf`].
    fn search_leaf(
        &self,
        searcher: &IndexSearcher,
        ctx: &Arc<LeafReaderContext>,
        min_doc_id: i32,
        max_doc_id: i32,
        weight: &Arc<dyn Weight>,
        collector: &mut dyn Collector,
    ) -> Result<()> {
        searcher.super_search_leaf(ctx, min_doc_id, max_doc_id, weight, collector)
    }

    /// `IndexSearcher.count(Query)`.
    ///
    /// # Errors
    ///
    /// As [`IndexSearcher::super_count`].
    fn count(&self, searcher: &IndexSearcher, query: Arc<dyn Query>) -> Result<i32> {
        searcher.super_count(query)
    }

    /// `IndexSearcher.search(Query, int)`.
    ///
    /// # Errors
    ///
    /// As [`IndexSearcher::super_search`].
    fn search(&self, searcher: &IndexSearcher, query: Arc<dyn Query>, n: i32) -> Result<TopDocs> {
        searcher.super_search(query, n)
    }

    /// `IndexSearcher.searchAfter(ScoreDoc, Query, int)`.
    ///
    /// # Errors
    ///
    /// As [`IndexSearcher::super_search_after`].
    fn search_after(
        &self,
        searcher: &IndexSearcher,
        after: Option<ScoreDoc>,
        query: Arc<dyn Query>,
        num_hits: i32,
    ) -> Result<TopDocs> {
        searcher.super_search_after(after, query, num_hits)
    }

    /// `IndexSearcher.termStatistics(Term, int, long)`.
    ///
    /// # Errors
    ///
    /// As [`IndexSearcher::super_term_statistics`].
    fn term_statistics(
        &self,
        searcher: &IndexSearcher,
        term: &Term,
        doc_freq: i32,
        total_term_freq: i64,
    ) -> Result<TermStatistics> {
        searcher.super_term_statistics(term, doc_freq, total_term_freq)
    }

    /// `IndexSearcher.collectionStatistics(String)`.
    ///
    /// # Errors
    ///
    /// As [`IndexSearcher::super_collection_statistics`].
    fn collection_statistics(
        &self,
        searcher: &IndexSearcher,
        field: &str,
    ) -> Result<Option<CollectionStatistics>> {
        searcher.super_collection_statistics(field)
    }

    /// `IndexSearcher.search(Query, int, Sort)`.
    ///
    /// # Errors
    ///
    /// As [`IndexSearcher::super_search_with_sort`].
    fn search_with_sort(
        &self,
        searcher: &IndexSearcher,
        query: Arc<dyn Query>,
        n: i32,
        sort: &Sort,
    ) -> Result<TopFieldDocs> {
        searcher.super_search_with_sort(query, n, sort)
    }

    /// `IndexSearcher.search(Query, int, Sort, boolean)`.
    ///
    /// # Errors
    ///
    /// As [`IndexSearcher::super_search_with_sort_and_scores`].
    fn search_with_sort_and_scores(
        &self,
        searcher: &IndexSearcher,
        query: Arc<dyn Query>,
        n: i32,
        sort: &Sort,
        do_doc_scores: bool,
    ) -> Result<TopFieldDocs> {
        searcher.super_search_with_sort_and_scores(query, n, sort, do_doc_scores)
    }

    /// `IndexSearcher.searchAfter(ScoreDoc, Query, int, Sort)`.
    ///
    /// # Errors
    ///
    /// As [`IndexSearcher::super_search_after_with_sort`].
    fn search_after_with_sort(
        &self,
        searcher: &IndexSearcher,
        after: Option<FieldDoc>,
        query: Arc<dyn Query>,
        n: i32,
        sort: &Sort,
    ) -> Result<TopFieldDocs> {
        searcher.super_search_after_with_sort(after, query, n, sort)
    }

    /// `IndexSearcher.searchAfter(ScoreDoc, Query, int, Sort, boolean)`.
    ///
    /// # Errors
    ///
    /// As [`IndexSearcher::super_search_after_with_sort_and_scores`].
    fn search_after_with_sort_and_scores(
        &self,
        searcher: &IndexSearcher,
        after: Option<FieldDoc>,
        query: Arc<dyn Query>,
        num_hits: i32,
        sort: &Sort,
        do_doc_scores: bool,
    ) -> Result<TopFieldDocs> {
        searcher.super_search_after_with_sort_and_scores(
            after,
            query,
            num_hits,
            sort,
            do_doc_scores,
        )
    }

    /// The `protected IndexSearcher.slices(List<LeafReaderContext>)`.
    ///
    /// # Errors
    ///
    /// As [`IndexSearcher::default_slices`].
    fn slices(
        &self,
        _searcher: &IndexSearcher,
        leaves: &[Arc<LeafReaderContext>],
    ) -> Result<Vec<LeafSlice>> {
        IndexSearcher::default_slices(leaves)
    }

    /// `IndexSearcher.toString()`.
    ///
    /// # Errors
    ///
    /// Propagates the formatter's error.
    fn fmt(&self, searcher: &IndexSearcher, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        searcher.super_fmt(f)
    }
}

/// Implements search over a single [`IndexReader`].
///
/// Equivalent to `org.apache.lucene.search.IndexSearcher`.
///
/// Applications usually only need [`search`](Self::search). For performance
/// reasons, if the index is unchanging, a single searcher should be shared
/// across multiple searches instead of creating one per search. When the index
/// has changed, obtain a new reader with
/// [`open_if_changed`](crate::index::open_if_changed) and create a new searcher
/// from it, which is relatively cheap.
///
/// [`search`](Self::search) and [`search_after`](Self::search_after) only count
/// hits accurately up to 1000 and may return a
/// [lower bound](crate::search::TotalHitsRelation::GREATER_THAN_OR_EQUAL_TO) of
/// the hit count beyond that. On queries matching many documents, counting hits
/// may take much longer than computing the top hits, so this trade-off gives
/// some information about the hit count without slowing search down too much.
/// The hits themselves are always accurate. Applications that need an exact
/// count should build a collector manager and call
/// [`search_with_manager`](Self::search_with_manager).
///
/// **Divergence from Lucene 10.6.1.** Java's class is designed for subclassing.
/// Rust has no implementation inheritance, so the overridable methods that
/// `lucene/test-framework`'s subclasses override — `createWeight`, `rewrite`,
/// `search(LeafReaderContextPartition[], Weight, Collector)`, `searchLeaf`,
/// `slices`, `search(Query, int, Sort)` and `toString` — the other sorted
/// `search`/`searchAfter` methods, which `search(Query, int, Sort)` calls
/// virtually, and the methods `ShardSearchingTestBase.NodeState.ShardIndexSearcher`
/// overrides — `search(Query, int)`, `searchAfter(ScoreDoc, Query, int)`,
/// `termStatistics` and `collectionStatistics` — dispatch to an optional
/// [`IndexSearcherOverrides`] installed with
/// [`set_overrides`](Self::set_overrides); every call site that Java makes
/// virtual goes through that dispatch, so an override observes exactly the
/// calls a Java subclass does. `explain(Weight, int)` remains an inherent
/// method: no subclass in Lucene 10.6.1's core or test framework overrides
/// it. The setters, which Java
/// documents as "call before starting to use this searcher", take `&mut self`
/// for the same reason no lock is needed around them.
pub struct IndexSearcher {
    /// The subclass behaviour; `None` for a plain `IndexSearcher`.
    overrides: Option<Arc<dyn IndexSearcherOverrides>>,
    reader: Arc<dyn IndexReader>,
    reader_context: Arc<dyn IndexReaderContext>,
    leaf_contexts: Vec<Arc<LeafReaderContext>>,
    /// Java's `volatile LeafSlice[] leafSlices`: set once, on success only.
    leaf_slices: OnceLock<Vec<LeafSlice>>,
    /// The monitor of the `synchronized computeAndCacheSlices()`.
    compute_slices_lock: Mutex<()>,
    /// Used internally to load-balance the threads executing a query.
    task_executor: Arc<TaskExecutor>,
    similarity: Arc<dyn Similarity>,
    query_cache: Option<Arc<dyn QueryCache>>,
    query_caching_policy: Option<Arc<dyn QueryCachingPolicy>>,
    query_timeout: Option<Arc<dyn QueryTimeout>>,
    /// Set on whichever thread ran past the timeout.
    partial_result: Arc<AtomicBool>,
}

impl Clone for IndexSearcher {
    /// Copies the searcher's configuration and shared state.
    ///
    /// **This has no counterpart in Lucene 10.6.1**, where a `Weight` simply
    /// holds a reference to the `IndexSearcher` that created it —
    /// `AbstractMultiTermQueryConstantScoreWrapper.RewritingWeight` does, so
    /// that it can rewrite a sub-query per leaf. This port's
    /// [`Weight`] trait objects are `'static` and
    /// [`Query::create_weight`] only
    /// receives a borrow, so such a weight keeps a clone instead.
    ///
    /// Every field is either an [`Arc`] or a vector of them, so the clone is
    /// cheap and shares all mutable state — the timeout, the partial-result
    /// flag and the query cache included. Nothing observes the identity of an
    /// `IndexSearcher`: the reader context, whose identity
    /// [`TermStates`](crate::index::terms::TermStates) compares, is shared.
    fn clone(&self) -> Self {
        Self {
            overrides: self.overrides.clone(),
            reader: Arc::clone(&self.reader),
            reader_context: Arc::clone(&self.reader_context),
            leaf_contexts: self.leaf_contexts.clone(),
            leaf_slices: self.leaf_slices.clone(),
            compute_slices_lock: Mutex::new(()),
            task_executor: Arc::clone(&self.task_executor),
            similarity: Arc::clone(&self.similarity),
            query_cache: self.query_cache.clone(),
            query_caching_policy: self.query_caching_policy.clone(),
            query_timeout: self.query_timeout.clone(),
            partial_result: Arc::clone(&self.partial_result),
        }
    }
}

impl fmt::Debug for IndexSearcher {
    /// Renders as `IndexSearcher.toString()` does, through the installed
    /// [`IndexSearcherOverrides::fmt`] when there is one.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.overrides.as_ref() {
            Some(overrides) => IndexSearcherOverrides::fmt(&**overrides, self, f),
            None => self.super_fmt(f),
        }
    }
}

impl IndexSearcher {
    /// The inherited `IndexSearcher.toString()`.
    ///
    /// # Errors
    ///
    /// Propagates the formatter's error.
    pub fn super_fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "IndexSearcher({}; taskExecutor={:?})",
            self.reader, self.task_executor
        )
    }
}

impl IndexSearcher {
    /// Creates a searcher over the provided index.
    ///
    /// Equivalent to `new IndexSearcher(IndexReader)`.
    ///
    /// # Errors
    ///
    /// Propagates the slice construction error for an empty leaf.
    pub fn new(reader: Arc<dyn IndexReader>) -> Result<Self> {
        Self::with_executor(reader, None)
    }

    /// Creates a searcher running searches for each slice on the provided
    /// executor.
    ///
    /// Equivalent to `new IndexSearcher(IndexReader, Executor)`.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new), and [`LuceneErrorKind::AlreadyClosed`] when `reader`
    /// is closed, as `reader.getContext()` fails.
    pub fn with_executor(
        reader: Arc<dyn IndexReader>,
        executor: Option<Arc<dyn Executor>>,
    ) -> Result<Self> {
        // `this(r.getContext(), executor)` (`IndexSearcher.java:207-209`): a
        // closed reader fails here.
        let context = Arc::clone(&reader).get_context()?;
        Self::from_context(context, executor)
    }

    /// Creates a searcher over the provided top-level reader context.
    ///
    /// Equivalent to `new IndexSearcher(IndexReaderContext, Executor)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::AssertionError`] under `debug_assertions`
    /// when the context is not top-level, which Java only asserts
    /// (`IndexSearcher.java:225-226`), and propagates the slice construction
    /// error for an empty leaf.
    pub fn from_context(
        context: Arc<dyn IndexReaderContext>,
        executor: Option<Arc<dyn Executor>>,
    ) -> Result<Self> {
        if cfg!(debug_assertions) && !context.is_top_level() {
            return Err(LuceneError::from(LuceneErrorKind::AssertionError(format!(
                "IndexSearcher's ReaderContext must be topLevel for reader {}",
                context.reader()
            ))));
        }
        let reader = context.reader();
        let has_executor = executor.is_some();
        let task_executor = match executor {
            Some(executor) => Arc::new(TaskExecutor::new(executor)),
            None => Arc::new(TaskExecutor::same_thread()),
        };
        let leaf_contexts = Arc::clone(&context).leaves();

        let leaf_slices = OnceLock::new();
        if !has_executor {
            let slices = if leaf_contexts.is_empty() {
                Vec::new()
            } else {
                vec![LeafSlice::entire_segments(&leaf_contexts)?]
            };
            let _ = leaf_slices.set(slices);
        }

        Ok(Self {
            overrides: None,
            reader,
            reader_context: context,
            leaf_contexts,
            leaf_slices,
            compute_slices_lock: Mutex::new(()),
            task_executor,
            similarity: Arc::clone(&DEFAULT_SIMILARITY),
            query_cache: DEFAULT_QUERY_CACHE
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            query_caching_policy: DEFAULT_CACHING_POLICY
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            query_timeout: None,
            partial_result: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Returns the default similarity instance.
    ///
    /// Equivalent to `IndexSearcher.getDefaultSimilarity()`. In general this is
    /// only called to initialise searchers and writers; user code and query
    /// implementations should respect [`get_similarity`](Self::get_similarity).
    pub fn get_default_similarity() -> Arc<dyn Similarity> {
        Arc::clone(&DEFAULT_SIMILARITY)
    }

    /// Installs the subclass behaviour of this searcher.
    ///
    /// **Adaptation of Java subclassing**: a Java subclass's constructor runs
    /// `super(…)` and then its own body; the Rust equivalent builds the
    /// searcher and then installs the overrides. See
    /// [`IndexSearcherOverrides`].
    pub fn set_overrides(&mut self, overrides: Arc<dyn IndexSearcherOverrides>) {
        self.overrides = Some(overrides);
    }

    /// Returns the installed subclass behaviour, if any.
    pub fn get_overrides(&self) -> Option<&Arc<dyn IndexSearcherOverrides>> {
        self.overrides.as_ref()
    }

    /// Returns the leaf contexts associated with this searcher.
    ///
    /// Equivalent to `IndexSearcher.getLeafContexts()`.
    pub fn get_leaf_contexts(&self) -> &[Arc<LeafReaderContext>] {
        &self.leaf_contexts
    }

    /// Returns the default query cache, or `None` if caching is disabled.
    ///
    /// Equivalent to `IndexSearcher.getDefaultQueryCache()`.
    pub fn get_default_query_cache() -> Option<Arc<dyn QueryCache>> {
        DEFAULT_QUERY_CACHE
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Sets the default query cache.
    ///
    /// Equivalent to `IndexSearcher.setDefaultQueryCache(QueryCache)`.
    pub fn set_default_query_cache(default_query_cache: Option<Arc<dyn QueryCache>>) {
        *DEFAULT_QUERY_CACHE
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = default_query_cache;
    }

    /// Returns the default query caching policy.
    ///
    /// Equivalent to `IndexSearcher.getDefaultQueryCachingPolicy()`.
    pub fn get_default_query_caching_policy() -> Option<Arc<dyn QueryCachingPolicy>> {
        DEFAULT_CACHING_POLICY
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Sets the default query caching policy.
    ///
    /// Equivalent to
    /// `IndexSearcher.setDefaultQueryCachingPolicy(QueryCachingPolicy)`.
    pub fn set_default_query_caching_policy(policy: Option<Arc<dyn QueryCachingPolicy>>) {
        *DEFAULT_CACHING_POLICY
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = policy;
    }

    /// Returns the maximum number of clauses permitted, 1024 by default.
    ///
    /// Equivalent to `IndexSearcher.getMaxClauseCount()`.
    pub fn get_max_clause_count() -> i32 {
        MAX_CLAUSE_COUNT.load(Ordering::Relaxed)
    }

    /// Sets the maximum number of clauses permitted per query.
    ///
    /// Equivalent to `IndexSearcher.setMaxClauseCount(int)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when `value` is below 1.
    pub fn set_max_clause_count(value: i32) -> Result<()> {
        if value < 1 {
            return Err(LuceneError::illegal_argument(
                "maxClauseCount must be >= 1".to_string(),
            ));
        }
        MAX_CLAUSE_COUNT.store(value, Ordering::Relaxed);
        Ok(())
    }

    /// Sets the query cache to use when scores are not needed, or `None` to
    /// never cache query matches.
    ///
    /// Equivalent to `IndexSearcher.setQueryCache(QueryCache)`. It should be
    /// called *before* starting to use this searcher, and queries should not be
    /// modified after they have been passed to a caching searcher.
    pub fn set_query_cache(&mut self, query_cache: Option<Arc<dyn QueryCache>>) {
        self.query_cache = query_cache;
    }

    /// Returns this searcher's query cache.
    ///
    /// Equivalent to `IndexSearcher.getQueryCache()`.
    pub fn get_query_cache(&self) -> Option<&Arc<dyn QueryCache>> {
        self.query_cache.as_ref()
    }

    /// Sets the query caching policy.
    ///
    /// Equivalent to
    /// `IndexSearcher.setQueryCachingPolicy(QueryCachingPolicy)`. It should be
    /// called *before* starting to use this searcher.
    pub fn set_query_caching_policy(&mut self, policy: Arc<dyn QueryCachingPolicy>) {
        self.query_caching_policy = Some(policy);
    }

    /// Returns this searcher's query caching policy.
    ///
    /// Equivalent to `IndexSearcher.getQueryCachingPolicy()`.
    pub fn get_query_caching_policy(&self) -> Option<&Arc<dyn QueryCachingPolicy>> {
        self.query_caching_policy.as_ref()
    }

    /// Creates the leaf slices, each holding a subset of the given leaves and
    /// each executed in a single thread.
    ///
    /// Equivalent to the `protected IndexSearcher.slices(List<LeafReaderContext>)`,
    /// which delegates to
    /// [`compute_slices`](Self::compute_slices) with the default thresholds and
    /// without segment partitions. By default, segments with more than 250,000
    /// documents get their own thread.
    ///
    /// # Errors
    ///
    /// Propagates the partition construction error for an empty leaf.
    pub fn default_slices(leaves: &[Arc<LeafReaderContext>]) -> Result<Vec<LeafSlice>> {
        Self::compute_slices(leaves, MAX_DOCS_PER_SLICE, MAX_SEGMENTS_PER_SLICE, false)
    }

    /// Segregates leaf contexts amongst multiple slices, according to the
    /// provided maximum number of documents and segments per slice.
    ///
    /// Equivalent to the `public static IndexSearcher.slices(List, int, int,
    /// boolean)`; the name differs because Rust has no overloading.
    ///
    /// * `leaves` — the leaves to slice;
    /// * `max_docs_per_slice` — the maximum number of documents in a slice;
    /// * `max_segments_per_slice` — the maximum number of segments in a slice;
    /// * `allow_segment_partitions` — whether a segment holding more documents
    ///   than `max_docs_per_slice` may be split into equally-sized partitions,
    ///   each getting its own slice.
    ///
    /// Intra-segment concurrency is not enabled by default, because there is
    /// still a performance penalty for queries requiring segment-level
    /// computation ahead of time, such as points and range queries.
    ///
    /// # Errors
    ///
    /// Propagates the partition construction error for an empty leaf.
    pub fn compute_slices(
        leaves: &[Arc<LeafReaderContext>],
        max_docs_per_slice: i32,
        max_segments_per_slice: usize,
        allow_segment_partitions: bool,
    ) -> Result<Vec<LeafSlice>> {
        // Make a copy so we can sort by maxDoc, descending.
        let mut sorted_leaves: Vec<Arc<LeafReaderContext>> = leaves.to_vec();
        sorted_leaves.sort_by_key(|leaf| std::cmp::Reverse(leaf.leaf_reader().max_doc()));

        if allow_segment_partitions {
            return Self::slices_with_segment_partitions(
                max_docs_per_slice,
                max_segments_per_slice,
                &sorted_leaves,
            );
        }

        let mut grouped_leaves: Vec<Vec<Arc<LeafReaderContext>>> = Vec::new();
        let mut doc_sum: i64 = 0;
        let mut open_group: Option<usize> = None;
        for ctx in &sorted_leaves {
            if ctx.leaf_reader().max_doc() > max_docs_per_slice {
                debug_assert!(open_group.is_none());
                grouped_leaves.push(vec![Arc::clone(ctx)]);
            } else {
                match open_group {
                    None => {
                        grouped_leaves.push(vec![Arc::clone(ctx)]);
                        open_group = Some(grouped_leaves.len() - 1);
                    }
                    Some(index) => grouped_leaves[index].push(Arc::clone(ctx)),
                }

                doc_sum += i64::from(ctx.leaf_reader().max_doc());
                let group_len = grouped_leaves[open_group.unwrap_or(0)].len();
                if group_len >= max_segments_per_slice || doc_sum > i64::from(max_docs_per_slice) {
                    open_group = None;
                    doc_sum = 0;
                }
            }
        }

        let mut slices = Vec::with_capacity(grouped_leaves.len());
        for current_leaf in &grouped_leaves {
            slices.push(LeafSlice::entire_segments(current_leaf)?);
        }
        Ok(slices)
    }

    /// Equivalent to the private
    /// `IndexSearcher.slicesWithSegmentPartitions(int, int, List)`.
    fn slices_with_segment_partitions(
        max_docs_per_slice: i32,
        max_segments_per_slice: usize,
        sorted_leaves: &[Arc<LeafReaderContext>],
    ) -> Result<Vec<LeafSlice>> {
        let mut grouped_leaf_partitions: Vec<Vec<LeafReaderContextPartition>> = Vec::new();
        let mut current_slice_num_docs: i32 = 0;
        let mut open_group: Option<usize> = None;
        for ctx in sorted_leaves {
            let max_doc = ctx.leaf_reader().max_doc();
            if max_doc > max_docs_per_slice {
                debug_assert!(open_group.is_none());
                // If the segment does not fit in a single slice, split it into
                // at most 5 partitions of equal size.
                let num_slices = 5.min(
                    max_doc.div_euclid(max_docs_per_slice)
                        + i32::from(max_doc.rem_euclid(max_docs_per_slice) != 0),
                );
                let num_docs = max_doc / num_slices;
                let mut max_doc_id = num_docs;
                let mut min_doc_id = 0;
                for _ in 0..num_slices - 1 {
                    grouped_leaf_partitions.push(vec![
                        LeafReaderContextPartition::create_from_and_to(
                            Arc::clone(ctx),
                            min_doc_id,
                            max_doc_id,
                        )?,
                    ]);
                    min_doc_id = max_doc_id;
                    max_doc_id += num_docs;
                }
                // The last slice gets all the remaining docs.
                grouped_leaf_partitions.push(vec![LeafReaderContextPartition::create_from_and_to(
                    Arc::clone(ctx),
                    min_doc_id,
                    max_doc,
                )?]);
            } else {
                let index = match open_group {
                    Some(index) => index,
                    None => {
                        grouped_leaf_partitions.push(Vec::new());
                        let index = grouped_leaf_partitions.len() - 1;
                        open_group = Some(index);
                        index
                    }
                };
                grouped_leaf_partitions[index].push(
                    LeafReaderContextPartition::create_for_entire_segment(Arc::clone(ctx))?,
                );

                current_slice_num_docs = current_slice_num_docs.wrapping_add(max_doc);
                // We only split a segment when it does not fit entirely in a
                // slice. We do not partition the segment that makes the current
                // slice go over maxDocsPerSlice, so a slice either contains
                // multiple entire segments, or a single partition of a segment.
                if grouped_leaf_partitions[index].len() >= max_segments_per_slice
                    || current_slice_num_docs > max_docs_per_slice
                {
                    open_group = None;
                    current_slice_num_docs = 0;
                }
            }
        }

        Ok(grouped_leaf_partitions
            .into_iter()
            .map(LeafSlice::new)
            .collect())
    }

    /// Returns the index reader this searches.
    ///
    /// Equivalent to `IndexSearcher.getIndexReader()`.
    pub fn get_index_reader(&self) -> &Arc<dyn IndexReader> {
        &self.reader
    }

    /// Returns a reader for the stored fields of this index.
    ///
    /// Equivalent to `IndexSearcher.storedFields()`, sugar for
    /// `getIndexReader().storedFields()`. It never returns nothing, even if no
    /// stored fields were indexed, and the returned instance should only be
    /// used by a single thread.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while opening the stored fields.
    pub fn stored_fields(&self) -> Result<Box<dyn StoredFields>> {
        self.reader.stored_fields()
    }

    /// Sets the similarity used by this searcher.
    ///
    /// Equivalent to `IndexSearcher.setSimilarity(Similarity)`.
    pub fn set_similarity(&mut self, similarity: Arc<dyn Similarity>) {
        self.similarity = similarity;
    }

    /// Returns the similarity used to compute scores.
    ///
    /// Equivalent to `IndexSearcher.getSimilarity()`.
    pub fn get_similarity(&self) -> &Arc<dyn Similarity> {
        &self.similarity
    }

    /// Returns the leaf slices used for concurrent searching.
    ///
    /// Equivalent to the `final IndexSearcher.getSlices()`, which computes them
    /// once and caches them.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`] when a slice targets several
    /// partitions of the same leaf, and propagates the slice construction
    /// error.
    pub fn get_slices(&self) -> Result<&[LeafSlice]> {
        match self.leaf_slices.get() {
            Some(slices) => Ok(slices),
            None => self.compute_and_cache_slices(),
        }
    }

    /// The `protected IndexSearcher.slices(List<LeafReaderContext>)`,
    /// dispatched to the installed [`IndexSearcherOverrides::slices`] when there
    /// is one, else [`default_slices`](Self::default_slices).
    fn slices(&self, leaves: &[Arc<LeafReaderContext>]) -> Result<Vec<LeafSlice>> {
        match self.overrides.as_ref() {
            Some(overrides) => overrides.slices(self, leaves),
            None => Self::default_slices(leaves),
        }
    }

    /// Computes the leaf slices once and caches them.
    ///
    /// Equivalent to the private `synchronized
    /// IndexSearcher.computeAndCacheSlices()`: under the searcher's monitor
    /// ([`compute_slices_lock`](Self::compute_slices_lock)), the cached slices
    /// are rechecked, else computed, checked and stored. As in Java, only
    /// success is stored: a failure of `slices` or of the distinct-leaves check
    /// propagates unchanged and the next call computes again.
    fn compute_and_cache_slices(&self) -> Result<&[LeafSlice]> {
        let _monitor = self
            .compute_slices_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(slices) = self.leaf_slices.get() {
            return Ok(slices);
        }
        let slices = self.slices(&self.leaf_contexts)?;
        // Enforce that there are not multiple leaf partitions within the same
        // leaf slice pointing to the same leaf context. It is a requirement
        // that Collector::get_leaf_collector is called once per leaf context;
        // it also makes no sense to partition a segment and then search those
        // partitions as part of the same slice, because the goal of
        // partitioning is parallel searching, which happens at the slice level.
        for leaf_slice in &slices {
            if leaf_slice.partitions.len() <= 1 {
                continue;
            }
            Self::enforce_distinct_leaves(leaf_slice)?;
        }
        Ok(self.leaf_slices.get_or_init(|| slices))
    }

    /// Equivalent to the private `IndexSearcher.enforceDistinctLeaves`.
    fn enforce_distinct_leaves(leaf_slice: &LeafSlice) -> Result<()> {
        let mut distinct_leaves = std::collections::HashSet::new();
        for leaf_partition in &leaf_slice.partitions {
            if !distinct_leaves.insert(leaf_partition.ctx.id()) {
                return Err(LuceneError::illegal_state(
                    "The same slice targets multiple leaf partitions of the same leaf reader context. A physical segment should rather get partitioned to be searched concurrently from as many slices as the number of leaf partitions it is split into."
                        .to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Counts how many documents match the given query.
    ///
    /// Equivalent to `IndexSearcher.count(Query)`. It may be faster than
    /// counting the number of hits by collecting all matches, because the count
    /// is retrieved from the index statistics whenever possible.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while rewriting, weighting or counting.
    pub fn count(&self, query: Arc<dyn Query>) -> Result<i32> {
        match self.overrides.as_ref() {
            Some(overrides) => overrides.count(self, query),
            None => self.super_count(query),
        }
    }

    /// The body of `IndexSearcher.count(Query)`, which an
    /// [`IndexSearcherOverrides::count`] reaches as Java's `super.count`; its
    /// recursive counts go through [`count`](Self::count), as Java's virtual
    /// calls do.
    ///
    /// # Errors
    ///
    /// As [`count`](Self::count).
    pub fn super_count(&self, query: Arc<dyn Query>) -> Result<i32> {
        // CSQ.rewrite may simplify the query -- don't need scores
        let query = self.rewrite(Arc::new(ConstantScoreQuery::new(query)))?;

        {
            // Unwrap CSQ to check for optimizations on the inner query
            let inner_query = match query.as_any().downcast_ref::<ConstantScoreQuery>() {
                Some(csq) => csq.get_query(),
                None => Arc::clone(&query),
            };

            // Check if two clause disjunction optimization applies
            if let Some(boolean_query) = inner_query.as_any().downcast_ref::<BooleanQuery>() {
                if self.reader.max_doc() == self.reader.num_docs()
                    && boolean_query.is_two_clause_pure_disjunction_with_terms()
                {
                    let queries =
                        boolean_query.rewrite_two_clause_disjunction_with_terms_for_count(self)?;
                    let count_term1 = self.count(Arc::clone(&queries[0]))?;
                    let count_term2 = self.count(Arc::clone(&queries[1]))?;
                    if count_term1 == 0 || count_term2 == 0 {
                        return Ok(count_term1.max(count_term2));
                        // Only apply optimization if the intersection is
                        // significantly smaller than the union
                    } else if f64::from(count_term1.min(count_term2))
                        / f64::from(count_term1.max(count_term2))
                        < 0.1
                    {
                        return Ok(count_term1 + count_term2 - self.count(Arc::clone(&queries[2]))?);
                    }
                }
            }
        }

        // Use the already-rewritten query directly, avoiding a redundant
        // rewrite in `search_with_collector`.
        let collector_manager = TotalHitCountCollectorManager::new(self.get_slices()?);
        let first_collector = collector_manager.new_collector()?;
        let weight = self.create_weight(query, first_collector.score_mode(), 1.0)?;
        self.search_weight(weight, &collector_manager, first_collector)
    }

    /// Finds the top `num_hits` hits for `query` where all results come after a
    /// previous result.
    ///
    /// Equivalent to `IndexSearcher.searchAfter(ScoreDoc, Query, int)`. Passing
    /// the bottom result of a previous page as `after` makes this an efficient
    /// way to page deeply through large result sets.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when `after.doc` exceeds the
    /// number of documents in the reader, and propagates any I/O error.
    pub fn search_after(
        &self,
        after: Option<ScoreDoc>,
        query: Arc<dyn Query>,
        num_hits: i32,
    ) -> Result<TopDocs> {
        match self.overrides.as_ref() {
            Some(overrides) => overrides.search_after(self, after, query, num_hits),
            None => self.super_search_after(after, query, num_hits),
        }
    }

    /// The inherited body of [`search_after`](Self::search_after)
    /// (`super.searchAfter(after, query, numHits)`).
    ///
    /// # Errors
    ///
    /// As [`search_after`](Self::search_after).
    pub fn super_search_after(
        &self,
        after: Option<ScoreDoc>,
        query: Arc<dyn Query>,
        num_hits: i32,
    ) -> Result<TopDocs> {
        let limit = self.reader.max_doc().max(1);
        if let Some(after) = after.as_ref() {
            if after.doc >= limit {
                return Err(LuceneError::illegal_argument(format!(
                    "after.doc exceeds the number of documents in the reader: after.doc={} limit={limit}",
                    after.doc
                )));
            }
        }

        let capped_num_hits = num_hits.min(limit);
        let manager =
            TopScoreDocCollectorManager::new(capped_num_hits, after, TOTAL_HITS_THRESHOLD)?;

        self.search_with_manager(query, &manager)
    }

    /// Search implementation with arbitrary sorting, plus control over whether
    /// hit scores should be computed: finds the top `n` hits for `query`,
    /// sorted by `sort`, filling in each hit's score when `do_doc_scores`.
    ///
    /// Equivalent to `IndexSearcher.search(Query, int, Sort, boolean)`; the
    /// name differs because Rust has no overloading.
    ///
    /// # Errors
    ///
    /// As [`search_after_with_sort_and_scores`](Self::search_after_with_sort_and_scores).
    pub fn search_with_sort_and_scores(
        &self,
        query: Arc<dyn Query>,
        n: i32,
        sort: &Sort,
        do_doc_scores: bool,
    ) -> Result<TopFieldDocs> {
        match self.overrides.as_ref() {
            Some(overrides) => {
                overrides.search_with_sort_and_scores(self, query, n, sort, do_doc_scores)
            }
            None => self.super_search_with_sort_and_scores(query, n, sort, do_doc_scores),
        }
    }

    /// The inherited body of
    /// [`search_with_sort_and_scores`](Self::search_with_sort_and_scores)
    /// (`super.search(query, n, sort, doDocScores)`), which calls the virtual
    /// five-argument `searchAfter`.
    ///
    /// # Errors
    ///
    /// As [`search_after_with_sort_and_scores`](Self::search_after_with_sort_and_scores).
    pub fn super_search_with_sort_and_scores(
        &self,
        query: Arc<dyn Query>,
        n: i32,
        sort: &Sort,
        do_doc_scores: bool,
    ) -> Result<TopFieldDocs> {
        self.search_after_with_sort_and_scores(None, query, n, sort, do_doc_scores)
    }

    /// Search implementation with arbitrary sorting: finds the top `n` hits
    /// for `query`, sorted by `sort`.
    ///
    /// Equivalent to `IndexSearcher.search(Query, int, Sort)`; the name differs
    /// because Rust has no overloading.
    ///
    /// # Errors
    ///
    /// As [`search_after_with_sort_and_scores`](Self::search_after_with_sort_and_scores).
    pub fn search_with_sort(
        &self,
        query: Arc<dyn Query>,
        n: i32,
        sort: &Sort,
    ) -> Result<TopFieldDocs> {
        match self.overrides.as_ref() {
            Some(overrides) => overrides.search_with_sort(self, query, n, sort),
            None => self.super_search_with_sort(query, n, sort),
        }
    }

    /// The inherited body of [`search_with_sort`](Self::search_with_sort)
    /// (`super.search(query, n, sort)`), which calls the virtual five-argument
    /// `searchAfter`.
    ///
    /// # Errors
    ///
    /// As [`search_after_with_sort_and_scores`](Self::search_after_with_sort_and_scores).
    pub fn super_search_with_sort(
        &self,
        query: Arc<dyn Query>,
        n: i32,
        sort: &Sort,
    ) -> Result<TopFieldDocs> {
        self.search_after_with_sort_and_scores(None, query, n, sort, false)
    }

    /// Finds the top `n` hits for `query`, sorted by `sort`, where all results
    /// come after a previous result.
    ///
    /// Equivalent to `IndexSearcher.searchAfter(ScoreDoc, Query, int, Sort)`.
    /// Java declares the result as `TopDocs`; the object it returns is the
    /// [`TopFieldDocs`] answered here, whose
    /// [`to_top_docs`](TopFieldDocs::to_top_docs) is the `TopDocs` view.
    ///
    /// # Errors
    ///
    /// As [`search_after_with_sort_and_scores`](Self::search_after_with_sort_and_scores).
    pub fn search_after_with_sort(
        &self,
        after: Option<FieldDoc>,
        query: Arc<dyn Query>,
        n: i32,
        sort: &Sort,
    ) -> Result<TopFieldDocs> {
        match self.overrides.as_ref() {
            Some(overrides) => overrides.search_after_with_sort(self, after, query, n, sort),
            None => self.super_search_after_with_sort(after, query, n, sort),
        }
    }

    /// The inherited body of
    /// [`search_after_with_sort`](Self::search_after_with_sort)
    /// (`super.searchAfter(after, query, n, sort)`), which calls the virtual
    /// five-argument `searchAfter`.
    ///
    /// # Errors
    ///
    /// As [`search_after_with_sort_and_scores`](Self::search_after_with_sort_and_scores).
    pub fn super_search_after_with_sort(
        &self,
        after: Option<FieldDoc>,
        query: Arc<dyn Query>,
        n: i32,
        sort: &Sort,
    ) -> Result<TopFieldDocs> {
        self.search_after_with_sort_and_scores(after, query, n, sort, false)
    }

    /// Finds the top `num_hits` hits for `query`, sorted by `sort`, where all
    /// results come after a previous result, filling in each hit's score when
    /// `do_doc_scores`.
    ///
    /// Equivalent to
    /// `IndexSearcher.searchAfter(ScoreDoc, Query, int, Sort, boolean)`. Java
    /// takes a `ScoreDoc` and throws `IllegalArgumentException("after must be
    /// a FieldDoc; got " + after)` when it is not a `FieldDoc`
    /// (`IndexSearcher.java:715-723`); `after` is typed as a [`FieldDoc`] here,
    /// which makes that case unrepresentable.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when `after.doc` exceeds the
    /// number of documents in the reader, or when
    /// [`TopFieldCollectorManager::new`] rejects its arguments, and propagates
    /// any I/O error.
    pub fn search_after_with_sort_and_scores(
        &self,
        after: Option<FieldDoc>,
        query: Arc<dyn Query>,
        num_hits: i32,
        sort: &Sort,
        do_doc_scores: bool,
    ) -> Result<TopFieldDocs> {
        match self.overrides.as_ref() {
            Some(overrides) => overrides.search_after_with_sort_and_scores(
                self,
                after,
                query,
                num_hits,
                sort,
                do_doc_scores,
            ),
            None => self.super_search_after_with_sort_and_scores(
                after,
                query,
                num_hits,
                sort,
                do_doc_scores,
            ),
        }
    }

    /// The inherited body of
    /// [`search_after_with_sort_and_scores`](Self::search_after_with_sort_and_scores)
    /// (`super.searchAfter(after, query, numHits, sort, doDocScores)`), which
    /// is the private `searchAfter(FieldDoc, Query, int, Sort, boolean)`
    /// (`IndexSearcher.java:725-749`).
    ///
    /// # Errors
    ///
    /// As [`search_after_with_sort_and_scores`](Self::search_after_with_sort_and_scores).
    pub fn super_search_after_with_sort_and_scores(
        &self,
        after: Option<FieldDoc>,
        query: Arc<dyn Query>,
        num_hits: i32,
        sort: &Sort,
        do_doc_scores: bool,
    ) -> Result<TopFieldDocs> {
        let limit = self.reader.max_doc().max(1);
        if let Some(after) = after.as_ref() {
            if after.score_doc.doc >= limit {
                return Err(LuceneError::illegal_argument(format!(
                    "after.doc exceeds the number of documents in the reader: after.doc={} limit={limit}",
                    after.score_doc.doc
                )));
            }
        }
        let capped_num_hits = num_hits.min(limit);
        let rewritten_sort = sort.rewrite(self)?.into_owned();

        let manager = TopFieldCollectorManager::new(
            rewritten_sort,
            capped_num_hits,
            after,
            TOTAL_HITS_THRESHOLD,
        )?;

        let mut top_docs = self.search_with_manager(Arc::clone(&query), &manager)?;
        if do_doc_scores {
            // `TopFieldCollector.populateScores(topDocs.scoreDocs, this, query)`
            // fills in the scores of the `FieldDoc`s in place; the hits are
            // `FieldDoc`s here, so their `ScoreDoc` part is scored and
            // written back.
            let mut score_docs: Vec<ScoreDoc> = top_docs
                .score_docs
                .iter()
                .map(|hit| hit.score_doc)
                .collect();
            TopFieldCollector::populate_scores(&mut score_docs, self, query)?;
            for (hit, scored) in top_docs.score_docs.iter_mut().zip(score_docs) {
                hit.score_doc = scored;
            }
        }
        Ok(top_docs)
    }

    /// Returns the configured timeout for the searches running through this
    /// searcher, if any.
    ///
    /// Equivalent to `IndexSearcher.getTimeout()`.
    pub fn get_timeout(&self) -> Option<&Arc<dyn QueryTimeout>> {
        self.query_timeout.as_ref()
    }

    /// Sets a timeout for the searches running through this searcher.
    ///
    /// Equivalent to `IndexSearcher.setTimeout(QueryTimeout)`.
    pub fn set_timeout(&mut self, query_timeout: Option<Arc<dyn QueryTimeout>>) {
        self.query_timeout = query_timeout;
    }

    /// Finds the top `n` hits for `query`.
    ///
    /// Equivalent to `IndexSearcher.search(Query, int)`.
    ///
    /// # Errors
    ///
    /// As [`search_after`](Self::search_after).
    pub fn search(&self, query: Arc<dyn Query>, n: i32) -> Result<TopDocs> {
        match self.overrides.as_ref() {
            Some(overrides) => overrides.search(self, query, n),
            None => self.super_search(query, n),
        }
    }

    /// The inherited body of [`search`](Self::search) (`super.search(query,
    /// n)`), which calls the virtual [`search_after`](Self::search_after)
    /// (`IndexSearcher.java:629-631`).
    ///
    /// # Errors
    ///
    /// As [`search_after`](Self::search_after).
    pub fn super_search(&self, query: Arc<dyn Query>, n: i32) -> Result<TopDocs> {
        self.search_after(None, query, n)
    }

    /// Lower-level search API, calling
    /// [`LeafCollector::collect`](crate::search::LeafCollector::collect) for
    /// every matching document.
    ///
    /// Equivalent to the deprecated `IndexSearcher.search(Query, Collector)`,
    /// deprecated in favour of
    /// [`search_with_manager`](Self::search_with_manager) because that one
    /// supports concurrency. The name differs because Rust has no overloading.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while rewriting, weighting or
    /// collecting.
    pub fn search_with_collector(
        &self,
        query: Arc<dyn Query>,
        collector: &mut dyn Collector,
    ) -> Result<()> {
        let query = self.rewrite_for_score_mode(query, collector.score_mode().needs_scores())?;
        let weight = self.create_weight(query, collector.score_mode(), 1.0)?;
        collector.set_weight(Arc::clone(&weight));
        for ctx in &self.leaf_contexts {
            // Search each subreader.
            self.search_leaf(ctx, 0, NO_MORE_DOCS, &weight, collector)?;
        }
        Ok(())
    }

    /// Returns `true` if any search hit the configured timeout.
    ///
    /// Equivalent to `IndexSearcher.timedOut()`.
    pub fn timed_out(&self) -> bool {
        self.partial_result.load(Ordering::SeqCst)
    }

    /// Lower-level search API: searches all leaves with the given collector
    /// manager, parallelising the collection over
    /// [`get_slices`](Self::get_slices) through this searcher's executor.
    ///
    /// Equivalent to
    /// `IndexSearcher.search(Query, CollectorManager<C, T>)`; the name differs
    /// because Rust has no overloading.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`] when the manager produces
    /// collectors with differing score modes, and propagates any I/O error.
    pub fn search_with_manager<M>(&self, query: Arc<dyn Query>, manager: &M) -> Result<M::Output>
    where
        M: CollectorManager,
        M::Collector: Send + 'static,
    {
        let first_collector = manager.new_collector()?;
        let query =
            self.rewrite_for_score_mode(query, first_collector.score_mode().needs_scores())?;
        let weight = self.create_weight(query, first_collector.score_mode(), 1.0)?;
        self.search_weight(weight, manager, first_collector)
    }

    /// Equivalent to the private
    /// `IndexSearcher.search(Weight, CollectorManager, C)`.
    fn search_weight<M>(
        &self,
        weight: Arc<dyn Weight>,
        manager: &M,
        first_collector: M::Collector,
    ) -> Result<M::Output>
    where
        M: CollectorManager,
        M::Collector: Send + 'static,
    {
        let leaf_slices = self.get_slices()?;
        if leaf_slices.is_empty() {
            // There are no segments, nothing to offload to the executor, but we
            // do need to reduce in order to create some kind of empty result.
            debug_assert!(self.leaf_contexts.is_empty());
            return manager.reduce(vec![first_collector]);
        }

        let mut collectors = Vec::with_capacity(leaf_slices.len());
        collectors.push(first_collector);
        let score_mode = collectors[0].score_mode();
        for _ in 1..leaf_slices.len() {
            let collector = manager.new_collector()?;
            if score_mode != collector.score_mode() {
                return Err(LuceneError::illegal_state(
                    "CollectorManager does not always produce collectors with the same score mode"
                        .to_string(),
                ));
            }
            collectors.push(collector);
        }

        let mut tasks: Vec<Box<dyn FnOnce() -> Result<M::Collector> + Send + 'static>> =
            Vec::with_capacity(leaf_slices.len());
        for (slice, collector) in leaf_slices.iter().zip(collectors) {
            let partitions: Vec<LeafReaderContextPartition> = slice.partitions.to_vec();
            let weight = Arc::clone(&weight);
            // Java's task calls the overridable `search(partitions, weight,
            // collector)` on `this`; the clone shares every piece of state.
            let searcher = self.clone();
            let mut collector = collector;
            tasks.push(Box::new(move || {
                searcher.search_partitions(&partitions, &weight, &mut collector)?;
                Ok(collector)
            }));
        }

        let results = self.task_executor.invoke_all(tasks)?;
        manager.reduce(results)
    }

    /// Lower-level search API: searches the given leaf partitions exclusively.
    ///
    /// Equivalent to the `protected IndexSearcher.search(
    /// LeafReaderContextPartition[], Weight, Collector)`. To search across all
    /// of this searcher's leaves, use [`get_leaf_contexts`](Self::get_leaf_contexts).
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while collecting.
    pub fn search_partitions(
        &self,
        partitions: &[LeafReaderContextPartition],
        weight: &Arc<dyn Weight>,
        collector: &mut dyn Collector,
    ) -> Result<()> {
        match self.overrides.as_ref() {
            Some(overrides) => overrides.search_partitions(self, partitions, weight, collector),
            None => self.super_search_partitions(partitions, weight, collector),
        }
    }

    /// The inherited body of [`search_partitions`](Self::search_partitions)
    /// (`super.search(partitions, weight, collector)`).
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while collecting.
    pub fn super_search_partitions(
        &self,
        partitions: &[LeafReaderContextPartition],
        weight: &Arc<dyn Weight>,
        collector: &mut dyn Collector,
    ) -> Result<()> {
        collector.set_weight(Arc::clone(weight));

        for partition in partitions {
            // Search each subreader partition.
            self.search_leaf(
                &partition.ctx,
                partition.min_doc_id,
                partition.max_doc_id,
                weight,
                collector,
            )?;
        }
        Ok(())
    }

    /// Lower-level search API, calling
    /// [`LeafCollector::collect`](crate::search::LeafCollector::collect) for
    /// every matching document of one leaf.
    ///
    /// Equivalent to the `protected IndexSearcher.searchLeaf(LeafReaderContext,
    /// int, int, Weight, Collector)`.
    ///
    /// * `ctx` — the leaf to execute the search against;
    /// * `min_doc_id` — the lower bound of the doc ID range to search;
    /// * `max_doc_id` — the upper bound of the doc ID range to search;
    /// * `weight` — the weight matching documents;
    /// * `collector` — the collector receiving hits.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while collecting. The early-termination
    /// and timeout signals are handled here, exactly where Java catches
    /// `CollectionTerminatedException` and `TimeExceededException`.
    pub fn search_leaf(
        &self,
        ctx: &Arc<LeafReaderContext>,
        min_doc_id: i32,
        max_doc_id: i32,
        weight: &Arc<dyn Weight>,
        collector: &mut dyn Collector,
    ) -> Result<()> {
        match self.overrides.as_ref() {
            Some(overrides) => {
                overrides.search_leaf(self, ctx, min_doc_id, max_doc_id, weight, collector)
            }
            None => self.super_search_leaf(ctx, min_doc_id, max_doc_id, weight, collector),
        }
    }

    /// The inherited body of [`search_leaf`](Self::search_leaf)
    /// (`super.searchLeaf(…)`).
    ///
    /// # Errors
    ///
    /// As [`search_leaf`](Self::search_leaf).
    pub fn super_search_leaf(
        &self,
        ctx: &Arc<LeafReaderContext>,
        min_doc_id: i32,
        max_doc_id: i32,
        weight: &Arc<dyn Weight>,
        collector: &mut dyn Collector,
    ) -> Result<()> {
        let query_timeout = self.query_timeout.as_ref();
        let partial_result = &self.partial_result;
        let mut leaf_collector = match collector.get_leaf_collector(ctx) {
            Ok(leaf_collector) => leaf_collector,
            Err(CollectionError::CollectionTerminated) => {
                // There is no doc of interest in this reader context; continue
                // with the following leaf.
                return Ok(());
            }
            Err(err) => return Err(err.into_lucene_error()),
        };

        let scorer_supplier = weight.scorer_supplier(ctx)?;
        if let Some(mut scorer_supplier) = scorer_supplier {
            scorer_supplier.set_top_level_scoring_clause()?;
            let mut scorer = scorer_supplier.bulk_scorer()?;
            if let Some(query_timeout) = query_timeout {
                scorer = Box::new(TimeLimitingBulkScorer::new(
                    scorer,
                    Arc::clone(query_timeout),
                ));
            }
            let live_docs = ctx.leaf_reader().get_live_docs();
            // Optimise for the case when live docs are stored in a bit set.
            let accept_docs = ScorerUtil::likely_live_docs(live_docs.as_deref());
            match scorer.score(
                &mut *leaf_collector,
                accept_docs.as_ref().map(LikelyLiveDocs::as_bits),
                min_doc_id,
                max_doc_id,
            ) {
                Ok(_) => {}
                // Collection was terminated prematurely; continue with the
                // following leaf.
                Err(CollectionError::CollectionTerminated) => {}
                Err(CollectionError::TimeExceeded) => {
                    partial_result.store(true, Ordering::SeqCst);
                }
                Err(CollectionError::Lucene(err)) => return Err(err),
            }
        }
        // Note: this is called if collection ran successfully, including the
        // above special cases of early termination and timeout, but no other
        // failure.
        leaf_collector.finish()
    }

    /// Rewrites a query into primitive queries.
    ///
    /// Equivalent to `IndexSearcher.rewrite(Query)`, which loops until the
    /// query stops changing and then validates the total clause count.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::TooManyNestedClauses`] when the query has more than
    /// [`get_max_clause_count`](Self::get_max_clause_count) clauses
    /// cumulatively, and propagates any I/O error.
    pub fn rewrite(&self, original: Arc<dyn Query>) -> Result<Arc<dyn Query>> {
        match self.overrides.as_ref() {
            Some(overrides) => overrides.rewrite(self, original),
            None => self.super_rewrite(original),
        }
    }

    /// The inherited body of [`rewrite`](Self::rewrite) (`super.rewrite(q)`).
    ///
    /// # Errors
    ///
    /// As [`rewrite`](Self::rewrite).
    pub fn super_rewrite(&self, original: Arc<dyn Query>) -> Result<Arc<dyn Query>> {
        let mut query = original;
        while let Some(rewritten) = query.rewrite(self)? {
            query = rewritten;
        }
        let mut visitor = Self::get_num_clauses_check_visitor();
        query.visit(&mut visitor);
        visitor.check()?;
        Ok(query)
    }

    /// Returns a [`QueryVisitor`] that recursively counts the clauses a query
    /// and its children cumulatively have and validates that the total does not
    /// exceed [`get_max_clause_count`](Self::get_max_clause_count).
    ///
    /// Equivalent to the private static
    /// `IndexSearcher.getNumClausesCheckVisitor()`. Java's visitor throws
    /// `TooManyNestedClauses` from the visiting methods; see
    /// [`NumClausesCheckVisitor`] for how this port reports the same violation.
    fn get_num_clauses_check_visitor() -> NumClausesCheckVisitor {
        NumClausesCheckVisitor::default()
    }

    /// Rewrites a query, taking advantage of the extra rewrite rules that apply
    /// when scores are not needed.
    ///
    /// Equivalent to the private `IndexSearcher.rewrite(Query, boolean)`.
    fn rewrite_for_score_mode(
        &self,
        original: Arc<dyn Query>,
        needs_scores: bool,
    ) -> Result<Arc<dyn Query>> {
        if needs_scores {
            self.rewrite(original)
        } else {
            // Take advantage of the few extra rewrite rules of
            // ConstantScoreQuery.
            self.rewrite(Arc::new(ConstantScoreQuery::new(original)))
        }
    }

    /// Returns an explanation of how `doc` scored against `query`.
    ///
    /// Equivalent to `IndexSearcher.explain(Query, int)`. It is intended for
    /// developing similarity implementations and, for good performance, should
    /// not be displayed with every hit: computing an explanation is as
    /// expensive as executing the query over the entire index.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while rewriting, weighting or
    /// explaining.
    pub fn explain(&self, query: Arc<dyn Query>, doc: i32) -> Result<Explanation> {
        let query = self.rewrite(query)?;
        let weight = self.create_weight(query, ScoreMode::COMPLETE, 1.0)?;
        self.explain_weight(&weight, doc)
    }

    /// Returns an explanation of how `doc` scored against `weight`.
    ///
    /// Equivalent to the `protected IndexSearcher.explain(Weight, int)`;
    /// applications should call [`explain`](Self::explain) instead.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while explaining.
    pub fn explain_weight(&self, weight: &Arc<dyn Weight>, doc: i32) -> Result<Explanation> {
        let n = sub_index_from_leaves(doc, &self.leaf_contexts);
        let ctx = &self.leaf_contexts[n as usize];
        let de_based_doc = doc - ctx.doc_base();
        let live_docs = ctx.leaf_reader().get_live_docs();
        if let Some(live_docs) = live_docs.as_ref() {
            if !live_docs.get(de_based_doc as usize) {
                return Ok(Explanation::no_match(
                    format!("Document {doc} is deleted"),
                    Vec::new(),
                ));
            }
        }
        weight.explain(ctx, de_based_doc)
    }

    /// Creates a [`Weight`] for the given query, adding caching when possible
    /// and configured.
    ///
    /// Equivalent to `IndexSearcher.createWeight(Query, ScoreMode, float)`
    /// (`IndexSearcher.java:986-995`). The query is assumed to have been
    /// [`rewrite`](Self::rewrite)n already. The policy is present unless a
    /// caller removed it with [`set_default_query_caching_policy`]; Java's
    /// policy can never be null.
    ///
    /// [`set_default_query_caching_policy`]: Self::set_default_query_caching_policy
    ///
    /// # Errors
    ///
    /// Propagates any error raised while building the weight, including the
    /// [`LuceneErrorKind::UnsupportedOperation`] a query that does not implement
    /// `create_weight` returns.
    pub fn create_weight(
        &self,
        query: Arc<dyn Query>,
        score_mode: ScoreMode,
        boost: f32,
    ) -> Result<Arc<dyn Weight>> {
        match self.overrides.as_ref() {
            Some(overrides) => overrides.create_weight(self, query, score_mode, boost),
            None => self.super_create_weight(query, score_mode, boost),
        }
    }

    /// The inherited body of [`create_weight`](Self::create_weight)
    /// (`super.createWeight(q, scoreMode, boost)`).
    ///
    /// # Errors
    ///
    /// As [`create_weight`](Self::create_weight).
    pub fn super_create_weight(
        &self,
        query: Arc<dyn Query>,
        score_mode: ScoreMode,
        boost: f32,
    ) -> Result<Arc<dyn Weight>> {
        let mut weight = query.create_weight_shared(self, score_mode, boost)?;
        if !score_mode.needs_scores() {
            if let (Some(query_cache), Some(policy)) = (
                self.query_cache.as_ref(),
                self.query_caching_policy.as_ref(),
            ) {
                weight = query_cache.do_cache(weight, Arc::clone(policy));
            }
        }
        Ok(weight)
    }

    /// Returns this searcher's top-level reader context.
    ///
    /// Equivalent to `IndexSearcher.getTopReaderContext()`.
    pub fn get_top_reader_context(&self) -> &Arc<dyn IndexReaderContext> {
        &self.reader_context
    }

    /// Returns the statistics for a term.
    ///
    /// Equivalent to `IndexSearcher.termStatistics(Term, int, long)`. Java
    /// makes it overridable so that, for instance, a subclass can return a
    /// term's statistics across a distributed collection.
    ///
    /// * `doc_freq` — the document frequency of the term, at least 1;
    /// * `total_term_freq` — the total term frequency.
    ///
    /// # Errors
    ///
    /// Propagates the [`TermStatistics`] validation error, which triggers when
    /// `doc_freq` is not positive.
    pub fn term_statistics(
        &self,
        term: &Term,
        doc_freq: i32,
        total_term_freq: i64,
    ) -> Result<TermStatistics> {
        match self.overrides.as_ref() {
            Some(overrides) => overrides.term_statistics(self, term, doc_freq, total_term_freq),
            None => self.super_term_statistics(term, doc_freq, total_term_freq),
        }
    }

    /// The inherited body of [`term_statistics`](Self::term_statistics)
    /// (`super.termStatistics(term, docFreq, totalTermFreq)`).
    ///
    /// # Errors
    ///
    /// As [`term_statistics`](Self::term_statistics).
    pub fn super_term_statistics(
        &self,
        term: &Term,
        doc_freq: i32,
        total_term_freq: i64,
    ) -> Result<TermStatistics> {
        // This constructor fails if docFreq <= 0.
        TermStatistics::new(term.bytes().clone(), i64::from(doc_freq), total_term_freq)
    }

    /// Returns the statistics for a field, or `None` if the field does not
    /// exist — that is, has no indexed terms.
    ///
    /// Equivalent to `IndexSearcher.collectionStatistics(String)`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the terms, and the
    /// [`CollectionStatistics`] validation error.
    pub fn collection_statistics(&self, field: &str) -> Result<Option<CollectionStatistics>> {
        match self.overrides.as_ref() {
            Some(overrides) => overrides.collection_statistics(self, field),
            None => self.super_collection_statistics(field),
        }
    }

    /// The inherited body of
    /// [`collection_statistics`](Self::collection_statistics)
    /// (`super.collectionStatistics(field)`).
    ///
    /// # Errors
    ///
    /// As [`collection_statistics`](Self::collection_statistics).
    pub fn super_collection_statistics(&self, field: &str) -> Result<Option<CollectionStatistics>> {
        let mut doc_count: i64 = 0;
        let mut sum_total_term_freq: i64 = 0;
        let mut sum_doc_freq: i64 = 0;
        for leaf in &self.leaf_contexts {
            // `Terms.getTerms(leaf.reader(), field)`.
            let terms = crate::index::terms::get_terms(leaf.leaf_reader().as_ref(), field)?;
            doc_count += i64::from(terms.doc_count()?);
            sum_total_term_freq += terms.sum_total_term_freq()?;
            sum_doc_freq += terms.sum_doc_freq()?;
        }
        if doc_count == 0 {
            return Ok(None);
        }
        Ok(Some(CollectionStatistics::new(
            field,
            i64::from(self.reader.max_doc()),
            doc_count,
            sum_total_term_freq,
            sum_doc_freq,
        )?))
    }

    /// Returns the task executor this searcher relies on to execute concurrent
    /// operations.
    ///
    /// Equivalent to `IndexSearcher.getTaskExecutor()`.
    pub fn get_task_executor(&self) -> &Arc<TaskExecutor> {
        &self.task_executor
    }
}

#[cfg(test)]
mod sorted_search_dispatch_tests {
    use std::sync::{Arc, Mutex};

    use super::{IndexSearcher, IndexSearcherOverrides};
    use crate::error::Result;
    use crate::index::{IndexReader, MultiReader};
    use crate::search::{FieldDoc, MatchAllDocsQuery, Query, Sort, SortField, TopFieldDocs};

    /// Records which sorted `search`/`searchAfter` override each call reached.
    #[derive(Debug, Default)]
    struct Recording {
        calls: Mutex<Vec<String>>,
    }

    impl Recording {
        fn record(&self, call: String) {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(call);
        }
    }

    impl IndexSearcherOverrides for Recording {
        fn search_with_sort(
            &self,
            searcher: &IndexSearcher,
            query: Arc<dyn Query>,
            n: i32,
            sort: &Sort,
        ) -> Result<TopFieldDocs> {
            self.record(format!("search({n})"));
            searcher.super_search_with_sort(query, n, sort)
        }

        fn search_with_sort_and_scores(
            &self,
            searcher: &IndexSearcher,
            query: Arc<dyn Query>,
            n: i32,
            sort: &Sort,
            do_doc_scores: bool,
        ) -> Result<TopFieldDocs> {
            self.record(format!("search({n}, {do_doc_scores})"));
            searcher.super_search_with_sort_and_scores(query, n, sort, do_doc_scores)
        }

        fn search_after_with_sort(
            &self,
            searcher: &IndexSearcher,
            after: Option<FieldDoc>,
            query: Arc<dyn Query>,
            n: i32,
            sort: &Sort,
        ) -> Result<TopFieldDocs> {
            self.record(format!("searchAfter({}, {n})", after.is_some()));
            searcher.super_search_after_with_sort(after, query, n, sort)
        }

        fn search_after_with_sort_and_scores(
            &self,
            searcher: &IndexSearcher,
            after: Option<FieldDoc>,
            query: Arc<dyn Query>,
            num_hits: i32,
            sort: &Sort,
            do_doc_scores: bool,
        ) -> Result<TopFieldDocs> {
            self.record(format!(
                "searchAfter({}, {num_hits}, {do_doc_scores})",
                after.is_some()
            ));
            searcher.super_search_after_with_sort_and_scores(
                after,
                query,
                num_hits,
                sort,
                do_doc_scores,
            )
        }
    }

    /// Each public sorted method is virtual, and the three convenience
    /// overloads reach the five-argument `searchAfter` virtually
    /// (`IndexSearcher.java:668-723`), so a subclass overriding it observes
    /// every sorted search.
    #[test]
    fn sorted_searches_dispatch_as_java_virtual_calls() {
        let reader: Arc<dyn IndexReader> = Arc::new(MultiReader::new(Vec::new(), false).unwrap());
        let mut searcher = IndexSearcher::new(reader).unwrap();
        let recording = Arc::new(Recording::default());
        searcher.set_overrides(Arc::clone(&recording) as Arc<dyn IndexSearcherOverrides>);
        let sort = Sort::new_fields(vec![SortField::FIELD_DOC.clone()]).unwrap();
        let query = || Arc::new(MatchAllDocsQuery) as Arc<dyn Query>;

        searcher.search_with_sort(query(), 3, &sort).unwrap();
        searcher
            .search_with_sort_and_scores(query(), 4, &sort, true)
            .unwrap();
        searcher
            .search_after_with_sort(Some(FieldDoc::new(0, 0.0)), query(), 5, &sort)
            .unwrap_err();
        searcher
            .search_after_with_sort_and_scores(None, query(), 6, &sort, false)
            .unwrap();
        assert_eq!(
            *recording
                .calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            [
                "search(3)",
                "searchAfter(false, 3, false)",
                "search(4, true)",
                "searchAfter(false, 4, true)",
                "searchAfter(true, 5)",
                "searchAfter(true, 5, false)",
                "searchAfter(false, 6, false)",
            ]
        );
    }
}

#[cfg(test)]
mod shard_search_dispatch_tests {
    use std::sync::{Arc, Mutex};

    use super::{IndexSearcher, IndexSearcherOverrides};
    use crate::error::Result;
    use crate::index::{IndexReader, MultiReader, Term};
    use crate::search::similarities::{CollectionStatistics, TermStatistics};
    use crate::search::{MatchAllDocsQuery, Query, ScoreDoc, TopDocs};

    /// Records which of the overrides `ShardSearchingTestBase`'s
    /// `ShardIndexSearcher` relies on each call reached.
    #[derive(Debug, Default)]
    struct Recording {
        calls: Mutex<Vec<String>>,
    }

    impl Recording {
        fn record(&self, call: String) {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(call);
        }
    }

    impl IndexSearcherOverrides for Recording {
        fn search(
            &self,
            searcher: &IndexSearcher,
            query: Arc<dyn Query>,
            n: i32,
        ) -> Result<TopDocs> {
            self.record(format!("search({n})"));
            searcher.super_search(query, n)
        }

        fn search_after(
            &self,
            searcher: &IndexSearcher,
            after: Option<ScoreDoc>,
            query: Arc<dyn Query>,
            num_hits: i32,
        ) -> Result<TopDocs> {
            self.record(format!("searchAfter({}, {num_hits})", after.is_some()));
            searcher.super_search_after(after, query, num_hits)
        }

        fn term_statistics(
            &self,
            searcher: &IndexSearcher,
            term: &Term,
            doc_freq: i32,
            total_term_freq: i64,
        ) -> Result<TermStatistics> {
            self.record(format!("termStatistics({doc_freq}, {total_term_freq})"));
            // A subclass answering distributed statistics, as
            // `ShardIndexSearcher.termStatistics` does.
            searcher.super_term_statistics(term, doc_freq * 3, total_term_freq * 3)
        }

        fn collection_statistics(
            &self,
            searcher: &IndexSearcher,
            field: &str,
        ) -> Result<Option<CollectionStatistics>> {
            self.record(format!("collectionStatistics({field})"));
            searcher.super_collection_statistics(field)
        }
    }

    fn empty_searcher() -> IndexSearcher {
        let reader: Arc<dyn IndexReader> = Arc::new(MultiReader::new(Vec::new(), false).unwrap());
        IndexSearcher::new(reader).unwrap()
    }

    /// `search(Query, int)` and `searchAfter(ScoreDoc, Query, int)` are
    /// virtual, and `search(Query, int)` reaches `searchAfter` virtually
    /// (`IndexSearcher.java:593-631`); `termStatistics` and
    /// `collectionStatistics` are virtual too (`IndexSearcher.java:1142-1157`),
    /// as `ShardSearchingTestBase.NodeState.ShardIndexSearcher` requires.
    #[test]
    fn shard_searcher_overrides_dispatch_as_java_virtual_calls() {
        let mut searcher = empty_searcher();
        let recording = Arc::new(Recording::default());
        searcher.set_overrides(Arc::clone(&recording) as Arc<dyn IndexSearcherOverrides>);
        let query = || Arc::new(MatchAllDocsQuery) as Arc<dyn Query>;
        searcher.search(query(), 3).unwrap();
        searcher.search_after(None, query(), 4).unwrap();
        let term = Term::new("body", crate::util::BytesRef::from_char_sequence("x"));
        let stats = searcher.term_statistics(&term, 2, 5).unwrap();
        assert_eq!((stats.doc_freq(), stats.total_term_freq()), (6, 15));
        assert!(searcher.collection_statistics("body").unwrap().is_none());
        assert_eq!(
            *recording
                .calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            [
                "search(3)",
                "searchAfter(false, 3)",
                "searchAfter(false, 4)",
                "termStatistics(2, 5)",
                "collectionStatistics(body)",
            ]
        );
    }

    /// Without overrides the four methods answer the inherited bodies, as
    /// before the dispatch existed.
    #[test]
    fn plain_searcher_answers_the_inherited_bodies() {
        let searcher = empty_searcher();
        let term = Term::new("body", crate::util::BytesRef::from_char_sequence("x"));
        let stats = searcher.term_statistics(&term, 2, 5).unwrap();
        let inherited = searcher.super_term_statistics(&term, 2, 5).unwrap();
        assert_eq!(
            (stats.doc_freq(), stats.total_term_freq()),
            (inherited.doc_freq(), inherited.total_term_freq())
        );
        assert!(searcher.term_statistics(&term, 0, 0).is_err());
        assert!(searcher.collection_statistics("body").unwrap().is_none());
        let hits = searcher
            .search(Arc::new(MatchAllDocsQuery) as Arc<dyn Query>, 1)
            .unwrap();
        assert_eq!(hits.score_docs.len(), 0);
    }
}
