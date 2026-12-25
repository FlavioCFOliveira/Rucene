//! The base of exact and sloppy phrase matching, ported from
//! `org.apache.lucene.search.PhraseMatcher`.

#![deny(unsafe_code)]

use std::cell::RefCell;
use std::rc::Rc;

use crate::codecs::lucene104::postings_reader::BlockPostingsEnum;
use crate::codecs::lucene90::norms::TypedNorms;
use crate::error::Result;
use crate::index::{
    DocAndFloatFeatureBuffer, FreqAndNormBuffer, Impacts, ImpactsEnum, ImpactsRef, ImpactsSource,
    NumericDocValues, PostingsEnum, SlowImpactsEnum,
};
use crate::search::conjunction_disi::{ConjunctionOp, ConjunctionPart, ConjunctionParts};
use crate::search::doc_id_set_iterator::{DocIdSetIterator, NO_MORE_DOCS};
use crate::search::impacts_disi::ImpactsDISI;
use crate::search::sim_scorer_source::SharedSimScorer;
use crate::search::two_phase_iterator::ScorerIterator;
use crate::util::FixedBitSet;

/// A postings list shared between the conjunction that iterates it and the
/// phrase matcher that reads positions from it.
///
/// **Divergence from Lucene 10.5.0.** Java hands the same `PostingsEnum` object
/// to `ConjunctionUtils.intersectIterators`, to the impacts source and to the
/// `PostingsAndPosition` / `PhrasePositions` that reads its positions; all
/// three then advance and query one object. Rust forbids that aliasing, so the
/// enum lives in an `Rc<RefCell<..>>` that every user shares. Only one of them
/// touches it at a time, so no borrow ever overlaps.
///
/// **Static fast path (rmp #679–#682).** Java's JIT inlines the postings calls
/// of the phrase matchers, which are monomorphic in practice
/// (`BlockPostingsEnum`). The port reaches the enum through a `dyn` call per
/// `freq`, `nextPosition`, `advance`, `nextDoc` and `docID`, so a
/// `BlockPostingsEnum` handed in is moved out of its box once, through the
/// hidden [`PostingsEnum::into_any`] hook, and every call on it is then
/// static and inlinable. Any other enum keeps the `dyn` path. The calls and
/// their results are the same either way.
#[derive(Clone)]
pub struct SharedPostings {
    inner: Rc<RefCell<SharedEnum>>,
}

/// The enum a [`SharedPostings`] holds: the core's block postings enum by its
/// concrete type, any other enum, or a plain postings enum with the
/// `SlowImpactsEnum` Java builds over it.
enum SharedEnum {
    Block(Box<BlockPostingsEnum>),
    Dyn(Box<dyn ImpactsEnum>),
    /// Java iterates the postings enum itself and keeps the `SlowImpactsEnum`
    /// as an impacts source only, so the bulk methods the latter does not
    /// override go to the delegate ([`with_iterator!`]).
    Slow(SlowImpactsEnum),
    /// [`Slow`](Self::Slow) over the core's own postings enum, held by its
    /// concrete type as [`Block`](Self::Block) holds it.
    SlowBlock(SlowImpactsEnum<BlockPostingsEnum>),
}

/// Calls `$body` with `$e` bound to the enum, statically for the block enum.
macro_rules! with_enum {
    ($shared:expr, $e:ident => $body:expr) => {
        match $shared {
            SharedEnum::Block($e) => $body,
            SharedEnum::Dyn($e) => $body,
            SharedEnum::Slow($e) => $body,
            SharedEnum::SlowBlock($e) => $body,
        }
    };
}

/// [`with_enum!`] for the bulk methods: `$e` is the enum Java iterates.
macro_rules! with_iterator {
    ($shared:expr, $e:ident => $body:expr) => {
        match $shared {
            SharedEnum::Block($e) => $body,
            SharedEnum::Dyn($e) => $body,
            SharedEnum::Slow(slow) => {
                let $e = slow.delegate_mut();
                $body
            }
            SharedEnum::SlowBlock(slow) => {
                let $e = slow.delegate_mut();
                $body
            }
        }
    };
}

impl std::fmt::Debug for SharedPostings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedPostings")
    }
}

impl SharedPostings {
    /// Shares a postings list.
    pub fn new(postings: Box<dyn ImpactsEnum>) -> Self {
        let is_block = postings
            .disi_as_any()
            .is_some_and(|any| any.is::<BlockPostingsEnum>());
        let shared = if is_block {
            SharedEnum::Block(
                postings
                    .into_any()
                    .and_then(|any| any.downcast::<BlockPostingsEnum>().ok())
                    .expect("INVARIANT: disi_as_any named a BlockPostingsEnum"),
            )
        } else {
            SharedEnum::Dyn(postings)
        };
        Self {
            inner: Rc::new(RefCell::new(shared)),
        }
    }

    /// Shares a postings list that has no impacts, together with the
    /// `SlowImpactsEnum` over it.
    ///
    /// Equivalent to `iterators.add(postingsEnum); impacts.add(new
    /// SlowImpactsEnum(postingsEnum))` (`SynonymQuery.java:320-322`), and to
    /// what `PhraseQuery` builds when the mode is not `TOP_SCORES`
    /// (`PhraseQuery.java:539-541`).
    pub(crate) fn from_postings(mut postings: Box<dyn PostingsEnum>) -> Self {
        let is_block = postings
            .as_any_mut()
            .is_some_and(|any| any.is::<BlockPostingsEnum>());
        let shared = if is_block {
            SharedEnum::SlowBlock(SlowImpactsEnum::new_typed(
                postings
                    .into_any()
                    .and_then(|any| any.downcast::<BlockPostingsEnum>().ok())
                    .expect("INVARIANT: as_any_mut named a BlockPostingsEnum"),
            ))
        } else {
            SharedEnum::Slow(SlowImpactsEnum::new(postings))
        };
        Self {
            inner: Rc::new(RefCell::new(shared)),
        }
    }

    /// Takes the postings list out of its sharing cell, for a phrase matcher
    /// that owns it from then on.
    ///
    /// When another handle still shares the list, the shared handle itself is
    /// owned instead, so every caller keeps seeing one enum.
    pub(crate) fn into_phrase_postings(self) -> PhrasePostings {
        let inner = match Rc::try_unwrap(self.inner) {
            Ok(cell) => cell.into_inner(),
            Err(inner) => SharedEnum::Dyn(Box::new(SharedPostings { inner })),
        };
        PhrasePostings { inner }
    }

    /// Returns the term frequency in the current document.
    ///
    /// Equivalent to `PostingsEnum.freq()`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the frequency.
    #[inline]
    pub fn freq(&self) -> Result<i32> {
        with_enum!(&*self.inner.borrow(), e => e.freq())
    }

    /// Returns the next position.
    ///
    /// Equivalent to `PostingsEnum.nextPosition()`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the position.
    #[inline]
    pub fn next_position(&self) -> Result<i32> {
        with_enum!(&mut *self.inner.borrow_mut(), e => e.next_position())
    }

    /// Returns the start offset of the current position.
    ///
    /// Equivalent to `PostingsEnum.startOffset()`.
    pub fn start_offset(&self) -> i32 {
        with_enum!(&*self.inner.borrow(), e => e.start_offset())
    }

    /// Returns the end offset of the current position.
    ///
    /// Equivalent to `PostingsEnum.endOffset()`.
    pub fn end_offset(&self) -> i32 {
        with_enum!(&*self.inner.borrow(), e => e.end_offset())
    }

    /// Returns the cost of this postings list.
    ///
    /// Equivalent to `DocIdSetIterator.cost()`.
    pub fn cost(&self) -> i64 {
        with_enum!(&*self.inner.borrow(), e => e.cost())
    }
}

impl DocIdSetIterator for SharedPostings {
    fn java_to_string(&self) -> String {
        match &*self.inner.borrow() {
            SharedEnum::Block(e) => e.java_to_string(),
            SharedEnum::Dyn(e) => e.java_to_string(),
            SharedEnum::Slow(e) => e.delegate_ref().java_to_string(),
            SharedEnum::SlowBlock(e) => e.delegate_ref().java_to_string(),
        }
    }

    #[inline]
    fn doc_id(&self) -> i32 {
        with_enum!(&*self.inner.borrow(), e => e.doc_id())
    }

    #[inline]
    fn next_doc(&mut self) -> Result<i32> {
        with_enum!(&mut *self.inner.borrow_mut(), e => e.next_doc())
    }

    #[inline]
    fn advance(&mut self, target: i32) -> Result<i32> {
        with_enum!(&mut *self.inner.borrow_mut(), e => e.advance(target))
    }

    fn cost(&self) -> i64 {
        with_enum!(&*self.inner.borrow(), e => e.cost())
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        with_iterator!(&mut *self.inner.borrow_mut(), e => e.into_bit_set(up_to, bit_set, offset))
    }

    fn into_array(&mut self, up_to: i32, docs: &mut [i32]) -> Result<usize> {
        with_iterator!(&mut *self.inner.borrow_mut(), e => e.into_array(up_to, docs))
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        with_iterator!(&mut *self.inner.borrow_mut(), e => e.doc_id_run_end())
    }
}

impl ImpactsSource for SharedPostings {
    fn advance_shallow(&mut self, target: i32) -> Result<()> {
        with_enum!(&mut *self.inner.borrow_mut(), e => e.advance_shallow(target))
    }

    /// The shared enum's own view, lent with the `RefCell` borrow held for as
    /// long as the view lives ([`ImpactsRef::Guarded`]): Java returns the
    /// enum's view, which reads the enum's fields until it is advanced. A
    /// view the enum builds per call (Java's `new Impacts()`) cannot outlive
    /// that borrow here, so it is copied, level by level, into an owned
    /// [`CopiedImpacts`].
    fn get_impacts(&mut self) -> Result<ImpactsRef<'_>> {
        let mut built: Option<Result<CopiedImpacts>> = None;
        let lent = std::cell::RefMut::filter_map(self.inner.borrow_mut(), |inner| {
            let impacts = match inner {
                SharedEnum::Block(e) => e.get_impacts(),
                SharedEnum::Dyn(e) => e.get_impacts(),
                SharedEnum::Slow(e) => e.get_impacts(),
                SharedEnum::SlowBlock(e) => e.get_impacts(),
            };
            match impacts {
                Ok(ImpactsRef::Borrowed(view)) => Some(view),
                Ok(mut view) => {
                    built = Some(Ok(CopiedImpacts::copy_of(&mut *view)));
                    None
                }
                Err(error) => {
                    built = Some(Err(error));
                    None
                }
            }
        });
        match lent {
            Ok(view) => Ok(ImpactsRef::Guarded(view)),
            Err(_) => Ok(ImpactsRef::Owned(Box::new(built.expect(
                "INVARIANT: the closure records a view or an error when it lends none",
            )?))),
        }
    }
}

impl std::fmt::Display for SharedPostings {
    /// Port-only sharing wrapper with no Lucene counterpart: Java hands the
    /// same `ImpactsEnum` object to three collaborators, so what would be
    /// rendered there is the enumeration itself. This forwards to it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &*self.inner.borrow() {
            SharedEnum::Block(e) => std::fmt::Display::fmt(&**e, f),
            SharedEnum::Dyn(e) => std::fmt::Display::fmt(&**e, f),
            SharedEnum::Slow(e) => std::fmt::Display::fmt(e.delegate_ref(), f),
            SharedEnum::SlowBlock(e) => std::fmt::Display::fmt(e.delegate_ref(), f),
        }
    }
}

impl PostingsEnum for SharedPostings {
    #[inline]
    fn freq(&self) -> Result<i32> {
        SharedPostings::freq(self)
    }

    #[inline]
    fn next_position(&mut self) -> Result<i32> {
        SharedPostings::next_position(self)
    }

    fn start_offset(&self) -> i32 {
        SharedPostings::start_offset(self)
    }

    fn end_offset(&self) -> i32 {
        SharedPostings::end_offset(self)
    }

    /// **Divergence from Lucene 10.5.0.** The payload of the current position
    /// cannot travel out of the shared borrow, so this handle reports no
    /// payload. Nothing that shares a postings list this way — the phrase
    /// matchers, [`SynonymQuery`](crate::search::SynonymQuery) and
    /// [`CombinedFieldQuery`](crate::search::CombinedFieldQuery) — reads
    /// payloads; reach the underlying enum directly when they are needed.
    fn get_payload(&self) -> Result<Option<&[u8]>> {
        Ok(None)
    }

    fn next_postings(&mut self, up_to: i32, buffer: &mut DocAndFloatFeatureBuffer) -> Result<()> {
        with_iterator!(&mut *self.inner.borrow_mut(), e => e.next_postings(up_to, buffer))
    }
}

impl ImpactsEnum for SharedPostings {}

/// One phrase term's postings list, owned by the
/// [`PhraseConjunction`] of its phrase matcher.
///
/// Java's phrase matchers hold the term's `PostingsEnum` by reference in
/// three places: the conjunction that iterates it, the impacts source and the
/// `PhrasePositions` / `PostingsAndPosition` that reads its positions
/// (`SloppyPhraseMatcher.java:95-102`, `ExactPhraseMatcher.java:62-82`). Here
/// the conjunction owns the enums in a slice (an arena), and the readers of
/// positions hold an index into it: the equivalent of those shared
/// references, with no reference counting and no runtime borrow check. The
/// core's block postings enum is held by its concrete type, so that every
/// per-position call is static and inlinable, as Java's JIT inlines the
/// monomorphic call; any other enum is called through `dyn`. The calls and
/// their results are the same either way.
pub struct PhrasePostings {
    inner: SharedEnum,
}

impl std::fmt::Debug for PhrasePostings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PhrasePostings")
    }
}

impl PhrasePostings {
    /// The core's block postings enum, when it is the one held.
    ///
    /// PERF: the methods a phrase calls per document and per position inline
    /// this case and leave the others out of line.
    #[inline(always)]
    fn block(&self) -> Option<&BlockPostingsEnum> {
        match &self.inner {
            SharedEnum::Block(e) => Some(e),
            SharedEnum::SlowBlock(e) => Some(e.delegate_ref()),
            SharedEnum::Dyn(_) | SharedEnum::Slow(_) => None,
        }
    }

    /// The mutable form of [`block`](Self::block).
    #[inline(always)]
    fn block_mut(&mut self) -> Option<&mut BlockPostingsEnum> {
        match &mut self.inner {
            SharedEnum::Block(e) => Some(e),
            SharedEnum::SlowBlock(e) => Some(e.delegate_mut()),
            SharedEnum::Dyn(_) | SharedEnum::Slow(_) => None,
        }
    }

    /// Returns the term frequency in the current document.
    ///
    /// Equivalent to `PostingsEnum.freq()`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the frequency.
    #[inline(always)]
    pub fn freq(&self) -> Result<i32> {
        match self.block() {
            Some(e) => e.freq(),
            None => self.freq_of_other(),
        }
    }

    /// [`freq`](Self::freq) for a caller that has the enum to itself.
    #[inline(always)]
    pub(crate) fn freq_exclusive(&mut self) -> Result<i32> {
        match self.block_mut() {
            Some(e) => e.freq_exclusive(),
            None => self.freq_of_other(),
        }
    }

    #[inline(never)]
    fn freq_of_other(&self) -> Result<i32> {
        with_enum!(&self.inner, e => e.freq())
    }

    /// Returns the next position.
    ///
    /// Equivalent to `PostingsEnum.nextPosition()`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the position.
    #[inline(always)]
    pub fn next_position(&mut self) -> Result<i32> {
        match self.block_mut() {
            Some(e) => e.next_position_inlined(),
            None => self.next_position_of_other(),
        }
    }

    /// [`next_position`](Self::next_position) where the positions of the
    /// current document are normally pending: only that step is inlined, and
    /// the rest of `nextPosition()` stays out of line.
    #[inline(always)]
    pub(crate) fn next_position_in_doc(&mut self) -> Result<i32> {
        match self.block_mut() {
            Some(e) => e.next_position_in_doc(),
            None => self.next_position_of_other(),
        }
    }

    /// Calls [`next_position`](Self::next_position) until it returns a position
    /// at or above `target`, at least once and at most `max_calls` times.
    /// Returns the last position and the number of calls.
    #[inline(always)]
    pub(crate) fn advance_position(&mut self, target: i32, max_calls: u32) -> Result<(i32, u32)> {
        match self.block_mut() {
            Some(e) => e.advance_position(target, max_calls),
            None => self.advance_position_of_other(target, max_calls),
        }
    }

    #[inline(never)]
    fn advance_position_of_other(&mut self, target: i32, max_calls: u32) -> Result<(i32, u32)> {
        let mut calls = 0;
        loop {
            let position = with_enum!(&mut self.inner, e => e.next_position())?;
            calls += 1;
            if position >= target || calls == max_calls {
                return Ok((position, calls));
            }
        }
    }

    #[inline(never)]
    fn next_position_of_other(&mut self) -> Result<i32> {
        with_enum!(&mut self.inner, e => e.next_position())
    }

    /// Returns the start offset of the current position.
    ///
    /// Equivalent to `PostingsEnum.startOffset()`.
    pub fn start_offset(&self) -> i32 {
        with_enum!(&self.inner, e => e.start_offset())
    }

    /// Returns the end offset of the current position.
    ///
    /// Equivalent to `PostingsEnum.endOffset()`.
    pub fn end_offset(&self) -> i32 {
        with_enum!(&self.inner, e => e.end_offset())
    }

    #[inline(always)]
    fn doc_id(&self) -> i32 {
        if let Some(e) = self.block() {
            return e.doc_id();
        }
        with_enum!(&self.inner, e => e.doc_id())
    }

    #[inline(always)]
    fn next_doc(&mut self) -> Result<i32> {
        match self.block_mut() {
            Some(e) => e.next_doc_inlined(),
            None => self.next_doc_of_other(),
        }
    }

    #[inline(never)]
    fn next_doc_of_other(&mut self) -> Result<i32> {
        with_enum!(&mut self.inner, e => e.next_doc())
    }

    #[allow(clippy::wrong_self_convention)]
    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        with_iterator!(&mut self.inner, e => e.into_bit_set(up_to, bit_set, offset))
    }

    #[inline(always)]
    fn advance(&mut self, target: i32) -> Result<i32> {
        match self.block_mut() {
            Some(e) => e.advance_inlined(target),
            None => self.advance_of_other(target),
        }
    }

    #[inline(never)]
    fn advance_of_other(&mut self, target: i32) -> Result<i32> {
        with_enum!(&mut self.inner, e => e.advance(target))
    }

    fn cost(&self) -> i64 {
        with_enum!(&self.inner, e => e.cost())
    }

    fn advance_shallow(&mut self, target: i32) -> Result<()> {
        with_enum!(&mut self.inner, e => e.advance_shallow(target))
    }

    fn get_impacts(&mut self) -> Result<ImpactsRef<'_>> {
        with_enum!(&mut self.inner, e => e.get_impacts())
    }
}

/// The impacts a [`PhraseConjunction`] reports to its `MaxScoreCache`.
#[derive(Debug, Clone, Copy)]
enum PhraseImpacts {
    /// The sloppy matcher's dummy impacts ([`DummyImpactsSource`]).
    Dummy,
    /// The exact matcher's merged impacts of every term
    /// (`ExactPhraseMatcher.mergeImpacts`), led by the term at this index.
    Merged { lead_index: usize },
}

/// The conjunction of a phrase's term postings, which owns them.
///
/// Equivalent to the `ConjunctionDISI` that
/// `ConjunctionUtils.intersectIterators` builds over the phrase's
/// `PostingsEnum`s (`ConjunctionUtils.java:52-63`, `ConjunctionDISI.java:93-199`):
/// the iterators sorted by
/// increasing cost, a stable sort, the two cheapest leading
/// (`ConjunctionDISI.doNext`, `ConjunctionDISI.java:165-199`). Postings are
/// never bit set iterators nor two-phase iterators, so the bit set and
/// two-phase branches of `createConjunction` never apply.
///
/// It is also the impacts source of the phrase: dummy impacts for sloppy
/// phrases (`SloppyPhraseMatcher.java:103-139`), the merged impacts of every
/// term for exact phrases (`ExactPhraseMatcher.mergeImpacts`,
/// `ExactPhraseMatcher.java:207-300`). Java builds those sources over the same
/// enum objects; here they read the owned enums.
///
/// The postings stay in the order the matcher received them, so a phrase
/// position's ordinal indexes its own postings list.
pub struct PhraseConjunction {
    postings: Vec<PhrasePostings>,
    lead1: usize,
    lead2: usize,
    others: Vec<usize>,
    impacts: PhraseImpacts,
}

impl std::fmt::Debug for PhraseConjunction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhraseConjunction")
            .field("terms", &self.postings.len())
            .finish_non_exhaustive()
    }
}

impl PhraseConjunction {
    fn new(postings: Vec<PhrasePostings>, impacts: PhraseImpacts) -> Result<Self> {
        if postings.len() < 2 {
            return Err(crate::error::LuceneError::illegal_argument(
                "Cannot make a ConjunctionDISI of less than 2 iterators".to_string(),
            ));
        }
        // Check that all sub-iterators are on the same doc ID
        // (`ConjunctionDISI.java:95-104`).
        let cur_doc = postings[0].doc_id();
        if postings.iter().any(|p| p.doc_id() != cur_doc) {
            return Err(crate::error::LuceneError::illegal_argument(
                "Sub-iterators of ConjunctionDISI are not on the same document!".to_string(),
            ));
        }
        // Sort the list first to allow the sparser iterator to lead the
        // matching (`ConjunctionDISI.java:129-131`; `CollectionUtil.timSort` is
        // stable, and so is `sort_by_key`).
        let mut order: Vec<usize> = (0..postings.len()).collect();
        order.sort_by_key(|&i| postings[i].cost());
        Ok(Self {
            lead1: order[0],
            lead2: order[1],
            others: order[2..].to_vec(),
            postings,
            impacts,
        })
    }

    /// The conjunction of a sloppy phrase, with dummy impacts.
    pub(crate) fn sloppy(postings: Vec<PhrasePostings>) -> Result<Self> {
        Self::new(postings, PhraseImpacts::Dummy)
    }

    /// The conjunction of an exact phrase, with the merged impacts of its
    /// terms.
    ///
    /// Iteration of block boundaries uses the impacts enum with the lower
    /// cost, consistent with `BlockMaxConjunctionScorer`
    /// (`ExactPhraseMatcher.java:208-216`).
    pub(crate) fn exact(postings: Vec<PhrasePostings>) -> Result<Self> {
        let mut lead_index = 0usize;
        for (i, e) in postings.iter().enumerate() {
            if i == 0 || e.cost() < postings[lead_index].cost() {
                lead_index = i;
            }
        }
        Self::new(postings, PhraseImpacts::Merged { lead_index })
    }

    /// The postings lists, in the order the matcher received them.
    #[inline]
    pub fn postings(&self) -> &[PhrasePostings] {
        &self.postings
    }

    /// The postings lists, mutably, in the order the matcher received them.
    #[inline]
    pub fn postings_mut(&mut self) -> &mut [PhrasePostings] {
        &mut self.postings
    }

    /// Equivalent to the private `ConjunctionDISI.doNext(int)`
    /// (`ConjunctionDISI.java:165-199`).
    ///
    /// PERF: compiled into its two callers. A conjunction that leap-frogs with
    /// another iterator makes one call of `advance` per candidate, so a second
    /// frame is a visible share of it.
    #[inline(always)]
    fn do_next(&mut self, mut doc: i32) -> Result<i32> {
        let (lead1, lead2) = (self.lead1, self.lead2);
        'advance_head: loop {
            debug_assert_eq!(doc, self.postings[lead1].doc_id());

            // Find agreement between the two iterators with the lower costs;
            // they are special-cased because they do not need the
            // `other.docID() < doc` check the other iterators need.
            let next2 = self.postings[lead2].advance(doc)?;
            if next2 != doc {
                doc = self.postings[lead1].advance(next2)?;
                if next2 != doc {
                    continue 'advance_head;
                }
            }

            // Then find agreement with the other iterators.
            for k in 0..self.others.len() {
                let other = self.others[k];
                // `other.docID()` may already equal `doc` if the previous
                // iteration continued `advanceHead` and the advance on the
                // lead exactly matched.
                if self.postings[other].doc_id() < doc {
                    let next = self.postings[other].advance(doc)?;
                    if next > doc {
                        // Iterator beyond the current doc: advance the lead
                        // and continue to the new highest doc.
                        doc = self.postings[lead1].advance(next)?;
                        continue 'advance_head;
                    }
                }
            }

            // Success: all iterators are on the same doc.
            return Ok(doc);
        }
    }

    /// Equivalent to the private `ConjunctionDISI.assertItersOnSameDoc()`.
    fn assert_iters_on_same_doc(&self) -> bool {
        let cur_doc = self.postings[self.lead1].doc_id();
        self.postings.iter().all(|p| p.doc_id() == cur_doc)
    }
}

impl DocIdSetIterator for PhraseConjunction {
    #[inline]
    fn doc_id(&self) -> i32 {
        self.postings[self.lead1].doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        debug_assert!(
            self.assert_iters_on_same_doc(),
            "Sub-iterators of ConjunctionDISI are not on the same document!"
        );
        let doc = self.postings[self.lead1].next_doc()?;
        self.do_next(doc)
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        debug_assert!(
            self.assert_iters_on_same_doc(),
            "Sub-iterators of ConjunctionDISI are not one the same document!"
        );
        let doc = self.postings[self.lead1].advance(target)?;
        self.do_next(doc)
    }

    /// `ConjunctionDISI.cost()`: the cost of the cheapest iterator.
    fn cost(&self) -> i64 {
        self.postings[self.lead1].cost()
    }

    /// The clauses Java moves up when this `ConjunctionDISI` is nested in
    /// another: `lead1`, `lead2`, `others`, each named by its position in the
    /// postings.
    fn conjunction_parts(&mut self) -> ConjunctionParts {
        let iterators = [self.lead1, self.lead2]
            .iter()
            .chain(&self.others)
            .map(|&i| ConjunctionPart {
                id: Some(i),
                cost: self.postings[i].cost(),
                doc: self.postings[i].doc_id(),
                bit_set: None,
            })
            .collect();
        ConjunctionParts {
            iterators,
            two_phases: Vec::new(),
        }
    }

    fn conjunction_part(&mut self, part: Option<usize>, op: ConjunctionOp<'_>) -> Result<i32> {
        let Some(part) = part else {
            return op.apply_to(self);
        };
        let postings = &mut self.postings[part];
        match op {
            ConjunctionOp::NextDoc => postings.next_doc(),
            ConjunctionOp::Advance(target) => postings.advance(target),
            ConjunctionOp::IntoBitSet {
                up_to,
                bit_set,
                offset,
            } => {
                postings.into_bit_set(up_to, bit_set, offset)?;
                Ok(postings.doc_id())
            }
            ConjunctionOp::SetDocId(_) => Err(crate::error::LuceneError::illegal_state(
                "a PostingsEnum is not a BitSetIterator".to_string(),
            )),
        }
    }
}

impl ImpactsSource for PhraseConjunction {
    fn advance_shallow(&mut self, target: i32) -> Result<()> {
        match self.impacts {
            PhraseImpacts::Dummy => Ok(()),
            PhraseImpacts::Merged { .. } => {
                for postings in &mut self.postings {
                    postings.advance_shallow(target)?;
                }
                Ok(())
            }
        }
    }

    fn get_impacts(&mut self) -> Result<ImpactsRef<'_>> {
        match self.impacts {
            PhraseImpacts::Dummy => Ok(ImpactsRef::Owned(Box::new(DummyImpacts::new()))),
            PhraseImpacts::Merged { lead_index } => {
                let mut impacts = Vec::with_capacity(self.postings.len());
                for postings in &mut self.postings {
                    impacts.push(postings.get_impacts()?);
                }
                Ok(ImpactsRef::Owned(Box::new(
                    crate::search::exact_phrase_matcher::MergedImpacts::new(impacts, lead_index),
                )))
            }
        }
    }
}

/// A [`DocIdSetIterator`] paired with the [`ImpactsSource`] that describes it.
///
/// **This has no counterpart in Lucene 10.5.0.** Java passes the iterator and
/// the impacts source to `new ImpactsDISI(iterator, new MaxScoreCache(source,
/// scorer))` as two separate objects. This port's
/// [`MaxScoreCache`](crate::search::MaxScoreCache) does not hold its source —
/// see its own documentation — so [`ImpactsDISI`] holds one value that is
/// both, which is what this type is. The phrase matchers,
/// [`SynonymQuery`](crate::search::SynonymQuery) and
/// [`CombinedFieldQuery`](crate::search::CombinedFieldQuery) all build one.
pub struct IteratorWithImpacts<I: DocIdSetIterator = Box<dyn DocIdSetIterator>> {
    iterator: I,
    impacts: Box<dyn ImpactsSource>,
}

impl<I: DocIdSetIterator> std::fmt::Debug for IteratorWithImpacts<I> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IteratorWithImpacts")
    }
}

impl<I: DocIdSetIterator> IteratorWithImpacts<I> {
    /// Pairs an iterator with the impacts that describe it.
    pub fn new(iterator: I, impacts: Box<dyn ImpactsSource>) -> Self {
        Self { iterator, impacts }
    }

    /// Returns the wrapped iterator.
    pub fn iterator_ref(&self) -> &I {
        &self.iterator
    }
}

impl IteratorWithImpacts<Box<dyn DocIdSetIterator>> {
    /// Pairs a [`ScorerIterator`] with the impacts that describe it.
    pub fn from_scorer_iterator(iterator: ScorerIterator, impacts: Box<dyn ImpactsSource>) -> Self {
        Self::new(iterator.into_doc_id_set_iterator(), impacts)
    }
}

impl<I: DocIdSetIterator> DocIdSetIterator for IteratorWithImpacts<I> {
    fn java_to_string(&self) -> String {
        self.iterator.java_to_string()
    }

    fn wraps_two_phase_iterator(&self) -> bool {
        self.iterator.wraps_two_phase_iterator()
    }

    fn doc_id(&self) -> i32 {
        self.iterator.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.iterator.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.iterator.advance(target)
    }

    fn cost(&self) -> i64 {
        self.iterator.cost()
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        self.iterator.into_bit_set(up_to, bit_set, offset)
    }

    fn into_array(&mut self, up_to: i32, docs: &mut [i32]) -> Result<usize> {
        self.iterator.into_array(up_to, docs)
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        self.iterator.doc_id_run_end()
    }
}

impl<I: DocIdSetIterator> ImpactsSource for IteratorWithImpacts<I> {
    fn advance_shallow(&mut self, target: i32) -> Result<()> {
        self.impacts.advance_shallow(target)
    }

    fn get_impacts(&mut self) -> Result<ImpactsRef<'_>> {
        self.impacts.get_impacts()
    }
}

/// The impacts-aware approximation both phrase matchers expose: the
/// [`PhraseConjunction`] that owns the phrase's postings, wrapped with its
/// `MaxScoreCache` (`new ImpactsDISI(approximation, new
/// MaxScoreCache(impactsSource, scorer))`, `SloppyPhraseMatcher.java:140`,
/// `ExactPhraseMatcher.java:67-68`).
pub type PhraseImpactsDISI = ImpactsDISI<PhraseConjunction>;

/// The part of a [`PhraseScorer`](crate::search::PhraseScorer) that scores a
/// frequency: Java's `simScorer`, `norms` and `minCompetitiveScore` fields.
#[doc(hidden)]
pub struct PhraseScoring {
    sim_scorer: SharedSimScorer,
    /// The norms, by concrete type when they are a core norms iterator.
    norms: Option<TypedNorms>,
    /// The document of [`norm`](Self::norm), or a value no document has.
    norm_doc: i32,
    norm: i64,
    pub(crate) min_competitive_score: f32,
}

impl PhraseScoring {
    pub(crate) fn new(
        sim_scorer: SharedSimScorer,
        norms: Option<Box<dyn NumericDocValues>>,
    ) -> Self {
        Self {
            sim_scorer,
            norms: norms.map(TypedNorms::new),
            norm_doc: i32::MIN,
            norm: 1,
            min_competitive_score: 0.0,
        }
    }

    /// The score of `freq` on `doc`, whose norm is `1` when the field has none.
    ///
    /// PERF: a document whose highest score is competitive is scored twice, by
    /// `matches()` and by `score()` (`PhraseScorer.java:64-81, 87-98`); the
    /// norm the first read is kept for the second.
    #[inline(always)]
    pub(crate) fn score(&mut self, freq: f32, doc: i32) -> Result<f32> {
        if doc != self.norm_doc {
            if let Some(norms) = self.norms.as_mut() {
                self.norm = norms.value_or(doc, 1)?;
            }
            self.norm_doc = doc;
        }
        Ok(self.sim_scorer.score(freq, self.norm))
    }
}

/// The base of exact and sloppy phrase matching.
///
/// Equivalent to the abstract class `org.apache.lucene.search.PhraseMatcher`.
/// To find matches on a document, first advance
/// [`approximation`](Self::approximation) to the relevant document, then call
/// [`reset_positions`](Self::reset_positions); the matches are then iterated
/// with [`next_match`](Self::next_match).
///
/// **Divergence from Lucene 10.5.0.** Java's `impactsApproximation()` hands the
/// `ImpactsDISI` itself to `PhraseScorer`, which then reads its `MaxScoreCache`
/// and pushes the minimum competitive score into it. That object owns the
/// approximation in this port, and the two matchers wrap different iterators,
/// so the three operations the scorer performs on it —
/// [`set_min_competitive_score`](Self::set_min_competitive_score),
/// [`advance_shallow`](Self::advance_shallow) and
/// [`get_max_score`](Self::get_max_score) — are declared here instead.
pub trait PhraseMatcher {
    /// An approximation that only matches documents that have all terms.
    ///
    /// Equivalent to `PhraseMatcher.approximation()`.
    fn approximation(&mut self) -> &mut dyn DocIdSetIterator;

    /// The same approximation, for inspection.
    ///
    /// The shared-borrow sibling of [`approximation`](Self::approximation); see
    /// [`TwoPhaseIterator::approximation_ref`](crate::search::TwoPhaseIterator::approximation_ref)
    /// for why this port needs the two uses kept apart.
    fn approximation_ref(&self) -> &dyn DocIdSetIterator;

    /// An upper bound on the number of possible matches on this document.
    ///
    /// Equivalent to `PhraseMatcher.maxFreq()`. It may be called before
    /// [`reset_positions`](Self::reset_positions), to enable early termination
    /// of non-competitive documents in
    /// [`ScoreMode::TOP_SCORES`](crate::search::ScoreMode::TOP_SCORES) mode, as
    /// long as the approximation has been advanced to the target document.
    /// Implementations lazily load any required state — term frequencies, for
    /// instance — on first access per document.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the frequencies.
    fn max_freq(&mut self) -> Result<f32>;

    /// Called after the approximation has been advanced, to load the positions
    /// for matching.
    ///
    /// Equivalent to `PhraseMatcher.resetPositions()`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading positions.
    fn reset_positions(&mut self) -> Result<()>;

    /// Finds the next match on the current document, returning `false` if there
    /// are none.
    ///
    /// Equivalent to `PhraseMatcher.nextMatch()`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading positions.
    fn next_match(&mut self) -> Result<bool>;

    /// Whether [`into_any`](Self::into_any) answers.
    #[doc(hidden)]
    fn has_any(&self) -> bool {
        false
    }

    /// This matcher as [`Any`](std::any::Any), so that
    /// [`PhraseScorer`](crate::search::PhraseScorer) can hold it by its concrete
    /// type.
    #[doc(hidden)]
    fn into_any(self: Box<Self>) -> Option<Box<dyn std::any::Any>> {
        None
    }

    /// `approximation_ref().doc_id()`; an override makes the same call through
    /// the concrete type of its approximation.
    #[doc(hidden)]
    fn doc_id(&self) -> i32 {
        self.approximation_ref().doc_id()
    }

    /// `approximation().next_doc()`; an override makes the same call through
    /// the concrete type of its approximation.
    #[doc(hidden)]
    fn next_approximation_doc(&mut self) -> Result<i32> {
        self.approximation().next_doc()
    }

    /// `approximation().advance(target)`; see
    /// [`next_approximation_doc`](Self::next_approximation_doc).
    #[doc(hidden)]
    fn advance_approximation(&mut self, target: i32) -> Result<i32> {
        self.approximation().advance(target)
    }

    /// The `matches()` of `PhraseScorer`'s two-phase view
    /// (`PhraseScorer.java:64-81`), with the scoring it reads once a minimum
    /// competitive score is set.
    ///
    /// As a method of the trait it is compiled once per matcher, with direct
    /// calls; none should override it with another result.
    #[doc(hidden)]
    fn matches(&mut self, competitive: Option<&mut PhraseScoring>) -> Result<bool> {
        if let Some(scoring) = competitive {
            let max_freq = self.max_freq()?;
            if scoring.score(max_freq, self.doc_id())? < scoring.min_competitive_score {
                // The maximum score we could get is less than the minimum
                // competitive score.
                return Ok(false);
            }
        }
        self.reset_and_match()
    }

    /// `resetPositions(); return nextMatch();`, the end of the `matches()` of
    /// `PhraseScorer`'s two-phase view (`PhraseScorer.java:79-81`), in one call.
    #[doc(hidden)]
    #[inline(always)]
    fn reset_and_match(&mut self) -> Result<bool> {
        self.reset_positions()?;
        self.next_match()
    }

    /// The sum of the weights of the current match and of every later match on
    /// the current document: the loop of `PhraseScorer.score()`
    /// (`PhraseScorer.java:87-92`).
    ///
    /// As a method of the trait it is compiled once per matcher, with direct
    /// calls; none should override it with another result.
    #[doc(hidden)]
    fn sum_sloppy_weights(&mut self) -> Result<f32> {
        let mut freq = self.sloppy_weight();
        while self.next_match()? {
            freq += self.sloppy_weight();
        }
        Ok(freq)
    }

    /// Sets the bit `doc - offset` of every document of the approximation, from
    /// its current one up to `up_to`, on which the phrase occurs.
    ///
    /// **This has no counterpart in Lucene.** It is the loop of
    /// `TwoPhaseIterator.intoBitSet` (`TwoPhaseIterator.java:128-137`) over the
    /// two-phase view of `PhraseScorer` without a minimum competitive score.
    /// As a method of the trait it is compiled once per matcher, with direct
    /// calls; none should override it with another result.
    #[doc(hidden)]
    #[allow(clippy::wrong_self_convention)]
    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        let mut doc = self.doc_id();
        while doc < up_to {
            if self.reset_and_match()? {
                bit_set.set((doc - offset) as usize);
            }
            doc = self.next_approximation_doc()?;
        }
        Ok(())
    }

    /// The slop-adjusted weight of the current match; the sum of these weights
    /// is the frequency used for scoring.
    ///
    /// Equivalent to `PhraseMatcher.sloppyWeight()`.
    fn sloppy_weight(&self) -> f32;

    /// The start position of the current match.
    ///
    /// Equivalent to `PhraseMatcher.startPosition()`.
    fn start_position(&self) -> i32;

    /// The end position of the current match.
    ///
    /// Equivalent to `PhraseMatcher.endPosition()`.
    fn end_position(&self) -> i32;

    /// The start offset of the current match.
    ///
    /// Equivalent to `PhraseMatcher.startOffset()`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the offset.
    fn start_offset(&self) -> Result<i32>;

    /// The end offset of the current match.
    ///
    /// Equivalent to `PhraseMatcher.endOffset()`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the offset.
    fn end_offset(&self) -> Result<i32>;

    /// An estimate of the average cost of finding all matches on a document.
    ///
    /// Equivalent to `PhraseMatcher.getMatchCost()`; see
    /// [`TwoPhaseIterator::match_cost`](crate::search::TwoPhaseIterator::match_cost).
    fn get_match_cost(&self) -> f32;

    /// An approximation that is aware of impacts, used for early termination
    /// in [`ScoreMode::TOP_SCORES`](crate::search::ScoreMode::TOP_SCORES) mode.
    ///
    /// Equivalent to the abstract `PhraseMatcher#impactsApproximation`
    /// (`PhraseMatcher.java:43`). Java's `PhraseScorer` keeps the returned
    /// object in a field; here the matcher owns it and lends it out, so the
    /// three methods below reach it through this accessor every time.
    fn impacts_approximation(&mut self) -> &mut PhraseImpactsDISI;

    /// Pushes a minimum competitive score into the impacts approximation.
    ///
    /// Equivalent to `impactsApproximation().setMinCompetitiveScore(float)`.
    fn set_min_competitive_score(&mut self, min_score: f32) {
        self.impacts_approximation()
            .set_min_competitive_score(min_score);
    }

    /// Shallow-advances the impacts approximation.
    ///
    /// Equivalent to
    /// `impactsApproximation().getMaxScoreCache().advanceShallow(int)`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the impacts.
    fn advance_shallow(&mut self, target: i32) -> Result<i32> {
        let (source, cache) = self.impacts_approximation().split_mut();
        cache.advance_shallow(source, target)
    }

    /// Returns the maximum score up to `up_to`, included.
    ///
    /// Equivalent to
    /// `impactsApproximation().getMaxScoreCache().getMaxScore(int)`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the impacts.
    fn get_max_score(&mut self, up_to: i32) -> Result<f32> {
        let (source, cache) = self.impacts_approximation().split_mut();
        cache.get_max_score(source, up_to)
    }
}

/// An [`ImpactsSource`] that reports a single, unbounded dummy impact.
///
/// Equivalent to the anonymous `ImpactsSource`
/// [`SloppyPhraseMatcher`](crate::search::SloppyPhraseMatcher) installs: a good
/// upper bound of the sloppy frequency would be the sum of the sub-frequencies,
/// which is correct but usually so much higher than the actual sloppy frequency
/// that it does not help skip irrelevant documents, so sloppy phrase queries
/// use dummy impacts.
#[derive(Debug, Default, Clone, Copy)]
pub struct DummyImpactsSource;

impl ImpactsSource for DummyImpactsSource {
    fn advance_shallow(&mut self, _target: i32) -> Result<()> {
        Ok(())
    }

    fn get_impacts(&mut self) -> Result<ImpactsRef<'_>> {
        Ok(ImpactsRef::Owned(Box::new(DummyImpacts::new())))
    }
}

/// The single dummy impact [`DummyImpactsSource`] reports: the `new Impacts()`
/// built per call, whose `impactBuffer` holds `(Integer.MAX_VALUE, 1)`
/// (`SloppyPhraseMatcher.java:111-131`), the constant
/// [`DUMMY_IMPACT`](crate::index::postings_enum::DUMMY_IMPACT).
#[derive(Debug, Default, Clone, Copy)]
struct DummyImpacts;

impl DummyImpacts {
    fn new() -> Self {
        Self
    }
}

impl Impacts for DummyImpacts {
    fn num_levels(&self) -> i32 {
        1
    }

    fn doc_id_up_to(&self, _level: i32) -> i32 {
        NO_MORE_DOCS
    }

    fn get_impacts(&mut self, _level: i32) -> &FreqAndNormBuffer {
        &crate::index::postings_enum::DUMMY_IMPACT
    }
}

/// A copy of every level of an [`Impacts`] view.
///
/// **This has no counterpart in Lucene 10.5.0.** It exists only for the
/// [`SharedPostings`] divergence: a view the shared enum builds per call
/// (Java's `new Impacts()`, such as `SlowImpactsEnum`'s) may borrow the enum,
/// and cannot outlive the `RefCell` borrow that reached it, so
/// [`SharedPostings`] answers with a copy of what it reports. The enum is not
/// advanced while the copy is read (Java's contract for the view), so every
/// answer is the one the view would give.
struct CopiedImpacts {
    doc_id_up_to: Vec<i32>,
    levels: Vec<FreqAndNormBuffer>,
}

impl CopiedImpacts {
    fn copy_of(view: &mut dyn Impacts) -> Self {
        let num_levels = view.num_levels().max(0) as usize;
        let mut doc_id_up_to = Vec::with_capacity(num_levels);
        let mut levels = Vec::with_capacity(num_levels);
        for level in 0..num_levels as i32 {
            doc_id_up_to.push(view.doc_id_up_to(level));
            let impacts = view.get_impacts(level);
            let mut copy = FreqAndNormBuffer::new();
            copy.grow_no_copy(impacts.size);
            copy.freqs[..impacts.size].copy_from_slice(&impacts.freqs[..impacts.size]);
            copy.norms[..impacts.size].copy_from_slice(&impacts.norms[..impacts.size]);
            copy.size = impacts.size;
            levels.push(copy);
        }
        Self {
            doc_id_up_to,
            levels,
        }
    }
}

impl Impacts for CopiedImpacts {
    fn num_levels(&self) -> i32 {
        self.levels.len() as i32
    }

    fn doc_id_up_to(&self, level: i32) -> i32 {
        self.doc_id_up_to[level as usize]
    }

    fn get_impacts(&mut self, level: i32) -> &FreqAndNormBuffer {
        &self.levels[level as usize]
    }
}
