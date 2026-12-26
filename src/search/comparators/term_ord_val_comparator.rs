//! Ordinal-based term sorting, ported from
//! `org.apache.lucene.search.comparators.TermOrdValComparator` and its
//! competitive-state hierarchy.

#![deny(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

use crate::error::{LuceneError, Result};
use crate::index::{
    DocValuesSkipIndexType, IndexOptions, LeafReader, LeafReaderContext, PostingsEnum,
    SortedDocValues, SortedDocValuesTermsEnum, TermsEnum, POSTINGS_ENUM_NONE,
};
use crate::search::abstract_doc_id_set_iterator::AbstractDocIdSetIterator;
use crate::search::comparators::updateable_doc_id_set_iterator::UpdateableDocIdSetIterator;
use crate::search::doc_id_set_iterator::{all, empty, DocIdSetIterator, NO_MORE_DOCS};
use crate::search::field_comparator::{SlotComparator, SortValue};
use crate::search::index_searcher::IndexSearcher;
use crate::search::pruning::Pruning;
use crate::search::scorable::Scorable;
use crate::search::skip_block_range_iterator::SkipBlockRangeIterator;
use crate::util::{BytesRef, FixedBitSet, PriorityQueue, PriorityQueueComparator};

/// A postings enum together with the doc-values ordinal of its term.
///
/// Equivalent to the private record
/// `TermOrdValComparator.PostingsEnumAndOrd`.
struct PostingsEnumAndOrd {
    postings: Box<dyn PostingsEnum>,
    ord: i32,
}

/// Orders the disjunction so that the least doc ID is the top of the queue.
///
/// Equivalent to the anonymous `PriorityQueue.lessThan` of
/// `PostingsBasedCompetitiveState.init`.
struct PostingsDocIdComparator;

impl PriorityQueueComparator<Rc<RefCell<PostingsEnumAndOrd>>> for PostingsDocIdComparator {
    fn less_than(
        &self,
        a: &Rc<RefCell<PostingsEnumAndOrd>>,
        b: &Rc<RefCell<PostingsEnumAndOrd>>,
    ) -> bool {
        a.borrow().postings.doc_id() < b.borrow().postings.doc_id()
    }
}

/// The postings of the competitive ordinal range, in ordinal order and as a
/// priority queue ordered by doc ID.
///
/// **Divergence from Lucene 10.6.1.** Java keeps the same
/// `PostingsEnumAndOrd` objects in an `ArrayDeque` (ordered by ordinal, so that
/// ordinals falling out of the competitive range can be trimmed from either
/// end) and in a `PriorityQueue` (ordered by doc ID, which is what iteration
/// needs). Rust cannot put one owned value into two containers, so each entry
/// is an [`Rc`] shared by both — which is exactly the object sharing Java
/// expresses — and both live in this one structure so that the disjunction
/// iterator and the comparator can share it.
struct PostingsDisjunction {
    postings: VecDeque<Rc<RefCell<PostingsEnumAndOrd>>>,
    queue: PriorityQueue<Rc<RefCell<PostingsEnumAndOrd>>, PostingsDocIdComparator>,
}

/// Iterates the union of the postings of every competitive term.
///
/// Equivalent to the anonymous `AbstractDocIdSetIterator` that
/// `PostingsBasedCompetitiveState` builds as its `disjunctionIterator`.
struct DisjunctionIterator {
    base: AbstractDocIdSetIterator,
    disjunction: Rc<RefCell<PostingsDisjunction>>,
}

impl DocIdSetIterator for DisjunctionIterator {
    fn doc_id(&self) -> i32 {
        self.base.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.advance(self.base.doc.wrapping_add(1))
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        let mut disjunction = self.disjunction.borrow_mut();
        loop {
            let top_doc = match disjunction.queue.top() {
                // The priority queue is empty, so none of the remaining
                // documents are competitive.
                None => return Ok(self.base.set(NO_MORE_DOCS)),
                Some(top) => top.borrow().postings.doc_id(),
            };
            if top_doc >= target {
                return Ok(self.base.set(top_doc));
            }
            // Java mutates the top in place and calls `updateTop()`. This crate's
            // priority queue exposes no mutable view of its top, so the entry is
            // popped, advanced and re-added; the queue holds the same entries
            // afterwards, and a binary heap always reports the same minimum.
            let top = disjunction
                .queue
                .pop()
                .expect("INVARIANT: the top was just observed to be present");
            top.borrow_mut().postings.advance(target)?;
            disjunction.queue.add(top);
        }
    }

    fn cost(&self) -> i64 {
        let disjunction = self.disjunction.borrow();
        disjunction
            .postings
            .iter()
            .map(|entry| entry.borrow().postings.cost())
            .sum()
    }
}

/// Whether the adaptive skip iterator is still measuring, actively skipping, or
/// has given up.
///
/// Equivalent to the private enum
/// `SkipperBasedCompetitiveState.State`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkipState {
    Warming,
    Active,
    Disabled,
}

/// The number of block-boundary crossings the adaptive skip iterator tolerates
/// without an effective skip before disabling itself.
///
/// Equivalent to `SkipperBasedCompetitiveState.WARMUP_BOUNDARY_CROSSINGS`.
const WARMUP_BOUNDARY_CROSSINGS: i32 = 16;

/// The maximum number of terms a postings-based competitive iterator will pull
/// from the terms dictionary.
///
/// Equivalent to `PostingsBasedCompetitiveState.MAX_TERMS`.
const MAX_TERMS: i32 = 1024;

/// Wraps a [`SkipBlockRangeIterator`] and monitors whether skipping is
/// effective.
///
/// Equivalent to the private inner class
/// `SkipperBasedCompetitiveState.AdaptiveSkipIterator`. Block-boundary
/// crossings are tracked through the skipper's level-0 block end so that
/// within-block advances — which always return `target` — do not dilute the
/// signal. After [`WARMUP_BOUNDARY_CROSSINGS`] crossings with no effective skip
/// observed, the wrapper disables itself and becomes a trivial pass-through
/// iterator. If any boundary crossing produces an effective skip, the wrapper
/// stops monitoring and uses the skip iterator permanently.
///
/// **Divergence from Lucene 10.6.1.** Java reads the current block boundary
/// back from the shared `DocValuesSkipper` with `skipper.maxDocID(0)`. This
/// port reads it from the wrapped iterator's own
/// [`SkipBlockRangeIterator::block_end`], which is `skipper.maxDocID(0) + 1` on
/// the very same skipper, so that the skipper does not have to be aliased.
struct AdaptiveSkipIterator {
    base: AbstractDocIdSetIterator,
    inner: SkipBlockRangeIterator,
    state: Rc<Cell<SkipState>>,
    /// The handle this iterator replaces itself in when it gives up.
    competitive_iterator: UpdateableDocIdSetIterator,
    max_doc: i32,
    block_end_doc: i32,
    boundary_crossings: i32,
}

impl DocIdSetIterator for AdaptiveSkipIterator {
    fn doc_id(&self) -> i32 {
        self.base.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.advance(self.base.doc.wrapping_add(1))
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        let doc = match self.state.get() {
            SkipState::Disabled => target,
            SkipState::Active => self.inner.advance(target)?,
            SkipState::Warming => {
                let result = self.inner.advance(target)?;
                if target > self.block_end_doc {
                    self.block_end_doc = self.inner.block_end().wrapping_sub(1);
                    self.boundary_crossings += 1;
                    if result > target {
                        // Skipping has happened, so switch to permanently
                        // active skipping.
                        self.state.set(SkipState::Active);
                    } else if self.boundary_crossings >= WARMUP_BOUNDARY_CROSSINGS {
                        // We have crossed a number of block boundaries without
                        // any skipping happening, so it is not helping. Switch
                        // to no skipping to avoid the overhead.
                        self.state.set(SkipState::Disabled);
                        self.competitive_iterator
                            .update(Box::new(all(self.max_doc)?));
                    }
                }
                result
            }
        };
        Ok(self.base.set(doc))
    }

    fn cost(&self) -> i64 {
        self.inner.cost()
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        if self.state.get() == SkipState::Disabled {
            return Ok(NO_MORE_DOCS);
        }
        self.inner.doc_id_run_end()
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        if self.state.get() == SkipState::Disabled {
            bit_set.set_range((self.base.doc - offset) as usize, (up_to - offset) as usize);
            self.base.doc = up_to;
            return Ok(());
        }
        self.inner.into_bit_set(up_to, bit_set, offset)?;
        self.base.doc = self.inner.doc_id();
        Ok(())
    }
}

/// The competitive-iterator strategies a [`TermOrdValComparator`] can use.
///
/// Equivalent to the private abstract class
/// `TermOrdValComparator.CompetitiveState` and its three subclasses. The
/// updateable iterator every subclass shares is held beside the strategy.
enum CompetitiveStateKind {
    /// Equivalent to `EmptyCompetitiveState`, used when the field has no terms
    /// and no skip index: every value is missing, so nothing is competitive.
    Empty,
    /// Equivalent to `PostingsBasedCompetitiveState`.
    Postings {
        reader: Arc<dyn LeafReader>,
        field: String,
        dense: bool,
        /// Java's `docValuesTerms`: a terms enum over the leaf's values
        /// object, which the comparator keeps reading documents from.
        doc_values_terms: Box<dyn TermsEnum>,
        disjunction: Option<Rc<RefCell<PostingsDisjunction>>>,
        docs_with_field_installed: bool,
    },
    /// Equivalent to `SkipperBasedCompetitiveState`.
    Skipper {
        reader: Arc<dyn LeafReader>,
        field: String,
        max_doc: i32,
        prev_min_ord: i32,
        prev_max_ord: i32,
        state: Rc<Cell<SkipState>>,
    },
}

/// The competitive state of the segment being collected.
///
/// Equivalent to `TermOrdValComparator.CompetitiveState`, whose constructor
/// creates the updateable iterator and seeds it with every document.
struct CompetitiveState {
    iterator: UpdateableDocIdSetIterator,
    kind: CompetitiveStateKind,
}

impl CompetitiveState {
    /// Equivalent to `CompetitiveState(LeafReaderContext)`.
    fn new(max_doc: i32, kind: CompetitiveStateKind) -> Result<Self> {
        let iterator = UpdateableDocIdSetIterator::new();
        iterator.update(Box::new(all(max_doc)?));
        if let CompetitiveStateKind::Skipper { max_doc, .. } = &kind {
            // `SkipperBasedCompetitiveState` repeats the seeding in its own
            // constructor; the value is the same.
            iterator.update(Box::new(all(*max_doc)?));
        }
        Ok(Self { iterator, kind })
    }
}

/// How a term comparator obtains the sorted doc values of a segment.
///
/// Equivalent to the `protected SortedDocValues
/// TermOrdValComparator.getSortedDocValues(LeafReaderContext, String)` hook,
/// which defaults to `DocValues.getSorted(context.reader(), field)` and which
/// `SortedSetSortField` overrides to install a
/// [`SortedSetSelector`](crate::search::SortedSetSelector) view.
///
/// **Divergence from Lucene 10.6.1.** Java's hook receives the whole
/// [`LeafReaderContext`]; this port passes the leaf reader it would have read
/// from it, because a context cannot be stored beyond the call that produced
/// it, and the postings-based competitive iterator re-derives the doc values
/// after the call has returned.
///
/// It is shared and thread-safe because the comparator that holds it is handed
/// to an executor's worker with its collector.
pub type SortedDocValuesSource =
    Arc<dyn Fn(&dyn LeafReader, &str) -> Result<Box<dyn SortedDocValues>> + Send + Sync>;

/// The per-segment state of a [`TermOrdValComparator`].
///
/// Equivalent to the fields of the inner class
/// `TermOrdValComparator.TermOrdValLeafComparator`.
pub struct TermOrdValLeafState {
    /// The current reader's doc ordinals and values.
    ///
    /// Shared with the postings-based competitive state's `docValuesTerms`,
    /// the `values.termsEnum()` Java hands it (`TermOrdValComparator.java:273`).
    terms_index: Rc<RefCell<Box<dyn SortedDocValues>>>,
    /// Whether the current bottom slot matches the current reader.
    bottom_same_reader: bool,
    /// The bottom ordinal, cached for faster comparisons.
    bottom_ord: i32,
    top_same_reader: bool,
    top_ord: i32,
    /// The ordinal to use for a missing value.
    missing_ord: i32,
    competitive_state: Option<CompetitiveState>,
    dense: bool,
}

impl TermOrdValLeafState {
    /// Whether the adaptive skip iterator gave up.
    ///
    /// Equivalent to the package-private, test-only
    /// `TermOrdValLeafComparator.isSkippingDisabled()`
    /// (`TermOrdValComparator.java:505-510`): index-based competitive
    /// iterators are never disabled.
    pub fn is_skipping_disabled(&self) -> bool {
        matches!(
            self.competitive_state.as_ref().map(|c| &c.kind),
            Some(CompetitiveStateKind::Skipper { state, .. }) if state.get() == SkipState::Disabled
        )
    }
}

/// Sorts by the field's natural term sort order, using ordinals.
///
/// Equivalent to `org.apache.lucene.search.comparators.TermOrdValComparator`.
/// This is functionally equivalent to
/// [`TermValComparator`](crate::search::TermValComparator), but it first
/// resolves the strings to their relative ordinal positions — using the index
/// returned by
/// [`LeafReader::get_sorted_doc_values`] —
/// and does most comparisons using the ordinals. For medium to large results
/// this comparator is much faster; for very small result sets it may be slower.
pub struct TermOrdValComparator {
    /// The ordinal of each slot.
    ords: Vec<i32>,
    /// The value of each slot.
    values: Vec<Option<BytesRef>>,
    /// Which reader last copied a value into each slot. When two slots are
    /// compared, comparing by ordinal is enough if the reader generation is the
    /// same; otherwise the values must be compared, which is slower.
    reader_gen: Vec<i32>,
    /// The generation of the reader currently being collected.
    current_reader_gen: i32,
    field: String,
    reverse: bool,
    sort_missing_last: bool,
    /// The bottom value, the same as `values[bottom_slot]` once `bottom_slot`
    /// is set. Cached for faster comparisons.
    bottom_value: Option<BytesRef>,
    /// The bottom slot, or `-1` while the queue is not full.
    bottom_slot: i32,
    /// The value set by
    /// [`FieldComparator::set_top_value`](crate::search::FieldComparator::set_top_value).
    top_value: Option<BytesRef>,
    /// `-1` if missing values sort first, `1` if they sort last.
    missing_sort_cmp: i32,
    /// Whether this is the only comparator.
    single_sort: bool,
    /// Whether this comparator is allowed to skip documents.
    can_skip_documents: bool,
    /// Whether the collector is done counting hits, so that documents may start
    /// being skipped.
    hits_threshold_reached: bool,
    doc_values_source: Option<SortedDocValuesSource>,
}

impl std::fmt::Debug for TermOrdValComparator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TermOrdValComparator")
            .field("field", &self.field)
            .field("reverse", &self.reverse)
            .field("sort_missing_last", &self.sort_missing_last)
            .finish_non_exhaustive()
    }
}

impl TermOrdValComparator {
    /// Creates a comparator over `num_hits` slots, with control over how
    /// missing values are sorted.
    ///
    /// Equivalent to
    /// `new TermOrdValComparator(int, String, boolean, boolean, Pruning)`. Pass
    /// `sort_missing_last = true` to put missing values at the end.
    pub fn new(
        num_hits: usize,
        field: impl Into<String>,
        sort_missing_last: bool,
        reverse: bool,
        pruning: Pruning,
    ) -> Self {
        Self {
            ords: vec![0; num_hits],
            values: vec![None; num_hits],
            reader_gen: vec![0; num_hits],
            current_reader_gen: -1,
            field: field.into(),
            reverse,
            sort_missing_last,
            bottom_value: None,
            bottom_slot: -1,
            top_value: None,
            missing_sort_cmp: if sort_missing_last { 1 } else { -1 },
            single_sort: false,
            can_skip_documents: pruning != Pruning::NONE,
            hits_threshold_reached: false,
            doc_values_source: None,
        }
    }

    /// Installs a replacement for the default sorted-doc-values lookup.
    ///
    /// Equivalent to overriding
    /// `TermOrdValComparator.getSortedDocValues(LeafReaderContext, String)`,
    /// which is what `SortedSetSortField.getComparator` does; see
    /// [`SortedDocValuesSource`].
    pub fn set_sorted_doc_values_source(&mut self, source: SortedDocValuesSource) {
        self.doc_values_source = Some(source);
    }

    /// Opens the sorted doc values of `reader` through the installed source, or
    /// through `DocValues.getSorted` when none is installed.
    fn open_sorted_doc_values(&self, reader: &dyn LeafReader) -> Result<Box<dyn SortedDocValues>> {
        match self.doc_values_source.as_ref() {
            Some(source) => source(reader, &self.field),
            None => crate::index::DocValues::get_sorted(reader, &self.field),
        }
    }

    /// The body of the overridden `compareValues(BytesRef, BytesRef)`.
    fn compare_bytes(&self, val1: Option<&BytesRef>, val2: Option<&BytesRef>) -> i32 {
        match (val1, val2) {
            (None, None) => 0,
            (None, Some(_)) => self.missing_sort_cmp,
            (Some(_), None) => -self.missing_sort_cmp,
            (Some(a), Some(b)) => match a.cmp(b) {
                Ordering::Less => -1,
                Ordering::Equal => 0,
                Ordering::Greater => 1,
            },
        }
    }

    /// Equivalent to the private
    /// `TermOrdValLeafComparator.getOrdForDoc(int)`.
    fn get_ord_for_doc(leaf: &mut TermOrdValLeafState, doc: i32) -> Result<i32> {
        if leaf.terms_index.borrow_mut().advance_exact(doc)? {
            leaf.terms_index.borrow().ord_value()
        } else {
            Ok(-1)
        }
    }

    /// Equivalent to the private
    /// `TermOrdValLeafComparator.shouldEnableSkipping(boolean)`.
    fn should_enable_skipping(&self, dense: bool) -> bool {
        if dense || self.top_value.is_some() {
            true
        } else if self.reverse == self.sort_missing_last {
            // Missing values sort first, so they are competitive until the
            // queue is full of them. Without a tie breaker they stop being
            // competitive at that point, which makes skipping worth enabling;
            // `update_competitive_iterator` decides when it starts.
            self.single_sort
        } else {
            true
        }
    }

    /// Equivalent to the private
    /// `TermOrdValLeafComparator.updateCompetitiveIterator()`.
    fn update_competitive_iterator(&mut self, leaf: &mut TermOrdValLeafState) -> Result<()> {
        if leaf.competitive_state.is_none()
            || !self.hits_threshold_reached
            || self.bottom_slot == -1
        {
            return Ok(());
        }

        let (min_ord, max_ord) = {
            let value_count = leaf.terms_index.borrow().get_value_count()?;
            // This logic to figure out the minimum and maximum ordinals is
            // quite complex and verbose; it mirrors Lucene's exactly.
            let (min_ord, max_ord) = if !self.reverse {
                let min_ord = if self.top_value.is_some() {
                    if leaf.top_same_reader {
                        leaf.top_ord
                    } else {
                        // When the top value does not exist in the segment,
                        // topOrd is the previous ordinal, and we are only
                        // interested in values that compare strictly greater.
                        leaf.top_ord + 1
                    }
                } else if self.sort_missing_last || leaf.dense {
                    0
                } else if self.bottom_value.is_none() && self.single_sort {
                    // The worst entry of the queue is itself a missing value
                    // and nothing breaks ties, so another missing value cannot
                    // enter the queue. The test is on the bottom value and not
                    // on `bottom_ord == missing_ord`, which also holds for a
                    // real value that sorts before ordinal 0 of this segment.
                    0
                } else {
                    // Missing values are still competitive.
                    -1
                };

                let max_ord = if leaf.bottom_ord == leaf.missing_ord {
                    // The queue still contains missing values.
                    if self.single_sort {
                        // Without a tie breaker we can start ignoring missing
                        // values from now on.
                        value_count - 1
                    } else {
                        i32::MAX
                    }
                } else if leaf.bottom_same_reader {
                    // Without a tie breaker we can start ignoring values that
                    // compare equal to the current top value too.
                    if self.single_sort {
                        leaf.bottom_ord - 1
                    } else {
                        leaf.bottom_ord
                    }
                } else {
                    leaf.bottom_ord
                };
                (min_ord, max_ord)
            } else {
                let min_ord = if leaf.bottom_ord == leaf.missing_ord {
                    // The queue still contains missing values.
                    if self.single_sort {
                        0
                    } else {
                        -1
                    }
                } else if leaf.bottom_same_reader {
                    if self.single_sort {
                        leaf.bottom_ord + 1
                    } else {
                        leaf.bottom_ord
                    }
                } else {
                    leaf.bottom_ord + 1
                };

                let max_ord = if self.top_value.is_some() {
                    leaf.top_ord
                } else if !self.sort_missing_last || leaf.dense {
                    value_count - 1
                } else {
                    i32::MAX
                };
                (min_ord, max_ord)
            };
            (min_ord, max_ord)
        };

        if min_ord == -1 || max_ord == i32::MAX {
            // Missing values are still competitive, so we cannot skip yet.
            return Ok(());
        }
        debug_assert!(min_ord >= 0);
        debug_assert!(max_ord < leaf.terms_index.borrow().get_value_count()?);
        self.competitive_state_update(leaf, min_ord, max_ord)
    }

    /// Equivalent to `CompetitiveState.update(int, int)`, dispatched on the
    /// concrete strategy.
    fn competitive_state_update(
        &mut self,
        leaf: &mut TermOrdValLeafState,
        min_ord: i32,
        max_ord: i32,
    ) -> Result<()> {
        let doc_values_source = self.doc_values_source.clone();
        let Some(competitive) = leaf.competitive_state.as_mut() else {
            return Ok(());
        };
        match &mut competitive.kind {
            CompetitiveStateKind::Empty => {
                competitive.iterator.update(Box::new(empty()));
                Ok(())
            }
            CompetitiveStateKind::Skipper {
                reader,
                field,
                max_doc,
                prev_min_ord,
                prev_max_ord,
                state,
            } => {
                if state.get() == SkipState::Disabled {
                    return Ok(());
                }
                if min_ord == *prev_min_ord && max_ord == *prev_max_ord {
                    return Ok(());
                }
                *prev_min_ord = min_ord;
                *prev_max_ord = max_ord;
                let Some(skipper) = reader.get_doc_values_skipper(field)? else {
                    return Ok(());
                };
                let iterator = AdaptiveSkipIterator {
                    base: AbstractDocIdSetIterator::new(),
                    inner: SkipBlockRangeIterator::new(
                        skipper,
                        i64::from(min_ord),
                        i64::from(max_ord),
                    ),
                    state: Rc::clone(state),
                    competitive_iterator: competitive.iterator.clone(),
                    max_doc: *max_doc,
                    block_end_doc: -1,
                    boundary_crossings: 0,
                };
                competitive.iterator.update(Box::new(iterator));
                Ok(())
            }
            CompetitiveStateKind::Postings {
                reader,
                field,
                dense,
                doc_values_terms,
                disjunction,
                docs_with_field_installed,
            } => {
                let max_terms = MAX_TERMS.min(IndexSearcher::get_max_clause_count());
                let size = (max_ord - min_ord + 1).max(0);
                if size > max_terms {
                    if !*dense && !*docs_with_field_installed {
                        let docs_with_field = match doc_values_source.as_ref() {
                            Some(source) => source(reader.as_ref(), field)?,
                            None => crate::index::DocValues::get_sorted(reader.as_ref(), field)?,
                        };
                        competitive
                            .iterator
                            .update(docs_with_field as Box<dyn DocIdSetIterator>);
                        *docs_with_field_installed = true;
                    }
                } else if disjunction.is_none() {
                    let built = init_postings(
                        reader.as_ref(),
                        field,
                        doc_values_terms.as_mut(),
                        min_ord,
                        max_ord,
                    )?;
                    let shared = Rc::new(RefCell::new(built));
                    *disjunction = Some(Rc::clone(&shared));
                    competitive.iterator.update(Box::new(DisjunctionIterator {
                        base: AbstractDocIdSetIterator::new(),
                        disjunction: shared,
                    }));
                } else {
                    let shared = disjunction
                        .as_ref()
                        .expect("INVARIANT: the disjunction was just observed to be present");
                    let mut shared = shared.borrow_mut();
                    if (size as usize) < shared.postings.len() {
                        // One or more ordinals were removed.
                        debug_assert!(shared
                            .postings
                            .front()
                            .is_none_or(|entry| entry.borrow().ord <= min_ord));
                        while shared
                            .postings
                            .front()
                            .is_some_and(|entry| entry.borrow().ord < min_ord)
                        {
                            shared.postings.pop_front();
                        }
                        debug_assert!(shared
                            .postings
                            .back()
                            .is_none_or(|entry| entry.borrow().ord >= max_ord));
                        while shared
                            .postings
                            .back()
                            .is_some_and(|entry| entry.borrow().ord > max_ord)
                        {
                            shared.postings.pop_back();
                        }
                        shared.queue.clear();
                        let entries: Vec<_> = shared.postings.iter().map(Rc::clone).collect();
                        shared.queue.add_all(entries);
                    }
                }
                Ok(())
            }
        }
    }
}

/// `values.termsEnum()` over the leaf's values object, shared by handle: the
/// implementation's own enum (Lucene90's `TermsDict`), or the default
/// `SortedDocValuesTermsEnum` over the shared object.
fn shared_terms_enum(values: &Rc<RefCell<Box<dyn SortedDocValues>>>) -> Result<Box<dyn TermsEnum>> {
    let independent = values.borrow().independent_terms_enum()?;
    Ok(match independent {
        Some(terms_enum) => terms_enum,
        None => SortedDocValuesTermsEnum::new(Rc::clone(values)),
    })
}

/// Pulls the postings of every term whose ordinal lies in
/// `[min_ord, max_ord]` and builds the priority queue over them.
///
/// Equivalent to the private `PostingsBasedCompetitiveState.init(int, int)`.
fn init_postings(
    reader: &dyn LeafReader,
    field: &str,
    doc_values_terms: &mut dyn TermsEnum,
    min_ord: i32,
    max_ord: i32,
) -> Result<PostingsDisjunction> {
    let size = (max_ord - min_ord + 1).max(0) as usize;
    let mut postings: VecDeque<Rc<RefCell<PostingsEnumAndOrd>>> = VecDeque::with_capacity(size);
    if size > 0 {
        // `docValuesTerms.seekExact(minOrd); BytesRef minTerm = docValuesTerms.term();`
        doc_values_terms.seek_ord(i64::from(min_ord))?;
        let min_term = doc_values_terms
            .term()?
            .ok_or_else(LuceneError::null_pointer)?;
        // `context.reader().terms(field).iterator()`
        // (`TermOrdValComparator.java:633`): a null `Terms` is dereferenced.
        let Some(terms) = reader.terms(field)? else {
            return Err(LuceneError::null_pointer_with_message(
                "Cannot invoke \"org.apache.lucene.index.Terms.iterator()\" because the return \
                 value of \"org.apache.lucene.index.LeafReader.terms(String)\" is null",
            ));
        };
        let mut terms_enum = terms.iterator()?;
        if !terms_enum.seek_exact(min_term)? {
            return Err(LuceneError::illegal_state(format!(
                "Term {min_term} exists in doc values but not in the terms index"
            )));
        }
        postings.push_back(Rc::new(RefCell::new(PostingsEnumAndOrd {
            postings: terms_enum
                .postings(None, POSTINGS_ENUM_NONE)?
                .ok_or_else(LuceneError::null_pointer)?,
            ord: min_ord,
        })));
        for ord in min_ord + 1..=max_ord {
            let next = terms_enum.next()?;
            let Some(next) = next else {
                return Err(LuceneError::illegal_state(format!(
                    "Terms have more than {ord} unique terms while doc values have exactly {ord} terms"
                )));
            };
            // `next` is read only by the `assert` below, which is compiled
            // only with debug assertions.
            #[cfg(not(debug_assertions))]
            let _ = &next;
            // `assert docValuesTerms.seekExact(next) && docValuesTerms.ord() == ord;`
            #[cfg(debug_assertions)]
            {
                let next = next.clone();
                debug_assert!(
                    doc_values_terms.seek_exact(&next)?
                        && doc_values_terms.ord()? == i64::from(ord)
                );
            }
            postings.push_back(Rc::new(RefCell::new(PostingsEnumAndOrd {
                postings: terms_enum
                    .postings(None, POSTINGS_ENUM_NONE)?
                    .ok_or_else(LuceneError::null_pointer)?,
                ord,
            })));
        }
    }
    let mut queue = PriorityQueue::new(size, PostingsDocIdComparator)?;
    let entries: Vec<_> = postings.iter().map(Rc::clone).collect();
    queue.add_all(entries);
    Ok(PostingsDisjunction { postings, queue })
}

impl SlotComparator for TermOrdValComparator {
    type Leaf = TermOrdValLeafState;

    fn compare(&self, slot1: i32, slot2: i32) -> i32 {
        if self.reader_gen[slot1 as usize] == self.reader_gen[slot2 as usize] {
            return self.ords[slot1 as usize] - self.ords[slot2 as usize];
        }
        self.compare_bytes(
            self.values[slot1 as usize].as_ref(),
            self.values[slot2 as usize].as_ref(),
        )
    }

    fn set_top_value(&mut self, value: SortValue) {
        // Null is fine: it means the last doc of the prior search was missing
        // this value.
        self.top_value = value.as_bytes().cloned();
    }

    fn value(&self, slot: i32) -> SortValue {
        match &self.values[slot as usize] {
            None => SortValue::Null,
            Some(value) => SortValue::Bytes(value.clone()),
        }
    }

    /// Equivalent to `TermOrdValComparator.getLeafComparator(LeafReaderContext)`,
    /// which returns `new TermOrdValLeafComparator(getSortedDocValues(context, field))`;
    /// the leaf constructor recomputes the bottom and the top for the segment
    /// and sets up the competitive iterator.
    fn new_leaf(&mut self, context: &LeafReaderContext) -> Result<TermOrdValLeafState> {
        self.current_reader_gen += 1;
        let reader = context.leaf_reader();
        let max_doc = reader.max_doc();
        let mut terms_index = self.open_sorted_doc_values(reader.as_ref())?;

        let missing_ord = if self.sort_missing_last { i32::MAX } else { -1 };

        let (top_ord, top_same_reader) = match self.top_value.as_ref() {
            Some(top_value) => {
                // Recompute topOrd/topSameReader.
                let ord = terms_index.lookup_term(top_value)?;
                if ord >= 0 {
                    (ord, true)
                } else {
                    (-ord - 2, false)
                }
            }
            None => (missing_ord, true),
        };

        let mut leaf = TermOrdValLeafState {
            terms_index: Rc::new(RefCell::new(terms_index)),
            bottom_same_reader: false,
            bottom_ord: 0,
            top_same_reader,
            top_ord,
            missing_ord,
            competitive_state: None,
            dense: false,
        };

        if self.bottom_slot != -1 {
            // Recompute bottomOrd/bottomSameReader.
            let bottom_slot = self.bottom_slot;
            self.set_bottom(&mut leaf, bottom_slot)?;
        }

        let mut enable_skipping = false;
        let mut has_terms = false;
        let mut has_skipper = false;
        let mut dense = false;
        if self.can_skip_documents {
            let field_infos = reader.get_field_infos();
            match field_infos.field_info(&self.field) {
                None => {
                    let value_count = leaf.terms_index.borrow().get_value_count()?;
                    if value_count != 0 {
                        return Err(LuceneError::illegal_state(format!(
                            "Field [{}] cannot be found in field infos",
                            self.field
                        )));
                    }
                    enable_skipping = true;
                }
                Some(field_info) if field_info.get_index_options() != IndexOptions::NONE => {
                    let terms = reader.terms(&self.field)?;
                    has_terms = terms.is_some();
                    dense = match terms {
                        Some(terms) => terms.doc_count()? == max_doc,
                        None => false,
                    };
                    enable_skipping = self.should_enable_skipping(dense);
                }
                Some(field_info)
                    if field_info.doc_values_skip_index_type() != DocValuesSkipIndexType::NONE =>
                {
                    let skipper = reader.get_doc_values_skipper(&self.field)?;
                    has_skipper = skipper.is_some();
                    dense = skipper.is_some_and(|skipper| skipper.global_doc_count() == max_doc);
                    enable_skipping = self.should_enable_skipping(dense);
                }
                Some(_) => {}
            }
        }

        if enable_skipping {
            let kind = if has_terms {
                CompetitiveStateKind::Postings {
                    reader: Arc::clone(&reader),
                    field: self.field.clone(),
                    dense,
                    // `values.termsEnum()` (`TermOrdValComparator.java:273`),
                    // over the leaf's own values object.
                    doc_values_terms: shared_terms_enum(&leaf.terms_index)?,
                    disjunction: None,
                    docs_with_field_installed: false,
                }
            } else if has_skipper {
                CompetitiveStateKind::Skipper {
                    reader: Arc::clone(&reader),
                    field: self.field.clone(),
                    max_doc,
                    prev_min_ord: i32::MIN,
                    prev_max_ord: i32::MIN,
                    state: Rc::new(Cell::new(SkipState::Warming)),
                }
            } else {
                CompetitiveStateKind::Empty
            };
            let state = CompetitiveState::new(max_doc, kind)?;
            leaf.dense = dense;
            leaf.competitive_state = Some(state);
        } else {
            leaf.dense = dense;
        }

        self.update_competitive_iterator(&mut leaf)?;
        Ok(leaf)
    }

    fn compare_values(&self, first: &SortValue, second: &SortValue) -> i32 {
        self.compare_bytes(first.as_bytes(), second.as_bytes())
    }

    fn set_single_sort(&mut self) {
        self.single_sort = true;
    }

    fn disable_skipping(&mut self) {
        self.can_skip_documents = false;
    }

    /// Equivalent to `TermOrdValLeafComparator.disableSkipping()`: drops the
    /// competitive iterator, so that this segment is scanned without skipping.
    /// The collector terminates early on its own, because the search sort is a
    /// prefix of this segment's index sort.
    fn disable_leaf_skipping(&mut self, leaf: &mut TermOrdValLeafState) {
        leaf.competitive_state = None;
    }

    fn set_bottom(&mut self, leaf: &mut TermOrdValLeafState, bottom: i32) -> Result<()> {
        self.bottom_slot = bottom;
        self.bottom_value = self.values[bottom as usize].clone();

        let current_reader_gen = self.current_reader_gen;
        let bottom_value = self.bottom_value.clone();
        let ord_at_slot = self.ords[bottom as usize];
        let reader_gen_at_slot = self.reader_gen[bottom as usize];

        let mut ords_write: Option<i32> = None;
        let mut reader_gen_write: Option<i32> = None;
        {
            if current_reader_gen == reader_gen_at_slot {
                leaf.bottom_ord = ord_at_slot;
                leaf.bottom_same_reader = true;
            } else if bottom_value.is_none() {
                // The missing ordinal is null for all segments.
                debug_assert_eq!(ord_at_slot, leaf.missing_ord);
                leaf.bottom_ord = leaf.missing_ord;
                leaf.bottom_same_reader = true;
                reader_gen_write = Some(current_reader_gen);
            } else {
                let value = bottom_value
                    .as_ref()
                    .expect("INVARIANT: the bottom value was just observed to be present");
                let ord = leaf.terms_index.borrow_mut().lookup_term(value)?;
                if ord < 0 {
                    leaf.bottom_ord = -ord - 2;
                    leaf.bottom_same_reader = false;
                } else {
                    leaf.bottom_ord = ord;
                    // Exact value match.
                    leaf.bottom_same_reader = true;
                    reader_gen_write = Some(current_reader_gen);
                    ords_write = Some(ord);
                }
            }
        }
        if let Some(gen) = reader_gen_write {
            self.reader_gen[bottom as usize] = gen;
        }
        if let Some(ord) = ords_write {
            self.ords[bottom as usize] = ord;
        }

        self.update_competitive_iterator(leaf)
    }

    fn compare_bottom(
        &mut self,
        leaf: &mut TermOrdValLeafState,
        doc: i32,
        _scorer: &mut dyn Scorable,
    ) -> Result<i32> {
        debug_assert!(self.bottom_slot != -1);
        let mut doc_ord = Self::get_ord_for_doc(leaf, doc)?;
        if doc_ord == -1 {
            doc_ord = leaf.missing_ord;
        }
        if leaf.bottom_same_reader {
            // The ordinal is precisely comparable, even in the equal case.
            Ok(leaf.bottom_ord - doc_ord)
        } else if leaf.bottom_ord >= doc_ord {
            // The equal case always means bottom is greater than doc, because
            // bottom_ord was set to the lower bound in set_bottom.
            Ok(1)
        } else {
            Ok(-1)
        }
    }

    fn compare_top(
        &mut self,
        leaf: &mut TermOrdValLeafState,
        doc: i32,
        _scorer: &mut dyn Scorable,
    ) -> Result<i32> {
        let mut ord = Self::get_ord_for_doc(leaf, doc)?;
        if ord == -1 {
            ord = leaf.missing_ord;
        }
        if leaf.top_same_reader {
            // The ordinal is precisely comparable, even in the equal case.
            Ok(leaf.top_ord - ord)
        } else if ord <= leaf.top_ord {
            // The equal case always means doc is less than the value, because
            // top_ord was set to the lower bound.
            Ok(1)
        } else {
            Ok(-1)
        }
    }

    fn copy(
        &mut self,
        leaf: &mut TermOrdValLeafState,
        slot: i32,
        doc: i32,
        _scorer: &mut dyn Scorable,
    ) -> Result<()> {
        let mut ord = Self::get_ord_for_doc(leaf, doc)?;
        let current_reader_gen = self.current_reader_gen;
        let value = if ord == -1 {
            ord = leaf.missing_ord;
            None
        } else {
            debug_assert!(ord >= 0);
            Some(BytesRef::deep_copy_of(
                leaf.terms_index.borrow_mut().lookup_ord(ord)?,
            ))
        };
        self.values[slot as usize] = value;
        self.ords[slot as usize] = ord;
        self.reader_gen[slot as usize] = current_reader_gen;
        Ok(())
    }

    fn set_scorer(
        &mut self,
        _leaf: &mut TermOrdValLeafState,
        _scorer: &mut dyn Scorable,
    ) -> Result<()> {
        Ok(())
    }

    fn competitive_iterator(
        &mut self,
        leaf: &mut TermOrdValLeafState,
    ) -> Result<Option<crate::search::CompetitiveIterator>> {
        Ok(leaf
            .competitive_state
            .as_ref()
            // PERF: another handle onto the shared iterator, unboxed.
            .map(|state| crate::search::CompetitiveIterator::Updateable(state.iterator.clone())))
    }

    fn set_hits_threshold_reached(&mut self, leaf: &mut TermOrdValLeafState) -> Result<()> {
        self.hits_threshold_reached = true;
        self.update_competitive_iterator(leaf)
    }
}

#[cfg(test)]
mod shared_values_tests {
    use super::*;
    use crate::codecs::{register_codec, Lucene104Codec};
    use crate::document::{Document, SortedDocValuesField, Store, StringField};
    use crate::index::directory_reader;
    use crate::index::index_writer::IndexWriter;
    use crate::index::index_writer_config::IndexWriterConfig;
    use crate::store::{ByteBuffersDirectory, Directory};

    /// Indexes `f` as a string field with sorted doc values over `values`,
    /// plus `m`, a multi-valued sorted-set field.
    fn index(values: &[&str]) -> Arc<dyn crate::index::directory_reader::DirectoryReader> {
        let _ = register_codec("Lucene104", Lucene104Codec::new());
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let writer = IndexWriter::new(Arc::clone(&dir), IndexWriterConfig::new()).unwrap();
        for value in values {
            let mut doc = Document::new();
            doc.add(StringField::new("f", value.to_string(), Store::NO).unwrap());
            doc.add(SortedDocValuesField::new(
                "f",
                BytesRef::new(value.as_bytes().to_vec()),
            ));
            writer.add_document(&doc).unwrap();
        }
        writer.commit().unwrap();
        writer.close().unwrap();
        directory_reader::open(dir).unwrap()
    }

    /// The `docValuesTerms` of the leaf's postings-based competitive state.
    fn doc_values_terms(leaf: &TermOrdValLeafState) -> &dyn TermsEnum {
        match leaf.competitive_state.as_ref().map(|state| &state.kind) {
            Some(CompetitiveStateKind::Postings {
                doc_values_terms, ..
            }) => doc_values_terms.as_ref(),
            _ => panic!("no postings-based competitive state"),
        }
    }

    /// Regression for rmp #668: the postings-based competitive state reads
    /// the terms through `values.termsEnum()` over the leaf's own values
    /// object (`TermOrdValComparator.java:273`), which on Lucene90 values is
    /// the codec's own `TermsDict` (`Lucene90DocValuesProducer.java:1707-1710`).
    #[test]
    fn the_postings_competitive_state_uses_the_values_terms_enum() {
        let reader = index(&["c", "a", "b", "a"]);
        let leaves = Arc::clone(&reader).leaves().unwrap();
        let mut comparator =
            TermOrdValComparator::new(2, "f", false, false, Pruning::GREATER_THAN_OR_EQUAL_TO);
        let leaf = comparator.new_leaf(&leaves[0]).unwrap();
        assert!(
            doc_values_terms(&leaf)
                .to_string()
                .contains("Lucene90DocValuesProducer$TermsDict@"),
            "{}",
            doc_values_terms(&leaf)
        );
        // `TermsDict` reads the field's entry, not the leaf's values object.
        assert_eq!(Rc::strong_count(&leaf.terms_index), 1);
        drop(leaf);
        reader.close().unwrap();
    }

    /// Values whose `termsEnum()` is `SortedDocValues`' default, a
    /// `SortedDocValuesTermsEnum` (here a wrapper that overrides nothing),
    /// give the competitive state an enum over the leaf's own values object.
    #[test]
    fn a_default_terms_enum_shares_the_leaf_values() {
        let reader = index(&["c", "a", "b", "a"]);
        let leaves = Arc::clone(&reader).leaves().unwrap();
        let mut comparator =
            TermOrdValComparator::new(2, "f", false, false, Pruning::GREATER_THAN_OR_EQUAL_TO);
        comparator.set_sorted_doc_values_source(Arc::new(
            |reader: &dyn LeafReader, field: &str| {
                Ok(
                    Box::new(DefaultTermsEnumValues(crate::index::DocValues::get_sorted(
                        reader, field,
                    )?)) as Box<dyn SortedDocValues>,
                )
            },
        ));
        let leaf = comparator.new_leaf(&leaves[0]).unwrap();
        assert!(doc_values_terms(&leaf)
            .to_string()
            .contains("org.apache.lucene.index.SortedDocValuesTermsEnum@"));
        // The leaf and the competitive state's `docValuesTerms`.
        assert_eq!(Rc::strong_count(&leaf.terms_index), 2);
        drop(leaf);
        reader.close().unwrap();
    }

    /// Sorted doc values that keep `SortedDocValues`' default `termsEnum()`.
    struct DefaultTermsEnumValues(Box<dyn SortedDocValues>);

    impl DocIdSetIterator for DefaultTermsEnumValues {
        fn doc_id(&self) -> i32 {
            self.0.doc_id()
        }
        fn next_doc(&mut self) -> Result<i32> {
            self.0.next_doc()
        }
        fn advance(&mut self, target: i32) -> Result<i32> {
            self.0.advance(target)
        }
        fn cost(&self) -> i64 {
            self.0.cost()
        }
    }

    impl crate::index::DocValuesIterator for DefaultTermsEnumValues {
        fn advance_exact(&mut self, target: i32) -> Result<bool> {
            self.0.advance_exact(target)
        }
    }

    impl SortedDocValues for DefaultTermsEnumValues {
        fn ord_value(&self) -> Result<i32> {
            self.0.ord_value()
        }
        fn get_value_count(&self) -> Result<i32> {
            self.0.get_value_count()
        }
        fn lookup_ord(&mut self, ord: i32) -> Result<&BytesRef> {
            self.0.lookup_ord(ord)
        }
    }
}
