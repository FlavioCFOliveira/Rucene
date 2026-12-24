//! Hit comparison, ported from `org.apache.lucene.search.FieldComparator` and
//! its two nested classes `RelevanceComparator` and `TermValComparator`.

#![deny(unsafe_code)]

use std::any::{Any, TypeId};
use std::cmp::Ordering;
use std::fmt::Debug;
use std::sync::Arc;

use crate::search::comparators::int_comparator::{IntComparator, IntLeafComparator};
use crate::util::atomic_ref_cell::{AtomicRefCell, AtomicRefMut};

use crate::error::Result;
use crate::index::{BinaryDocValues, DocValues, LeafReaderContext};
use crate::search::leaf_field_comparator::LeafFieldComparator;
use crate::search::scorable::Scorable;
use crate::util::{BytesRef, BytesRefBuilder};

/// Reproduces `java.lang.Float.compare(float, float)`.
///
/// It is a total order that differs from Rust's `PartialOrd`: every `NaN`
/// compares equal to every other `NaN` and greater than positive infinity, and
/// `-0.0` compares less than `0.0`.
pub(crate) fn java_float_compare(a: f32, b: f32) -> i32 {
    if a < b {
        return -1;
    }
    if a > b {
        return 1;
    }
    let a_bits = if a.is_nan() {
        0x7fc0_0000u32 as i32
    } else {
        a.to_bits() as i32
    };
    let b_bits = if b.is_nan() {
        0x7fc0_0000u32 as i32
    } else {
        b.to_bits() as i32
    };
    match a_bits.cmp(&b_bits) {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

/// Reproduces `java.lang.Double.compare(double, double)`.
///
/// See [`java_float_compare`] for how it differs from Rust's `PartialOrd`.
pub(crate) fn java_double_compare(a: f64, b: f64) -> i32 {
    if a < b {
        return -1;
    }
    if a > b {
        return 1;
    }
    let a_bits = if a.is_nan() {
        0x7ff8_0000_0000_0000u64 as i64
    } else {
        a.to_bits() as i64
    };
    let b_bits = if b.is_nan() {
        0x7ff8_0000_0000_0000u64 as i64
    } else {
        b.to_bits() as i64
    };
    match a_bits.cmp(&b_bits) {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

/// Reproduces `java.lang.Integer.compare(int, int)`.
pub(crate) fn java_int_compare(a: i32, b: i32) -> i32 {
    match a.cmp(&b) {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

/// Reproduces `java.lang.Long.compare(long, long)`.
pub(crate) fn java_long_compare(a: i64, b: i64) -> i32 {
    match a.cmp(&b) {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

/// A value a [`FieldComparator`] stores in one of its slots.
///
/// **Divergence from Lucene 10.5.0.** Java parameterises the comparator as
/// `FieldComparator<T>` and stores the values it produces in the `Object[]` of
/// [`FieldDoc::fields`](crate::search::FieldDoc). Rust has no common supertype
/// for the boxed primitives Lucene uses there, so the union of the value types
/// its comparators produce becomes this enum: `Float` for
/// [`RelevanceComparator`] and
/// [`FloatComparator`](crate::search::comparators::FloatComparator), `Int` for
/// [`DocComparator`](crate::search::comparators::DocComparator) and
/// [`IntComparator`](crate::search::comparators::IntComparator), `Long` and
/// `Double` for their comparators, and `Bytes`/`Null` for the term
/// comparators, whose `BytesRef` value is `null` when the document has none.
#[derive(Debug, Clone)]
pub enum SortValue {
    /// No value: Java's `null`, which the term comparators produce for a
    /// document that is missing the sort field.
    Null,
    /// A boxed `Integer`.
    Int(i32),
    /// A boxed `Long`.
    Long(i64),
    /// A boxed `Float`.
    Float(f32),
    /// A boxed `Double`.
    Double(f64),
    /// A `BytesRef` term value.
    Bytes(BytesRef),
}

impl SortValue {
    /// Compares two values the way Java's `Comparable.compareTo` does for the
    /// boxed type each variant stands for, treating [`SortValue::Null`] as
    /// Java's `null`: smaller than everything, and equal to itself.
    ///
    /// Equivalent to the body of the default
    /// `FieldComparator.compareValues(T, T)`.
    pub fn compare_to(&self, other: &SortValue) -> i32 {
        match (self, other) {
            (SortValue::Null, SortValue::Null) => 0,
            (SortValue::Null, _) => -1,
            (_, SortValue::Null) => 1,
            (SortValue::Int(a), SortValue::Int(b)) => java_int_compare(*a, *b),
            (SortValue::Long(a), SortValue::Long(b)) => java_long_compare(*a, *b),
            (SortValue::Float(a), SortValue::Float(b)) => java_float_compare(*a, *b),
            (SortValue::Double(a), SortValue::Double(b)) => java_double_compare(*a, *b),
            (SortValue::Bytes(a), SortValue::Bytes(b)) => match a.cmp(b) {
                Ordering::Less => -1,
                Ordering::Equal => 0,
                Ordering::Greater => 1,
            },
            // Java would raise a ClassCastException here; the comparators only
            // ever see values of their own type, so ordering mixed variants by
            // their discriminant merely keeps the function total.
            _ => java_int_compare(self.rank(), other.rank()),
        }
    }

    /// The ordering rank of the variant, used only to keep
    /// [`compare_to`](Self::compare_to) total for mismatched variants.
    fn rank(&self) -> i32 {
        match self {
            SortValue::Null => 0,
            SortValue::Int(_) => 1,
            SortValue::Long(_) => 2,
            SortValue::Float(_) => 3,
            SortValue::Double(_) => 4,
            SortValue::Bytes(_) => 5,
        }
    }

    /// Returns the wrapped `f32` when this is a [`SortValue::Float`].
    ///
    /// Equivalent to Java's `(float) value` cast, which
    /// [`TopFieldCollector`](crate::search::TopFieldCollector) applies to the
    /// value of a [`RelevanceComparator`] slot.
    pub fn as_float(&self) -> Option<f32> {
        match self {
            SortValue::Float(value) => Some(*value),
            _ => None,
        }
    }

    /// Returns the wrapped [`BytesRef`] when this is a [`SortValue::Bytes`].
    pub fn as_bytes(&self) -> Option<&BytesRef> {
        match self {
            SortValue::Bytes(value) => Some(value),
            _ => None,
        }
    }
}

impl PartialEq for SortValue {
    /// Reproduces the equality of the boxed Java types: `Float.equals` and
    /// `Double.equals` compare bit patterns, so two `NaN`s are equal while
    /// `0.0` and `-0.0` are not.
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (SortValue::Null, SortValue::Null) => true,
            (SortValue::Int(a), SortValue::Int(b)) => a == b,
            (SortValue::Long(a), SortValue::Long(b)) => a == b,
            (SortValue::Float(a), SortValue::Float(b)) => {
                (a.is_nan() && b.is_nan()) || a.to_bits() == b.to_bits()
            }
            (SortValue::Double(a), SortValue::Double(b)) => {
                (a.is_nan() && b.is_nan()) || a.to_bits() == b.to_bits()
            }
            (SortValue::Bytes(a), SortValue::Bytes(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for SortValue {}

impl std::fmt::Display for SortValue {
    /// Renders the value the way Java's `Arrays.toString(Object[])` renders the
    /// boxed value each variant stands for, which is what
    /// [`FieldDoc`](crate::search::FieldDoc) prints.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SortValue::Null => f.write_str("null"),
            SortValue::Int(value) => write!(f, "{value}"),
            SortValue::Long(value) => write!(f, "{value}"),
            // `Float.toString` / `Double.toString`, not Rust's shortest form
            // (`1.0` renders as `1.0`, not `1`).
            SortValue::Float(value) => f.write_str(&crate::util::java_fmt::float_to_string(*value)),
            SortValue::Double(value) => {
                f.write_str(&crate::util::java_fmt::double_to_string(*value))
            }
            SortValue::Bytes(value) => write!(f, "{value}"),
        }
    }
}

/// Expert: compares hits so as to determine their sort order when collecting
/// the top results with [`TopFieldCollector`](crate::search::TopFieldCollector).
///
/// Equivalent to the abstract class `org.apache.lucene.search.FieldComparator<T>`;
/// the concrete implementations correspond to the
/// [`SortFieldType`](crate::search::SortFieldType) variants.
///
/// The document IDs passed to the leaf comparators must only move forwards,
/// since they use doc-values iterators to retrieve sort values.
///
/// This API is designed to achieve high performance sorting, by exposing a
/// tight interaction with [`FieldValueHitQueue`](crate::search::FieldValueHitQueue)
/// as it visits hits. Whenever a hit is competitive, it is enrolled into a
/// virtual slot, which is an integer ranging from `0` to `num_hits - 1`.
///
/// As in Java, [`get_leaf_comparator`](Self::get_leaf_comparator) returns a
/// separate [`LeafFieldComparator`] for every segment, which the collector
/// drives while the hit queue keeps calling [`compare`](Self::compare) and
/// [`value`](Self::value) on this comparator. The comparator is `Send`, so a
/// collector can be handed to an executor's worker; the leaf comparator, which
/// holds the segment's iterators, is created and dropped on that worker.
pub trait FieldComparator: Debug + Send {
    /// Compares the hit at `slot1` with the hit at `slot2`.
    ///
    /// Equivalent to `FieldComparator.compare(int, int)`. Returns any `N < 0`
    /// if `slot2`'s value is sorted after `slot1`'s, any `N > 0` if `slot2`'s
    /// value is sorted before `slot1`'s, and `0` if they are equal.
    fn compare(&self, slot1: i32, slot2: i32) -> i32;

    /// Records the top value, for future calls to
    /// [`LeafFieldComparator::compare_top`].
    ///
    /// Equivalent to `FieldComparator.setTopValue(T)`. This is only called for
    /// searches that use `search_after` (deep paging), and is called before any
    /// call to [`get_leaf_comparator`](Self::get_leaf_comparator).
    fn set_top_value(&mut self, value: SortValue);

    /// Returns the actual value in `slot`.
    ///
    /// Equivalent to `FieldComparator.value(int)`.
    fn value(&self, slot: i32) -> SortValue;

    /// Returns the comparator to use for the given leaf.
    ///
    /// Equivalent to `FieldComparator.getLeafComparator(LeafReaderContext)`.
    /// All doc IDs supplied to the returned comparator are relative to the
    /// current reader — add the context's doc base to map one to a top-level
    /// doc ID.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while opening the segment's values.
    fn get_leaf_comparator(
        &mut self,
        context: &LeafReaderContext,
    ) -> Result<Box<dyn LeafFieldComparator>>;

    /// Returns this comparator as [`Any`], so that a caller can recover its
    /// concrete type.
    ///
    /// **Divergence from Lucene 10.5.0.** Java reaches the concrete type
    /// through `getClass()`, which
    /// [`TopFieldCollector`](crate::search::TopFieldCollector) uses to detect a
    /// [`RelevanceComparator`]. Rust needs the escape hatch to be declared;
    /// every implementation writes `self`.
    fn as_any(&self) -> &dyn Any;

    /// Returns a negative integer if `first` is less than `second`, `0` if they
    /// are equal, and a positive integer otherwise.
    ///
    /// Equivalent to `FieldComparator.compareValues(T, T)`, whose default
    /// assumes the type is `Comparable` and treats `null` as smaller than
    /// everything. [`RelevanceComparator`] and the term comparators override
    /// it.
    fn compare_values(&self, first: &SortValue, second: &SortValue) -> i32 {
        first.compare_to(second)
    }

    /// Informs the comparator that the sort is done on this single field.
    ///
    /// Equivalent to `FieldComparator.setSingleSort()`, a no-op by default.
    /// This is useful to enable some optimizations for skipping non-competitive
    /// documents.
    fn set_single_sort(&mut self) {}

    /// Informs the comparator that skipping documents should be disabled.
    ///
    /// Equivalent to `FieldComparator.disableSkipping()`, a no-op by default.
    /// This is called by [`TopFieldCollector`](crate::search::TopFieldCollector)
    /// in cases where skipping should not be applied or is not necessary — for
    /// instance when the search sort is a prefix of the index sort, so that
    /// early termination is already handled by the collector and extra work in
    /// the comparator would be redundant.
    fn disable_skipping(&mut self) {}

    /// Runs `body` with this comparator's [`compare`](Self::compare), which
    /// it may call any number of times before returning.
    ///
    /// **This has no counterpart in Lucene 10.5.0.** It lets the hit queue
    /// sift with one acquisition of a comparator's slot state per heap
    /// operation instead of one per `compare` call: Java's
    /// `FieldValueHitQueue.lessThan` reads the slots in place
    /// (`FieldValueHitQueue.java:75-87,102-118`), while a
    /// [`SharedFieldComparator`] has to lock them. The comparisons made, their
    /// order and their results are exactly those of calling `compare`; the
    /// default implementation is that call.
    fn with_slot_compare(&self, body: &mut dyn FnMut(&SlotCompare<'_>)) {
        body(&|slot1, slot2| self.compare(slot1, slot2));
    }
}

/// A comparator's `compare(slot1, slot2)`, as
/// [`FieldComparator::with_slot_compare`] lends it.
pub type SlotCompare<'a> = dyn Fn(i32, i32) -> i32 + 'a;

/// The two halves of a Lucene comparator: the outer class's slot state and
/// logic, and the state of the leaf comparator it creates for each segment.
///
/// Every comparator in Lucene's core keeps its slot values on the outer
/// `FieldComparator` and creates a `LeafFieldComparator` per segment that
/// reads the segment's values and writes into those slots — an inner class
/// (`NumericComparator.NumericLeafComparator`,
/// `TermOrdValComparator.TermOrdValLeafComparator`,
/// `DocComparator.DocLeafComparator`) or the comparator itself returning
/// `this` (`RelevanceComparator`, `TermValComparator`,
/// `SimpleFieldComparator`). An implementor is the outer object; its
/// [`Leaf`](Self::Leaf) is the inner object's own fields, and the leaf methods
/// receive it beside `self`, exactly as an inner class reaches both its own
/// fields and its enclosing instance's. [`SharedFieldComparator`] and
/// [`SharedLeafComparator`] assemble the two halves into Lucene's two
/// objects.
pub trait SlotComparator: Debug + Send + Sync + 'static {
    /// The fields of the leaf comparator created for one segment.
    type Leaf: 'static;

    /// Equivalent to `FieldComparator.compare(int, int)`.
    fn compare(&self, slot1: i32, slot2: i32) -> i32;

    /// Equivalent to `FieldComparator.setTopValue(T)`.
    fn set_top_value(&mut self, value: SortValue);

    /// Equivalent to `FieldComparator.value(int)`.
    fn value(&self, slot: i32) -> SortValue;

    /// Equivalent to `FieldComparator.compareValues(T, T)`.
    fn compare_values(&self, first: &SortValue, second: &SortValue) -> i32 {
        first.compare_to(second)
    }

    /// Equivalent to `FieldComparator.setSingleSort()`.
    fn set_single_sort(&mut self) {}

    /// Equivalent to `FieldComparator.disableSkipping()`.
    fn disable_skipping(&mut self) {}

    /// Builds the leaf comparator's fields for `context`.
    ///
    /// Equivalent to the body of `getLeafComparator(LeafReaderContext)`: the
    /// inner leaf comparator's constructor, or the per-segment set-up a
    /// comparator that returns `this` performs first.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while opening the segment's values.
    fn new_leaf(&mut self, context: &LeafReaderContext) -> Result<Self::Leaf>;

    /// Equivalent to `LeafFieldComparator.setBottom(int)`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the slot's value.
    fn set_bottom(&mut self, leaf: &mut Self::Leaf, slot: i32) -> Result<()>;

    /// Equivalent to `LeafFieldComparator.compareBottom(int)`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the document's value.
    fn compare_bottom(
        &mut self,
        leaf: &mut Self::Leaf,
        doc: i32,
        scorer: &mut dyn Scorable,
    ) -> Result<i32>;

    /// Equivalent to `LeafFieldComparator.compareTop(int)`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the document's value.
    fn compare_top(
        &mut self,
        leaf: &mut Self::Leaf,
        doc: i32,
        scorer: &mut dyn Scorable,
    ) -> Result<i32>;

    /// Equivalent to `LeafFieldComparator.copy(int, int)`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the document's value.
    fn copy(
        &mut self,
        leaf: &mut Self::Leaf,
        slot: i32,
        doc: i32,
        scorer: &mut dyn Scorable,
    ) -> Result<()>;

    /// Equivalent to `LeafFieldComparator.setScorer(Scorable)`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while preparing for collection.
    fn set_scorer(&mut self, leaf: &mut Self::Leaf, scorer: &mut dyn Scorable) -> Result<()>;

    /// Equivalent to `LeafFieldComparator.competitiveIterator()`, `null` by
    /// default.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while building the iterator.
    fn competitive_iterator(
        &mut self,
        _leaf: &mut Self::Leaf,
    ) -> Result<Option<crate::search::CompetitiveIterator>> {
        Ok(None)
    }

    /// Equivalent to `LeafFieldComparator.setHitsThresholdReached()`, a no-op
    /// by default.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reacting to the notification.
    fn set_hits_threshold_reached(&mut self, _leaf: &mut Self::Leaf) -> Result<()> {
        Ok(())
    }

    /// Equivalent to `LeafFieldComparator.disableSkipping()`, a no-op by
    /// default: turns skipping off for the segment of `leaf` only, where
    /// [`disable_skipping`](Self::disable_skipping) turns it off for every
    /// leaf created afterwards.
    fn disable_leaf_skipping(&mut self, _leaf: &mut Self::Leaf) {}
}

/// Borrows a comparator's shared state for one call. A panic during the
/// call releases the borrow and leaves the slots as far as that call got,
/// which is still a valid comparator state.
///
/// The borrow is exclusive, one atomic read-modify-write to take it and a
/// plain store to release it, where a `Mutex` costs two read-modify-writes.
/// Java's inner leaf comparators reach these fields with no synchronisation
/// at all; a comparator and its leaf comparators are only ever used by the
/// one thread that collects with them, so the borrow never conflicts. A
/// conflicting borrow — the two halves used concurrently from two threads,
/// a data race in Java — panics instead of blocking.
fn lock_slots<C>(shared: &AtomicRefCell<C>) -> AtomicRefMut<'_, C> {
    shared.borrow_mut()
}

/// The outer comparator of a [`SlotComparator`]: what the hit queue holds.
///
/// Its slot state is shared with the [`SharedLeafComparator`] it creates for
/// each segment, which is what Java's inner leaf comparators reach through
/// their enclosing instance. The state is behind an [`AtomicRefCell`] so that
/// the comparator is `Send` while a leaf comparator writes into it on the
/// thread that collects the segment.
pub struct SharedFieldComparator<C: SlotComparator> {
    shared: Arc<AtomicRefCell<C>>,
}

impl<C: SlotComparator> SharedFieldComparator<C> {
    /// Wraps the outer state `comparator`.
    pub fn new(comparator: C) -> Self {
        Self {
            shared: Arc::new(AtomicRefCell::new(comparator)),
        }
    }

    /// Runs `body` on the concrete comparator.
    ///
    /// Java tests in a comparator's package cast the `FieldComparator` a
    /// `SortField` returns to its concrete class and set its protected fields
    /// (`TestNumericComparator` sets `queueFull`, `hitsThresholdReached` and
    /// `bottom`); this is the access the shared slot state allows.
    pub fn with_comparator<R>(&self, body: impl FnOnce(&mut C) -> R) -> R {
        body(&mut lock_slots(&self.shared))
    }
}

impl SharedFieldComparator<IntComparator> {
    /// `getLeafComparator(context)` of an int comparator, as its concrete
    /// leaf class, for a crate-internal caller that dispatches to it
    /// statically (see `TopFieldCollector`'s leaf collector).
    pub(crate) fn int_leaf_comparator(
        &self,
        context: &LeafReaderContext,
    ) -> Result<IntLeafComparator> {
        let leaf = lock_slots(&self.shared).new_leaf(context)?;
        Ok(IntLeafComparator::new(SharedLeafComparator {
            shared: Arc::clone(&self.shared),
            leaf,
        }))
    }
}

impl<C: SlotComparator> Debug for SharedFieldComparator<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        lock_slots(&self.shared).fmt(f)
    }
}

impl<C: SlotComparator> FieldComparator for SharedFieldComparator<C> {
    fn compare(&self, slot1: i32, slot2: i32) -> i32 {
        lock_slots(&self.shared).compare(slot1, slot2)
    }

    /// Locks the slot state once and compares through the guard: the
    /// comparisons are [`SlotComparator::compare`] itself, as in
    /// [`compare`](Self::compare), without a lock and unlock around each.
    /// `body` must not reach this comparator's state any other way while it
    /// runs (the hit queue only compares), or it would wait on this lock.
    fn with_slot_compare(&self, body: &mut dyn FnMut(&SlotCompare<'_>)) {
        let slots = lock_slots(&self.shared);
        body(&|slot1, slot2| slots.compare(slot1, slot2));
    }

    fn set_top_value(&mut self, value: SortValue) {
        lock_slots(&self.shared).set_top_value(value);
    }

    fn value(&self, slot: i32) -> SortValue {
        lock_slots(&self.shared).value(slot)
    }

    fn get_leaf_comparator(
        &mut self,
        context: &LeafReaderContext,
    ) -> Result<Box<dyn LeafFieldComparator>> {
        let leaf = lock_slots(&self.shared).new_leaf(context)?;
        let leaf = SharedLeafComparator {
            shared: Arc::clone(&self.shared),
            leaf,
        };
        // PERF: the int comparator gets the leaf class of its own that Lucene
        // has (`IntComparator.IntLeafComparator`), which keeps `bottom` in
        // the leaf so that `compareBottom` borrows no shared state (rmp #680).
        if TypeId::of::<C>() == TypeId::of::<IntComparator>() {
            let leaf: Box<dyn Any> = Box::new(leaf);
            let leaf = leaf
                .downcast::<SharedLeafComparator<IntComparator>>()
                .expect("INVARIANT: C is IntComparator");
            return Ok(Box::new(IntLeafComparator::new(*leaf)));
        }
        Ok(Box::new(leaf))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn compare_values(&self, first: &SortValue, second: &SortValue) -> i32 {
        lock_slots(&self.shared).compare_values(first, second)
    }

    fn set_single_sort(&mut self) {
        lock_slots(&self.shared).set_single_sort();
    }

    fn disable_skipping(&mut self) {
        lock_slots(&self.shared).disable_skipping();
    }
}

/// The leaf comparator of a [`SlotComparator`] for one segment: its own
/// fields, and the outer comparator's shared state it writes into.
pub struct SharedLeafComparator<C: SlotComparator> {
    shared: Arc<AtomicRefCell<C>>,
    leaf: C::Leaf,
}

impl<C: SlotComparator> SharedLeafComparator<C> {
    /// The leaf comparator's own fields, which in Java are the fields of the
    /// concrete leaf comparator class.
    pub fn leaf(&self) -> &C::Leaf {
        &self.leaf
    }

    /// The outer comparator's shared state and the leaf's own fields, for a
    /// crate-internal leaf comparator built on this one.
    pub(crate) fn parts_mut(&mut self) -> (&AtomicRefCell<C>, &mut C::Leaf) {
        (&self.shared, &mut self.leaf)
    }
}

impl<C: SlotComparator> LeafFieldComparator for SharedLeafComparator<C> {
    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }

    fn set_bottom(&mut self, slot: i32) -> Result<()> {
        lock_slots(&self.shared).set_bottom(&mut self.leaf, slot)
    }

    fn compare_bottom(&mut self, doc: i32, scorer: &mut dyn Scorable) -> Result<i32> {
        lock_slots(&self.shared).compare_bottom(&mut self.leaf, doc, scorer)
    }

    fn compare_top(&mut self, doc: i32, scorer: &mut dyn Scorable) -> Result<i32> {
        lock_slots(&self.shared).compare_top(&mut self.leaf, doc, scorer)
    }

    fn copy(&mut self, slot: i32, doc: i32, scorer: &mut dyn Scorable) -> Result<()> {
        lock_slots(&self.shared).copy(&mut self.leaf, slot, doc, scorer)
    }

    fn set_scorer(&mut self, scorer: &mut dyn Scorable) -> Result<()> {
        lock_slots(&self.shared).set_scorer(&mut self.leaf, scorer)
    }

    fn competitive_iterator(&mut self) -> Result<Option<crate::search::CompetitiveIterator>> {
        lock_slots(&self.shared).competitive_iterator(&mut self.leaf)
    }

    fn set_hits_threshold_reached(&mut self) -> Result<()> {
        lock_slots(&self.shared).set_hits_threshold_reached(&mut self.leaf)
    }

    fn disable_skipping(&mut self) {
        lock_slots(&self.shared).disable_leaf_skipping(&mut self.leaf);
    }
}

/// Whether `comparator` is a [`RelevanceComparator`].
///
/// Equivalent to Java's `firstComparator instanceof RelevanceComparator`
/// (`TopFieldCollector.java:323`).
pub fn is_relevance_comparator(comparator: &dyn FieldComparator) -> bool {
    comparator
        .as_any()
        .is::<SharedFieldComparator<RelevanceComparator>>()
}

/// Sorts by descending relevance.
///
/// Equivalent to `org.apache.lucene.search.FieldComparator.RelevanceComparator`,
/// a `static final` nested class that also implements `LeafFieldComparator`.
///
/// **Note**: when sorting only by descending relevance and then secondarily by
/// ascending doc ID, performance is better using
/// [`TopScoreDocCollector`](crate::search::TopScoreDocCollector) directly,
/// which [`IndexSearcher::search`](crate::search::IndexSearcher::search) uses
/// when no [`Sort`](crate::search::Sort) is specified.
#[derive(Debug)]
pub struct RelevanceComparator {
    scores: Vec<f32>,
    bottom: f32,
    top_value: f32,
}

impl RelevanceComparator {
    /// Creates a new comparator based on relevance for `num_hits`.
    ///
    /// Equivalent to `new RelevanceComparator(int)`.
    pub fn new(num_hits: usize) -> Self {
        Self {
            scores: vec![0.0; num_hits],
            bottom: 0.0,
            top_value: 0.0,
        }
    }
}

impl SlotComparator for RelevanceComparator {
    /// `RelevanceComparator.getLeafComparator` returns `this`, which keeps no
    /// per-segment field.
    type Leaf = ();

    fn compare(&self, slot1: i32, slot2: i32) -> i32 {
        java_float_compare(self.scores[slot2 as usize], self.scores[slot1 as usize])
    }

    fn set_top_value(&mut self, value: SortValue) {
        self.top_value = value.as_float().unwrap_or(0.0);
    }

    fn value(&self, slot: i32) -> SortValue {
        SortValue::Float(self.scores[slot as usize])
    }

    /// Equivalent to the overridden `compareValues(Float, Float)`, reversed
    /// intentionally because relevance sorts descending by default.
    fn compare_values(&self, first: &SortValue, second: &SortValue) -> i32 {
        second.compare_to(first)
    }

    fn new_leaf(&mut self, _context: &LeafReaderContext) -> Result<()> {
        Ok(())
    }

    fn set_bottom(&mut self, _leaf: &mut (), slot: i32) -> Result<()> {
        self.bottom = self.scores[slot as usize];
        Ok(())
    }

    fn compare_bottom(
        &mut self,
        _leaf: &mut (),
        _doc: i32,
        scorer: &mut dyn Scorable,
    ) -> Result<i32> {
        let score = scorer.score()?;
        debug_assert!(!score.is_nan());
        Ok(java_float_compare(score, self.bottom))
    }

    fn compare_top(&mut self, _leaf: &mut (), _doc: i32, scorer: &mut dyn Scorable) -> Result<i32> {
        let doc_value = scorer.score()?;
        debug_assert!(!doc_value.is_nan());
        Ok(java_float_compare(doc_value, self.top_value))
    }

    fn copy(
        &mut self,
        _leaf: &mut (),
        slot: i32,
        _doc: i32,
        scorer: &mut dyn Scorable,
    ) -> Result<()> {
        let score = scorer.score()?;
        debug_assert!(!score.is_nan());
        self.scores[slot as usize] = score;
        Ok(())
    }

    fn set_scorer(&mut self, _leaf: &mut (), _scorer: &mut dyn Scorable) -> Result<()> {
        Ok(())
    }
}

/// Sorts by the field's natural term sort order.
///
/// Equivalent to `org.apache.lucene.search.FieldComparator.TermValComparator`,
/// a nested class that also implements `LeafFieldComparator`. All comparisons
/// are done using `BytesRef` ordering, which is slow for medium to large result
/// sets but possibly very fast for very small ones; see
/// [`TermOrdValComparator`](crate::search::comparators::TermOrdValComparator)
/// for the ordinal-based alternative.
///
/// Java's `protected getBinaryDocValues(LeafReaderContext, String)`, which a
/// subclass overrides, is
/// [`set_binary_doc_values_source`](Self::set_binary_doc_values_source).
pub struct TermValComparator {
    /// Whether `values[slot]` is non-`null` in Java; its bytes are then those
    /// of the slot's buffer in [`Self::temp_brs`], which is what
    /// `values[slot] = tempBRs[slot].get()` makes it reference.
    present: Vec<bool>,
    /// The reusable buffer of each slot, Java's `tempBRs`.
    temp_brs: Vec<BytesRefBuilder>,
    field: String,
    /// The slot whose buffer `bottom` references, or `None` when it is `null`.
    bottom: Option<usize>,
    top_value: Option<BytesRef>,
    missing_sort_cmp: i32,
    binary_doc_values_source: Option<BinaryDocValuesSource>,
}

/// An override of the protected
/// `TermValComparator.getBinaryDocValues(LeafReaderContext, String)`
/// (`FieldComparator.java:270-274`), as `BinarySortField.getComparator`
/// declares in its anonymous subclass (`BinarySortField.java:185-194`).
///
/// It is shared and thread-safe because the comparator that holds it is
/// handed to an executor's worker with its collector.
pub type BinaryDocValuesSource =
    Arc<dyn Fn(&LeafReaderContext, &str) -> Result<Box<dyn BinaryDocValues>> + Send + Sync>;

impl Debug for TermValComparator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TermValComparator")
            .field("field", &self.field)
            .field("missing_sort_cmp", &self.missing_sort_cmp)
            .finish_non_exhaustive()
    }
}

impl TermValComparator {
    /// Creates a comparator over `num_hits` slots for `field`.
    ///
    /// Equivalent to `new TermValComparator(int, String, boolean)`.
    pub fn new(num_hits: usize, field: impl Into<String>, sort_missing_last: bool) -> Self {
        Self {
            present: vec![false; num_hits],
            temp_brs: std::iter::repeat_with(BytesRefBuilder::new)
                .take(num_hits)
                .collect(),
            field: field.into(),
            bottom: None,
            top_value: None,
            missing_sort_cmp: if sort_missing_last { 1 } else { -1 },
            binary_doc_values_source: None,
        }
    }

    /// Installs a replacement for the default binary-doc-values lookup.
    ///
    /// Equivalent to overriding
    /// `TermValComparator.getBinaryDocValues(LeafReaderContext, String)`; see
    /// [`BinaryDocValuesSource`].
    pub fn set_binary_doc_values_source(&mut self, source: BinaryDocValuesSource) {
        self.binary_doc_values_source = Some(source);
    }

    /// The value of `slot`, Java's `values[slot]`.
    fn slot_value(&self, slot: i32) -> Option<&BytesRef> {
        let slot = slot as usize;
        self.present[slot].then(|| self.temp_brs[slot].get_ref())
    }

    /// Equivalent to the private `TermValComparator.getValueForDoc(int)`,
    /// over the `docTerms` field `getLeafComparator` set for the segment.
    fn get_value_for_doc(
        doc_terms: &mut dyn BinaryDocValues,
        doc: i32,
    ) -> Result<Option<BytesRef>> {
        if doc_terms.advance_exact(doc)? {
            Ok(Some(doc_terms.binary_value()?))
        } else {
            Ok(None)
        }
    }

    /// The body of the overridden `compareValues(BytesRef, BytesRef)`, where
    /// missing values always sort first.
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
}

impl SlotComparator for TermValComparator {
    /// The `docTerms` field `getLeafComparator` sets before returning `this`.
    type Leaf = Box<dyn BinaryDocValues>;

    fn compare(&self, slot1: i32, slot2: i32) -> i32 {
        self.compare_bytes(self.slot_value(slot1), self.slot_value(slot2))
    }

    fn set_top_value(&mut self, value: SortValue) {
        // Null is fine: it means the last doc of the prior search was missing
        // this value.
        self.top_value = value.as_bytes().cloned();
    }

    fn value(&self, slot: i32) -> SortValue {
        self.slot_value(slot).map_or(SortValue::Null, |value| {
            SortValue::Bytes(BytesRef::deep_copy_of(value))
        })
    }

    fn compare_values(&self, first: &SortValue, second: &SortValue) -> i32 {
        self.compare_bytes(first.as_bytes(), second.as_bytes())
    }

    fn new_leaf(&mut self, context: &LeafReaderContext) -> Result<Box<dyn BinaryDocValues>> {
        // `docTerms = getBinaryDocValues(context, field)` (`FieldComparator.java:278`).
        if let Some(source) = self.binary_doc_values_source.as_ref() {
            return source(context, &self.field);
        }
        let reader = context.leaf_reader();
        DocValues::get_binary(reader.as_ref(), &self.field)
    }

    fn set_bottom(&mut self, _leaf: &mut Self::Leaf, slot: i32) -> Result<()> {
        let slot = slot as usize;
        self.bottom = self.present[slot].then_some(slot);
        Ok(())
    }

    fn compare_bottom(
        &mut self,
        leaf: &mut Self::Leaf,
        doc: i32,
        _scorer: &mut dyn Scorable,
    ) -> Result<i32> {
        let comparable_bytes = Self::get_value_for_doc(leaf.as_mut(), doc)?;
        let bottom = self.bottom.map(|slot| self.temp_brs[slot].get_ref());
        Ok(self.compare_bytes(bottom, comparable_bytes.as_ref()))
    }

    fn compare_top(
        &mut self,
        leaf: &mut Self::Leaf,
        doc: i32,
        _scorer: &mut dyn Scorable,
    ) -> Result<i32> {
        let comparable_bytes = Self::get_value_for_doc(leaf.as_mut(), doc)?;
        Ok(self.compare_bytes(self.top_value.as_ref(), comparable_bytes.as_ref()))
    }

    fn copy(
        &mut self,
        leaf: &mut Self::Leaf,
        slot: i32,
        doc: i32,
        _scorer: &mut dyn Scorable,
    ) -> Result<()> {
        let comparable_bytes = Self::get_value_for_doc(leaf.as_mut(), doc)?;
        let slot = slot as usize;
        self.present[slot] = comparable_bytes.is_some();
        if let Some(comparable_bytes) = &comparable_bytes {
            self.temp_brs[slot].copy_ref(comparable_bytes);
        }
        Ok(())
    }

    fn set_scorer(&mut self, _leaf: &mut Self::Leaf, _scorer: &mut dyn Scorable) -> Result<()> {
        Ok(())
    }
}
