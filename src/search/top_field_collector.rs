//! Sorted top-N collection, ported from
//! `org.apache.lucene.search.TopFieldCollector`.

#![deny(unsafe_code)]

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::error::{LuceneError, Result};
use crate::index::{sub_index_from_leaves, LeafReaderContext};
use crate::search::collection_terminated_exception::{CollectionError, CollectionResult};
use crate::search::collector::{Collector, LeafCollector};
use crate::search::comparators::int_comparator::{IntComparator, IntLeafComparator};
use crate::search::field_comparator::{is_relevance_comparator, SharedFieldComparator};
use crate::search::field_doc::FieldDoc;
use crate::search::field_value_hit_queue::{Entry, FieldValueHitQueue};
use crate::search::index_searcher::IndexSearcher;
use crate::search::leaf_field_comparator::LeafFieldComparator;
use crate::search::max_score_accumulator::MaxScoreAccumulator;
use crate::search::multi_leaf_field_comparator::MultiLeafFieldComparator;
use crate::search::query::Query;
use crate::search::scorable::Scorable;
use crate::search::score_caching_wrapping_scorer::ScoreCachingWrappingScorer;
use crate::search::score_doc::ScoreDoc;
use crate::search::score_mode::ScoreMode;
use crate::search::scorer::Scorer;
use crate::search::sort::{Sort, SortField};
use crate::search::top_docs_collector::TopDocsCollector;
use crate::search::top_field_docs::TopFieldDocs;
use crate::search::top_score_doc_collector::DocScoreEncoder;
use crate::search::total_hits::{TotalHits, TotalHitsRelation};

/// Returns whether a search sorted by `search_sort` may terminate early on a
/// segment sorted by `index_sort`.
///
/// Equivalent to the package-private
/// `TopFieldCollector.canEarlyTerminate(Sort, Sort)`.
pub fn can_early_terminate(search_sort: &Sort, index_sort: Option<&Sort>) -> bool {
    can_early_terminate_on_doc_id(search_sort)
        || can_early_terminate_on_prefix(search_sort, index_sort)
}

/// Equivalent to the private
/// `TopFieldCollector.canEarlyTerminateOnDocId(Sort)`.
fn can_early_terminate_on_doc_id(search_sort: &Sort) -> bool {
    match search_sort.fields().first() {
        Some(first) => *first == SortField::FIELD_DOC,
        None => false,
    }
}

/// Equivalent to the private
/// `TopFieldCollector.canEarlyTerminateOnPrefix(Sort, Sort)`: early
/// termination is possible when the search sort is a prefix of the index sort.
fn can_early_terminate_on_prefix(search_sort: &Sort, index_sort: Option<&Sort>) -> bool {
    match index_sort {
        None => false,
        Some(index_sort) => {
            let fields1 = search_sort.fields();
            let fields2 = index_sort.fields();
            if fields1.len() > fields2.len() {
                return false;
            }
            fields1 == &fields2[..fields1.len()]
        }
    }
}

/// A [`Collector`] that sorts by [`SortField`] using
/// [`FieldComparator`](crate::search::FieldComparator)s.
///
/// Equivalent to the abstract class
/// `org.apache.lucene.search.TopFieldCollector` and both of its package-private
/// subclasses. See
/// [`TopFieldCollectorManager`](crate::search::TopFieldCollectorManager) for
/// how to instantiate one with support for concurrency in
/// [`IndexSearcher`].
///
/// **Divergence from Lucene 10.6.1.** Java splits the collector into
/// `SimpleFieldCollector` and `PagingFieldCollector`, which differ only in
/// whether an `after` hit is set and in the extra top-value check that entails.
/// This port carries `after` as an [`Option`] and branches on it, exactly as
/// [`TopScoreDocCollector`](crate::search::TopScoreDocCollector) already does
/// for the same split; the collected hits are identical.
///
/// **Divergence from Lucene 10.6.1.** A Java collector is an object any number
/// of references can reach: `TopFieldCollectorManager.getCollectors()` hands
/// back the very collectors the search is filling. Rust forbids that alias
/// for an owned value, so this type is a handle over shared state. Each
/// handle the manager keeps (see
/// [`TopFieldCollectorManager::get_collectors`](crate::search::TopFieldCollectorManager::get_collectors))
/// sees what the search did through the handle it was given; a leaf
/// collector locks the state for the leaf it collects, exactly as long as it
/// borrowed the collector before. Using another handle to the same collector
/// — one from `get_collectors()` — while such a leaf collector is alive
/// waits for the lock: on another thread until the leaf collector is
/// dropped, and on the same thread forever, because `std::sync::Mutex` is
/// not re-entrant. `Mutex::lock` documents that a second lock on the
/// holding thread never returns and leaves a deadlock or a panic
/// unspecified; measured on Linux with rustc 1.99.1, it deadlocks.
///
/// Lucene runs each collector of a search on its own executor task and
/// reduces them on the calling thread (`IndexSearcher.java:764-796`); only the
/// manager's `newCollector()` is single-threaded
/// (`TopFieldCollectorManager.java:66-69`). The state is therefore behind a
/// `Mutex` in an `Arc`, so that a handle is `Send` and `Sync` exactly when the
/// state is `Send`. Today it is not: [`FieldComparator`](crate::search::FieldComparator)
/// carries no `Send` bound, so neither does the hit queue that holds the
/// comparators — which was already true of this type before handles existed.
#[derive(Debug)]
pub struct TopFieldCollector {
    state: SharedCollectorState<TopFieldCollectorState>,
}

/// How a [`TopFieldCollector`]'s state is shared between its handles: `Send`
/// and `Sync` whenever the state is `Send`.
pub(crate) type SharedCollectorState<S> = Arc<Mutex<S>>;

/// The state of a [`TopFieldCollector`], shared by every handle to it.
#[derive(Debug)]
struct TopFieldCollectorState {
    sort: Sort,
    queue: FieldValueHitQueue,
    after: Option<FieldDoc>,
    /// The number of hits collected on the current page.
    ///
    /// Equivalent to `PagingFieldCollector.collectedHits`.
    collected_hits: i32,
    num_hits: i32,
    total_hits_threshold: i32,
    can_set_min_score: bool,
    /// An accumulator that maintains the maximum of the segments' minimum
    /// competitive scores.
    min_score_acc: Option<Arc<MaxScoreAccumulator>>,
    /// The current local minimum competitive score already propagated to the
    /// underlying scorer.
    min_competitive_score: f32,
    bottom: Option<Entry>,
    queue_full: bool,
    doc_base: i32,
    needs_scores: bool,
    score_mode: ScoreMode,
    total_hits: i32,
    total_hits_relation: TotalHitsRelation,
}

impl TopFieldCollector {
    /// Creates a collector keeping `num_hits` candidates, sorted by `sort`.
    ///
    /// Equivalent to the private
    /// `TopFieldCollector(FieldValueHitQueue, int, int, boolean, MaxScoreAccumulator)`
    /// constructor plus the `SimpleFieldCollector` and `PagingFieldCollector`
    /// ones. It is public here because Rust has no package visibility;
    /// [`TopFieldCollectorManager`](crate::search::TopFieldCollectorManager) is
    /// still the intended way to build one.
    ///
    /// When `after` is set, every comparator is told the top value it carries,
    /// which is what makes the collector page.
    pub fn new(
        sort: Sort,
        mut queue: FieldValueHitQueue,
        after: Option<FieldDoc>,
        num_hits: i32,
        total_hits_threshold: i32,
        min_score_acc: Option<Arc<MaxScoreAccumulator>>,
    ) -> Self {
        let needs_scores = sort.needs_scores();
        let num_comparators = queue.get_comparators().len();
        let first_is_relevance = is_relevance_comparator(queue.get_comparators()[0].as_ref());
        let reverse_mul = queue.get_reverse_mul()[0];

        let (score_mode, can_set_min_score) = if first_is_relevance
            && reverse_mul == 1 // the natural sort is preserved (descending relevance)
            && total_hits_threshold != i32::MAX
        {
            (ScoreMode::TOP_SCORES, true)
        } else if total_hits_threshold != i32::MAX {
            (
                if needs_scores {
                    ScoreMode::TOP_DOCS_WITH_SCORES
                } else {
                    ScoreMode::TOP_DOCS
                },
                false,
            )
        } else {
            (
                if needs_scores {
                    ScoreMode::COMPLETE
                } else {
                    ScoreMode::COMPLETE_NO_SCORES
                },
                false,
            )
        };

        if let Some(after) = after.as_ref() {
            // Tell all comparators their top value.
            if let Some(fields) = after.fields.as_ref() {
                for (i, comparator) in queue.get_comparators_mut().iter_mut().enumerate() {
                    if let Some(value) = fields.get(i) {
                        comparator.set_top_value(value.clone());
                    }
                }
            }
        }
        debug_assert!(num_comparators >= 1);

        let state = TopFieldCollectorState {
            sort,
            queue,
            after,
            collected_hits: 0,
            num_hits,
            total_hits_threshold: total_hits_threshold.max(num_hits),
            can_set_min_score,
            min_score_acc,
            min_competitive_score: 0.0,
            bottom: None,
            queue_full: false,
            doc_base: 0,
            needs_scores,
            score_mode,
            total_hits: 0,
            total_hits_relation: TotalHitsRelation::EQUAL_TO,
        };
        let state = Arc::new(Mutex::new(state));
        Self { state }
    }

    /// Returns another handle to this same collector.
    ///
    /// What a second Java reference to the collector is: the manager keeps
    /// one for every collector it creates, so that
    /// [`TopFieldCollectorManager::get_collectors`](crate::search::TopFieldCollectorManager::get_collectors)
    /// can hand back the collectors the search filled.
    pub(crate) fn share(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
        }
    }

    /// Locks the shared state. A panic while it was held leaves the state as
    /// far as that collection got, which is still a valid collector state.
    fn lock(&self) -> MutexGuard<'_, TopFieldCollectorState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The number of hits this collector counts accurately.
    ///
    /// Equivalent to reading the package-private `totalHitsThreshold` field.
    pub fn total_hits_threshold(&self) -> i32 {
        self.lock().total_hits_threshold
    }

    /// Returns the accumulator of the minimum competitive score this collector
    /// shares with its siblings, if any.
    ///
    /// Equivalent to reading the package-private `minScoreAcc` field.
    pub fn min_score_acc(&self) -> Option<Arc<MaxScoreAccumulator>> {
        self.lock().min_score_acc.clone()
    }

    /// Returns whether collection terminated early.
    ///
    /// Equivalent to `TopFieldCollector.isEarlyTerminated()`.
    pub fn is_early_terminated(&self) -> bool {
        self.lock().total_hits_relation == TotalHitsRelation::GREATER_THAN_OR_EQUAL_TO
    }

    /// Populates the [`scores`](crate::search::ScoreDoc::score) of the given
    /// hits.
    ///
    /// Equivalent to the static
    /// `TopFieldCollector.populateScores(ScoreDoc[], IndexSearcher, Query)`.
    ///
    /// * `top_docs` — the hits to populate, which are rewritten in place;
    /// * `searcher` — the searcher that computed them;
    /// * `query` — the query that computed them.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when there is evidence that the
    /// hits were computed against a different searcher or a different query,
    /// and propagates any I/O error raised while scoring.
    pub fn populate_scores(
        top_docs: &mut [ScoreDoc],
        searcher: &IndexSearcher,
        query: Arc<dyn Query>,
    ) -> Result<()> {
        // Sort the hits in doc-ID order. Java clones the array first because it
        // sorts a caller-owned array; this port sorts the slice the caller
        // handed over, which is the same slice whose scores it fills in.
        let mut order: Vec<usize> = (0..top_docs.len()).collect();
        order.sort_by_key(|&i| top_docs[i].doc);

        let rewritten = searcher.rewrite(query)?;
        let weight = searcher.create_weight(rewritten, ScoreMode::COMPLETE, 1.0)?;
        let contexts = Arc::clone(searcher.get_index_reader()).leaves()?;
        let max_doc = searcher.get_index_reader().max_doc();

        let mut current_context: Option<Arc<LeafReaderContext>> = None;
        let mut current_scorer: Option<Box<dyn Scorer>> = None;
        for &i in &order {
            let doc = top_docs[i].doc;
            let needs_new_context = match current_context.as_ref() {
                None => true,
                Some(context) => doc >= context.doc_base() + context.leaf_reader().max_doc(),
            };
            if needs_new_context {
                if doc < 0 || doc >= max_doc {
                    return Err(LuceneError::illegal_argument(format!(
                        "Index {doc} out of bounds for length {max_doc}"
                    )));
                }
                let new_context_index = sub_index_from_leaves(doc, &contexts);
                let context = Arc::clone(&contexts[new_context_index as usize]);
                let scorer_supplier = weight.scorer_supplier(&context)?;
                let Some(mut scorer_supplier) = scorer_supplier else {
                    return Err(LuceneError::illegal_argument(format!(
                        "Doc id {doc} doesn't match the query"
                    )));
                };
                // Random access.
                current_scorer = Some(scorer_supplier.get(1)?);
                current_context = Some(context);
            }
            let context = current_context
                .as_ref()
                .expect("INVARIANT: a context was just installed");
            let scorer = current_scorer
                .as_mut()
                .expect("INVARIANT: a scorer was just installed");
            let leaf_doc = doc - context.doc_base();
            debug_assert!(leaf_doc >= 0);
            let advanced = scorer.iterator().advance(leaf_doc)?;
            if leaf_doc != advanced {
                return Err(LuceneError::illegal_argument(format!(
                    "Doc id {doc} doesn't match the query"
                )));
            }
            top_docs[i].score = scorer.score()?;
        }
        Ok(())
    }
}

impl TopFieldCollectorState {
    /// Equivalent to `TopFieldCollector.updateGlobalMinCompetitiveScore(Scorable)`.
    fn update_global_min_competitive_score(&mut self, scorer: &mut dyn Scorable) -> Result<()> {
        let Some(acc) = self.min_score_acc.as_ref() else {
            debug_assert!(false, "minScoreAcc must be present");
            return Ok(());
        };
        if !self.can_set_min_score {
            return Ok(());
        }
        // The global maximum score can be checked even if the local queue is
        // not full or the threshold is not reached on the local competitor: the
        // fact that there is a shared minimum competitive score implies that one
        // of the collectors hit its totalHitsThreshold already.
        let max_min_score = acc.get_raw();
        if max_min_score != i64::MIN {
            let score = DocScoreEncoder::to_score(max_min_score);
            if score > self.min_competitive_score {
                scorer.set_min_competitive_score(score)?;
                self.min_competitive_score = score;
                self.total_hits_relation = TotalHitsRelation::GREATER_THAN_OR_EQUAL_TO;
            }
        }
        Ok(())
    }

    /// Equivalent to `TopFieldCollector.updateMinCompetitiveScore(Scorable)`.
    fn update_min_competitive_score(&mut self, scorer: &mut dyn Scorable) -> Result<()> {
        if self.can_set_min_score && self.queue_full && self.total_hits > self.total_hits_threshold
        {
            let bottom = self
                .bottom
                .expect("INVARIANT: the queue is full, so a bottom entry exists");
            let min_score = self.queue.get_comparators()[0]
                .value(bottom.slot)
                .as_float()
                .expect("INVARIANT: canSetMinScore implies the first comparator is a RelevanceComparator");
            if min_score > self.min_competitive_score {
                scorer.set_min_competitive_score(min_score)?;
                self.min_competitive_score = min_score;
                self.total_hits_relation = TotalHitsRelation::GREATER_THAN_OR_EQUAL_TO;
                if let Some(acc) = self.min_score_acc.as_ref() {
                    acc.accumulate(DocScoreEncoder::encode(self.doc_base, min_score));
                }
            }
        }
        Ok(())
    }

    /// Equivalent to the `final TopFieldCollector.add(int, int)`.
    fn add(&mut self, slot: i32, doc: i32) {
        let doc_base = self.doc_base;
        self.bottom = self.queue.add(Entry::new(slot, doc_base + doc));
        // The queue is full either when totalHits == numHits, in which case
        // slot = totalHits - 1, or when collectedHits == numHits (hits on the
        // current page) and slot = collectedHits - 1.
        debug_assert!(slot < self.num_hits);
        self.queue_full = slot == self.num_hits - 1;
    }

    /// Equivalent to the `final TopFieldCollector.updateBottom(int)`.
    fn update_bottom(&mut self, doc: i32) {
        // bottom.score is already set to NaN in add().
        let doc_base = self.doc_base;
        self.queue.set_top_doc(doc_base + doc);
        self.bottom = self.queue.update_top();
    }
}

impl Collector for TopFieldCollector {
    fn score_mode(&self) -> ScoreMode {
        self.lock().score_mode
    }

    fn get_leaf_collector<'a>(
        &'a mut self,
        context: &LeafReaderContext,
    ) -> CollectionResult<Box<dyn LeafCollector + 'a>> {
        let mut parent = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let state = &mut *parent;
        // Whether the search sort is a prefix of the index sort is decided per
        // segment: a `MultiReader` may combine segments with different index
        // sorts, so the answer cannot be kept across leaves (GITHUB#14399).
        let search_sort_part_of_index_sort =
            can_early_terminate(&state.sort, context.leaf_reader().get_meta_data().sort());
        // `queue.getComparators(context)`, wrapped in a
        // `MultiLeafFieldComparator` when there are several.
        // PERF: a single int sort field gets its concrete leaf comparator, so
        // that the per-document calls dispatch statically (rmp #680; Java's
        // JIT inlines the monomorphic `comparator` call site). The leaf
        // comparator is built exactly as `getComparators(context)` builds it.
        let single_int = match state.queue.get_comparators() {
            [only] => only
                .as_any()
                .downcast_ref::<SharedFieldComparator<IntComparator>>()
                .map(|int| int.int_leaf_comparator(context))
                .transpose()?,
            _ => None,
        };
        let reverse_mul = state.queue.get_reverse_mul().to_vec();
        // When the search sort is part of this segment's index sort, early
        // termination handles the segment and skipping work in the comparators
        // is redundant. Java disables it after it built the
        // `MultiLeafFieldComparator`, through the array both share; here the
        // comparators move into that type, so it happens just before.
        let (comparator, reverse_mul) = if let Some(mut int) = single_int {
            if search_sort_part_of_index_sort {
                int.disable_skipping();
            }
            (LeafComparator::Int(Box::new(int)), reverse_mul[0])
        } else {
            let mut comparators = state.queue.get_leaf_comparators(context)?;
            if search_sort_part_of_index_sort {
                for comparator in &mut comparators {
                    comparator.disable_skipping();
                }
            }
            if comparators.len() == 1 {
                (
                    LeafComparator::Dyn(
                        comparators
                            .pop()
                            .expect("INVARIANT: exactly one comparator was just counted"),
                    ),
                    reverse_mul[0],
                )
            } else {
                (
                    LeafComparator::Dyn(Box::new(MultiLeafFieldComparator::new(
                        comparators,
                        reverse_mul,
                    )?)),
                    1,
                )
            }
        };

        // Reset the minimum competitive score.
        state.min_competitive_score = 0.0;
        state.doc_base = context.doc_base();
        let doc_base = state.doc_base;
        let after_doc = state
            .after
            .as_ref()
            .map(|after| after.score_doc.doc - doc_base);

        let needs_scores = state.needs_scores;
        let collector = TopFieldLeafCollector {
            parent,
            comparator,
            reverse_mul,
            search_sort_part_of_index_sort,
            after_doc,
            collected_all_competitive_hits: false,
        };
        if needs_scores {
            // Score-based comparators may need to call score() several times —
            // once for the comparison, and once to copy the score into the
            // priority queue.
            Ok(Box::new(ScoreCachingWrappingScorer::wrap(collector)))
        } else {
            Ok(Box::new(collector))
        }
    }
}

impl TopDocsCollector for TopFieldCollector {
    type Hit = FieldDoc;
    type Docs = TopFieldDocs;

    fn total_hits(&self) -> i32 {
        self.lock().total_hits
    }

    fn total_hits_relation(&self) -> TotalHitsRelation {
        self.lock().total_hits_relation
    }

    fn pq_size(&self) -> usize {
        self.lock().queue.size()
    }

    /// Equivalent to `pq.pop()` followed by `queue.fillFields(...)`, which is
    /// what `TopFieldCollector.populateResults` does with each popped entry.
    fn pop(&mut self) -> Option<FieldDoc> {
        let mut state = self.lock();
        let entry = state.queue.pop()?;
        Some(state.queue.fill_fields(&entry))
    }

    /// Equivalent to `TopFieldCollector.newTopDocs(ScoreDoc[], int)`, which
    /// returns a [`TopFieldDocs`] carrying the sort fields.
    ///
    /// # Errors
    ///
    /// Propagates the [`TotalHits`] validation error, which cannot trigger for
    /// a non-negative hit count.
    fn new_top_docs(&self, results: Option<Vec<FieldDoc>>, _start: i32) -> Result<TopFieldDocs> {
        let state = self.lock();
        Ok(TopFieldDocs::new(
            TotalHits::new(i64::from(state.total_hits), state.total_hits_relation)?,
            results.unwrap_or_default(),
            state.queue.get_fields().to_vec(),
        ))
    }
}

/// The per-leaf half of a [`TopFieldCollector`].
///
/// Equivalent to the abstract inner class
/// `TopFieldCollector.TopFieldLeafCollector` together with the two anonymous
/// subclasses that `SimpleFieldCollector.getLeafCollector` and
/// `PagingFieldCollector.getLeafCollector` return.
/// `TopFieldLeafCollector.comparator`, with the int leaf comparator held as its
/// concrete type.
///
/// **Internal deviation.** Java holds a `LeafFieldComparator` and relies on the
/// JIT to inline the monomorphic call site; here the single-int-field case is
/// a separate variant whose calls dispatch statically. Every other sort goes
/// through the trait object, as before.
enum LeafComparator {
    Int(Box<IntLeafComparator>),
    Dyn(Box<dyn LeafFieldComparator>),
}

impl LeafComparator {
    #[inline]
    fn set_bottom(&mut self, slot: i32) -> Result<()> {
        match self {
            Self::Int(c) => c.set_bottom(slot),
            Self::Dyn(c) => c.set_bottom(slot),
        }
    }

    #[inline]
    fn compare_bottom(&mut self, doc: i32, scorer: &mut dyn Scorable) -> Result<i32> {
        match self {
            Self::Int(c) => c.compare_bottom(doc, scorer),
            Self::Dyn(c) => c.compare_bottom(doc, scorer),
        }
    }

    #[inline]
    fn compare_top(&mut self, doc: i32, scorer: &mut dyn Scorable) -> Result<i32> {
        match self {
            Self::Int(c) => c.compare_top(doc, scorer),
            Self::Dyn(c) => c.compare_top(doc, scorer),
        }
    }

    #[inline]
    fn copy(&mut self, slot: i32, doc: i32, scorer: &mut dyn Scorable) -> Result<()> {
        match self {
            Self::Int(c) => c.copy(slot, doc, scorer),
            Self::Dyn(c) => c.copy(slot, doc, scorer),
        }
    }

    fn set_scorer(&mut self, scorer: &mut dyn Scorable) -> Result<()> {
        match self {
            Self::Int(c) => c.set_scorer(scorer),
            Self::Dyn(c) => c.set_scorer(scorer),
        }
    }

    fn competitive_iterator(&mut self) -> Result<Option<crate::search::CompetitiveIterator>> {
        match self {
            Self::Int(c) => c.competitive_iterator(),
            Self::Dyn(c) => c.competitive_iterator(),
        }
    }

    fn set_hits_threshold_reached(&mut self) -> Result<()> {
        match self {
            Self::Int(c) => c.set_hits_threshold_reached(),
            Self::Dyn(c) => c.set_hits_threshold_reached(),
        }
    }
}

struct TopFieldLeafCollector<'a> {
    /// The collector's state, locked for as long as this leaf is collected.
    parent: MutexGuard<'a, TopFieldCollectorState>,
    /// The leaf comparator of the sort, or the `MultiLeafFieldComparator`
    /// over the leaf comparators of a multi-field sort.
    ///
    /// Equivalent to `TopFieldLeafCollector.comparator`.
    comparator: LeafComparator,
    /// `reverseMul[0]` for a single comparator, `1` for the
    /// `MultiLeafFieldComparator`, which applies the multipliers itself.
    ///
    /// Equivalent to `TopFieldLeafCollector.reverseMul`.
    reverse_mul: i32,
    /// Whether the search sort is a prefix of this segment's index sort,
    /// decided per segment.
    ///
    /// Equivalent to `TopFieldLeafCollector.searchSortPartOfIndexSort`.
    search_sort_part_of_index_sort: bool,
    /// The `after` hit rebased on the current leaf, when paging.
    ///
    /// Equivalent to `final int afterDoc = after.doc - docBase`.
    after_doc: Option<i32>,
    /// Whether every competitive hit of this leaf has already been collected.
    ///
    /// Equivalent to `TopFieldLeafCollector.collectedAllCompetitiveHits`.
    collected_all_competitive_hits: bool,
}

impl std::fmt::Debug for TopFieldLeafCollector<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TopFieldLeafCollector")
            .field("after_doc", &self.after_doc)
            .finish_non_exhaustive()
    }
}

impl TopFieldLeafCollector<'_> {
    /// Equivalent to `TopFieldLeafCollector.countHit()`.
    // PERF: per-document path of `collect`, kept in the doc loop (rmp #680).
    #[inline(always)]
    fn count_hit(&mut self, scorer: &mut dyn Scorable) -> Result<()> {
        self.parent.total_hits += 1;
        let hit_count_so_far = self.parent.total_hits;

        if let Some(acc) = self.parent.min_score_acc.as_ref() {
            let mod_interval = acc.mod_interval();
            if (i64::from(hit_count_so_far) & mod_interval) == 0 {
                self.parent.update_global_min_competitive_score(scorer)?;
            }
        }
        if !self.parent.score_mode.is_exhaustive()
            && self.parent.total_hits_relation == TotalHitsRelation::EQUAL_TO
            && self.parent.total_hits > self.parent.total_hits_threshold
        {
            // The hits threshold was reached for the first time; notify the
            // comparator about it.
            self.comparator.set_hits_threshold_reached()?;
            self.parent.total_hits_relation = TotalHitsRelation::GREATER_THAN_OR_EQUAL_TO;
        }
        Ok(())
    }

    /// Equivalent to `TopFieldLeafCollector.thresholdCheck(int)`.
    #[inline(always)]
    fn threshold_check(&mut self, doc: i32, scorer: &mut dyn Scorable) -> CollectionResult<bool> {
        if self.collected_all_competitive_hits
            || self.reverse_mul * self.comparator.compare_bottom(doc, scorer)? <= 0
        {
            // Since docs are visited in doc ID order, a comparison of 0 means
            // this document is larger than anything else in the queue and
            // therefore not competitive.
            if self.search_sort_part_of_index_sort {
                if self.parent.total_hits > self.parent.total_hits_threshold {
                    self.parent.total_hits_relation = TotalHitsRelation::GREATER_THAN_OR_EQUAL_TO;
                    return Err(CollectionError::CollectionTerminated);
                }
                self.collected_all_competitive_hits = true;
            } else if self.parent.total_hits_relation == TotalHitsRelation::EQUAL_TO {
                // The minimum competitive score can start being set here, the
                // first time the threshold is reached.
                self.parent.update_min_competitive_score(scorer)?;
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// Equivalent to `TopFieldLeafCollector.collectCompetitiveHit(int)`.
    ///
    /// PERF: kept out of line, with [`collect_any_hit`](Self::collect_any_hit),
    /// so that [`collect`](LeafCollector::collect), inlined into the doc loop of
    /// `collect_stream`, carries only the counting and threshold path every
    /// document takes (rmp #680).
    #[inline(never)]
    fn collect_competitive_hit(&mut self, doc: i32, scorer: &mut dyn Scorable) -> Result<()> {
        // This hit is competitive: replace the bottom element of the queue and
        // adjust the top.
        let bottom_slot = self
            .parent
            .bottom
            .expect("INVARIANT: the queue is full, so a bottom entry exists")
            .slot;
        self.comparator.copy(bottom_slot, doc, scorer)?;
        self.parent.update_bottom(doc);
        let bottom_slot = self
            .parent
            .bottom
            .expect("INVARIANT: updateBottom leaves a bottom entry")
            .slot;
        self.comparator.set_bottom(bottom_slot)?;
        self.parent.update_min_competitive_score(scorer)
    }

    /// Equivalent to `TopFieldLeafCollector.collectAnyHit(int, int)`.
    #[inline(never)]
    fn collect_any_hit(
        &mut self,
        doc: i32,
        hits_collected: i32,
        scorer: &mut dyn Scorable,
    ) -> Result<()> {
        // Startup transient: the queue has not gathered numHits yet.
        let slot = hits_collected - 1;
        // Copy the hit into the queue.
        self.comparator.copy(slot, doc, scorer)?;
        self.parent.add(slot, doc);
        if self.parent.queue_full {
            let bottom_slot = self
                .parent
                .bottom
                .expect("INVARIANT: a full queue has a bottom entry")
                .slot;
            self.comparator.set_bottom(bottom_slot)?;
            self.parent.update_min_competitive_score(scorer)?;
        }
        Ok(())
    }
}

impl LeafCollector for TopFieldLeafCollector<'_> {
    fn set_scorer(&mut self, scorer: &mut dyn Scorable) -> Result<()> {
        self.comparator.set_scorer(scorer)?;
        if self.parent.min_score_acc.is_none() {
            self.parent.update_min_competitive_score(scorer)
        } else {
            self.parent.update_global_min_competitive_score(scorer)
        }
    }

    // PERF: `#[inline]` alone left the call in the `collect_stream` loop.
    #[inline(always)]
    fn collect(&mut self, doc: i32, scorer: &mut dyn Scorable) -> CollectionResult<()> {
        self.count_hit(scorer)?;
        match self.after_doc {
            None => {
                if self.parent.queue_full {
                    if self.threshold_check(doc, scorer)? {
                        return Ok(());
                    }
                    self.collect_competitive_hit(doc, scorer)?;
                } else {
                    let total_hits = self.parent.total_hits;
                    self.collect_any_hit(doc, total_hits, scorer)?;
                }
            }
            Some(after_doc) => {
                if self.parent.queue_full && self.threshold_check(doc, scorer)? {
                    return Ok(());
                }
                let top_cmp = self.reverse_mul * self.comparator.compare_top(doc, scorer)?;
                if top_cmp > 0 || (top_cmp == 0 && doc <= after_doc) {
                    // Already collected on a previous page. Check whether the
                    // hits threshold is reached and the competitive score can be
                    // updated, which is necessary to account for a possible
                    // update to the global minimum competitive score.
                    if self.parent.total_hits_relation == TotalHitsRelation::EQUAL_TO {
                        self.parent.update_min_competitive_score(scorer)?;
                    }
                    return Ok(());
                }
                if self.parent.queue_full {
                    self.collect_competitive_hit(doc, scorer)?;
                } else {
                    self.parent.collected_hits += 1;
                    let collected_hits = self.parent.collected_hits;
                    self.collect_any_hit(doc, collected_hits, scorer)?;
                }
            }
        }
        Ok(())
    }

    fn competitive_iterator(&mut self) -> Result<Option<crate::search::CompetitiveIterator>> {
        self.comparator.competitive_iterator()
    }
}
