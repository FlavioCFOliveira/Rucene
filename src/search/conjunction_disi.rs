//! Conjunctions of iterators, ported from
//! `org.apache.lucene.search.ConjunctionDISI`.
//!
//! # Adaptation: one type instead of three
//!
//! Java splits a conjunction across `ConjunctionDISI`, which intersects the
//! *approximations*, and the private `ConjunctionTwoPhaseIterator`, whose
//! approximation **is** that `ConjunctionDISI` and whose `matches()` confirms
//! the two-phase clauses. The approximation of every two-phase clause therefore
//! lives in two places at once: inside the `ConjunctionDISI`'s iterator array
//! and inside the `TwoPhaseIterator` it belongs to.
//!
//! Rust cannot own an approximation apart from the iterator that produces it,
//! so this port fuses the two classes: [`ConjunctionDISI`] owns every clause as
//! a [`ConjunctionMember`], implements [`DocIdSetIterator`] as the intersection
//! of the approximations, and implements [`TwoPhaseIterator`] by returning
//! itself as the approximation and confirming the two-phase clauses in
//! `matches()`. The lead/tail split, the cost-ascending approximation order, the
//! match-cost-ascending confirmation order and the `doNext` loop are unchanged.
//!
//! The private `BitSetConjunctionDISI` is fused in too: the clauses whose
//! approximation is a [`BitSetIterator`] costlier than the cheapest clause are
//! not advanced but tested against their bit sets, and positioned with
//! `setDocId` on a match (`ConjunctionDISI.java:114-138, 227-345`).
//!
//! # Collapsing nested conjunctions
//!
//! `ConjunctionDISI.addIterator` and `addTwoPhaseIterator` recognise, with
//! class tests, a `TwoPhaseIterator` behind `TwoPhaseIterator.unwrap`, a nested
//! `ConjunctionDISI`, `BitSetConjunctionDISI` or `ConjunctionTwoPhaseIterator`,
//! and move the clauses of that object up to the parent. In Java those clauses
//! stay referenced by the nested object too: its scorer still reads their
//! scores and positions. Here the nested object keeps owning them and answers
//! [`DocIdSetIterator::conjunction_parts`] with one [`ConjunctionPart`] per
//! iterator Java would move up, and the parent orders and moves each part by
//! itself, through [`DocIdSetIterator::conjunction_part`] and
//! [`DocIdSetIterator::conjunction_confirm`]. Because parts are named rather
//! than lent, a handle that shares its object through a `RefCell` forwards the
//! three calls and hides nothing.

#![deny(unsafe_code)]

use std::sync::Arc;

use crate::error::{LuceneError, Result};
use crate::search::doc_id_set_iterator::{default_into_bit_set, DocIdSetIterator, NO_MORE_DOCS};
use crate::search::scorer::Scorer;
use crate::search::two_phase_iterator::{ScorerIterator, TwoPhaseIterator};
use crate::util::bit_set::{BitSet, BitSetIterator};
use crate::util::FixedBitSet;

/// Message used where a two-phase view is known to be present because it was
/// observed once at construction time.
const TWO_PHASE_INVARIANT: &str =
    "INVARIANT: the member was built two-phase and a Scorer returns a stable view";

/// One iterator that an object contributes to the conjunction it is added to:
/// an entry that `ConjunctionDISI.addIterator` appends to `allIterators`.
pub struct ConjunctionPart {
    /// The name the object gives this iterator, or `None` when the iterator is
    /// the object itself.
    pub id: Option<usize>,
    /// `iterator.cost()`.
    pub cost: i64,
    /// `iterator.docID()`.
    pub doc: i32,
    /// `((BitSetIterator) iterator).getBitSet()`, when the iterator is a
    /// [`BitSetIterator`].
    pub bit_set: Option<Arc<dyn BitSet>>,
}

/// One two-phase iterator that an object contributes to the conjunction it is
/// added to: an entry that `ConjunctionDISI.addTwoPhaseIterator` appends to
/// `twoPhaseIterators`.
pub struct ConjunctionTwoPhasePart {
    /// The name the object gives this two-phase iterator.
    pub id: usize,
    /// `twoPhase.matchCost()`.
    pub match_cost: f32,
}

/// What an object contributes to the conjunction it is added to, in the order
/// Java appends it; see the [module documentation](self).
pub struct ConjunctionParts {
    /// The entries for `allIterators`.
    pub iterators: Vec<ConjunctionPart>,
    /// The entries for `twoPhaseIterators`.
    pub two_phases: Vec<ConjunctionTwoPhasePart>,
}

impl ConjunctionParts {
    /// The object as one iterator, which is `allIterators.add(disi)`.
    pub fn opaque<T: DocIdSetIterator + ?Sized>(iterator: &mut T) -> Self {
        let bit_set = iterator
            .disi_as_any_mut()
            .and_then(|any| any.downcast_mut::<BitSetIterator>())
            .map(|iterator| Arc::clone(iterator.get_bit_set()));
        Self {
            iterators: vec![ConjunctionPart {
                id: None,
                cost: iterator.cost(),
                doc: iterator.doc_id(),
                bit_set,
            }],
            two_phases: Vec::new(),
        }
    }

    /// The parts of `two_phase`: those of its approximation, then its own
    /// two-phase iterators.
    ///
    /// Equivalent to `ConjunctionDISI.addTwoPhaseIterator`. The two-phase
    /// iterators of the approximation get the odd names, those of `two_phase`
    /// the even ones; [`confirm_two_phase`](Self::confirm_two_phase) reads
    /// them back.
    pub fn of_two_phase<T: TwoPhaseIterator + ?Sized>(two_phase: &mut T) -> Self {
        let mut parts = two_phase.approximation().conjunction_parts();
        for part in &mut parts.two_phases {
            part.id = part.id * 2 + 1;
        }
        let own = two_phase.conjunction_two_phases();
        parts
            .two_phases
            .extend(
                own.into_iter()
                    .enumerate()
                    .map(|(k, match_cost)| ConjunctionTwoPhasePart {
                        id: k * 2,
                        match_cost,
                    }),
            );
        parts
    }

    /// `matches()` of the two-phase iterator named `id` by
    /// [`of_two_phase`](Self::of_two_phase).
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while confirming.
    pub fn confirm_two_phase<T: TwoPhaseIterator + ?Sized>(
        two_phase: &mut T,
        id: usize,
    ) -> Result<bool> {
        if id.is_multiple_of(2) {
            two_phase.conjunction_matches(id / 2)
        } else {
            two_phase.approximation().conjunction_confirm(id / 2)
        }
    }

    /// The parts of an iterator that confirms the candidates of `two_phase`,
    /// which `TwoPhaseIterator.unwrap` sees through.
    ///
    /// No part is the confirming iterator itself, so each has a name: `0` for
    /// the approximation itself, `k + 1` for its part `k`;
    /// [`move_confirming`](Self::move_confirming) reads them back.
    pub fn of_confirming<T: TwoPhaseIterator + ?Sized>(two_phase: &mut T) -> Self {
        let mut parts = Self::of_two_phase(two_phase);
        for part in &mut parts.iterators {
            part.id = Some(part.id.map_or(0, |id| id + 1));
        }
        parts
    }

    /// Moves the iterator named `id` by [`of_confirming`](Self::of_confirming).
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while moving.
    pub fn move_confirming<T: TwoPhaseIterator + ?Sized>(
        two_phase: &mut T,
        id: usize,
        op: ConjunctionOp<'_>,
    ) -> Result<i32> {
        two_phase
            .approximation()
            .conjunction_part(id.checked_sub(1), op)
    }

    /// The parts of `scorer.iterator()`, which unwraps to
    /// `scorer.twoPhaseIterator()` when the scorer has one.
    pub fn of_scorer_iterator(scorer: &mut dyn Scorer) -> Self {
        if let Some(two_phase) = scorer.two_phase_iterator() {
            return Self::of_confirming(two_phase);
        }
        scorer.iterator().conjunction_parts()
    }

    /// Moves the iterator named `id` by
    /// [`of_scorer_iterator`](Self::of_scorer_iterator).
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while moving.
    pub fn move_scorer_iterator(
        scorer: &mut dyn Scorer,
        id: Option<usize>,
        op: ConjunctionOp<'_>,
    ) -> Result<i32> {
        if let (Some(id), Some(two_phase)) = (id, scorer.two_phase_iterator()) {
            return Self::move_confirming(two_phase, id, op);
        }
        scorer.iterator().conjunction_part(id, op)
    }

    /// `matches()` of the two-phase iterator named `id` by
    /// [`of_scorer_iterator`](Self::of_scorer_iterator).
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while confirming.
    pub fn confirm_scorer_iterator(scorer: &mut dyn Scorer, id: usize) -> Result<bool> {
        if let Some(two_phase) = scorer.two_phase_iterator() {
            return Self::confirm_two_phase(two_phase, id);
        }
        scorer.iterator().conjunction_confirm(id)
    }
}

/// What a conjunction does to one [`ConjunctionPart`].
pub enum ConjunctionOp<'a> {
    /// `iterator.nextDoc()`.
    NextDoc,
    /// `iterator.advance(target)`.
    Advance(i32),
    /// `((BitSetIterator) iterator).setDocId(doc)`.
    SetDocId(i32),
    /// `iterator.intoBitSet(upTo, bitSet, offset)`.
    IntoBitSet {
        /// The first document that is not loaded.
        up_to: i32,
        /// The set the documents are loaded into.
        bit_set: &'a mut FixedBitSet,
        /// The document of the first bit.
        offset: i32,
    },
}

impl ConjunctionOp<'_> {
    /// Applies the operation to `iterator` and returns the document it is on
    /// afterwards.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised by the iterator, and returns an
    /// [`IllegalState`](crate::error::LuceneErrorKind::IllegalState) error for
    /// [`SetDocId`](Self::SetDocId) on another class than [`BitSetIterator`].
    #[inline]
    pub fn apply_to<T: DocIdSetIterator + ?Sized>(self, iterator: &mut T) -> Result<i32> {
        match self {
            Self::NextDoc => iterator.next_doc(),
            Self::Advance(target) => iterator.advance(target),
            Self::SetDocId(doc) => {
                iterator
                    .disi_as_any_mut()
                    .and_then(|any| any.downcast_mut::<BitSetIterator>())
                    .ok_or_else(|| LuceneError::illegal_state("not a BitSetIterator".to_string()))?
                    .set_doc_id(doc);
                Ok(doc)
            }
            Self::IntoBitSet {
                up_to,
                bit_set,
                offset,
            } => {
                iterator.into_bit_set(up_to, bit_set, offset)?;
                Ok(iterator.doc_id())
            }
        }
    }
}

/// One member of a [`ConjunctionDISI`].
///
/// Equivalent to one entry of the `allIterators` / `twoPhaseIterators` pair
/// Java threads through `ConjunctionDISI.createConjunction`, plus — for the
/// [`from_scorer`](Self::from_scorer) shape — the `Scorer` that
/// [`ConjunctionScorer`](crate::search::ConjunctionScorer) keeps beside the
/// conjunction so that it can score the matches.
pub struct ConjunctionMember {
    kind: MemberKind,
    cost: i64,
    match_cost: f32,
    has_two_phase: bool,
    /// Whether the member was added through `addScorer`, `addIterator` or
    /// `addTwoPhaseIterator`, which collapse a nested conjunction, rather than
    /// put in the lists of `createConjunction` as it is.
    collapse: bool,
    /// The current doc ID of a scorer member's approximation. Java's
    /// conjunction keeps the scorer's approximation — its two-phase view's,
    /// or its iterator — and reads `docID()` off that iterator, never off the
    /// scorer (`ConjunctionDISI.addScorer`); a Rust scorer lends its
    /// approximation only mutably, so the member records the doc ID each move
    /// of the approximation returns.
    scorer_doc: i32,
}

enum MemberKind {
    Plain(Box<dyn DocIdSetIterator>),
    TwoPhase(Box<dyn TwoPhaseIterator>),
    Scorer(Box<dyn Scorer>),
}

impl std::fmt::Debug for ConjunctionMember {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConjunctionMember")
            .field("cost", &self.cost)
            .field("match_cost", &self.match_cost)
            .field("has_two_phase", &self.has_two_phase)
            .finish_non_exhaustive()
    }
}

impl ConjunctionMember {
    /// Wraps a plain iterator, which needs no confirmation.
    ///
    /// Equivalent to an entry of the `allIterators` list given to
    /// `ConjunctionDISI.createConjunction`; [`add_iterator`] also collapses a
    /// nested conjunction.
    pub fn from_iterator(iterator: Box<dyn DocIdSetIterator>) -> Self {
        let cost = iterator.cost();
        Self {
            kind: MemberKind::Plain(iterator),
            cost,
            match_cost: 0.0,
            has_two_phase: false,
            collapse: false,
            scorer_doc: -1,
        }
    }

    /// Wraps a two-phase iterator, whose approximation drives iteration and
    /// whose `matches()` confirms.
    ///
    /// Equivalent to an entry of the `twoPhaseIterators` list given to
    /// `ConjunctionDISI.createConjunction` and its approximation in
    /// `allIterators`; [`add_two_phase_iterator`] also collapses a nested
    /// conjunction.
    pub fn from_two_phase(two_phase: Box<dyn TwoPhaseIterator>) -> Self {
        let cost = two_phase.approximation_ref().cost();
        let match_cost = two_phase.match_cost();
        Self {
            kind: MemberKind::TwoPhase(two_phase),
            cost,
            match_cost,
            has_two_phase: true,
            collapse: false,
            scorer_doc: -1,
        }
    }

    /// Wraps a scorer, splitting it the way `ConjunctionDISI.addScorer` does:
    /// by its two-phase view when it has one, by its iterator otherwise.
    pub fn from_scorer(mut scorer: Box<dyn Scorer>) -> Self {
        let has_two_phase = scorer.two_phase_iterator().is_some();
        let match_cost = if has_two_phase {
            scorer
                .two_phase_iterator()
                .expect(TWO_PHASE_INVARIANT)
                .match_cost()
        } else {
            0.0
        };
        let cost = if has_two_phase {
            scorer
                .two_phase_iterator()
                .expect(TWO_PHASE_INVARIANT)
                .approximation_ref()
                .cost()
        } else {
            scorer.iterator().cost()
        };
        let scorer_doc = if has_two_phase {
            scorer
                .two_phase_iterator()
                .expect(TWO_PHASE_INVARIANT)
                .approximation_ref()
                .doc_id()
        } else {
            scorer.iterator().doc_id()
        };
        Self {
            kind: MemberKind::Scorer(scorer),
            cost,
            match_cost,
            has_two_phase,
            collapse: false,
            scorer_doc,
        }
    }

    /// This member with its nested conjunctions collapsed into the parent.
    fn collapsed(mut self) -> Self {
        self.collapse = true;
        self
    }

    /// The entries this member adds to `allIterators` and `twoPhaseIterators`.
    fn parts(&mut self) -> ConjunctionParts {
        if !self.collapse {
            return ConjunctionParts::opaque(self.approximation());
        }
        match self.two_phase() {
            Some(two_phase) => ConjunctionParts::of_two_phase(two_phase),
            None => self.approximation().conjunction_parts(),
        }
    }

    /// Confirms the two-phase iterator [`parts`](Self::parts) named `id`.
    fn confirm(&mut self, id: usize) -> Result<bool> {
        if self.has_two_phase {
            let two_phase = self
                .two_phase()
                .expect("INVARIANT: has_two_phase implies a two-phase view");
            ConjunctionParts::confirm_two_phase(two_phase, id)
        } else {
            self.approximation().conjunction_confirm(id)
        }
    }

    /// Returns the cost of this member's approximation, read once at
    /// construction.
    ///
    /// Equivalent to `DocIdSetIterator.cost()` on the approximation Java stores.
    pub fn cost(&self) -> i64 {
        self.cost
    }

    /// Returns the match cost, or `0` when this member needs no confirmation.
    ///
    /// Equivalent to `TwoPhaseIterator.matchCost()`.
    pub fn match_cost(&self) -> f32 {
        self.match_cost
    }

    /// Returns whether this member needs confirming through
    /// [`matches`](Self::matches).
    pub fn has_two_phase(&self) -> bool {
        self.has_two_phase
    }

    /// Returns the wrapped scorer, when this member was built from one.
    ///
    /// Equivalent to the reference `ConjunctionScorer` keeps in its `scorers`
    /// and `required` collections.
    pub fn scorer(&mut self) -> Option<&mut dyn Scorer> {
        match &mut self.kind {
            MemberKind::Scorer(scorer) => Some(&mut **scorer),
            _ => None,
        }
    }

    /// Returns the current doc ID of this member's approximation.
    ///
    /// Equivalent to `approximation.docID()`.
    pub fn doc_id(&self) -> i32 {
        match &self.kind {
            MemberKind::Plain(iterator) => iterator.doc_id(),
            MemberKind::TwoPhase(two_phase) => two_phase.approximation_ref().doc_id(),
            MemberKind::Scorer(_) => self.scorer_doc,
        }
    }

    /// Advances this member's approximation to `target`.
    ///
    /// Equivalent to `approximation.advance(int)`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while advancing.
    pub fn advance(&mut self, target: i32) -> Result<i32> {
        let doc = self.approximation().advance(target)?;
        self.scorer_doc = doc;
        Ok(doc)
    }

    /// Advances this member's approximation to the next document.
    ///
    /// Equivalent to `approximation.nextDoc()`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while advancing.
    pub fn next_doc(&mut self) -> Result<i32> {
        let doc = self.approximation().next_doc()?;
        self.scorer_doc = doc;
        Ok(doc)
    }

    /// Records the doc ID of a scorer member's approximation after it was
    /// moved through [`approximation`](Self::approximation) rather than
    /// through [`advance`](Self::advance) or [`next_doc`](Self::next_doc).
    pub(crate) fn sync_scorer_doc(&mut self) {
        if matches!(self.kind, MemberKind::Scorer(_)) {
            self.scorer_doc = self.approximation().doc_id();
        }
    }

    /// Returns this member's approximation.
    ///
    /// Equivalent to reading the `approximation` field Java stores beside the
    /// two-phase view.
    pub fn approximation(&mut self) -> &mut dyn DocIdSetIterator {
        match &mut self.kind {
            MemberKind::Plain(iterator) => &mut **iterator,
            MemberKind::TwoPhase(two_phase) => two_phase.approximation(),
            MemberKind::Scorer(scorer) => {
                if self.has_two_phase {
                    scorer
                        .two_phase_iterator()
                        .expect(TWO_PHASE_INVARIANT)
                        .approximation()
                } else {
                    scorer.iterator()
                }
            }
        }
    }

    /// Returns the two-phase view, or `None` when this member needs no
    /// confirmation.
    pub fn two_phase(&mut self) -> Option<&mut dyn TwoPhaseIterator> {
        match &mut self.kind {
            MemberKind::Plain(_) => None,
            MemberKind::TwoPhase(two_phase) => Some(&mut **two_phase),
            MemberKind::Scorer(scorer) => scorer.two_phase_iterator(),
        }
    }

    /// Confirms the current document, or returns `true` when this member needs
    /// no confirmation.
    ///
    /// Equivalent to `twoPhase == null || twoPhase.matches()`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while confirming.
    pub fn matches(&mut self) -> Result<bool> {
        match self.two_phase() {
            None => Ok(true),
            Some(two_phase) => two_phase.matches(),
        }
    }

    /// Returns the end of the run of consecutive matching doc IDs containing
    /// the current one.
    ///
    /// Equivalent to `DenseConjunctionBulkScorer.DisiWrapper.docIDRunEnd()`,
    /// which reads the run end of the two-phase view when there is one and of
    /// the approximation otherwise.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while computing the run end.
    pub fn doc_id_run_end(&mut self) -> Result<i32> {
        if self.has_two_phase {
            let two_phase = self
                .two_phase()
                .expect("INVARIANT: has_two_phase implies a two-phase view");
            two_phase.doc_id_run_end()
        } else {
            self.approximation().doc_id_run_end()
        }
    }

    /// Loads the matching doc IDs below `up_to` into `bit_set`.
    ///
    /// Equivalent to `DenseConjunctionBulkScorer.DisiWrapper.intoBitSet(int,
    /// FixedBitSet, int)`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while iterating or confirming.
    #[allow(clippy::wrong_self_convention)]
    pub fn into_bit_set(
        &mut self,
        up_to: i32,
        bit_set: &mut FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        if self.has_two_phase {
            let two_phase = self
                .two_phase()
                .expect("INVARIANT: has_two_phase implies a two-phase view");
            two_phase.into_bit_set(up_to, bit_set, offset)?;
        } else {
            self.approximation().into_bit_set(up_to, bit_set, offset)?;
        }
        self.scorer_doc = self.approximation().doc_id();
        Ok(())
    }

    /// Clears the bits of `bit_set` whose documents this member does not
    /// match, in `[offset, up_to)`.
    ///
    /// Equivalent to `twoPhase.applyMask(int, FixedBitSet, int)` on the
    /// two-phase view, the only shape Java calls it on. A member that needs no
    /// confirmation is loaded with [`into_bit_set`](Self::into_bit_set) and
    /// intersected by its caller instead.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while iterating or confirming.
    ///
    /// # Panics
    ///
    /// Panics when this member has no two-phase view; see
    /// [`has_two_phase`](Self::has_two_phase).
    pub fn apply_mask(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        self.two_phase()
            .expect("INVARIANT: apply_mask is only called on a member with a two-phase view")
            .apply_mask(up_to, bit_set, offset)?;
        self.sync_scorer_doc();
        Ok(())
    }
}

/// One entry of `allIterators`: a [`ConjunctionPart`] of a member.
struct Clause {
    /// The position of the member.
    member: usize,
    /// The name of the part, `None` for the member's whole approximation.
    part: Option<usize>,
    cost: i64,
    /// The current doc ID of a named part, as its last move returned it.
    doc: i32,
    bit_set: Option<Arc<dyn BitSet>>,
}

/// One entry of `twoPhaseIterators`: a [`ConjunctionTwoPhasePart`] of a member.
struct TwoPhaseClause {
    /// The position of the member.
    member: usize,
    /// The name of the part, `None` for the member's whole two-phase view.
    part: Option<usize>,
    match_cost: f32,
}

/// A conjunction of [`DocIdSetIterator`]s.
///
/// Equivalent to the `final class org.apache.lucene.search.ConjunctionDISI`
/// fused with its private `ConjunctionTwoPhaseIterator`; see the
/// [module documentation](self). All sub-iterators must be on the same document
/// at all times; this iterates the doc IDs present in every one of them.
pub struct ConjunctionDISI {
    members: Vec<ConjunctionMember>,
    /// The iterators the members contribute, in the order Java adds them.
    clauses: Vec<Clause>,
    /// Positions of the clauses in ascending cost order: `[0]` is Java's
    /// `lead1`, `[1]` its `lead2`, the rest its `others`.
    approx_order: Vec<usize>,
    /// `BitSetConjunctionDISI.bitSetIterators`: the positions of the clauses
    /// that are a [`BitSetIterator`] costlier than the cheapest
    /// clause, least costly first. They are not in `approx_order`.
    bit_set_order: Vec<usize>,
    /// `BitSetConjunctionDISI.bitSets`, the sets of those iterators.
    bit_sets: Vec<Arc<dyn BitSet>>,
    /// `BitSetConjunctionDISI.minLength`, the shortest of those sets.
    min_length: i32,
    /// `BitSetConjunctionDISI.scratch`, the set the lead is loaded into by
    /// [`into_bit_set`](DocIdSetIterator::into_bit_set).
    scratch: Option<FixedBitSet>,
    /// `ConjunctionTwoPhaseIterator.twoPhaseIterators`, in ascending
    /// match-cost order.
    two_phases: Vec<TwoPhaseClause>,
    match_cost: f32,
    cost: i64,
}

impl std::fmt::Debug for ConjunctionDISI {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConjunctionDISI")
            .field("members", &self.members.len())
            .field("clauses", &self.clauses.len())
            .field("two_phase", &self.two_phases.len())
            .field("cost", &self.cost)
            .finish()
    }
}

impl ConjunctionDISI {
    /// Builds a conjunction over the given clauses.
    ///
    /// Equivalent to `ConjunctionDISI.createConjunction(List<DocIdSetIterator>,
    /// List<TwoPhaseIterator>)`, with the clauses already collected into
    /// [`ConjunctionMember`]s.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when fewer than two clauses are
    /// supplied, or when they are not all positioned on the same document —
    /// which is the `IllegalArgumentException` Java throws from
    /// `throwSubIteratorsNotOnSameDocument`.
    pub fn new(mut members: Vec<ConjunctionMember>) -> Result<Self> {
        let mut clauses: Vec<Clause> = Vec::with_capacity(members.len());
        let mut two_phases: Vec<TwoPhaseClause> = Vec::new();
        for (member, m) in members.iter_mut().enumerate() {
            let parts = m.parts();
            clauses.extend(parts.iterators.into_iter().map(|part| Clause {
                member,
                part: part.id,
                cost: part.cost,
                doc: part.doc,
                bit_set: part.bit_set,
            }));
            if m.collapse {
                two_phases.extend(parts.two_phases.into_iter().map(|part| TwoPhaseClause {
                    member,
                    part: Some(part.id),
                    match_cost: part.match_cost,
                }));
            } else if m.has_two_phase() {
                two_phases.push(TwoPhaseClause {
                    member,
                    part: None,
                    match_cost: m.match_cost(),
                });
            }
        }
        if clauses.len() < 2 {
            return Err(LuceneError::illegal_argument(
                "Cannot make a ConjunctionDISI of less than 2 iterators".to_string(),
            ));
        }

        // check that all sub-iterators are on the same doc ID; the
        // approximation of every two-phase iterator is among them
        let cur_doc = clauses[0].doc;
        if clauses.iter().any(|clause| clause.doc != cur_doc) {
            return Err(throw_sub_iterators_not_on_same_document());
        }

        // `ConjunctionDISI.createConjunction` (`ConjunctionDISI.java:114-138`):
        // every bit set iterator goes to the bit set clauses, except when it
        // has the minimum cost, since it then has to lead the iteration.
        let min_cost = clauses
            .iter()
            .map(|clause| clause.cost)
            .min()
            .unwrap_or(i64::MAX);
        let (mut bit_set_order, mut approx_order): (Vec<usize>, Vec<usize>) = (0..clauses.len())
            .partition(|&i| clauses[i].cost > min_cost && clauses[i].bit_set.is_some());
        // Sort the list first to allow the sparser iterator to lead the
        // matching. Java's CollectionUtil.timSort is stable, and so is
        // `sort_by_key`.
        approx_order.sort_by_key(|&i| clauses[i].cost);
        // Put the least costly bit set iterators first so that we exit as soon
        // as possible (`ArrayUtil.timSort`, stable).
        bit_set_order.sort_by_key(|&i| clauses[i].cost);
        let bit_sets: Vec<Arc<dyn BitSet>> = bit_set_order
            .iter()
            .filter_map(|&i| clauses[i].bit_set.clone())
            .collect();
        let min_length = bit_sets
            .iter()
            .map(|bit_set| bit_set.length() as i32)
            .min()
            .unwrap_or(i32::MAX);

        two_phases.sort_by(|a, b| crate::util::java_float_compare(a.match_cost, b.match_cost));

        // Compute the matchCost as the total matchCost of the sub iterators.
        let mut match_cost = 0.0f32;
        for two_phase in &two_phases {
            match_cost += two_phase.match_cost;
        }

        let cost = clauses[approx_order[0]].cost;

        Ok(Self {
            members,
            clauses,
            approx_order,
            bit_set_order,
            bit_sets,
            min_length,
            scratch: None,
            two_phases,
            match_cost,
            cost,
        })
    }

    /// `iterator.docID()` of a clause.
    #[inline]
    fn clause_doc(&self, clause: usize) -> i32 {
        let clause = &self.clauses[clause];
        match clause.part {
            None => self.members[clause.member].doc_id(),
            Some(_) => clause.doc,
        }
    }

    /// `iterator.advance(target)` of a clause.
    #[inline]
    fn clause_advance(&mut self, clause: usize, target: i32) -> Result<i32> {
        if self.clauses[clause].part.is_none() {
            let member = self.clauses[clause].member;
            return self.members[member].advance(target);
        }
        self.move_clause(clause, ConjunctionOp::Advance(target))
    }

    /// Applies `op` to a clause and returns the document it is then on.
    fn move_clause(&mut self, clause: usize, op: ConjunctionOp<'_>) -> Result<i32> {
        let clause = &mut self.clauses[clause];
        let member = &mut self.members[clause.member];
        let doc = member.approximation().conjunction_part(clause.part, op)?;
        clause.doc = doc;
        member.scorer_doc = doc;
        Ok(doc)
    }

    /// Positions the conjunction of the approximations other than the bit set
    /// clauses on its next doc.
    ///
    /// `lead.nextDoc()` of `BitSetConjunctionDISI`, whose lead is the
    /// `ConjunctionDISI` of the other clauses, or the one clause when only one
    /// is left (`ConjunctionDISI.java:127-134`).
    fn approximation_next_doc(&mut self) -> Result<i32> {
        let lead1 = self.approx_order[0];
        let clause = &self.clauses[lead1];
        let doc = if clause.part.is_none() {
            self.members[clause.member].next_doc()?
        } else {
            self.move_clause(lead1, ConjunctionOp::NextDoc)?
        };
        self.do_next(doc)
    }

    /// `lead.advance(target)`; see [`Self::approximation_next_doc`].
    fn approximation_advance(&mut self, target: i32) -> Result<i32> {
        let lead1 = self.approx_order[0];
        let doc = self.clause_advance(lead1, target)?;
        self.do_next(doc)
    }

    /// `lead.intoBitSet(upTo, bitSet, offset)`; see
    /// [`Self::approximation_next_doc`]. A single lead loads itself, in bulk
    /// when it can; several leads are a `ConjunctionDISI`, which inherits the
    /// default loop of `DocIdSetIterator.intoBitSet`.
    fn approximation_into_bit_set(
        &mut self,
        up_to: i32,
        bit_set: &mut FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        if let [lead] = self.approx_order[..] {
            self.move_clause(
                lead,
                ConjunctionOp::IntoBitSet {
                    up_to,
                    bit_set,
                    offset,
                },
            )?;
            return Ok(());
        }
        let mut doc = self.doc_id();
        while doc < up_to {
            bit_set.set((doc - offset) as usize);
            doc = self.approximation_next_doc()?;
        }
        Ok(())
    }

    /// `iterator.setDocId(doc)` on every `BitSetIterator` of
    /// `BitSetConjunctionDISI.bitSetIterators`.
    fn set_bit_set_doc_ids(&mut self, doc: i32) -> Result<()> {
        for k in 0..self.bit_set_order.len() {
            self.move_clause(self.bit_set_order[k], ConjunctionOp::SetDocId(doc))?;
        }
        Ok(())
    }

    /// Equivalent to `BitSetConjunctionDISI.doNext(int)`: skips the docs one
    /// of the bit sets does not hold, and positions every bit set iterator on
    /// a match, or on [`NO_MORE_DOCS`] once the lead is exhausted. With no bit
    /// set clause there is no `BitSetConjunctionDISI`, and `doc` stands.
    fn bit_set_do_next(&mut self, mut doc: i32) -> Result<i32> {
        if self.bit_set_order.is_empty() {
            return Ok(doc);
        }
        'advance_lead: loop {
            if doc >= self.min_length {
                if doc != NO_MORE_DOCS {
                    self.approximation_advance(NO_MORE_DOCS)?;
                }
                self.set_bit_set_doc_ids(NO_MORE_DOCS)?;
                return Ok(NO_MORE_DOCS);
            }
            for bit_set in &self.bit_sets {
                if !bit_set.get(doc as usize) {
                    doc = self.approximation_next_doc()?;
                    continue 'advance_lead;
                }
            }
            self.set_bit_set_doc_ids(doc)?;
            return Ok(doc);
        }
    }

    /// Returns the number of members.
    pub fn len(&self) -> usize {
        self.members.len()
    }

    /// Returns whether this conjunction has no member; it never has, because
    /// [`new`](Self::new) rejects fewer than two clauses.
    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    /// Returns whether any clause needs two-phase confirmation, that is,
    /// whether Java's `TwoPhaseIterator.unwrap` on the created conjunction
    /// would return non-`null`.
    pub fn has_two_phase(&self) -> bool {
        !self.two_phases.is_empty()
    }

    /// Returns the member at `position`, in construction order.
    pub fn member(&mut self, position: usize) -> &mut ConjunctionMember {
        &mut self.members[position]
    }

    /// Returns the members, in construction order.
    pub fn members(&mut self) -> &mut [ConjunctionMember] {
        &mut self.members
    }

    /// Equivalent to the private `ConjunctionDISI.doNext(int)`.
    fn do_next(&mut self, mut doc: i32) -> Result<i32> {
        if self.approx_order.len() == 1 {
            // A single clause leads alone: Java uses it directly rather than
            // building a `ConjunctionDISI` (`ConjunctionDISI.java:128-129`).
            return Ok(doc);
        }
        let lead1 = self.approx_order[0];
        let lead2 = self.approx_order[1];
        'advance_head: loop {
            debug_assert_eq!(doc, self.clause_doc(lead1));

            // find agreement between the two iterators with the lower costs; we
            // special case them because they do not need the
            // `other.docID() < doc` check that the `others` iterators need
            let next2 = self.clause_advance(lead2, doc)?;
            if next2 != doc {
                doc = self.clause_advance(lead1, next2)?;
                if next2 != doc {
                    continue 'advance_head;
                }
            }

            // then find agreement with other iterators
            for k in 2..self.approx_order.len() {
                let other = self.approx_order[k];
                // other.doc may already be equal to doc if we "continued
                // advanceHead" on the previous iteration and the advance on the
                // lead scorer exactly matched.
                if self.clause_doc(other) < doc {
                    let next = self.clause_advance(other, doc)?;
                    if next > doc {
                        // iterator beyond the current doc - advance lead and
                        // continue to the new highest doc.
                        doc = self.clause_advance(lead1, next)?;
                        continue 'advance_head;
                    }
                }
            }

            // success - all iterators are on the same doc
            return Ok(doc);
        }
    }

    /// Returns `true` if all sub-iterators are on the same doc ID, `false`
    /// otherwise.
    ///
    /// Equivalent to the private `ConjunctionDISI.assertItersOnSameDoc()`,
    /// which Java only ever evaluates from inside an `assert` — hence the
    /// [`debug_assert!`] calls in [`next_doc`](DocIdSetIterator::next_doc) and
    /// [`advance`](DocIdSetIterator::advance) below.
    fn assert_iters_on_same_doc(&self) -> bool {
        // `ConjunctionDISI.assertItersOnSameDoc()` over the approximations and
        // `BitSetConjunctionDISI.assertItersOnSameDoc()` over the bit set
        // iterators: every one is on the lead's doc.
        let lead1 = self.approx_order[0];
        let cur_doc = self.clause_doc(lead1);
        self.approx_order[1..]
            .iter()
            .chain(&self.bit_set_order)
            .all(|&i| self.clause_doc(i) == cur_doc)
    }
}

impl DocIdSetIterator for ConjunctionDISI {
    fn doc_id(&self) -> i32 {
        self.clause_doc(self.approx_order[0])
    }

    fn next_doc(&mut self) -> Result<i32> {
        debug_assert!(
            self.assert_iters_on_same_doc(),
            "Sub-iterators of ConjunctionDISI are not on the same document!"
        );
        let doc = self.approximation_next_doc()?;
        self.bit_set_do_next(doc)
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        debug_assert!(
            self.assert_iters_on_same_doc(),
            "Sub-iterators of ConjunctionDISI are not one the same document!"
        );
        let doc = self.approximation_advance(target)?;
        self.bit_set_do_next(doc)
    }

    fn cost(&self) -> i64 {
        self.cost
    }

    /// Equivalent to `BitSetConjunctionDISI.intoBitSet(int, FixedBitSet, int)`
    /// when there are bit set clauses: the lead is loaded into a scratch set
    /// and the bit sets are applied to it as masks. Without bit set clauses
    /// this is Java's plain `ConjunctionDISI`, which keeps the default loop.
    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        if self.bit_set_order.is_empty() {
            return default_into_bit_set(self, up_to, bit_set, offset);
        }
        let doc = self.doc_id();
        debug_assert!(offset <= doc, "offset={offset} docID()={doc} upTo={up_to}");
        if doc >= up_to {
            return Ok(());
        }

        // Bulk masking has a fixed cost per window; sparse leads are cheaper to
        // advance doc by doc. `self.cost` is `lead.cost()`.
        if self.cost < bit_set.length() as i64 {
            return default_into_bit_set(self, up_to, bit_set, offset);
        }

        let mut bulk_up_to = up_to.min(self.min_length);
        let destination_end = i64::from(offset) + bit_set.length() as i64;
        if destination_end < i64::from(bulk_up_to) {
            bulk_up_to = destination_end as i32;
        }

        if doc < bulk_up_to {
            let mut scratch = match self.scratch.take() {
                Some(mut scratch) if scratch.length() == bit_set.length() => {
                    scratch.clear_all();
                    scratch
                }
                _ => FixedBitSet::new(bit_set.length()),
            };

            self.approximation_into_bit_set(bulk_up_to, &mut scratch, offset)?;
            for bit_set_mask in &self.bit_sets {
                bit_set_mask.apply_mask(&mut scratch, offset as usize)?;
            }
            bit_set.or_set(&scratch);
            self.scratch = Some(scratch);

            let lead_doc = self.doc_id();
            self.bit_set_do_next(lead_doc)?;
        }

        if self.doc_id() < up_to {
            default_into_bit_set(self, up_to, bit_set, offset)?;
        }
        Ok(())
    }

    /// The iterators `ConjunctionDISI.addIterator` moves up
    /// (`ConjunctionDISI.java:61-76`): `lead1`, `lead2` and `others`, or, with
    /// bit set clauses, the `lead` as it is and the `bitSetIterators`.
    ///
    /// A clause is named by its position plus one; `0` names a `lead` that is
    /// itself a `ConjunctionDISI`.
    fn conjunction_parts(&mut self) -> ConjunctionParts {
        let part_of = |i: &usize| {
            let clause = &self.clauses[*i];
            ConjunctionPart {
                id: Some(i + 1),
                cost: clause.cost,
                doc: self.clause_doc(*i),
                bit_set: clause.bit_set.clone(),
            }
        };
        let iterators = if self.bit_set_order.is_empty() || self.approx_order.len() == 1 {
            self.approx_order
                .iter()
                .chain(&self.bit_set_order)
                .map(part_of)
                .collect()
        } else {
            let lead = ConjunctionPart {
                id: Some(0),
                cost: self.cost,
                doc: self.doc_id(),
                bit_set: None,
            };
            std::iter::once(lead)
                .chain(self.bit_set_order.iter().map(part_of))
                .collect()
        };
        ConjunctionParts {
            iterators,
            two_phases: Vec::new(),
        }
    }

    fn conjunction_part(&mut self, part: Option<usize>, op: ConjunctionOp<'_>) -> Result<i32> {
        match (part, op) {
            (None, op) => op.apply_to(self),
            (Some(0), ConjunctionOp::NextDoc) => self.approximation_next_doc(),
            (Some(0), ConjunctionOp::Advance(target)) => self.approximation_advance(target),
            (
                Some(0),
                ConjunctionOp::IntoBitSet {
                    up_to,
                    bit_set,
                    offset,
                },
            ) => {
                self.approximation_into_bit_set(up_to, bit_set, offset)?;
                Ok(self.doc_id())
            }
            (Some(0), ConjunctionOp::SetDocId(_)) => Err(LuceneError::illegal_state(
                "a ConjunctionDISI is not a BitSetIterator".to_string(),
            )),
            (Some(id), op) => self.move_clause(id - 1, op),
        }
    }
}

impl TwoPhaseIterator for ConjunctionDISI {
    fn approximation(&mut self) -> &mut dyn DocIdSetIterator {
        self
    }

    fn approximation_ref(&self) -> &dyn DocIdSetIterator {
        self
    }

    fn matches(&mut self) -> Result<bool> {
        // match cheapest first
        for k in 0..self.two_phases.len() {
            if !self.conjunction_matches(k)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn match_cost(&self) -> f32 {
        self.match_cost
    }

    /// `ConjunctionTwoPhaseIterator.twoPhaseIterators`, which
    /// `addTwoPhaseIterator` adds one by one (`ConjunctionDISI.java:84-88`).
    fn conjunction_two_phases(&self) -> Vec<f32> {
        self.two_phases.iter().map(|t| t.match_cost).collect()
    }

    fn conjunction_matches(&mut self, two_phase: usize) -> Result<bool> {
        let clause = &self.two_phases[two_phase];
        let member = &mut self.members[clause.member];
        match clause.part {
            None => member.matches(),
            Some(part) => member.confirm(part),
        }
    }
}

/// Adds `scorer` to `members`, splitting it into two phases when it supports
/// an approximation.
///
/// Equivalent to `ConjunctionDISI.addScorer(Scorer, List<DocIdSetIterator>,
/// List<TwoPhaseIterator>)`, which dispatches to
/// [`add_two_phase_iterator`] when `scorer.twoPhaseIterator()` is non-`null`
/// and to [`add_iterator`] otherwise. Here the split is performed by
/// [`ConjunctionMember::from_scorer`], because this port keeps the `Scorer`
/// itself so that [`ConjunctionScorer`](crate::search::ConjunctionScorer) can
/// score the matches; see the [module documentation](self).
pub fn add_scorer(scorer: Box<dyn Scorer>, members: &mut Vec<ConjunctionMember>) {
    members.push(ConjunctionMember::from_scorer(scorer).collapsed());
}

/// Adds `disi` to `members`, collapsing it when it is another conjunction.
///
/// Equivalent to `ConjunctionDISI.addIterator(DocIdSetIterator,
/// List<DocIdSetIterator>, List<TwoPhaseIterator>)`.
///
/// A two-phase iterator behind `disi` and the clauses of a nested conjunction
/// become clauses of the parent; see the [module documentation](self).
pub fn add_iterator(disi: Box<dyn DocIdSetIterator>, members: &mut Vec<ConjunctionMember>) {
    members.push(ConjunctionMember::from_iterator(disi).collapsed());
}

/// Adds `two_phase` to `members` as a clause whose candidates still need
/// confirming.
///
/// Equivalent to `ConjunctionDISI.addTwoPhaseIterator(TwoPhaseIterator,
/// List<DocIdSetIterator>, List<TwoPhaseIterator>)`, which appends the
/// approximation to `allIterators` and the two-phase iterator itself to
/// `twoPhaseIterators`. Here a single [`ConjunctionMember`] carries both,
/// because Rust cannot own an approximation apart from the iterator that
/// produces it. The approximation, and a `two_phase` that is itself a
/// conjunction, are collapsed; see the [module documentation](self).
pub fn add_two_phase_iterator(
    two_phase: Box<dyn TwoPhaseIterator>,
    members: &mut Vec<ConjunctionMember>,
) {
    members.push(ConjunctionMember::from_two_phase(two_phase).collapsed());
}

/// Builds a conjunction over the given clauses and returns it in the shape a
/// caller can tell apart.
///
/// Equivalent to `ConjunctionDISI.createConjunction(List<DocIdSetIterator>,
/// List<TwoPhaseIterator>)`.
///
/// **Divergence from Lucene 10.6.1.** Java's `allIterators` also holds the
/// approximation of every entry of `twoPhaseIterators`; here each two-phase
/// clause carries its own approximation, because Rust cannot own an
/// approximation apart from the iterator that produces it. The result is
/// returned as a [`ScorerIterator`] rather than as an erased
/// `DocIdSetIterator`, for the reason that type documents.
///
/// # Errors
///
/// As [`ConjunctionDISI::new`].
pub fn create_conjunction(members: Vec<ConjunctionMember>) -> Result<ScorerIterator> {
    let conjunction = ConjunctionDISI::new(members)?;
    if conjunction.has_two_phase() {
        Ok(ScorerIterator::TwoPhase(Box::new(conjunction)))
    } else {
        Ok(ScorerIterator::Simple(Box::new(conjunction)))
    }
}

/// Returns the error Java throws when the clauses are not all positioned on the
/// same document.
///
/// Equivalent to the private static
/// `ConjunctionDISI.throwSubIteratorsNotOnSameDocument()`, which throws an
/// `IllegalArgumentException` where Rust returns one for the caller to
/// propagate.
fn throw_sub_iterators_not_on_same_document() -> LuceneError {
    LuceneError::illegal_argument(
        "Sub-iterators of ConjunctionDISI are not on the same document!".to_string(),
    )
}

#[cfg(test)]
mod bit_set_conjunction_tests {
    use super::*;
    use crate::util::FixedBitSet;

    struct Docs {
        docs: Vec<i32>,
        i: usize,
        doc: i32,
    }

    impl DocIdSetIterator for Docs {
        fn doc_id(&self) -> i32 {
            self.doc
        }
        fn next_doc(&mut self) -> Result<i32> {
            self.doc = self.docs.get(self.i).copied().unwrap_or(NO_MORE_DOCS);
            self.i += 1;
            Ok(self.doc)
        }
        fn advance(&mut self, target: i32) -> Result<i32> {
            while self.doc < target {
                self.next_doc()?;
            }
            Ok(self.doc)
        }
        fn cost(&self) -> i64 {
            self.docs.len() as i64
        }
    }

    /// rmp #297: `createConjunction` moves a `BitSetIterator` costlier than
    /// the cheapest clause into a `BitSetConjunctionDISI`, which tests its bit
    /// set instead of advancing it and only positions it, with `setDocId`, on
    /// a match, and on `NO_MORE_DOCS` once the lead runs out.
    #[test]
    fn a_costlier_bit_set_iterator_is_tested_not_advanced() {
        let mut set = FixedBitSet::new(6);
        set.set(1);
        set.set(3);
        let lead = Docs {
            docs: vec![1, 5],
            i: 0,
            doc: -1,
        };
        let bit_set_iterator = BitSetIterator::new(Arc::new(set), 10).unwrap();
        let mut conjunction = ConjunctionDISI::new(vec![
            ConjunctionMember::from_iterator(Box::new(lead)),
            ConjunctionMember::from_iterator(Box::new(bit_set_iterator)),
        ])
        .unwrap();
        assert_eq!(conjunction.next_doc().unwrap(), 1);
        assert_eq!(conjunction.member(1).doc_id(), 1);
        assert_eq!(conjunction.next_doc().unwrap(), NO_MORE_DOCS);
        assert_eq!(conjunction.member(1).doc_id(), NO_MORE_DOCS);
        assert_eq!(conjunction.member(0).doc_id(), NO_MORE_DOCS);
        assert_eq!(conjunction.cost(), 2);
    }
}
