//! Doc-values range confirmation, ported from
//! `org.apache.lucene.search.DocValuesRangeIterator`.

#![deny(unsafe_code)]

use std::sync::Arc;

use crate::codecs::lucene90::doc_values::LazyNumericDocValues;
use crate::error::Result;
use crate::index::{
    DocValuesSkipper, NumericDocValues, SortedDocValues, SortedNumericDocValues,
    SortedSetDocValues, TermsEnum,
};
use crate::internal::hppc::LongHashSet;
use crate::search::doc_id_set_iterator::{
    empty, DocIdSetIterator, EmptyDocIdSetIterator, NO_MORE_DOCS,
};
use crate::search::max_score_bulk_scorer::LeapFrogFilter;
use crate::search::skip_block_range_iterator::{Match, SkipBlockRangeIterator};
use crate::search::two_phase_iterator::{default_apply_mask, TwoPhaseIterator};
use crate::util::{BitSet, FixedBitSet, LongBitSet};

/// The doc values a [`DocValuesRangeIterator`] confirms matches against.
///
/// Equivalent to the `disi` field of `DocValuesRangeIterator`'s subclasses,
/// which in Java is the very doc-values instance the predicate reads.
enum RangeValues {
    /// The codec's own numeric values, held by their concrete type.
    ///
    /// PERF: Java's JIT inlines the monomorphic `longValue` and `advance` of
    /// the confirmation, which this port reaches with static calls. Same
    /// object, same calls as [`Numeric`](Self::Numeric).
    Codec(Box<LazyNumericDocValues>),
    Numeric(Box<dyn NumericDocValues>),
    SortedNumeric(Box<dyn SortedNumericDocValues>),
    Sorted(Box<dyn SortedDocValues>),
    SortedSet(Box<dyn SortedSetDocValues>),
    /// The approximation of `EmptyRangeIterator`.
    Empty(EmptyDocIdSetIterator),
}

impl RangeValues {
    /// `values`, by their concrete type when they are the codec's.
    fn numeric(mut values: Box<dyn NumericDocValues>) -> Self {
        if values
            .disi_as_any_mut()
            .is_some_and(|any| any.is::<LazyNumericDocValues>())
        {
            return Self::Codec(
                values
                    .disi_into_any()
                    .and_then(|any| any.downcast::<LazyNumericDocValues>().ok())
                    .expect("INVARIANT: disi_as_any_mut named a LazyNumericDocValues"),
            );
        }
        Self::Numeric(values)
    }

    /// Returns the values as the [`DocIdSetIterator`] Java treats them as.
    fn as_iterator(&mut self) -> &mut dyn DocIdSetIterator {
        match self {
            RangeValues::Codec(values) => &mut **values,
            RangeValues::Numeric(values) => &mut **values,
            RangeValues::SortedNumeric(values) => &mut **values,
            RangeValues::Sorted(values) => &mut **values,
            RangeValues::SortedSet(values) => &mut **values,
            RangeValues::Empty(values) => values,
        }
    }

    /// The shared-borrow sibling of [`as_iterator`](Self::as_iterator).
    fn as_iterator_ref(&self) -> &dyn DocIdSetIterator {
        match self {
            RangeValues::Codec(values) => &**values,
            RangeValues::Numeric(values) => &**values,
            RangeValues::SortedNumeric(values) => &**values,
            RangeValues::Sorted(values) => &**values,
            RangeValues::SortedSet(values) => &**values,
            RangeValues::Empty(values) => values,
        }
    }
}

/// The confirmation each factory installs.
///
/// Equivalent to the `IOBooleanSupplier check` that every
/// `DocValuesRangeIterator` factory builds as a lambda over the doc values.
enum RangePredicate {
    /// `values.longValue()` is within `[min, max]`.
    NumericRange { min: i64, max: i64 },
    /// The first value that is `>= min` is also `<= max`.
    SortedNumericRange { min: i64, max: i64 },
    /// `values.ordValue()` is within `[min, max]`.
    OrdinalRange { min: i64, max: i64 },
    /// The first ordinal that is `>= min` is also `<= max`.
    SortedSetOrdinalRange { min: i64, max: i64 },
    /// `ords` holds `values.ordValue()`.
    SortedOrdinalSet { ords: OrdinalPredicate },
    /// Some ordinal of the document is in `[min, max]` and belongs to `ords`.
    SortedSetOrdinalSet {
        min: i64,
        max: i64,
        ords: OrdinalPredicate,
    },
    /// Nothing ever matches, as in `EmptyRangeIterator`.
    Never,
}

/// The membership test of an [`OrdinalSet`].
///
/// Equivalent to the `LongPredicate ords` component of the record
/// `DocValuesRangeIterator.OrdinalSet`, one variant per predicate Java
/// installs there.
enum OrdinalPredicate {
    /// `ord -> true`: every ordinal of the bounds belongs to the set, so no set
    /// is built.
    All,
    /// `LongHashSet::contains`, whose size follows the number of matching
    /// terms rather than the number of distinct values of the segment.
    Hash(LongHashSet),
    /// `LongBitSet::get`, for the callers that bring their own bit set.
    Bits(Arc<LongBitSet>),
}

impl OrdinalPredicate {
    /// Equivalent to `LongPredicate.test(long)`.
    #[inline]
    fn test(&self, ord: i64) -> bool {
        match self {
            OrdinalPredicate::All => true,
            OrdinalPredicate::Hash(ords) => ords.contains(ord),
            OrdinalPredicate::Bits(ords) => ords.get(ord),
        }
    }
}

/// A set of ordinals a query matches, with the bounds that frame it.
///
/// Equivalent to the private record `DocValuesRangeIterator.OrdinalSet`.
pub(crate) struct OrdinalSet {
    min: i64,
    max: i64,
    ords: OrdinalPredicate,
    /// Whether every ordinal in `[min, max]` is in the set, in which case the
    /// cheaper range check can replace the per-document lookup.
    contiguous: bool,
}

impl OrdinalSet {
    /// Whether the set cannot intersect the values a skipper covers.
    ///
    /// Equivalent to `OrdinalSet.disjoint(DocValuesSkipper)`.
    fn disjoint(&self, skipper: Option<&dyn DocValuesSkipper>) -> bool {
        match skipper {
            None => false,
            Some(skipper) => {
                self.min > skipper.global_max_value() || self.max < skipper.global_min_value()
            }
        }
    }
}

/// Builds the set of ordinals a terms enumeration covers.
///
/// Equivalent to the private static
/// `DocValuesRangeIterator.buildOrdinalSet(TermsEnum)`, which returns `null`
/// for an empty enumeration.
///
/// # Errors
///
/// Propagates any I/O error raised while enumerating.
pub(crate) fn build_ordinal_set(terms_enum: &mut dyn TermsEnum) -> Result<Option<OrdinalSet>> {
    if terms_enum.next()?.is_none() {
        return Ok(None);
    }
    let min = terms_enum.ord()?;
    let mut max = min;
    let mut collected = vec![min];
    let mut prev = min;
    let mut distinct_count: i64 = 1;
    // Distinct ordinals are tracked because a terms enumeration may yield
    // duplicate ordinals.
    while terms_enum.next()?.is_some() {
        let ord = terms_enum.ord()?;
        if ord != prev {
            distinct_count += 1;
            prev = ord;
        }
        max = ord;
        collected.push(ord);
    }
    // If every ordinal in `[min, max]` is present, the set is equivalent to an
    // ordinal range and can use the cheaper range check plus the block-level
    // "YES" short circuit.
    let contiguous = distinct_count == max - min + 1;
    if contiguous {
        return Ok(Some(OrdinalSet {
            min,
            max,
            ords: OrdinalPredicate::All,
            contiguous,
        }));
    }
    let mut ords = LongHashSet::with_expected_elements(collected.len() as i32);
    for ord in collected {
        ords.add(ord);
    }
    Ok(Some(OrdinalSet {
        min,
        max,
        ords: OrdinalPredicate::Hash(ords),
        contiguous,
    }))
}

/// The end of the step a bulk evaluation takes from the current block: the
/// block boundary, or, for a [`Match::Yes`] block, the end of the run over
/// several levels.
///
/// Equivalent to the private `BulkBlockRangeIterator.blockEnd(int)`.
fn block_end(block_iterator: &mut SkipBlockRangeIterator, up_to: i32) -> Result<i32> {
    Ok(up_to.min(block_iterator.doc_id_run_end()?))
}

/// A [`TwoPhaseIterator`] that confirms doc-values matches, using a
/// [`DocValuesSkipper`] to skip whole blocks of documents when it can.
///
/// Equivalent to the sealed abstract class
/// `org.apache.lucene.search.DocValuesRangeIterator` and its seven
/// implementations, which differ only in which doc values they read, whether a
/// skipper is present, and how a partially-matching block is evaluated in bulk.
/// Rust has no sealed hierarchies, so the variation is carried by the fields
/// below; every branch runs the same code Java's corresponding subclass does.
pub struct DocValuesRangeIterator {
    values: RangeValues,
    /// The block iterator over the skipper, which is the approximation when it
    /// is present.
    ///
    /// Equivalent to `DocValuesBlockRangeIterator.blockIterator`; `None` is the
    /// `DocValuesValueRangeIterator` shape, whose approximation is the doc
    /// values themselves.
    block_iterator: Option<SkipBlockRangeIterator>,
    predicate: RangePredicate,
    match_cost: f32,
    /// Whether block-level short circuits apply.
    ///
    /// Equivalent to being a `BulkBlockRangeIterator` rather than a plain
    /// `DocValuesBlockRangeIterator`.
    bulk: bool,
    /// The value or ordinal bounds a bulk block evaluates with.
    ///
    /// Equivalent to the `minValue`/`maxValue` fields of
    /// `BulkNumericRangeIterator` and `BulkSortedNumericRangeIterator`, and to
    /// the `minOrd`/`maxOrd` ones of `BulkSortedRangeIterator`.
    bulk_bounds: (i64, i64),
}

impl std::fmt::Debug for DocValuesRangeIterator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DocValuesRangeIterator")
            .field("has_block_iterator", &self.block_iterator.is_some())
            .field("match_cost", &self.match_cost)
            .field("bulk", &self.bulk)
            .finish_non_exhaustive()
    }
}

impl DocValuesRangeIterator {
    /// Confirms that a document's numeric value is within `[min, max]`.
    ///
    /// Equivalent to
    /// `DocValuesRangeIterator.forRange(NumericDocValues, DocValuesSkipper, long, long)`.
    pub fn for_range(
        values: Box<dyn NumericDocValues>,
        skipper: Option<Box<dyn DocValuesSkipper>>,
        min: i64,
        max: i64,
    ) -> Self {
        let predicate = RangePredicate::NumericRange { min, max };
        match skipper {
            None => Self {
                values: RangeValues::numeric(values),
                block_iterator: None,
                predicate,
                match_cost: 2.0,
                bulk: false,
                bulk_bounds: (min, max),
            },
            Some(skipper) => Self {
                values: RangeValues::numeric(values),
                block_iterator: Some(SkipBlockRangeIterator::new(skipper, min, max)),
                predicate,
                match_cost: 2.0,
                bulk: true,
                bulk_bounds: (min, max),
            },
        }
    }

    /// Confirms that one of a document's numeric values is within
    /// `[min, max]`.
    ///
    /// Equivalent to
    /// `DocValuesRangeIterator.forRange(SortedNumericDocValues, DocValuesSkipper, long, long)`.
    pub fn for_sorted_numeric_range(
        values: Box<dyn SortedNumericDocValues>,
        skipper: Option<Box<dyn DocValuesSkipper>>,
        min: i64,
        max: i64,
    ) -> Self {
        let predicate = RangePredicate::SortedNumericRange { min, max };
        match skipper {
            None => Self {
                values: RangeValues::SortedNumeric(values),
                block_iterator: None,
                predicate,
                match_cost: 5.0,
                bulk: false,
                bulk_bounds: (min, max),
            },
            Some(skipper) => Self {
                values: RangeValues::SortedNumeric(values),
                block_iterator: Some(SkipBlockRangeIterator::new(skipper, min, max)),
                predicate,
                // Java passes a match cost of 2 to the bulk sorted-numeric
                // iterator, not the 5 of the non-bulk one.
                match_cost: 2.0,
                bulk: true,
                bulk_bounds: (min, max),
            },
        }
    }

    /// Confirms that a document's ordinal is within `[min, max]`.
    ///
    /// Equivalent to
    /// `DocValuesRangeIterator.forOrdinalRange(SortedDocValues, DocValuesSkipper, long, long)`.
    pub fn for_ordinal_range(
        values: Box<dyn SortedDocValues>,
        skipper: Option<Box<dyn DocValuesSkipper>>,
        min: i64,
        max: i64,
    ) -> Self {
        let predicate = RangePredicate::OrdinalRange { min, max };
        Self {
            values: RangeValues::Sorted(values),
            block_iterator: skipper.map(|skipper| SkipBlockRangeIterator::new(skipper, min, max)),
            predicate,
            match_cost: 2.0,
            bulk: true,
            bulk_bounds: (min, max),
        }
        .with_bulk_only_when_skipping()
    }

    /// Confirms that one of a document's ordinals is within `[min, max]`.
    ///
    /// Equivalent to
    /// `DocValuesRangeIterator.forOrdinalRange(SortedSetDocValues, DocValuesSkipper, long, long)`.
    pub fn for_sorted_set_ordinal_range(
        values: Box<dyn SortedSetDocValues>,
        skipper: Option<Box<dyn DocValuesSkipper>>,
        min: i64,
        max: i64,
    ) -> Self {
        let predicate = RangePredicate::SortedSetOrdinalRange { min, max };
        Self {
            values: RangeValues::SortedSet(values),
            block_iterator: skipper.map(|skipper| SkipBlockRangeIterator::new(skipper, min, max)),
            predicate,
            match_cost: 5.0,
            bulk: true,
            bulk_bounds: (min, max),
        }
        .with_bulk_only_when_skipping()
    }

    /// Turns off the block short circuits when there is no block iterator,
    /// which is the `DocValuesValueRangeIterator` shape.
    fn with_bulk_only_when_skipping(mut self) -> Self {
        if self.block_iterator.is_none() {
            self.bulk = false;
        }
        self
    }

    /// Confirms that a document's ordinal belongs to the set the terms
    /// enumeration covers.
    ///
    /// Equivalent to
    /// `DocValuesRangeIterator.forOrdinalSet(SortedDocValues, DocValuesSkipper, TermsEnum)`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while enumerating the terms.
    pub fn for_ordinal_set(
        values: Box<dyn SortedDocValues>,
        skipper: Option<Box<dyn DocValuesSkipper>>,
        terms: &mut dyn TermsEnum,
    ) -> Result<Self> {
        let ordinal_set = build_ordinal_set(terms)?;
        Ok(Self::for_ordinal_set_inner(values, skipper, ordinal_set))
    }

    /// The body of [`for_ordinal_set`](Self::for_ordinal_set) after the terms
    /// were walked into `ordinal_set`.
    pub(crate) fn for_ordinal_set_inner(
        values: Box<dyn SortedDocValues>,
        skipper: Option<Box<dyn DocValuesSkipper>>,
        ordinal_set: Option<OrdinalSet>,
    ) -> Self {
        let Some(ordinal_set) = ordinal_set else {
            return Self::empty();
        };
        if ordinal_set.disjoint(skipper.as_deref()) {
            return Self::empty();
        }
        if ordinal_set.contiguous {
            return Self::for_ordinal_range(values, skipper, ordinal_set.min, ordinal_set.max);
        }
        let predicate = RangePredicate::SortedOrdinalSet {
            ords: ordinal_set.ords,
        };
        Self {
            values: RangeValues::Sorted(values),
            block_iterator: skipper.map(|skipper| {
                SkipBlockRangeIterator::new(skipper, ordinal_set.min, ordinal_set.max)
            }),
            predicate,
            match_cost: 2.0,
            // A non-contiguous ordinal set uses the plain block iterator, which
            // has no block-level short circuit.
            bulk: false,
            bulk_bounds: (ordinal_set.min, ordinal_set.max),
        }
    }

    /// Confirms that one of a document's ordinals belongs to the set the terms
    /// enumeration covers.
    ///
    /// Equivalent to
    /// `DocValuesRangeIterator.forOrdinalSet(SortedSetDocValues, DocValuesSkipper, TermsEnum)`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while enumerating the terms.
    pub fn for_sorted_set_ordinal_set(
        values: Box<dyn SortedSetDocValues>,
        skipper: Option<Box<dyn DocValuesSkipper>>,
        terms: &mut dyn TermsEnum,
    ) -> Result<Self> {
        let ordinal_set = build_ordinal_set(terms)?;
        Ok(Self::for_sorted_set_ordinal_set_inner(
            values,
            skipper,
            ordinal_set,
        ))
    }

    /// Confirms that one of a document's ordinals is set in `ords` and lies
    /// within `[min_ord, max_ord]`.
    ///
    /// Equivalent to
    /// `DocValuesRangeIterator.forOrdinalSet(SortedSetDocValues, DocValuesSkipper, long, long, LongBitSet)`.
    /// Contiguity is not inferred here: callers of this form are not required
    /// to keep every set bit within `[min_ord, max_ord]`, so it cannot be
    /// derived from the cardinality alone.
    pub fn for_ordinal_set_bits(
        values: Box<dyn SortedSetDocValues>,
        skipper: Option<Box<dyn DocValuesSkipper>>,
        min_ord: i64,
        max_ord: i64,
        ords: Arc<LongBitSet>,
    ) -> Self {
        Self::for_sorted_set_ordinal_set_inner(
            values,
            skipper,
            Some(OrdinalSet {
                min: min_ord,
                max: max_ord,
                ords: OrdinalPredicate::Bits(ords),
                contiguous: false,
            }),
        )
    }

    /// Equivalent to the private
    /// `forOrdinalSet(SortedSetDocValues, DocValuesSkipper, OrdinalSet)`.
    pub(crate) fn for_sorted_set_ordinal_set_inner(
        values: Box<dyn SortedSetDocValues>,
        skipper: Option<Box<dyn DocValuesSkipper>>,
        ordinal_set: Option<OrdinalSet>,
    ) -> Self {
        let Some(ordinal_set) = ordinal_set else {
            return Self::empty();
        };
        if ordinal_set.disjoint(skipper.as_deref()) {
            return Self::empty();
        }
        if ordinal_set.contiguous {
            return Self::for_sorted_set_ordinal_range(
                values,
                skipper,
                ordinal_set.min,
                ordinal_set.max,
            );
        }
        let predicate = RangePredicate::SortedSetOrdinalSet {
            min: ordinal_set.min,
            max: ordinal_set.max,
            ords: ordinal_set.ords,
        };
        Self {
            values: RangeValues::SortedSet(values),
            block_iterator: skipper.map(|skipper| {
                SkipBlockRangeIterator::new(skipper, ordinal_set.min, ordinal_set.max)
            }),
            predicate,
            match_cost: 5.0,
            bulk: false,
            bulk_bounds: (ordinal_set.min, ordinal_set.max),
        }
    }

    /// An iterator that matches nothing.
    ///
    /// Equivalent to the private `DocValuesRangeIterator.EmptyRangeIterator`.
    pub fn empty() -> Self {
        Self {
            values: RangeValues::Empty(empty()),
            block_iterator: None,
            predicate: RangePredicate::Never,
            match_cost: 0.0,
            bulk: false,
            bulk_bounds: (0, 0),
        }
    }

    /// Equivalent to the `final DocValuesBlockRangeIterator.advanceDisi(int)`.
    #[inline]
    fn advance_disi(&mut self, target: i32) -> Result<bool> {
        fn advance<D: DocIdSetIterator + ?Sized>(disi: &mut D, target: i32) -> Result<bool> {
            if disi.doc_id() >= target {
                return Ok(disi.doc_id() == target);
            }
            Ok(disi.advance(target)? == target)
        }
        match &mut self.values {
            RangeValues::Codec(values) => advance(&mut **values, target),
            other => advance(other.as_iterator(), target),
        }
    }

    /// Evaluates the confirmation the factory installed.
    ///
    /// Equivalent to calling the `IOBooleanSupplier check`.
    fn predicate(&mut self) -> Result<bool> {
        match &self.predicate {
            RangePredicate::Never => Ok(false),
            RangePredicate::NumericRange { min, max } => {
                let (min, max) = (*min, *max);
                let v = match &self.values {
                    RangeValues::Codec(values) => values.long_value()?,
                    RangeValues::Numeric(values) => values.long_value()?,
                    _ => return Ok(false),
                };
                Ok(v >= min && v <= max)
            }
            RangePredicate::SortedNumericRange { min, max } => {
                let (min, max) = (*min, *max);
                let RangeValues::SortedNumeric(values) = &mut self.values else {
                    return Ok(false);
                };
                let values = &mut **values;
                let count = values.doc_value_count()?;
                for _ in 0..count {
                    let v = values.next_value()?;
                    if v >= min {
                        return Ok(v <= max);
                    }
                }
                Ok(false)
            }
            RangePredicate::OrdinalRange { min, max } => {
                let (min, max) = (*min, *max);
                let RangeValues::Sorted(values) = &mut self.values else {
                    return Ok(false);
                };
                let ord = i64::from(values.ord_value()?);
                Ok(ord >= min && ord <= max)
            }
            RangePredicate::SortedSetOrdinalRange { min, max } => {
                let (min, max) = (*min, *max);
                let RangeValues::SortedSet(values) = &mut self.values else {
                    return Ok(false);
                };
                let values = &mut **values;
                let count = values.doc_value_count()?;
                for _ in 0..count {
                    let v = values.next_ord()?;
                    if v >= min {
                        return Ok(v <= max);
                    }
                }
                Ok(false)
            }
            RangePredicate::SortedOrdinalSet { ords } => {
                let RangeValues::Sorted(values) = &mut self.values else {
                    return Ok(false);
                };
                let ord = i64::from(values.ord_value()?);
                Ok(ords.test(ord))
            }
            RangePredicate::SortedSetOrdinalSet { min, max, ords } => {
                let (min, max) = (*min, *max);
                let RangeValues::SortedSet(values) = &mut self.values else {
                    return Ok(false);
                };
                let values = &mut **values;
                let count = values.doc_value_count()?;
                for _ in 0..count {
                    let v = values.next_ord()?;
                    if v > max {
                        return Ok(false);
                    }
                    if v >= min && ords.test(v) {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    }

    /// Evaluates a partially-matching block in bulk.
    ///
    /// Equivalent to the four `BulkBlockRangeIterator.intoMaybeBlock`
    /// implementations, dispatched on the kind of doc values.
    // Lucene: `BulkBlockRangeIterator.intoMaybeBlock` advances the iterator, so it takes `&mut self`.
    #[allow(clippy::wrong_self_convention)]
    fn into_maybe_block(
        &mut self,
        block_start: i32,
        block_end: i32,
        bit_set: &mut FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        let (min_value, max_value) = self.bulk_bounds;
        match &mut self.values {
            RangeValues::Codec(values) => {
                // As the next arm, over the codec's values.
                let from = block_start.max(values.doc_id());
                values.range_into_bit_set(from, block_end, min_value, max_value, bit_set, offset)
            }
            RangeValues::Numeric(values) => {
                // The doc values are the same instance as the approximation, so
                // a preceding `matches()` call may have moved them beyond
                // `block_start`. The starting point is adjusted to keep
                // `range_into_bit_set`'s `advance_exact` calls forward-only.
                let from = block_start.max(values.doc_id());
                values.range_into_bit_set(from, block_end, min_value, max_value, bit_set, offset)
            }
            RangeValues::SortedNumeric(values) => {
                let from = block_start.max(values.doc_id());
                values.range_into_bit_set(from, block_end, min_value, max_value, bit_set, offset)
            }
            RangeValues::Sorted(values) => {
                // `BulkSortedRangeIterator`, the only bulk shape over sorted
                // values: an ordinal set is not evaluated in bulk.
                let from = block_start.max(values.doc_id());
                values.ordinal_range_into_bit_set(
                    from, block_end, min_value, max_value, bit_set, offset,
                )
            }
            RangeValues::SortedSet(_) | RangeValues::Empty(_) => {
                // Equivalent to `BulkOrdinalRangeIterator.intoMaybeBlock`.
                if self.values.as_iterator().doc_id() < block_start {
                    self.values.as_iterator().advance(block_start)?;
                }
                let mut doc = self.values.as_iterator().doc_id();
                while doc < block_end {
                    if self.predicate()? {
                        bit_set.set((doc - offset) as usize);
                    }
                    doc = self.values.as_iterator().next_doc()?;
                }
                Ok(())
            }
        }
    }
}

/// A [`DocValuesRangeIterator`] over the numeric doc values of the default
/// format, borrowed with its parts resolved.
///
/// Equivalent to the views `DocValuesRangeIterator.forRange(NumericDocValues,
/// DocValuesSkipper, long, long)` returns: a `DocValuesValueRangeIterator`
/// without `blocks`, a `BulkNumericRangeIterator` with them.
///
/// PERF: a loop that holds this type confirms each document with direct calls,
/// as the JIT inlines them in Java.
#[doc(hidden)]
pub struct NumericRangeFilter<'a> {
    blocks: Option<&'a mut SkipBlockRangeIterator>,
    values: &'a mut LazyNumericDocValues,
    min: i64,
    max: i64,
}

impl NumericRangeFilter<'_> {
    /// `check.get()`.
    #[inline(always)]
    fn value_in_range(&self) -> Result<bool> {
        let v = self.values.long_value()?;
        Ok(v >= self.min && v <= self.max)
    }
}

impl LeapFrogFilter for NumericRangeFilter<'_> {
    #[inline(always)]
    fn advance(&mut self, target: i32) -> Result<i32> {
        match &mut self.blocks {
            Some(blocks) => blocks.advance(target),
            None => self.values.advance(target),
        }
    }

    /// As [`DocValuesRangeIterator`]'s `matches`.
    #[inline(always)]
    fn matches(&mut self) -> Result<bool> {
        let Some(blocks) = &self.blocks else {
            return self.value_in_range();
        };
        let r#match = blocks.get_match();
        if r#match == Match::Yes {
            return Ok(true);
        }
        // `advanceDisi(doc)`.
        let doc = blocks.doc_id();
        let mut values_doc = self.values.doc_id();
        if values_doc < doc {
            values_doc = self.values.advance(doc)?;
        }
        Ok(values_doc == doc && (r#match == Match::YesIfPresent || self.value_in_range()?))
    }
}

impl TwoPhaseIterator for DocValuesRangeIterator {
    /// Opts in to the `instanceof` test of `TestDocValuesQueries`.
    fn two_phase_as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn approximation(&mut self) -> &mut dyn DocIdSetIterator {
        match self.block_iterator.as_mut() {
            Some(block_iterator) => block_iterator,
            None => self.values.as_iterator(),
        }
    }

    fn approximation_ref(&self) -> &dyn DocIdSetIterator {
        match self.block_iterator.as_ref() {
            Some(block_iterator) => block_iterator,
            None => self.values.as_iterator_ref(),
        }
    }

    fn advance_approximation(&mut self, target: i32) -> Result<i32> {
        match (&mut self.block_iterator, &mut self.values) {
            (Some(block_iterator), _) => block_iterator.advance(target),
            (None, RangeValues::Codec(values)) => values.advance(target),
            (None, values) => values.as_iterator().advance(target),
        }
    }

    fn numeric_range_filter(&mut self) -> Option<NumericRangeFilter<'_>> {
        match (&self.predicate, &mut self.values) {
            (RangePredicate::NumericRange { min, max }, RangeValues::Codec(values))
                if self.bulk || self.block_iterator.is_none() =>
            {
                Some(NumericRangeFilter {
                    blocks: self.block_iterator.as_mut(),
                    values,
                    min: *min,
                    max: *max,
                })
            }
            _ => None,
        }
    }

    fn matches(&mut self) -> Result<bool> {
        let Some(block_iterator) = self.block_iterator.as_ref() else {
            // The `DocValuesValueRangeIterator` and `EmptyRangeIterator`
            // shapes, which confirm with the predicate alone.
            return self.predicate();
        };
        let doc = block_iterator.doc_id();
        if !self.bulk {
            // Equivalent to `DocValuesBlockRangeIterator.matches()`.
            return Ok(self.advance_disi(doc)? && self.predicate()?);
        }
        // Equivalent to `BulkBlockRangeIterator.matches()`.
        match block_iterator.get_match() {
            Match::Yes => Ok(true),
            Match::YesIfPresent => self.advance_disi(doc),
            Match::Maybe => Ok(self.advance_disi(doc)? && self.predicate()?),
        }
    }

    fn match_cost(&self) -> f32 {
        self.match_cost
    }

    /// Equivalent to `BulkBlockRangeIterator.docIDRunEnd()` for the bulk
    /// shape, and to the inherited `TwoPhaseIterator.docIDRunEnd()` for the
    /// others.
    ///
    /// This may be called on non-matches, so only [`Match::Yes`] proves that
    /// the current document and the rest of the run are actual matches; every
    /// other answer is the current document, "no known matching run".
    fn doc_id_run_end(&mut self) -> Result<i32> {
        match self.block_iterator.as_mut() {
            Some(block_iterator) if self.bulk && block_iterator.get_match() == Match::Yes => {
                block_iterator.doc_id_run_end()
            }
            _ => Ok(self.approximation_ref().doc_id()),
        }
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        if let (None, RangeValues::Codec(values), RangePredicate::NumericRange { min, max }) =
            (&self.block_iterator, &mut self.values, &self.predicate)
        {
            // The walk below, with static calls.
            return values.confirm_range_into_bit_set(up_to, *min, *max, bit_set, offset);
        }
        if !self.bulk || self.block_iterator.is_none() {
            // The default confirmation walk, which Java inherits from
            // `TwoPhaseIterator`.
            let mut doc = self.approximation_ref().doc_id();
            while doc < up_to {
                if self.matches()? {
                    bit_set.set((doc - offset) as usize);
                }
                doc = self.approximation().next_doc()?;
            }
            return Ok(());
        }

        // Equivalent to `BulkBlockRangeIterator.intoBitSet`.
        loop {
            let (block_start, r#match, block_end) = {
                let block_iterator = self
                    .block_iterator
                    .as_mut()
                    .expect("INVARIANT: the block iterator was just observed to be present");
                let block_start = block_iterator.doc_id();
                if block_start >= up_to {
                    break;
                }
                let r#match = block_iterator.get_match();
                (block_start, r#match, block_end(block_iterator, up_to)?)
            };

            match r#match {
                Match::Yes => bit_set.set_range(
                    (block_start - offset) as usize,
                    (block_end - offset) as usize,
                ),
                Match::YesIfPresent => {
                    // Every present value is in range, so every doc that has a
                    // value is marked. Delegating to `into_bit_set` lets a dense
                    // codec bulk-set the run rather than probing one doc at a
                    // time. Only advance forward: a preceding YES block leaves
                    // the doc values behind `block_start`, while
                    // MAYBE/YES_IF_PRESENT blocks leave them at or past it.
                    if self.values.as_iterator().doc_id() < block_start {
                        self.values.as_iterator().advance(block_start)?;
                    }
                    self.values
                        .as_iterator()
                        .into_bit_set(block_end, bit_set, offset)?;
                }
                Match::Maybe => self.into_maybe_block(block_start, block_end, bit_set, offset)?,
            }

            self.block_iterator
                .as_mut()
                .expect("INVARIANT: the block iterator was just observed to be present")
                .advance(block_end)?;
        }
        Ok(())
    }

    fn apply_mask(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        if !self.bulk || self.block_iterator.is_none() {
            // The default confirmation walk, which Java inherits from
            // `TwoPhaseIterator`.
            return default_apply_mask(self, up_to, bit_set, offset);
        }

        // Equivalent to `BulkBlockRangeIterator.applyMask`.
        let mut cursor = offset;
        let mut scratch: Option<FixedBitSet> = None;
        loop {
            let (block_start, r#match, block_end) = {
                let block_iterator = self
                    .block_iterator
                    .as_mut()
                    .expect("INVARIANT: the block iterator was just observed to be present");
                let block_start = block_iterator.doc_id();
                if block_start >= up_to {
                    break;
                }
                let r#match = block_iterator.get_match();
                (block_start, r#match, block_end(block_iterator, up_to)?)
            };
            if cursor < block_start {
                // `[cursor, block_start)` does not intersect the query range at
                // all: clear all the bits of this range.
                bit_set.clear_range((cursor - offset) as usize, (block_start - offset) as usize);
            }

            if r#match != Match::Yes
                && BitSet::next_set_bit_in_range(
                    &*bit_set,
                    block_start - offset,
                    block_end - offset,
                ) != NO_MORE_DOCS
            {
                let block_length = (block_end - block_start) as usize;
                let scratch = match &mut scratch {
                    Some(scratch) if scratch.length() >= block_length => scratch,
                    slot => slot.insert(FixedBitSet::new(block_length)),
                };
                if r#match == Match::YesIfPresent {
                    if self.values.as_iterator().doc_id() < block_start {
                        self.values.as_iterator().advance(block_start)?;
                    }
                    self.values
                        .as_iterator()
                        .into_bit_set(block_end, scratch, block_start)?;
                } else {
                    self.into_maybe_block(block_start, block_end, scratch, block_start)?;
                }
                FixedBitSet::and_range(
                    scratch,
                    0,
                    bit_set,
                    (block_start - offset) as usize,
                    block_length,
                );
                scratch.clear_range(0, block_length);
            }
            cursor = block_end;
            self.block_iterator
                .as_mut()
                .expect("INVARIANT: the block iterator was just observed to be present")
                .advance(block_end)?;
        }
        if cursor < up_to {
            // The block iterator has moved past `up_to`, so any remaining bit
            // above the cursor does not match.
            bit_set.clear_range((cursor - offset) as usize, (up_to - offset) as usize);
        }
        Ok(())
    }
}

#[cfg(test)]
mod build_ordinal_set_tests {
    use super::*;
    use crate::error::LuceneError;
    use crate::index::terms::SeekStatus;
    use crate::index::{ImpactsEnum, PostingsEnum};
    use crate::util::{AttributeSource, BytesRef};

    /// The ordinals of a terms enumeration, without terms: `buildOrdinalSet`
    /// only calls `next()` and `ord()`.
    struct Ordinals {
        ords: Vec<i64>,
        upto: usize,
        term: BytesRef,
        attributes: AttributeSource,
    }

    impl std::fmt::Display for Ordinals {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Ordinals")
        }
    }

    impl TermsEnum for Ordinals {
        fn attributes(&mut self) -> &mut AttributeSource {
            &mut self.attributes
        }

        fn seek_ceil(&mut self, _text: &BytesRef) -> Result<SeekStatus> {
            Err(LuceneError::unsupported_operation("seekCeil"))
        }

        fn seek_ord(&mut self, _ord: i64) -> Result<()> {
            Err(LuceneError::unsupported_operation("seekOrd"))
        }

        fn term(&self) -> Result<Option<&BytesRef>> {
            Ok(Some(&self.term))
        }

        fn ord(&self) -> Result<i64> {
            Ok(self.ords[self.upto - 1])
        }

        fn doc_freq(&mut self) -> Result<i32> {
            Err(LuceneError::unsupported_operation("docFreq"))
        }

        fn total_term_freq(&mut self) -> Result<i64> {
            Err(LuceneError::unsupported_operation("totalTermFreq"))
        }

        fn postings(
            &mut self,
            _reuse: Option<Box<dyn PostingsEnum>>,
            _flags: i32,
        ) -> Result<Option<Box<dyn PostingsEnum>>> {
            Err(LuceneError::unsupported_operation("postings"))
        }

        fn impacts(&mut self, _flags: i32) -> Result<Box<dyn ImpactsEnum>> {
            Err(LuceneError::unsupported_operation("impacts"))
        }

        fn next(&mut self) -> Result<Option<&BytesRef>> {
            if self.upto == self.ords.len() {
                return Ok(None);
            }
            self.upto += 1;
            Ok(Some(&self.term))
        }
    }

    fn build(ords: &[i64]) -> Option<OrdinalSet> {
        build_ordinal_set(&mut Ordinals {
            ords: ords.to_vec(),
            upto: 0,
            term: BytesRef::from_char_sequence("t"),
            attributes: AttributeSource::new(),
        })
        .unwrap()
    }

    /// rmp #760: a contiguous run, whatever its length and with repeated
    /// ordinals, is a range and holds no set.
    #[test]
    fn a_contiguous_run_holds_no_set() {
        assert!(build(&[]).is_none());
        for (ords, min, max) in [
            (&[7][..], 7, 7),
            (&[3, 4, 5, 6][..], 3, 6),
            (&[3, 4, 4, 5][..], 3, 5),
        ] {
            let set = build(ords).unwrap();
            assert_eq!((set.min, set.max, set.contiguous), (min, max, true));
            assert!(matches!(set.ords, OrdinalPredicate::All), "{ords:?}");
        }
    }

    /// rmp #760: a set with gaps holds a hash set of its terms, not a bit set
    /// of the million ordinals of the field.
    #[test]
    fn a_set_with_gaps_holds_its_terms_only() {
        // The repeated ordinal must not hide the gap.
        let set = build(&[0, 500_000, 500_000, 999_999]).unwrap();
        assert_eq!((set.min, set.max, set.contiguous), (0, 999_999, false));
        let OrdinalPredicate::Hash(ords) = &set.ords else {
            panic!("a hash set");
        };
        assert_eq!(ords.size(), 3);
        for (ord, expected) in [(0, true), (1, false), (500_000, true), (999_999, true)] {
            assert_eq!(set.ords.test(ord), expected, "{ord}");
        }
    }
}
