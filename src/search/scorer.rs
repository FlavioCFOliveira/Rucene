//! Scorers, ported from `org.apache.lucene.search.Scorer` and
//! `org.apache.lucene.search.FilterScorer`.

#![deny(unsafe_code)]

use crate::error::Result;
use crate::index::DocAndFloatFeatureBuffer;
use crate::search::collection_terminated_exception::CollectionResult;
use crate::search::collector::LeafCollector;
use crate::search::doc_id_set_iterator::{DocIdSetIterator, NO_MORE_DOCS};
use crate::search::scorable::{ChildScorable, Scorable};
use crate::search::two_phase_iterator::{ScorerIterator, TwoPhaseIterator};
use crate::util::Bits;

/// Common scoring functionality for the different types of queries.
///
/// Equivalent to the abstract class `org.apache.lucene.search.Scorer`, which
/// extends `Scorable`. A scorer exposes an [`iterator`](Self::iterator) over
/// the documents matching a query in increasing order of doc ID.
pub trait Scorer: Scorable {
    /// This scorer's `toString()`. No scorer of Lucene declares one, so that
    /// it is `java.lang.Object.toString()`: see
    /// [`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in).
    ///
    /// The default names the Rust type; an implementation porting a Lucene
    /// class overrides it with that class's binary name.
    fn scorer_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(std::any::type_name::<Self>())
    }

    /// Returns this scorer as [`Any`](std::any::Any), so that a caller can
    /// test its concrete type, or `None` when the type does not take part in
    /// such a test.
    ///
    /// **Divergence from Lucene 10.6.1.** Java tests a scorer's class with
    /// `instanceof` (`TestBooleanQuery.testConjunctionPropagatesApproximations`
    /// and its siblings check `scorer instanceof ConjunctionScorer`). Rust
    /// cannot downcast a `dyn Scorer`, so the escape hatch is declared in the
    /// shape of [`BulkScorer::as_any`](crate::search::BulkScorer::as_any); its
    /// default answers `None`, Java's `false` branch, and a type that is
    /// tested overrides it.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }

    /// Returns this scorer as a mutable [`Any`](std::any::Any), for the casts
    /// after which Java calls a mutating method, or `None` when the type does
    /// not take part in such a cast.
    ///
    /// Java casts a scorer to its class and then advances its state
    /// (`TestSloppyPhraseQuery.MaxFreqCollector.collect` casts to
    /// `PhraseScorer` and calls `matcher.nextMatch()`); this is the mutable
    /// counterpart of [`as_any`](Self::as_any), with the same default.
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        None
    }

    /// This scorer by value as [`Any`](std::any::Any), for a caller that
    /// [`as_any`](Self::as_any) told the concrete type and that keeps the
    /// scorer by that type, as
    /// [`PostingsEnum::into_any`](crate::index::PostingsEnum::into_any) does
    /// for a postings enum. A type that answers here answers with itself.
    #[doc(hidden)]
    fn into_any(self: Box<Self>) -> Option<Box<dyn std::any::Any>> {
        None
    }

    /// `approximation.advance(target)`, where `approximation` is the two-phase
    /// approximation when this scorer has one and its iterator otherwise, as
    /// `DisiWrapper.approximation` is (`DisiWrapper.java:67-78`).
    ///
    /// **This has no counterpart in Lucene.** Java keeps the approximation in
    /// a field and makes one interface call; here the view is derived from the
    /// scorer on each call. As a method of the trait the derivation is
    /// compiled once per scorer, with direct calls. None should override it
    /// with another result.
    #[doc(hidden)]
    fn advance_approximation(&mut self, target: i32) -> Result<i32> {
        if let Some(two_phase) = self.two_phase_iterator() {
            return two_phase.advance_approximation(target);
        }
        self.iterator().advance(target)
    }

    /// The loop of `DefaultBulkScorer.scoreTwoPhaseIterator` (`Weight.java:303-315`)
    /// over this scorer, from its current document up to `max`, or `None` to
    /// leave it to the bulk scorer.
    ///
    /// **This has no counterpart in Lucene**, whose JIT compiles the loop for
    /// the concrete class of the scorer. An override makes the same calls in
    /// the same order through the concrete types.
    #[doc(hidden)]
    fn score_two_phase(
        &mut self,
        _collector: &mut dyn LeafCollector,
        _accept_docs: Option<&dyn Bits>,
        _max: i32,
    ) -> Option<CollectionResult<()>> {
        None
    }

    /// Returns this scorer viewed as an [`IndriScorer`](crate::search::IndriScorer), or `None` when it is
    /// not one.
    ///
    /// **Divergence from Lucene 10.6.1.** Java writes
    /// `scorer instanceof IndriScorer indriScorer` in
    /// `IndriAndScorer.scoreDoc`, which is how an Indri disjunction decides
    /// which of its sub-scorers carry a boost and a smoothing score. Rust
    /// cannot downcast a `dyn Scorer`, so the test is declared as a method
    /// whose default answers `None` — Java's `false` branch — and
    /// [`IndriDisjunctionScorer`](crate::search::IndriDisjunctionScorer)
    /// overrides it.
    fn as_indri_scorer(&mut self) -> Option<&mut dyn crate::search::indri_scorer::IndriScorer> {
        None
    }

    /// Returns the doc ID that is currently being scored.
    ///
    /// Equivalent to `Scorer.docID()`.
    fn doc_id(&self) -> i32;

    /// Returns an iterator over the matching documents.
    ///
    /// Equivalent to `Scorer.iterator()`. The returned iterator is positioned
    /// on `-1` if no documents have been scored yet, on [`NO_MORE_DOCS`] if all
    /// documents have been scored already, and on the last scored document
    /// otherwise.
    ///
    /// As in Java the returned iterator is a *view*: its state is the scorer's
    /// state, so calling this method several times returns iterators that agree
    /// with each other. Rust expresses the view as a borrow of the scorer
    /// rather than as an independent object.
    fn iterator(&mut self) -> &mut dyn DocIdSetIterator;

    /// The object [`iterator`](Self::iterator) returns, lent immutably, for
    /// the `instanceof` tests Java makes on `scorer.iterator()`
    /// (`AcceptDocs.createBitSet`'s `instanceof BitSetIterator`, for one).
    /// `None` when the scorer cannot lend it without `&mut`, which answers
    /// those tests as a wrapper would.
    fn iterator_ref(&self) -> Option<&dyn DocIdSetIterator> {
        None
    }

    /// Optionally returns a [`TwoPhaseIterator`] view of this scorer, or `None`
    /// when two-phase iteration is not supported.
    ///
    /// Equivalent to `Scorer.twoPhaseIterator()`, which returns `null` by
    /// default. The returned iterator's
    /// [`approximation`](TwoPhaseIterator::approximation) must advance
    /// synchronously with [`iterator`](Self::iterator): advancing one advances
    /// the other. Implementing this method is typically useful on scorers with
    /// a high per-document overhead for confirming matches.
    fn two_phase_iterator(&mut self) -> Option<&mut dyn TwoPhaseIterator> {
        None
    }

    /// Advances to the block of documents that contains `target` in order to
    /// get scoring information about that block.
    ///
    /// Equivalent to `Scorer.advanceShallow(int)`, which returns
    /// [`NO_MORE_DOCS`] by default. This method is implicitly called by
    /// [`DocIdSetIterator::advance`] and [`DocIdSetIterator::next_doc`] on the
    /// returned doc ID. Calling it does not modify the current
    /// [`doc_id`](Self::doc_id). It returns a number that is greater than or
    /// equal to all documents contained in the current block, but less than any
    /// doc ID of the next block. `target` must be `>=` [`doc_id`](Self::doc_id)
    /// as well as all targets passed to this method so far.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the block metadata.
    fn advance_shallow(&mut self, _target: i32) -> Result<i32> {
        Ok(NO_MORE_DOCS)
    }

    /// Returns the maximum score that documents between the last `target` this
    /// scorer was [shallow-advanced](Self::advance_shallow) to, included, and
    /// `up_to`, included, may have.
    ///
    /// Equivalent to `Scorer.getMaxScore(int)`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the impacts.
    fn get_max_score(&mut self, up_to: i32) -> Result<f32>;

    /// Returns a new batch of doc IDs and scores, starting at the current doc
    /// ID and ending before `up_to`.
    ///
    /// Equivalent to `Scorer.nextDocsAndScores(int, Bits,
    /// DocAndFloatFeatureBuffer)`. Because it starts on the current doc ID, it
    /// is illegal to call this method when [`doc_id`](Self::doc_id) is `-1`. An
    /// empty result indicates that there are no postings left between the
    /// current doc ID and `up_to`.
    ///
    /// Implementations should ideally fill the buffer with between 8 and a
    /// couple of hundred entries, to keep heap requirements contained while
    /// still being large enough for operations on the buffer to vectorise. When
    /// this scorer exposes a [`two_phase_iterator`](Self::two_phase_iterator),
    /// it must be positioned on a matching document before this method is
    /// called.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while iterating or scoring.
    fn next_docs_and_scores(
        &mut self,
        up_to: i32,
        live_docs: Option<&dyn Bits>,
        buffer: &mut DocAndFloatFeatureBuffer,
    ) -> Result<()> {
        let batch_size = 64; // arbitrary
        buffer.grow_no_copy(batch_size);
        let mut size = 0;
        let mut doc = self.doc_id();
        while doc < up_to && size < batch_size {
            if live_docs.is_none_or(|bits| bits.get(doc as usize)) {
                buffer.docs[size] = doc;
                buffer.features[size] = self.score()?;
                size += 1;
            }
            doc = self.iterator().next_doc()?;
        }
        buffer.size = size;
        Ok(())
    }
}

/// A [`Scorable`] view of a borrowed [`Scorer`] that keeps its `Scorer`
/// identity: [`Scorable::as_scorer`] answers the scorer.
///
/// **Divergence from Lucene 10.6.1.** Java hands the `Scorer` itself to
/// `LeafCollector.setScorer`/`collect`, and a collector may test it with
/// `instanceof Scorer`. Upcasting a `&mut dyn Scorer` to a `&mut dyn Scorable`
/// keeps the concrete scorer's own [`Scorable::as_scorer`], which is `None`
/// unless that scorer overrides it, so the bulk scorers
/// that pass a `Scorer` to a collector (`DefaultBulkScorer`,
/// `ConstantScoreBulkScorer`, `BooleanScorer`'s single-clause window) pass this
/// view instead. Every other call is forwarded unchanged.
pub struct ScorerAsScorable<'a> {
    scorer: &'a mut dyn Scorer,
}

impl<'a> ScorerAsScorable<'a> {
    /// Wraps the given scorer.
    pub fn new(scorer: &'a mut dyn Scorer) -> Self {
        Self { scorer }
    }
}

impl std::fmt::Debug for ScorerAsScorable<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ScorerAsScorable")
    }
}

impl Scorable for ScorerAsScorable<'_> {
    fn score(&mut self) -> Result<f32> {
        self.scorer.score()
    }

    fn smoothing_score(&mut self, doc_id: i32) -> Result<f32> {
        self.scorer.smoothing_score(doc_id)
    }

    fn set_min_competitive_score(&mut self, min_score: f32) -> Result<()> {
        self.scorer.set_min_competitive_score(min_score)
    }

    fn children(&mut self) -> Result<Vec<ChildScorable<'_>>> {
        self.scorer.children()
    }

    fn as_scorer(&mut self) -> Option<&mut dyn Scorer> {
        Some(&mut *self.scorer)
    }

    fn class_id(&self) -> Option<std::any::TypeId> {
        self.scorer.class_id()
    }
}

/// A [`DocIdSetIterator`] that owns the [`Scorer`] it iterates.
///
/// **Divergence from Lucene 10.6.1.** Java writes `scorer.iterator()` and hands
/// the result to a `ConstantScoreScorer`, because the scorer stays alive
/// independently of the iterator it lent out. Rust needs whoever iterates to own
/// the iteration, so this adapter takes the scorer and forwards every call to
/// `scorer.iterator()`, [`DocIdSetIterator::doc_id_run_end`] included.
pub struct ScorerAsIterator {
    scorer: Box<dyn Scorer>,
    cost: i64,
    wraps_two_phase_iterator: bool,
}

impl std::fmt::Debug for ScorerAsIterator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScorerAsIterator")
            .field("cost", &self.cost)
            .finish_non_exhaustive()
    }
}

impl ScorerAsIterator {
    /// Takes ownership of the given scorer and iterates it.
    ///
    /// Equivalent to `scorer.iterator()`.
    pub fn new(mut scorer: Box<dyn Scorer>) -> Self {
        let iterator = scorer.iterator();
        let cost = iterator.cost();
        let wraps_two_phase_iterator = iterator.wraps_two_phase_iterator();
        Self {
            scorer,
            cost,
            wraps_two_phase_iterator,
        }
    }
}

impl DocIdSetIterator for ScorerAsIterator {
    /// The scorer's own iterator's `toString()`, when the scorer can lend that
    /// iterator immutably ([`Scorer::iterator_ref`]).
    fn java_to_string(&self) -> String {
        match self.scorer.iterator_ref() {
            Some(iterator) => iterator.java_to_string(),
            None => {
                crate::index::index_reader::java_object_to_string_stand_in(std::any::type_name::<
                    Self,
                >())
            }
        }
    }

    fn wraps_two_phase_iterator(&self) -> bool {
        self.wraps_two_phase_iterator
    }

    fn doc_id(&self) -> i32 {
        self.scorer.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.scorer.iterator().next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.scorer.iterator().advance(target)
    }

    fn cost(&self) -> i64 {
        self.cost
    }

    fn into_bit_set(
        &mut self,
        up_to: i32,
        bit_set: &mut crate::util::FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        self.scorer.iterator().into_bit_set(up_to, bit_set, offset)
    }

    fn into_array(&mut self, up_to: i32, docs: &mut [i32]) -> Result<usize> {
        self.scorer.iterator().into_array(up_to, docs)
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        self.scorer.iterator().doc_id_run_end()
    }

    /// `scorer.iterator() instanceof X`: the scorer's own iterator answers.
    fn disi_as_any(&self) -> Option<&dyn std::any::Any> {
        self.scorer.iterator_ref().and_then(|it| it.disi_as_any())
    }

    fn disi_as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        self.scorer.iterator().disi_as_any_mut()
    }

    /// `scorer.iterator()` answers for itself.
    fn conjunction_parts(&mut self) -> crate::search::conjunction_disi::ConjunctionParts {
        crate::search::conjunction_disi::ConjunctionParts::of_scorer_iterator(&mut *self.scorer)
    }

    fn conjunction_part(
        &mut self,
        part: Option<usize>,
        op: crate::search::conjunction_disi::ConjunctionOp<'_>,
    ) -> Result<i32> {
        crate::search::conjunction_disi::ConjunctionParts::move_scorer_iterator(
            &mut *self.scorer,
            part,
            op,
        )
    }

    fn conjunction_confirm(&mut self, two_phase: usize) -> Result<bool> {
        crate::search::conjunction_disi::ConjunctionParts::confirm_scorer_iterator(
            &mut *self.scorer,
            two_phase,
        )
    }
}

/// A [`TwoPhaseIterator`] that owns the [`Scorer`] whose two-phase view it
/// exposes.
///
/// **Divergence from Lucene 10.6.1.** The counterpart of [`ScorerAsIterator`]
/// for `scorer.twoPhaseIterator()`; see that type for why the scorer has to be
/// owned. This adapter is its own approximation, so that
/// [`TwoPhaseIterator::approximation_ref`], which the port declares on `&self`,
/// can be answered without borrowing the scorer mutably.
pub struct ScorerAsTwoPhaseIterator {
    scorer: Box<dyn Scorer>,
    cost: i64,
    match_cost: f32,
    /// [`TwoPhaseIterator::conjunction_two_phases`] of the view, read once.
    conjunction_match_costs: Vec<f32>,
}

impl std::fmt::Debug for ScorerAsTwoPhaseIterator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScorerAsTwoPhaseIterator")
            .field("cost", &self.cost)
            .field("match_cost", &self.match_cost)
            .finish_non_exhaustive()
    }
}

/// Message used where the two-phase view is known to be present because it was
/// observed once at construction and a scorer returns a stable view.
const TWO_PHASE_INVARIANT: &str =
    "INVARIANT: the two-phase view was observed at construction and a Scorer returns a stable view";

impl ScorerAsTwoPhaseIterator {
    /// Takes ownership of the given scorer and exposes its two-phase view.
    ///
    /// Equivalent to `scorer.twoPhaseIterator()`.
    ///
    /// # Panics
    ///
    /// Panics when the scorer has no two-phase view; use
    /// [`into_scorer_iterator`] rather than calling this directly.
    pub fn new(mut scorer: Box<dyn Scorer>) -> Self {
        let view = scorer
            .two_phase_iterator()
            .expect("a ScorerAsTwoPhaseIterator requires a scorer with a two-phase view");
        let match_cost = view.match_cost();
        let conjunction_match_costs = view.conjunction_two_phases();
        let cost = view.approximation_ref().cost();
        Self {
            scorer,
            cost,
            match_cost,
            conjunction_match_costs,
        }
    }
}

impl DocIdSetIterator for ScorerAsTwoPhaseIterator {
    fn doc_id(&self) -> i32 {
        self.scorer.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.scorer
            .two_phase_iterator()
            .expect(TWO_PHASE_INVARIANT)
            .approximation()
            .next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.scorer
            .two_phase_iterator()
            .expect(TWO_PHASE_INVARIANT)
            .approximation()
            .advance(target)
    }

    fn cost(&self) -> i64 {
        self.cost
    }

    fn into_bit_set(
        &mut self,
        up_to: i32,
        bit_set: &mut crate::util::FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        self.scorer
            .two_phase_iterator()
            .expect(TWO_PHASE_INVARIANT)
            .approximation()
            .into_bit_set(up_to, bit_set, offset)
    }

    fn into_array(&mut self, up_to: i32, docs: &mut [i32]) -> Result<usize> {
        self.scorer
            .two_phase_iterator()
            .expect(TWO_PHASE_INVARIANT)
            .approximation()
            .into_array(up_to, docs)
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        self.scorer
            .two_phase_iterator()
            .expect(TWO_PHASE_INVARIANT)
            .approximation()
            .doc_id_run_end()
    }

    fn conjunction_parts(&mut self) -> crate::search::conjunction_disi::ConjunctionParts {
        self.scorer
            .two_phase_iterator()
            .expect(TWO_PHASE_INVARIANT)
            .approximation()
            .conjunction_parts()
    }

    fn conjunction_part(
        &mut self,
        part: Option<usize>,
        op: crate::search::conjunction_disi::ConjunctionOp<'_>,
    ) -> Result<i32> {
        self.scorer
            .two_phase_iterator()
            .expect(TWO_PHASE_INVARIANT)
            .approximation()
            .conjunction_part(part, op)
    }

    fn conjunction_confirm(&mut self, two_phase: usize) -> Result<bool> {
        self.scorer
            .two_phase_iterator()
            .expect(TWO_PHASE_INVARIANT)
            .approximation()
            .conjunction_confirm(two_phase)
    }
}

impl TwoPhaseIterator for ScorerAsTwoPhaseIterator {
    fn approximation(&mut self) -> &mut dyn DocIdSetIterator {
        self
    }

    fn approximation_ref(&self) -> &dyn DocIdSetIterator {
        self
    }

    fn matches(&mut self) -> Result<bool> {
        self.scorer
            .two_phase_iterator()
            .expect(TWO_PHASE_INVARIANT)
            .matches()
    }

    fn match_cost(&self) -> f32 {
        self.match_cost
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        self.scorer
            .two_phase_iterator()
            .expect(TWO_PHASE_INVARIANT)
            .doc_id_run_end()
    }

    fn into_bit_set(
        &mut self,
        up_to: i32,
        bit_set: &mut crate::util::FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        self.scorer
            .two_phase_iterator()
            .expect(TWO_PHASE_INVARIANT)
            .into_bit_set(up_to, bit_set, offset)
    }

    fn apply_mask(
        &mut self,
        up_to: i32,
        bit_set: &mut crate::util::FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        self.scorer
            .two_phase_iterator()
            .expect(TWO_PHASE_INVARIANT)
            .apply_mask(up_to, bit_set, offset)
    }

    fn conjunction_two_phases(&self) -> Vec<f32> {
        self.conjunction_match_costs.clone()
    }

    fn conjunction_matches(&mut self, two_phase: usize) -> Result<bool> {
        self.scorer
            .two_phase_iterator()
            .expect(TWO_PHASE_INVARIANT)
            .conjunction_matches(two_phase)
    }
}

/// Splits an owned scorer into the iteration shape it exposes.
///
/// Equivalent to the `scorer.twoPhaseIterator() != null ? scorer.twoPhaseIterator()
/// : scorer.iterator()` choice Lucene writes wherever it builds a
/// [`ConstantScoreScorer`](crate::search::ConstantScoreScorer) around another
/// scorer's iteration.
pub fn into_scorer_iterator(mut scorer: Box<dyn Scorer>) -> ScorerIterator {
    if scorer.two_phase_iterator().is_some() {
        ScorerIterator::TwoPhase(Box::new(ScorerAsTwoPhaseIterator::new(scorer)))
    } else {
        ScorerIterator::Simple(Box::new(ScorerAsIterator::new(scorer)))
    }
}

/// A scorer that contains another scorer, which it uses as its basic source of
/// data, possibly transforming the data along the way.
///
/// Equivalent to `org.apache.lucene.search.FilterScorer`, whose `docID()`,
/// `iterator()` and `twoPhaseIterator()` are `final` delegations, whose
/// `score()` delegates, and whose `unwrap()` comes from `Unwrappable<Scorer>`
/// — reproduced here as [`inner`](Self::inner) and
/// [`into_inner`](Self::into_inner). Every other method keeps `Scorer`'s
/// default, as in Java: `FilterScorer` overrides nothing else.
///
/// An anonymous Java subclass that overrides `score()` and `getMaxScore(int)`
/// is a `FilterScorer` built with [`with_overrides`](Self::with_overrides), so
/// that it still answers `instanceof FilterScorer`.
///
/// **Divergence from Lucene 10.6.1.** Java leaves `getMaxScore(int)` abstract
/// on purpose, since the point of the class is to change how the score is
/// computed. Rust has no abstract methods on a concrete struct, so a
/// `FilterScorer` built with [`new`](Self::new) delegates `getMaxScore` too.
pub struct FilterScorer {
    inner: Box<dyn Scorer>,
    score_override: Option<FilterScoreFn>,
    max_score_override: Option<FilterMaxScoreFn>,
}

/// The `score()` override of a [`FilterScorer`] "subclass": it receives the
/// wrapped scorer, Java's `in`.
pub type FilterScoreFn = Box<dyn FnMut(&mut dyn Scorer) -> Result<f32> + Send>;

/// The `getMaxScore(int)` override of a [`FilterScorer`] "subclass".
pub type FilterMaxScoreFn = Box<dyn FnMut(&mut dyn Scorer, i32) -> Result<f32> + Send>;

impl FilterScorer {
    /// Wraps the given scorer.
    ///
    /// Equivalent to `new FilterScorer(Scorer)`; Java's null check is not
    /// needed because `Box<dyn Scorer>` cannot be null.
    pub fn new(inner: Box<dyn Scorer>) -> Self {
        Self {
            inner,
            score_override: None,
            max_score_override: None,
        }
    }

    /// Wraps the given scorer with the `score()` and `getMaxScore(int)`
    /// overrides of an anonymous `FilterScorer` subclass.
    pub fn with_overrides(
        inner: Box<dyn Scorer>,
        score: FilterScoreFn,
        max_score: FilterMaxScoreFn,
    ) -> Self {
        Self {
            inner,
            score_override: Some(score),
            max_score_override: Some(max_score),
        }
    }

    /// Returns the wrapped scorer.
    ///
    /// Equivalent to the `protected final Scorer in` field.
    pub fn inner(&self) -> &dyn Scorer {
        &*self.inner
    }

    /// Returns the wrapped scorer for mutation.
    pub fn inner_mut(&mut self) -> &mut dyn Scorer {
        &mut *self.inner
    }

    /// Unwraps this scorer, handing back the scorer it wraps.
    ///
    /// Equivalent to `org.apache.lucene.search.FilterScorer#unwrap`, the
    /// `Unwrappable<Scorer>` method that answers the `in` field. Java hands
    /// back a reference and keeps the wrapper usable; this port consumes the
    /// wrapper, since the wrapped scorer is owned. Use
    /// [`inner`](Self::inner) to peek at it without consuming.
    pub fn into_inner(self) -> Box<dyn Scorer> {
        self.inner
    }
}

impl std::fmt::Debug for FilterScorer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FilterScorer")
    }
}

impl Scorable for FilterScorer {
    fn score(&mut self) -> Result<f32> {
        match self.score_override.as_mut() {
            Some(score) => score(&mut *self.inner),
            None => self.inner.score(),
        }
    }
}

impl Scorer for FilterScorer {
    /// This scorer answers with itself: Java tests `instanceof FilterScorer`.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn doc_id(&self) -> i32 {
        self.inner.doc_id()
    }

    fn iterator(&mut self) -> &mut dyn DocIdSetIterator {
        self.inner.iterator()
    }

    fn iterator_ref(&self) -> Option<&dyn DocIdSetIterator> {
        self.inner.iterator_ref()
    }

    fn two_phase_iterator(&mut self) -> Option<&mut dyn TwoPhaseIterator> {
        self.inner.two_phase_iterator()
    }

    fn get_max_score(&mut self, up_to: i32) -> Result<f32> {
        match self.max_score_override.as_mut() {
            Some(max_score) => max_score(&mut *self.inner, up_to),
            None => self.inner.get_max_score(up_to),
        }
    }
}
