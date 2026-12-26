//! In-memory doc-values field updates for a single segment.
//!
//! Holds per-document updates to a single DocValues field, buffered in RAM
//! before they are written to a generation-named file.  Each update is either
//! a numeric (`i64`) value, a binary (`BytesRef`) value, or a *reset* that
//! clears the field for a document.
//!
//! Equivalent to `org.apache.lucene.index.DocValuesFieldUpdates`.

#![deny(unsafe_code)]

use std::fmt;

use std::sync::Arc;

use crate::error::{LuceneError, Result};
use crate::index::doc_values::{BinaryDocValues, DocValuesIterator, NumericDocValues};
use crate::index::DocValuesType;
use crate::search::doc_id_set_iterator::NO_MORE_DOCS;
use crate::search::DocIdSetIterator;
use crate::util::bit_set::BitSet;
use crate::util::bit_sets::SparseFixedBitSet;
use crate::util::packed::{AbstractPagedMutableOps, PackedInts, PagedGrowableWriter, PagedMutable};
use crate::util::{Accountable, BytesRef, BytesRefBuilder, RamUsageEstimator};

/// Page size of the packed doc and value arrays, Lucene's
/// `DocValuesFieldUpdates.PAGE_SIZE`.
const PAGE_SIZE: usize = 1024;

/// Mask stored in the low bit of each packed doc entry: `1` = has value,
/// `0` = reset (no value).
const HAS_VALUE_MASK: i64 = 1;
const HAS_NO_VALUE_MASK: i64 = 0;
const SHIFT: u32 = 1;

/// The values of the numeric subclass: a `PagedGrowableWriter` when the value
/// range is not known up front, a `PagedMutable` sized for it otherwise
/// (`NumericDocValuesFieldUpdates.java:66-93`).
enum NumericValues {
    Growable(PagedGrowableWriter),
    Fixed(PagedMutable),
}

impl NumericValues {
    fn get(&self, index: i64) -> i64 {
        match self {
            Self::Growable(values) => values.get(index),
            Self::Fixed(values) => values.get(index),
        }
    }

    fn set(&mut self, index: i64, value: i64) {
        match self {
            Self::Growable(values) => values.set(index, value),
            Self::Fixed(values) => values.set(index, value),
        }
    }

    fn resize(&mut self, size: i64) {
        match self {
            Self::Growable(values) => *values = resized(values, size),
            Self::Fixed(values) => *values = resized(values, size),
        }
    }

    fn ram_bytes_used(&self) -> i64 {
        match self {
            Self::Growable(values) => values.ram_bytes_used(),
            Self::Fixed(values) => values.ram_bytes_used(),
        }
    }
}

/// The state each `DocValuesFieldUpdates` subclass adds to the base class.
enum Values {
    /// `NumericDocValuesFieldUpdates`: `values` and `minValue`.
    Numeric {
        values: NumericValues,
        min_value: i64,
    },
    /// `BinaryDocValuesFieldUpdates`: `offsets`, `lengths` and `values`.
    Binary {
        offsets: PagedGrowableWriter,
        lengths: PagedGrowableWriter,
        values: BytesRefBuilder,
    },
    /// `SingleValueNumericDocValuesFieldUpdates`, whose state is
    /// [`DocValuesFieldUpdates::single_value`].
    SingleValue,
}

/// `AbstractPagedMutable.resize(long)`, which copies the array into one of
/// `size` values.
///
/// `AbstractPagedMutable.resize` cannot fail for a size this buffer asks for:
/// [`DocValuesFieldUpdates::add_internal`] refuses an entry beyond
/// `Integer.MAX_VALUE` with Java's `IllegalStateException` first, so every
/// requested size fits the paged arrays.
fn resized<T: AbstractPagedMutableOps>(values: &T, size: i64) -> T {
    values
        .resize(size)
        .expect("INVARIANT: add_internal caps an update buffer at Integer.MAX_VALUE entries")
}

/// The size `AbstractPagedMutable.grow(long)` gives an array of `current`
/// values that must hold `min_size`, or `None` when it already does: the
/// requested size plus an eighth of it, and at least three values more
/// (`AbstractPagedMutable.java:142-156`).
fn grown_size(current: i64, min_size: i64) -> Option<i64> {
    if min_size <= current {
        return None;
    }
    let extra = std::cmp::max(((min_size as u64) >> 3) as i64, 3);
    Some(min_size + extra)
}

/// Holds updates of a single DocValues field for a set of documents within one
/// segment.
///
/// Equivalent to `org.apache.lucene.index.DocValuesFieldUpdates`.
pub struct DocValuesFieldUpdates {
    /// Field name being updated.
    pub field: String,
    /// DocValues type of the field.
    pub dv_type: DocValuesType,
    /// Generation of this update packet.
    pub del_gen: i64,
    /// Maximum document ID for this segment.
    max_doc: i32,
    /// Packed doc entries, `(doc << SHIFT) | hasValueMask`, in a `PagedMutable`
    /// of `bitsRequired(maxDoc - 1) + SHIFT` bits (`DocValuesFieldUpdates.java:256-266`).
    docs: PagedMutable,
    /// The subclass's own arrays.
    values: Values,
    /// Number of updates currently buffered.
    size: usize,
    /// Whether `finish()` has been called.
    finished: bool,
    /// Whether any document's value was reset (removed); such a buffer cannot
    /// take the sparse incremental path.
    any_reset: bool,
    /// The subclass state when this instance is
    /// `NumericDocValuesFieldUpdates.SingleValueNumericDocValuesFieldUpdates`;
    /// see [`new_single_value_numeric`](Self::new_single_value_numeric).
    single_value: Option<SingleValueNumericDocValuesFieldUpdates>,
}

/// The updates of a numeric doc-values field that write one value to every
/// matched document.
///
/// Equivalent to
/// `org.apache.lucene.index.NumericDocValuesFieldUpdates.SingleValueNumericDocValuesFieldUpdates`
/// (`NumericDocValuesFieldUpdates.java:145-250`), which
/// `FrozenBufferedUpdates.applyDocValuesUpdates` builds instead of the general
/// packed form when the buffered updates of a field carry a single value
/// (`FrozenBufferedUpdates.java:284-304`): the value is kept once, and the
/// documents in a sparse bitset, with a second bitset marking the documents
/// whose last update was a reset.
///
/// **Divergence from Lucene 10.6.1.** Java's class extends
/// `DocValuesFieldUpdates`; this port's [`DocValuesFieldUpdates`] is one
/// concrete type — it already stands for both `NumericDocValuesFieldUpdates`
/// and `BinaryDocValuesFieldUpdates` — so the subclass's own state is this
/// struct, which a [`DocValuesFieldUpdates`] holds and dispatches to, exactly
/// where Java's overrides take over. Build one with
/// [`DocValuesFieldUpdates::new_single_value_numeric`].
#[derive(Clone, Debug)]
pub struct SingleValueNumericDocValuesFieldUpdates {
    value: i64,
    bit_set: SparseFixedBitSet,
    has_no_value: Option<SparseFixedBitSet>,
    has_at_least_one_value: bool,
}

impl SingleValueNumericDocValuesFieldUpdates {
    /// Equivalent to the subclass part of
    /// `SingleValueNumericDocValuesFieldUpdates(long, String, int, long)`.
    fn new(max_doc: i32, value: i64) -> Self {
        Self {
            value,
            bit_set: SparseFixedBitSet::new(max_doc.max(0) as usize).expect(
                "INVARIANT: a segment receiving doc-values updates has documents; \
                 Java's constructor throws IllegalArgumentException otherwise",
            ),
            has_no_value: None,
            has_at_least_one_value: false,
        }
    }

    /// Returns the value every updated document receives.
    ///
    /// Equivalent to the package-private `longValue()`, which Java keeps for
    /// testing.
    pub fn long_value(&self) -> i64 {
        self.value
    }

    /// Equivalent to `SingleValueNumericDocValuesFieldUpdates.add(int, long)`.
    fn add(&mut self, doc: i32, value: i64) {
        debug_assert_eq!(self.value, value);
        self.bit_set.set(doc as usize);
        self.has_at_least_one_value = true;
        if let Some(has_no_value) = self.has_no_value.as_mut() {
            has_no_value.clear(doc as usize);
        }
    }

    /// Equivalent to `SingleValueNumericDocValuesFieldUpdates.reset(int)`.
    fn reset(&mut self, doc: i32, max_doc: i32) {
        self.bit_set.set(doc as usize);
        self.has_at_least_one_value = true;
        self.has_no_value
            .get_or_insert_with(|| {
                SparseFixedBitSet::new(max_doc.max(0) as usize)
                    .expect("INVARIANT: the segment holds `doc`, so it has documents")
            })
            .set(doc as usize);
    }

    /// The part of `ramBytesUsed()` the subclass adds to the base class's:
    /// `bitSet.ramBytesUsed() + (hasNoValue == null ? 0 : hasNoValue.ramBytesUsed())`.
    fn ram_bytes_used(&self) -> i64 {
        self.bit_set.ram_bytes_used()
            + self
                .has_no_value
                .as_ref()
                .map_or(0, Accountable::ram_bytes_used)
    }
}

impl fmt::Debug for DocValuesFieldUpdates {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DocValuesFieldUpdates")
            .field("field", &self.field)
            .field("type", &self.dv_type)
            .field("del_gen", &self.del_gen)
            .field("size", &self.size)
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl DocValuesFieldUpdates {
    /// Creates a new, empty update buffer of a numeric field whose value range
    /// is not known, or of a binary field.
    ///
    /// A sorted-numeric update sets one value per document, so it shares the
    /// numeric buffer and only keeps its own type
    /// (`NumericDocValuesFieldUpdates(long, String, DocValuesType, int)`).
    ///
    /// Equivalent to `new NumericDocValuesFieldUpdates(long delGen, String
    /// field, int maxDoc)` for [`DocValuesType::NUMERIC`] and
    /// [`DocValuesType::SORTED_NUMERIC`]
    /// (`NumericDocValuesFieldUpdates.java:69-78`) and to `new
    /// BinaryDocValuesFieldUpdates(long delGen, String field, int maxDoc)` for
    /// [`DocValuesType::BINARY`] (`BinaryDocValuesFieldUpdates.java:76-81`).
    ///
    /// # Panics
    ///
    /// Panics if `dv_type` is none of the three, or `max_doc` is not
    /// positive, where Java's constructors throw.
    pub fn new(
        max_doc: i32,
        del_gen: i64,
        field: impl Into<String>,
        dv_type: DocValuesType,
    ) -> Self {
        let values = match dv_type {
            DocValuesType::NUMERIC | DocValuesType::SORTED_NUMERIC => Values::Numeric {
                values: NumericValues::Growable(
                    PagedGrowableWriter::new(1, PAGE_SIZE, 1, PackedInts::DEFAULT)
                        .expect("INVARIANT: one 1-bit value is a legal paged writer"),
                ),
                min_value: 0,
            },
            DocValuesType::BINARY => Values::Binary {
                offsets: PagedGrowableWriter::new(1, PAGE_SIZE, 1, PackedInts::FAST)
                    .expect("INVARIANT: one 1-bit value is a legal paged writer"),
                lengths: PagedGrowableWriter::new(1, PAGE_SIZE, 1, PackedInts::FAST)
                    .expect("INVARIANT: one 1-bit value is a legal paged writer"),
                values: BytesRefBuilder::new(),
            },
            other => unreachable!(
                "INVARIANT: only numeric, sorted-numeric and binary updates exist (no subclass for {other:?})"
            ),
        };
        Self::with_values(max_doc, del_gen, field, dv_type, values)
    }

    /// Creates a new, empty update buffer of a numeric field whose values all
    /// lie in `[min_value, max_value]`.
    ///
    /// Equivalent to `new NumericDocValuesFieldUpdates(long delGen, String
    /// field, long minValue, long maxValue, int maxDoc)`
    /// (`NumericDocValuesFieldUpdates.java:80-93`), which
    /// `FrozenBufferedUpdates.applyDocValuesUpdates` builds for buffered
    /// updates of more than one value (`FrozenBufferedUpdates.java:296-304`):
    /// the values are stored as `value - minValue` in a `PagedMutable` of
    /// `unsignedBitsRequired(maxValue - minValue)` bits.
    ///
    /// # Panics
    ///
    /// Panics if `max_doc` is not positive.
    pub fn new_numeric_with_range(
        del_gen: i64,
        field: impl Into<String>,
        min_value: i64,
        max_value: i64,
        max_doc: i32,
    ) -> Self {
        Self::new_numeric_with_range_of_type(
            del_gen,
            field,
            DocValuesType::NUMERIC,
            min_value,
            max_value,
            max_doc,
        )
    }

    /// [`new_numeric_with_range`](Self::new_numeric_with_range) for a numeric
    /// or sorted-numeric field, as `dv_type` says.
    ///
    /// Equivalent to `new NumericDocValuesFieldUpdates(long delGen, String
    /// field, DocValuesType type, long minValue, long maxValue, int maxDoc)`.
    ///
    /// # Panics
    ///
    /// Panics if `max_doc` is not positive.
    pub fn new_numeric_with_range_of_type(
        del_gen: i64,
        field: impl Into<String>,
        dv_type: DocValuesType,
        min_value: i64,
        max_value: i64,
        max_doc: i32,
    ) -> Self {
        debug_assert!(
            min_value <= max_value,
            "minValue must be <= maxValue [{min_value} > {max_value}]"
        );
        let bits_per_value = PackedInts::unsigned_bits_required(max_value.wrapping_sub(min_value));
        let values = Values::Numeric {
            values: NumericValues::Fixed(
                PagedMutable::new(1, PAGE_SIZE, bits_per_value, PackedInts::DEFAULT)
                    .expect("INVARIANT: a 1-64 bit width is a legal paged array"),
            ),
            min_value,
        };
        Self::with_values(max_doc, del_gen, field, dv_type, values)
    }

    /// The base class constructor, `DocValuesFieldUpdates(int maxDoc, long
    /// delGen, String field, DocValuesType type)` (`DocValuesFieldUpdates.java:256-266`).
    fn with_values(
        max_doc: i32,
        del_gen: i64,
        field: impl Into<String>,
        dv_type: DocValuesType,
        values: Values,
    ) -> Self {
        let bits_per_value = PackedInts::bits_required(i64::from(max_doc) - 1)
            .expect("INVARIANT: an updated segment has at least one document")
            + SHIFT as i32;
        let docs = PagedMutable::new(1, PAGE_SIZE, bits_per_value, PackedInts::DEFAULT)
            .expect("INVARIANT: a 2-33 bit width is a legal paged array");
        Self {
            field: field.into(),
            dv_type,
            del_gen,
            max_doc,
            docs,
            values,
            size: 0,
            finished: false,
            any_reset: false,
            single_value: None,
        }
    }

    /// Creates the updates of a numeric field that write `value` to every
    /// matched document.
    ///
    /// Equivalent to `new SingleValueNumericDocValuesFieldUpdates(long delGen,
    /// String field, int maxDoc, long value)`; see
    /// [`SingleValueNumericDocValuesFieldUpdates`].
    pub fn new_single_value_numeric(
        del_gen: i64,
        field: impl Into<String>,
        max_doc: i32,
        value: i64,
    ) -> Self {
        Self::new_single_value_numeric_of_type(
            del_gen,
            field,
            DocValuesType::NUMERIC,
            max_doc,
            value,
        )
    }

    /// [`new_single_value_numeric`](Self::new_single_value_numeric) for a
    /// numeric or sorted-numeric field, as `dv_type` says.
    ///
    /// Equivalent to `new SingleValueNumericDocValuesFieldUpdates(long delGen,
    /// String field, DocValuesType type, int maxDoc, long value)`.
    pub fn new_single_value_numeric_of_type(
        del_gen: i64,
        field: impl Into<String>,
        dv_type: DocValuesType,
        max_doc: i32,
        value: i64,
    ) -> Self {
        let mut updates = Self::with_values(max_doc, del_gen, field, dv_type, Values::SingleValue);
        updates.single_value = Some(SingleValueNumericDocValuesFieldUpdates::new(max_doc, value));
        updates
    }

    /// Returns the single-value state when this instance is a
    /// [`SingleValueNumericDocValuesFieldUpdates`].
    pub fn as_single_value_numeric(&self) -> Option<&SingleValueNumericDocValuesFieldUpdates> {
        self.single_value.as_ref()
    }

    /// Returns `true` if `finish()` has been called.
    pub fn get_finished(&self) -> bool {
        self.finished
    }

    /// Returns `true` if this instance contains any updates.
    ///
    /// Equivalent to `DocValuesFieldUpdates.any()`, and to the
    /// `SingleValueNumericDocValuesFieldUpdates` override, which also answers
    /// `true` once a document was added to its bitset.
    pub fn any(&self) -> bool {
        self.size > 0
            || self
                .single_value
                .as_ref()
                .is_some_and(|single| single.has_at_least_one_value)
    }

    /// Returns the number of buffered updates.
    pub fn size(&self) -> usize {
        self.size
    }

    /// Adds a numeric update for `doc`.
    ///
    /// # Errors
    ///
    /// `IllegalState` when this buffer is already finished or already holds
    /// `Integer.MAX_VALUE` entries (`add_internal`).
    ///
    /// # Panics
    ///
    /// Panics if `doc >= max_doc` (Java's `assert doc < maxDoc`).
    pub fn add_long(&mut self, doc: i32, value: i64) -> Result<()> {
        // `SingleValueNumericDocValuesFieldUpdates.add(int, long)` neither
        // checks `finished` nor records an entry: it only sets the document's
        // bit.
        if let Some(single) = self.single_value.as_mut() {
            debug_assert!(doc < self.max_doc, "doc {doc} >= maxDoc {}", self.max_doc);
            single.add(doc, value);
            return Ok(());
        }
        // `BinaryDocValuesFieldUpdates.add(int, long)` throws
        // `UnsupportedOperationException` (`BinaryDocValuesFieldUpdates.java:84-86`).
        if !matches!(self.values, Values::Numeric { .. }) {
            return Err(LuceneError::unsupported_operation(String::new()));
        }
        // `NumericDocValuesFieldUpdates.add(int, long)`
        // (`NumericDocValuesFieldUpdates.java:106-109`).
        let idx = self.add_internal(doc, HAS_VALUE_MASK)? as i64;
        if let Values::Numeric { values, min_value } = &mut self.values {
            values.set(idx, value.wrapping_sub(*min_value));
        }
        Ok(())
    }

    /// Adds a binary update for `doc`.
    ///
    /// # Errors
    ///
    /// `IllegalState` when this buffer is already finished or already holds
    /// `Integer.MAX_VALUE` entries (`add_internal`).
    ///
    /// # Panics
    ///
    /// Panics if `doc >= max_doc` (Java's `assert doc < maxDoc`).
    pub fn add_binary(&mut self, doc: i32, value: &BytesRef) -> Result<()> {
        // `SingleValueNumericDocValuesFieldUpdates.add(int, BytesRef)` and
        // `NumericDocValuesFieldUpdates.add(int, BytesRef)` throw
        // `UnsupportedOperationException` (`NumericDocValuesFieldUpdates.java:96-98`).
        if self.single_value.is_some() || !matches!(self.values, Values::Binary { .. }) {
            return Err(LuceneError::unsupported_operation(String::new()));
        }
        // `BinaryDocValuesFieldUpdates.add(int, BytesRef)`
        // (`BinaryDocValuesFieldUpdates.java:94-99`).
        let index = self.add_internal(doc, HAS_VALUE_MASK)? as i64;
        if let Values::Binary {
            offsets,
            lengths,
            values,
        } = &mut self.values
        {
            offsets.set(index, values.length() as i64);
            lengths.set(index, value.length as i64);
            values.append_ref(value);
        }
        Ok(())
    }

    /// Records an update with a value for `doc` without writing the value,
    /// and returns its index.
    ///
    /// Equivalent to `DocValuesFieldUpdates.add(int)`
    /// (`DocValuesFieldUpdates.java:376-378`), `addInternal(doc,
    /// HAS_VALUE_MASK)`; package private in Java, `pub` for
    /// `TestDocValuesFieldUpdates`.
    ///
    /// # Errors
    ///
    /// As `add_internal`.
    pub fn add_doc(&mut self, doc: i32) -> Result<usize> {
        self.add_internal(doc, HAS_VALUE_MASK)
    }

    /// Resets (clears) the value for `doc`.
    ///
    /// Equivalent to `DocValuesFieldUpdates.reset(int)`.
    ///
    /// # Errors
    ///
    /// As `add_internal`.
    ///
    pub fn reset(&mut self, doc: i32) -> Result<()> {
        self.any_reset = true;
        // `SingleValueNumericDocValuesFieldUpdates.reset(int)` marks the
        // document in both bitsets instead of recording an entry; it asserts
        // nothing about `doc` (`NumericDocValuesFieldUpdates.java:184-192`).
        if let Some(single) = self.single_value.as_mut() {
            single.reset(doc, self.max_doc);
            return Ok(());
        }
        self.add_internal(doc, HAS_NO_VALUE_MASK).map(|_| ())
    }

    /// Returns whether this buffer removed any document's value, as opposed to
    /// only setting values.
    ///
    /// Equivalent to `DocValuesFieldUpdates.anyReset()`.
    pub fn any_reset(&self) -> bool {
        self.any_reset
    }

    /// Equivalent to `DocValuesFieldUpdates.addInternal(int, long)`
    /// (`DocValuesFieldUpdates.java:380-398`): the structures grow only when
    /// they are full, through `grow(size + 1)`.
    ///
    /// # Errors
    ///
    /// `IllegalState("already finished")` once [`finish`](Self::finish) ran,
    /// and `IllegalState("cannot support more than Integer.MAX_VALUE
    /// doc/value entries")` when the buffer already holds `Integer.MAX_VALUE`
    /// entries (`DocValuesFieldUpdates.java:381-390`).
    ///
    /// # Panics
    ///
    /// Panics if `doc >= max_doc` (Java's `assert doc < maxDoc`).
    fn add_internal(&mut self, doc: i32, has_value_mask: i64) -> Result<usize> {
        if self.finished {
            return Err(LuceneError::illegal_state("already finished".to_string()));
        }
        assert!(doc < self.max_doc, "doc {doc} >= maxDoc {}", self.max_doc);
        // Lucene's limit: the `Sorter` interface takes `int` indexes.
        if self.size == i32::MAX as usize {
            return Err(LuceneError::illegal_state(
                "cannot support more than Integer.MAX_VALUE doc/value entries".to_string(),
            ));
        }
        if self.docs.size() == self.size as i64 {
            self.grow(self.size + 1);
        }
        self.docs
            .set(self.size as i64, (i64::from(doc) << SHIFT) | has_value_mask);
        self.size += 1;
        Ok(self.size - 1)
    }

    /// Makes room for at least `size` entries.
    ///
    /// Equivalent to `DocValuesFieldUpdates.grow(int)` together with the
    /// `NumericDocValuesFieldUpdates.grow(int)` and
    /// `BinaryDocValuesFieldUpdates.grow(int)` overrides, which grow their own
    /// arrays after `super.grow(size)`: each array goes through
    /// `AbstractPagedMutable.grow(long)` on its own size.
    fn grow(&mut self, size: usize) {
        let size = size as i64;
        if let Some(new_size) = grown_size(self.docs.size(), size) {
            self.docs = resized(&self.docs, new_size);
        }
        match &mut self.values {
            Values::Numeric { values, .. } => {
                let current = match values {
                    NumericValues::Growable(v) => v.size(),
                    NumericValues::Fixed(v) => v.size(),
                };
                if let Some(new_size) = grown_size(current, size) {
                    values.resize(new_size);
                }
            }
            Values::Binary {
                offsets, lengths, ..
            } => {
                if let Some(new_size) = grown_size(offsets.size(), size) {
                    *offsets = resized(offsets, new_size);
                }
                if let Some(new_size) = grown_size(lengths.size(), size) {
                    *lengths = resized(lengths, new_size);
                }
            }
            Values::SingleValue => {}
        }
    }

    /// Exchanges the entries at `i` and `j`.
    ///
    /// Equivalent to `DocValuesFieldUpdates.swap(int, int)` together with the
    /// `NumericDocValuesFieldUpdates` and `BinaryDocValuesFieldUpdates`
    /// overrides, which swap their own value columns after `super.swap(i, j)`.
    fn swap(&mut self, i: usize, j: usize) {
        let (i, j) = (i as i64, j as i64);
        let tmp_doc = self.docs.get(j);
        self.docs.set(j, self.docs.get(i));
        self.docs.set(i, tmp_doc);
        match &mut self.values {
            Values::Numeric { values, .. } => {
                let tmp = values.get(j);
                values.set(j, values.get(i));
                values.set(i, tmp);
            }
            Values::Binary {
                offsets, lengths, ..
            } => {
                let tmp = offsets.get(j);
                offsets.set(j, offsets.get(i));
                offsets.set(i, tmp);
                let tmp = lengths.get(j);
                lengths.set(j, lengths.get(i));
                lengths.set(i, tmp);
            }
            Values::SingleValue => {}
        }
    }

    /// Freezes internal data structures and sorts updates by docID for
    /// efficient iteration.
    ///
    /// Equivalent to `DocValuesFieldUpdates.finish()`.
    ///
    /// # Errors
    ///
    /// Returns `IllegalState` if called twice.
    pub fn finish(&mut self) -> Result<()> {
        if self.finished {
            return Err(LuceneError::illegal_state("already finished"));
        }
        self.finished = true;
        // shrink wrap
        if (self.size as i64) < self.docs.size() {
            self.resize(self.size);
        }
        if self.size > 1 {
            self.sort();
        }
        Ok(())
    }

    /// Resizes the packed doc entries and their values to hold exactly `size`
    /// updates.
    ///
    /// Equivalent to `DocValuesFieldUpdates.resize(int)` together with the
    /// `NumericDocValuesFieldUpdates.resize(int)` and
    /// `BinaryDocValuesFieldUpdates.resize(int)` overrides, which resize their
    /// own arrays after `super.resize(size)`.
    fn resize(&mut self, size: usize) {
        let size = size as i64;
        self.docs = resized(&self.docs, size);
        match &mut self.values {
            Values::Numeric { values, .. } => values.resize(size),
            Values::Binary {
                offsets, lengths, ..
            } => {
                *offsets = resized(offsets, size);
                *lengths = resized(lengths, size);
            }
            Values::SingleValue => {}
        }
    }

    /// Checks that [`finish`](Self::finish) has already run.
    ///
    /// Equivalent to `DocValuesFieldUpdates.ensureFinished()`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`](crate::error::LuceneErrorKind::IllegalState) when the buffer is not finished.
    pub fn ensure_finished(&self) -> Result<()> {
        if !self.finished {
            return Err(LuceneError::illegal_state("call finish first".to_string()));
        }
        Ok(())
    }

    /// Stable sort by docID (ascending), preserving insertion order for ties
    /// so the last update to a given docID wins during iteration.
    fn sort(&mut self) {
        // Java sorts with an `IntroSorter` over an `ords` array that records each
        // entry's original position, so that ties on docID keep insertion order
        // and the last update to a docID wins; its `swap` moves the ords and the
        // entries together. This port computes the same permutation with a
        // stable sort and then applies it in place through
        // [`swap`](Self::swap), which is where Java's `swap` override does its
        // work.
        let mut ords: Vec<usize> = (0..self.size).collect();
        ords.sort_by_key(|&i| (self.docs.get(i as i64) as u64) >> SHIFT);

        // `ords[new] = old`; invert it into "the entry at `old` belongs at
        // `new`", which is the form the in-place swap loop consumes.
        let mut destination = vec![0usize; self.size];
        for (new_pos, &old_pos) in ords.iter().enumerate() {
            destination[old_pos] = new_pos;
        }
        for i in 0..self.size {
            while destination[i] != i {
                let j = destination[i];
                self.swap(i, j);
                destination.swap(i, j);
            }
        }
    }

    /// Returns an iterator over the updated documents and their values.
    ///
    /// Documents are returned in increasing docID order.  When the same docID
    /// was updated multiple times, only the last update is returned.
    ///
    /// Equivalent to `DocValuesFieldUpdates.iterator()`.
    pub fn iterator(&self) -> DocValuesFieldUpdatesIterator<'_> {
        DocValuesFieldUpdatesIterator::new(UpdatesHandle::Borrowed(self))
    }

    /// [`iterator`](Self::iterator) for a caller that outlives the borrow of
    /// the updates: the iterator shares them, as a Java iterator does.
    pub(crate) fn shared_iterator(self: &Arc<Self>) -> DocValuesFieldUpdatesIterator<'static> {
        DocValuesFieldUpdatesIterator::new(UpdatesHandle::Shared(Arc::clone(self)))
    }
}

impl Accountable for DocValuesFieldUpdates {
    /// Equivalent to `ramBytesUsed()` of the concrete subclass:
    /// `NumericDocValuesFieldUpdates.java:138-143`,
    /// `BinaryDocValuesFieldUpdates.java:135-143` and
    /// `NumericDocValuesFieldUpdates.java:205-209`, each adding its own arrays
    /// to the base class's `DocValuesFieldUpdates.java:421-428`.
    fn ram_bytes_used(&self) -> i64 {
        let base = self.docs.ram_bytes_used()
            + RamUsageEstimator::NUM_BYTES_OBJECT_HEADER
            + 2 * 4
            + 2
            + 8
            + RamUsageEstimator::NUM_BYTES_OBJECT_REF;
        match &self.values {
            Values::Numeric { values, .. } => {
                values.ram_bytes_used() + base + 8 + RamUsageEstimator::NUM_BYTES_OBJECT_REF
            }
            Values::Binary {
                offsets,
                lengths,
                values,
            } => {
                base + offsets.ram_bytes_used()
                    + lengths.ram_bytes_used()
                    + RamUsageEstimator::NUM_BYTES_OBJECT_HEADER
                    + 2 * 4
                    + 3 * RamUsageEstimator::NUM_BYTES_OBJECT_REF
                    + values.bytes().len() as i64
            }
            Values::SingleValue => {
                base + self
                    .single_value
                    .as_ref()
                    .map_or(0, SingleValueNumericDocValuesFieldUpdates::ram_bytes_used)
            }
        }
    }
}

/// The updates an iterator reads: Java's iterators hold a reference to them.
enum UpdatesHandle<'a> {
    Borrowed(&'a DocValuesFieldUpdates),
    Shared(Arc<DocValuesFieldUpdates>),
}

impl std::ops::Deref for UpdatesHandle<'_> {
    type Target = DocValuesFieldUpdates;

    fn deref(&self) -> &DocValuesFieldUpdates {
        match self {
            Self::Borrowed(updates) => updates,
            Self::Shared(updates) => updates,
        }
    }
}

/// An iterator over documents and their updated values.
///
/// Only documents with updates are returned, in increasing docID order.  When
/// the same docID appears multiple times, only the final update is yielded.
///
/// Equivalent to `DocValuesFieldUpdates.Iterator`. Over a
/// [`SingleValueNumericDocValuesFieldUpdates`] it is the anonymous iterator
/// over a `BitSetIterator(bitSet, maxDoc)` that class returns.
pub struct DocValuesFieldUpdatesIterator<'a> {
    updates: UpdatesHandle<'a>,
    idx: usize,
    doc: i32,
    has_value: bool,
    // Cached current value (set by next_doc).
    current_long: i64,
    current_binary: BytesRef,
    current_is_binary: bool,
}

impl<'a> DocValuesFieldUpdatesIterator<'a> {
    fn new(updates: UpdatesHandle<'a>) -> Self {
        // `SingleValueNumericDocValuesFieldUpdates.iterator()`, unlike the base
        // class, does not call `ensureFinished()`:
        // `IllegalStateException("call finish first")`.
        assert!(
            updates.single_value.is_some() || updates.finished,
            "java.lang.IllegalStateException: call finish first"
        );
        Self {
            updates,
            idx: 0,
            doc: -1,
            has_value: false,
            current_long: 0,
            current_binary: BytesRef::default(),
            current_is_binary: false,
        }
    }

    /// Returns the delGen of this packet.
    pub fn del_gen(&self) -> i64 {
        self.updates.del_gen
    }

    /// Returns `true` if the current document has a value (not a reset).
    pub fn has_value(&self) -> bool {
        self.has_value
    }

    /// Returns the long value for the current document.
    ///
    /// Java's iterators return the value last set whatever `hasValue()` says.
    ///
    /// # Panics
    ///
    /// `java.lang.UnsupportedOperationException` on a binary iterator
    /// (`BinaryDocValuesFieldUpdates.java:68-70`).
    pub fn long_value(&self) -> i64 {
        if let Some(single) = self.updates.single_value.as_ref() {
            return single.value;
        }
        assert!(
            !self.current_is_binary,
            "java.lang.UnsupportedOperationException"
        );
        self.current_long
    }

    /// Returns the binary value for the current document.
    ///
    /// Java's iterators return the value last set whatever `hasValue()` says.
    ///
    /// # Panics
    ///
    /// `java.lang.UnsupportedOperationException` on a numeric iterator
    /// (`NumericDocValuesFieldUpdates.java:231-234`).
    pub fn binary_value(&self) -> BytesRef {
        assert!(
            self.current_is_binary,
            "java.lang.UnsupportedOperationException"
        );
        self.current_binary.clone()
    }
}

impl<'a> DocIdSetIterator for DocValuesFieldUpdatesIterator<'a> {
    fn doc_id(&self) -> i32 {
        self.doc
    }

    fn next_doc(&mut self) -> Result<i32> {
        let updates: &DocValuesFieldUpdates = &self.updates;
        if let Some(single) = updates.single_value.as_ref() {
            // `BitSetIterator.nextDoc()`, which is `advance(doc + 1)`.
            let target = self.doc + 1;
            self.doc = if target >= updates.max_doc {
                NO_MORE_DOCS
            } else {
                BitSet::next_set_bit(&single.bit_set, target)
            };
            // The anonymous iterator's `hasValue()`.
            self.has_value = self.doc != NO_MORE_DOCS
                && single
                    .has_no_value
                    .as_ref()
                    .is_none_or(|has_no_value| !has_no_value.get(self.doc as usize));
            return Ok(self.doc);
        }
        if self.idx >= updates.size {
            self.doc = NO_MORE_DOCS;
            return Ok(NO_MORE_DOCS);
        }
        let (docs, values) = (&updates.docs, &updates.values);
        // `DocValuesFieldUpdates.AbstractIterator.nextDoc()`
        // (`DocValuesFieldUpdates.java:446-470`).
        let mut long_doc = docs.get(self.idx as i64);
        self.idx += 1;
        // Scan forward to the last update for this doc.
        while self.idx < updates.size {
            let next = docs.get(self.idx as i64);
            if ((long_doc as u64) >> SHIFT) != ((next as u64) >> SHIFT) {
                break;
            }
            long_doc = next;
            self.idx += 1;
        }
        self.has_value = (long_doc & HAS_VALUE_MASK) > 0;
        if self.has_value {
            // `set(idx - 1)` of the subclass's iterator.
            let value_idx = (self.idx - 1) as i64;
            match values {
                Values::Numeric { values, min_value } => {
                    self.current_long = values.get(value_idx).wrapping_add(*min_value);
                    self.current_is_binary = false;
                }
                Values::Binary {
                    offsets,
                    lengths,
                    values,
                } => {
                    let offset = offsets.get(value_idx) as usize;
                    let length = lengths.get(value_idx) as usize;
                    self.current_binary =
                        BytesRef::new(values.bytes()[offset..offset + length].to_vec());
                    self.current_is_binary = true;
                }
                Values::SingleValue => {}
            }
        }
        self.doc = ((long_doc as u64) >> SHIFT) as i32;
        Ok(self.doc)
    }

    fn advance(&mut self, _target: i32) -> Result<i32> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    /// The final `Iterator.cost()` throws `UnsupportedOperationException`.
    ///
    /// # Panics
    ///
    /// Always: `cost` returns no `Result`, so the unchecked exception is raised
    /// as a panic payload.
    fn cost(&self) -> i64 {
        std::panic::panic_any(LuceneError::unsupported_operation(String::new()))
    }
}

/// Merge-sorts multiple iterators, one per delGen, favoring the largest delGen
/// that has updates for a given docID.
///
/// Equivalent to `DocValuesFieldUpdates.mergedIterator(Iterator[])`.
pub fn merged_iterator(subs: Vec<DocValuesFieldUpdatesIterator<'_>>) -> MergedIterator<'_> {
    if subs.is_empty() {
        return MergedIterator::empty();
    }
    if subs.len() == 1 {
        return MergedIterator::single(subs.into_iter().next().expect("subs non-empty"));
    }
    MergedIterator::merge(subs)
}

/// A merged iterator over multiple `DocValuesFieldUpdatesIterator`s.
///
/// Equivalent to the anonymous `Iterator` created by
/// `DocValuesFieldUpdates.mergedIterator`.
pub struct MergedIterator<'a> {
    // Each sub-iterator with its current docID.
    subs: Vec<MergedSub<'a>>,
    doc: i32,
    // Index into `subs` for the current top.
    top_idx: usize,
    /// Whether this is the anonymous merged view Java builds over several
    /// subs, whose `delGen()` throws; over one sub Java returns that sub
    /// itself, whose `delGen()` answers (`DocValuesFieldUpdates.java:158-160`).
    merged: bool,
}

struct MergedSub<'a> {
    it: DocValuesFieldUpdatesIterator<'a>,
    doc: i32,
}

impl<'a> MergedIterator<'a> {
    fn empty() -> Self {
        Self {
            subs: Vec::new(),
            doc: NO_MORE_DOCS,
            top_idx: 0,
            merged: false,
        }
    }

    /// Java returns the only sub itself, which this view forwards to.
    fn single(it: DocValuesFieldUpdatesIterator<'a>) -> Self {
        Self {
            subs: vec![MergedSub { it, doc: -1 }],
            doc: -1,
            top_idx: 0,
            merged: false,
        }
    }

    fn merge(subs: Vec<DocValuesFieldUpdatesIterator<'a>>) -> Self {
        let mut merged_subs: Vec<MergedSub<'a>> = Vec::with_capacity(subs.len());
        for mut s in subs.into_iter() {
            // Pre-advance each sub.
            let doc = s.next_doc().unwrap_or(NO_MORE_DOCS);
            if doc != NO_MORE_DOCS {
                merged_subs.push(MergedSub { it: s, doc });
            }
        }
        Self {
            subs: merged_subs,
            doc: -1,
            top_idx: 0,
            merged: true,
        }
    }

    /// Returns the delGen of the iterator when it stands for a single sub.
    ///
    /// Equivalent to `Iterator.delGen()` on what
    /// `DocValuesFieldUpdates.mergedIterator(Iterator[])` returns: over one sub
    /// Java hands back that sub, whose generation answers; over several it
    /// builds a merged view whose `delGen()` throws
    /// `UnsupportedOperationException` (`DocValuesFieldUpdates.java:231-234`),
    /// because the merged documents come from several generations. Over no
    /// live sub Java returns `null`, on which nothing can be asked; this port
    /// answers the same error.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::UnsupportedOperation`](crate::error::LuceneErrorKind::UnsupportedOperation) for the merged view.
    pub fn del_gen(&self) -> Result<i64> {
        match self.subs.first() {
            Some(sub) if !self.merged => Ok(sub.it.del_gen()),
            _ => Err(LuceneError::unsupported_operation(String::new())),
        }
    }

    /// Returns `true` if the current document has a value.
    pub fn has_value(&self) -> bool {
        self.top().has_value()
    }

    /// `queue.top()`, which `longValue()`, `binaryValue()` and `hasValue()`
    /// dereference (`DocValuesFieldUpdates.java:221-240`).
    ///
    /// # Panics
    ///
    /// With Java's `NullPointerException` when every sub is exhausted.
    fn top(&self) -> &DocValuesFieldUpdatesIterator<'a> {
        match self.subs.get(self.top_idx) {
            Some(sub) => &sub.it,
            None => std::panic::panic_any(LuceneError::null_pointer()),
        }
    }

    /// Returns the long value of the current top sub-iterator.
    pub fn long_value(&self) -> i64 {
        self.top().long_value()
    }

    /// Returns the binary value of the current top sub-iterator.
    pub fn binary_value(&self) -> BytesRef {
        self.top().binary_value()
    }
}

impl<'a> DocIdSetIterator for MergedIterator<'a> {
    fn doc_id(&self) -> i32 {
        self.doc
    }

    fn next_doc(&mut self) -> Result<i32> {
        if !self.merged {
            self.doc = match self.subs.first_mut() {
                Some(sub) => sub.it.next_doc()?,
                None => NO_MORE_DOCS,
            };
            return Ok(self.doc);
        }
        loop {
            if self.subs.is_empty() {
                self.doc = NO_MORE_DOCS;
                return Ok(NO_MORE_DOCS);
            }
            // Find the minimum docID, breaking ties by largest delGen.
            let mut min_idx = 0;
            let mut min_doc = self.subs[0].doc;
            for i in 1..self.subs.len() {
                // delGens are unique across our subs
                // (`assert cmp != 0`, `DocValuesFieldUpdates.java:173`):
                debug_assert!(
                    self.subs[i].doc != min_doc
                        || self.subs[i].it.del_gen() != self.subs[min_idx].it.del_gen()
                );
                if self.subs[i].doc < min_doc
                    || (self.subs[i].doc == min_doc
                        && self.subs[i].it.del_gen() > self.subs[min_idx].it.del_gen())
                {
                    min_idx = i;
                    min_doc = self.subs[i].doc;
                }
            }
            if min_doc == NO_MORE_DOCS {
                self.doc = NO_MORE_DOCS;
                return Ok(NO_MORE_DOCS);
            }
            if min_doc != self.doc {
                debug_assert!(min_doc > self.doc, "doc={} newDoc={min_doc}", self.doc);
                self.doc = min_doc;
                self.top_idx = min_idx;
                // Advance all NON-TOP subs at this docID past it, so the top
                // sub remains positioned at the current doc for value reads.
                let current = self.doc;
                let mut i = 0;
                while i < self.subs.len() {
                    if i != min_idx && self.subs[i].doc == current {
                        let next = self.subs[i].it.next_doc().unwrap_or(NO_MORE_DOCS);
                        self.subs[i].doc = next;
                        if next == NO_MORE_DOCS {
                            // `remove`, not `swap_remove`: the subs after `i`
                            // shift down by one, which is what keeps `min_idx`
                            // naming the top sub. `swap_remove` would move the
                            // last sub into `i` and leave `min_idx` pointing at
                            // the wrong one, so the value read for this
                            // document would come from a lower generation.
                            self.subs.remove(i);
                            if min_idx > i {
                                min_idx -= 1;
                            }
                            continue;
                        }
                    }
                    i += 1;
                }
                self.top_idx = min_idx;
                return Ok(self.doc);
            }
            // min_doc == self.doc: advance the top sub past the current doc.
            let next = self.subs[min_idx].it.next_doc().unwrap_or(NO_MORE_DOCS);
            self.subs[min_idx].doc = next;
            if next == NO_MORE_DOCS {
                self.subs.swap_remove(min_idx);
            }
        }
    }

    fn advance(&mut self, _target: i32) -> Result<i32> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    /// The final `Iterator.cost()` throws `UnsupportedOperationException`.
    ///
    /// # Panics
    ///
    /// Always: `cost` returns no `Result`, so the unchecked exception is raised
    /// as a panic payload.
    fn cost(&self) -> i64 {
        std::panic::panic_any(LuceneError::unsupported_operation(String::new()))
    }
}

/// The abstract members of `DocValuesFieldUpdates.Iterator` that read the
/// current update, which both [`DocValuesFieldUpdatesIterator`] and the
/// [`MergedIterator`] answer, as Java's single abstract class does for every
/// iterator it hands out.
pub trait FieldUpdatesIterator: DocValuesIterator {
    /// Equivalent to `Iterator.longValue()`.
    fn long_value(&self) -> i64;
    /// Equivalent to `Iterator.binaryValue()`.
    fn binary_value(&self) -> BytesRef;
    /// Equivalent to `Iterator.delGen()`.
    ///
    /// # Errors
    ///
    /// The `UnsupportedOperationException` of the merged view.
    fn del_gen(&self) -> Result<i64>;
    /// Equivalent to `Iterator.hasValue()`.
    fn has_value(&self) -> bool;
}

impl DocValuesIterator for DocValuesFieldUpdatesIterator<'_> {
    /// Equivalent to the final `DocValuesFieldUpdates.Iterator.advanceExact(int)`:
    /// `throw new UnsupportedOperationException()`.
    fn advance_exact(&mut self, _target: i32) -> Result<bool> {
        Err(LuceneError::unsupported_operation(String::new()))
    }
}

impl FieldUpdatesIterator for DocValuesFieldUpdatesIterator<'_> {
    fn long_value(&self) -> i64 {
        DocValuesFieldUpdatesIterator::long_value(self)
    }
    fn binary_value(&self) -> BytesRef {
        DocValuesFieldUpdatesIterator::binary_value(self)
    }
    fn del_gen(&self) -> Result<i64> {
        Ok(DocValuesFieldUpdatesIterator::del_gen(self))
    }
    fn has_value(&self) -> bool {
        DocValuesFieldUpdatesIterator::has_value(self)
    }
}

impl DocValuesIterator for MergedIterator<'_> {
    /// Equivalent to the final `DocValuesFieldUpdates.Iterator.advanceExact(int)`
    /// the merged view inherits: `throw new UnsupportedOperationException()`.
    fn advance_exact(&mut self, _target: i32) -> Result<bool> {
        Err(LuceneError::unsupported_operation(String::new()))
    }
}

impl FieldUpdatesIterator for MergedIterator<'_> {
    fn long_value(&self) -> i64 {
        MergedIterator::long_value(self)
    }
    fn binary_value(&self) -> BytesRef {
        MergedIterator::binary_value(self)
    }
    fn del_gen(&self) -> Result<i64> {
        MergedIterator::del_gen(self)
    }
    fn has_value(&self) -> bool {
        MergedIterator::has_value(self)
    }
}

/// Wraps the given iterator as a [`BinaryDocValues`].
///
/// Equivalent to `DocValuesFieldUpdates.Iterator.asBinaryDocValues(Iterator)`.
pub fn as_binary_doc_values<I: FieldUpdatesIterator>(iterator: I) -> IteratorBinaryDocValues<I> {
    IteratorBinaryDocValues { iterator }
}

/// Wraps the given iterator as a [`NumericDocValues`].
///
/// Equivalent to `DocValuesFieldUpdates.Iterator.asNumericDocValues(Iterator)`.
pub fn as_numeric_doc_values<I: FieldUpdatesIterator>(iterator: I) -> IteratorNumericDocValues<I> {
    IteratorNumericDocValues { iterator }
}

/// The anonymous `BinaryDocValues` of [`as_binary_doc_values`]: every
/// member forwards to the iterator.
#[derive(Debug)]
pub struct IteratorBinaryDocValues<I> {
    iterator: I,
}

impl<I: FieldUpdatesIterator> DocIdSetIterator for IteratorBinaryDocValues<I> {
    /// The anonymous class declares no `toString()`, so
    /// `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.index.DocValuesFieldUpdates$Iterator$1",
        )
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
}

impl<I: FieldUpdatesIterator> DocValuesIterator for IteratorBinaryDocValues<I> {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.iterator.advance_exact(target)
    }
}

impl<I: FieldUpdatesIterator> BinaryDocValues for IteratorBinaryDocValues<I> {
    fn binary_value(&self) -> Result<BytesRef> {
        Ok(self.iterator.binary_value())
    }
}

/// The anonymous `NumericDocValues` of [`as_numeric_doc_values`]: it
/// forwards to the iterator, except `advanceExact`, which throws itself.
#[derive(Debug)]
pub struct IteratorNumericDocValues<I> {
    iterator: I,
}

impl<I: FieldUpdatesIterator> DocIdSetIterator for IteratorNumericDocValues<I> {
    /// The anonymous class declares no `toString()`, so
    /// `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.index.DocValuesFieldUpdates$Iterator$2",
        )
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
}

impl<I: FieldUpdatesIterator> DocValuesIterator for IteratorNumericDocValues<I> {
    /// `throw new UnsupportedOperationException()`.
    fn advance_exact(&mut self, _target: i32) -> Result<bool> {
        Err(LuceneError::unsupported_operation(String::new()))
    }
}

impl<I: FieldUpdatesIterator> NumericDocValues for IteratorNumericDocValues<I> {
    fn long_value(&self) -> Result<i64> {
        Ok(self.iterator.long_value())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::LuceneErrorKind;

    #[test]
    fn numeric_updates_finish_and_iterate() {
        let mut updates = DocValuesFieldUpdates::new(100, 5, "count", DocValuesType::NUMERIC);
        updates.add_long(3, 30).unwrap();
        updates.add_long(1, 10).unwrap();
        updates.add_long(3, 31).unwrap(); // overwrite doc 3
        updates.finish().unwrap();

        let mut it = updates.iterator();
        assert_eq!(it.next_doc().unwrap(), 1);
        assert!(it.has_value());
        assert_eq!(it.long_value(), 10);

        assert_eq!(it.next_doc().unwrap(), 3);
        assert!(it.has_value());
        assert_eq!(it.long_value(), 31); // last update wins

        assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);
    }

    #[test]
    fn binary_updates_finish_and_iterate() {
        let mut updates = DocValuesFieldUpdates::new(100, 2, "label", DocValuesType::BINARY);
        updates
            .add_binary(0, &BytesRef::new(b"hello".to_vec()))
            .unwrap();
        updates
            .add_binary(2, &BytesRef::new(b"world".to_vec()))
            .unwrap();
        updates.finish().unwrap();

        let mut it = updates.iterator();
        assert_eq!(it.next_doc().unwrap(), 0);
        assert_eq!(it.binary_value().slice(), b"hello");
        assert_eq!(it.next_doc().unwrap(), 2);
        assert_eq!(it.binary_value().slice(), b"world");
        assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);
    }

    #[test]
    fn reset_clears_value() {
        let mut updates = DocValuesFieldUpdates::new(100, 1, "count", DocValuesType::NUMERIC);
        updates.add_long(5, 50).unwrap();
        updates.reset(5).unwrap(); // reset after add — last wins
        updates.finish().unwrap();

        let mut it = updates.iterator();
        assert_eq!(it.next_doc().unwrap(), 5);
        assert!(!it.has_value());
        assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);
    }

    #[test]
    fn finish_twice_errors() {
        let mut updates = DocValuesFieldUpdates::new(100, 1, "f", DocValuesType::NUMERIC);
        updates.add_long(0, 1).unwrap();
        updates.finish().unwrap();
        assert!(updates.finish().is_err());
    }

    #[test]
    fn any_and_size() {
        let mut updates = DocValuesFieldUpdates::new(100, 1, "f", DocValuesType::NUMERIC);
        assert!(!updates.any());
        assert_eq!(updates.size(), 0);
        updates.add_long(0, 1).unwrap();
        updates.add_long(1, 2).unwrap();
        assert!(updates.any());
        assert_eq!(updates.size(), 2);
    }

    #[test]
    fn merged_iterator_favors_largest_del_gen() {
        let mut u1 = DocValuesFieldUpdates::new(100, 1, "f", DocValuesType::NUMERIC);
        u1.add_long(0, 100).unwrap();
        u1.add_long(2, 200).unwrap();
        u1.finish().unwrap();

        let mut u2 = DocValuesFieldUpdates::new(100, 5, "f", DocValuesType::NUMERIC);
        u2.add_long(0, 999).unwrap(); // larger delGen, should win for doc 0
        u2.add_long(1, 111).unwrap();
        u2.finish().unwrap();

        let i1 = u1.iterator();
        let i2 = u2.iterator();
        let mut merged = merged_iterator(vec![i1, i2]);

        assert_eq!(merged.next_doc().unwrap(), 0);
        assert!(merged.has_value());
        assert_eq!(merged.long_value(), 999); // delGen 5 wins

        assert_eq!(merged.next_doc().unwrap(), 1);
        assert_eq!(merged.long_value(), 111);

        assert_eq!(merged.next_doc().unwrap(), 2);
        assert_eq!(merged.long_value(), 200);

        assert_eq!(merged.next_doc().unwrap(), NO_MORE_DOCS);
    }

    /// Five generations, in no particular order, update the same two
    /// documents; the subs run out together on the last one. The highest
    /// generation must win for both, as Java's priority queue picks it
    /// (`DocValuesFieldUpdates.java:162-178`), however the exhausted subs are
    /// removed.
    #[test]
    fn merged_iterator_keeps_the_highest_generation_when_subs_run_out_together() {
        let gens = [6i64, 4, 7, 3, 5];
        let updates: Vec<DocValuesFieldUpdates> = gens
            .iter()
            .map(|&gen| {
                let mut u = DocValuesFieldUpdates::new(2, gen, "f", DocValuesType::NUMERIC);
                u.add_long(0, gen * 10).unwrap();
                u.add_long(1, gen * 10 + 1).unwrap();
                u.finish().unwrap();
                u
            })
            .collect();
        let mut merged = merged_iterator(updates.iter().map(|u| u.iterator()).collect());
        assert_eq!(merged.next_doc().unwrap(), 0);
        // Generation 7 wrote `gen * 10`.
        assert_eq!(merged.long_value(), 70);
        // The merged view's `delGen()` throws in Java, positioned or not
        // (`DocValuesFieldUpdates.java:231-234`).
        assert!(
            matches!(merged.del_gen(), Err(ref __lerr) if matches!(&__lerr.kind, LuceneErrorKind::UnsupportedOperation { .. }))
        );
        assert_eq!(merged.next_doc().unwrap(), 1);
        assert_eq!(merged.long_value(), 71);
        assert_eq!(merged.next_doc().unwrap(), NO_MORE_DOCS);
        // The merged view's `delGen()` throws in Java
        // (`DocValuesFieldUpdates.java:231-234`).
        assert!(
            matches!(merged.del_gen(), Err(ref __lerr) if matches!(&__lerr.kind, LuceneErrorKind::UnsupportedOperation { .. }))
        );
    }

    #[test]
    fn merged_iterator_single_sub() {
        let mut u = DocValuesFieldUpdates::new(100, 1, "f", DocValuesType::NUMERIC);
        u.add_long(3, 30).unwrap();
        u.add_long(7, 70).unwrap();
        u.finish().unwrap();

        let mut merged = merged_iterator(vec![u.iterator()]);
        // One sub: Java returns the sub itself, whose generation answers.
        assert_eq!(merged.del_gen().unwrap(), 1);
        assert_eq!(merged.next_doc().unwrap(), 3);
        assert_eq!(merged.long_value(), 30);
        assert_eq!(merged.next_doc().unwrap(), 7);
        assert_eq!(merged.long_value(), 70);
        assert_eq!(merged.next_doc().unwrap(), NO_MORE_DOCS);
    }

    /// `grow` follows `AbstractPagedMutable.grow(long)`
    /// (`AbstractPagedMutable.java:142-156`) on every array: one that is
    /// already long enough is left alone, and otherwise it becomes
    /// `size + max(size >> 3, 3)` entries. The arrays start with one entry
    /// (`DocValuesFieldUpdates.java:265`, `NumericDocValuesFieldUpdates.java:76`).
    #[test]
    fn grow_follows_lucenes_paged_mutable_growth() {
        let mut updates = DocValuesFieldUpdates::new(1_000, -1, "f", DocValuesType::NUMERIC);
        assert_eq!(updates.docs.size(), 1);

        updates.grow(1);
        assert_eq!(updates.docs.size(), 1, "already long enough");

        updates.grow(2);
        assert_eq!(updates.docs.size(), 5, "2 + max(0, 3)");
        let Values::Numeric { values, .. } = &updates.values else {
            panic!("a numeric buffer");
        };
        let NumericValues::Growable(values) = values else {
            panic!("a growable writer");
        };
        assert_eq!(values.size(), updates.docs.size());

        updates.grow(5);
        assert_eq!(updates.docs.size(), 5, "already long enough");

        updates.grow(6);
        assert_eq!(updates.docs.size(), 9, "6 + max(0, 3)");

        updates.grow(64);
        assert_eq!(updates.docs.size(), 72, "64 + max(8, 3)");
    }

    /// `swap` exchanges the doc entry and its value together, which is what
    /// Java's base `swap` plus the numeric and binary overrides do between them.
    #[test]
    fn swap_moves_the_doc_entry_and_its_value_together() {
        let mut updates = DocValuesFieldUpdates::new(10, -1, "f", DocValuesType::NUMERIC);
        updates.add_long(1, 100).unwrap();
        updates.add_long(2, 200).unwrap();
        updates.swap(0, 1);
        assert_eq!(updates.docs.get(0) >> SHIFT, 2);
        assert_eq!(updates.docs.get(1) >> SHIFT, 1);
        let Values::Numeric { values, .. } = &updates.values else {
            panic!("a numeric buffer");
        };
        assert_eq!(values.get(0), 200);
        assert_eq!(values.get(1), 100);
    }

    /// The in-place sort must still be stable: with several updates to the same
    /// docID the *last* one has to win, which is what `finish` promises and what
    /// the iterator relies on.
    #[test]
    fn sorting_in_place_keeps_the_last_update_to_a_doc() {
        let mut updates = DocValuesFieldUpdates::new(10, -1, "f", DocValuesType::NUMERIC);
        for (doc, value) in [(5, 1), (1, 2), (5, 3), (3, 4), (1, 5), (5, 6)] {
            updates.add_long(doc, value).unwrap();
        }
        updates.finish().unwrap();
        let mut it = updates.iterator();
        let mut seen = Vec::new();
        loop {
            let doc = it.next_doc().unwrap();
            if doc == crate::search::NO_MORE_DOCS {
                break;
            }
            seen.push((doc, it.long_value()));
        }
        assert_eq!(seen, vec![(1, 5), (3, 4), (5, 6)]);
    }

    #[test]
    fn ram_bytes_used_is_positive() {
        let mut u = DocValuesFieldUpdates::new(100, 1, "f", DocValuesType::NUMERIC);
        u.add_long(0, 1).unwrap();
        u.finish().unwrap();
        assert!(u.ram_bytes_used() > 0);
    }
}

#[cfg(test)]
mod census_gap_tests {
    use super::*;
    use crate::error::LuceneErrorKind;

    /// G-110: a buffer already holding `Integer.MAX_VALUE` entries refuses
    /// another with `IllegalStateException("cannot support more than
    /// Integer.MAX_VALUE doc/value entries")` (`DocValuesFieldUpdates.java:386-389`),
    /// an error rather than a panic. The count is set directly: the entries
    /// themselves would take gigabytes.
    #[test]
    fn gap_g110_more_than_integer_max_value_entries_is_illegal_state() {
        let mut updates = DocValuesFieldUpdates::new(10, 1, "f", DocValuesType::NUMERIC);
        updates.size = i32::MAX as usize;
        let error = updates.add_long(0, 1).unwrap_err();
        assert!(
            matches!(
                &error.kind,
                LuceneErrorKind::IllegalState { message, .. }
                    if message == "cannot support more than Integer.MAX_VALUE doc/value entries"
            ),
            "{error:?}"
        );
    }
}

#[cfg(test)]
mod iterator_doc_values_tests {
    use super::*;
    use crate::error::LuceneErrorKind;

    fn is_unsupported(result: Result<bool>) -> bool {
        matches!(result, Err(ref __lerr) if matches!(&__lerr.kind, LuceneErrorKind::UnsupportedOperation { .. }))
    }

    /// #594: `DocValuesFieldUpdates.Iterator.advanceExact(int)` is final and
    /// throws `UnsupportedOperationException`, for one buffer's iterator and
    /// for the merged view.
    #[test]
    fn iterator_advance_exact_is_unsupported() {
        let mut updates = DocValuesFieldUpdates::new(10, 1, "n", DocValuesType::NUMERIC);
        updates.add_long(2, 20).unwrap();
        updates.finish().unwrap();
        assert!(is_unsupported(DocValuesIterator::advance_exact(
            &mut updates.iterator(),
            2
        )));
        let mut merged = merged_iterator(vec![updates.iterator()]);
        assert!(is_unsupported(DocValuesIterator::advance_exact(
            &mut merged,
            2
        )));
    }

    /// The exception `f` throws, raised as a panic payload.
    fn thrown<T>(f: impl FnOnce() -> T) -> LuceneError {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
            Ok(_) => panic!("Java throws here"),
            Err(payload) => *payload
                .downcast::<LuceneError>()
                .expect("an exception payload"),
        }
    }

    /// `DocValuesFieldUpdates.Iterator.cost()` is final and throws
    /// `UnsupportedOperationException` (`DocValuesFieldUpdates.java:60-62`),
    /// for one buffer's iterator, for the sub `mergedIterator` hands back
    /// alone, and for the merged view of several.
    #[test]
    fn iterator_cost_is_unsupported() {
        let buffer = |del_gen| {
            let mut updates = DocValuesFieldUpdates::new(10, del_gen, "n", DocValuesType::NUMERIC);
            updates.add_long(2, 20).unwrap();
            updates.finish().unwrap();
            updates
        };
        let (first, second) = (buffer(1), buffer(2));
        for error in [
            thrown(|| first.iterator().cost()),
            thrown(|| merged_iterator(vec![first.iterator()]).cost()),
            thrown(|| merged_iterator(vec![first.iterator(), second.iterator()]).cost()),
        ] {
            assert!(
                matches!(&error.kind, LuceneErrorKind::UnsupportedOperation { .. }),
                "{error:?}"
            );
        }
    }

    /// The merged view reads `queue.top()` in every value getter; an exhausted
    /// queue has none, so `hasValue()` throws `NullPointerException` as
    /// `longValue()` does (`DocValuesFieldUpdates.java:221-240`).
    #[test]
    fn exhausted_merged_iterator_has_no_top_to_ask() {
        let buffer = |del_gen| {
            let mut updates = DocValuesFieldUpdates::new(10, del_gen, "n", DocValuesType::NUMERIC);
            updates.add_long(2, 20 + del_gen).unwrap();
            updates.finish().unwrap();
            updates
        };
        let (first, second) = (buffer(1), buffer(2));
        let mut merged = merged_iterator(vec![first.iterator(), second.iterator()]);
        assert_eq!(merged.next_doc().unwrap(), 2);
        assert!(merged.has_value());
        assert_eq!(merged.long_value(), 22);
        assert_eq!(merged.next_doc().unwrap(), NO_MORE_DOCS);
        for error in [
            thrown(|| merged.has_value()),
            thrown(|| merged.long_value() != 0),
        ] {
            assert!(
                matches!(&error.kind, LuceneErrorKind::Unchecked { class, .. }
                    if *class == "java.lang.NullPointerException"),
                "{error:?}"
            );
        }
    }

    /// #594: `Iterator.asNumericDocValues(it)` forwards `nextDoc`/`docID`/
    /// `longValue` and throws `UnsupportedOperationException` from its own
    /// `advanceExact`; `Iterator.asBinaryDocValues(it)` forwards everything,
    /// so its `advanceExact` reaches the iterator's, which throws too.
    #[test]
    fn as_numeric_and_as_binary_doc_values_forward_to_the_iterator() {
        let mut updates = DocValuesFieldUpdates::new(10, 1, "n", DocValuesType::NUMERIC);
        updates.add_long(4, 40).unwrap();
        updates.add_long(1, 10).unwrap();
        updates.finish().unwrap();
        let mut numeric = as_numeric_doc_values(updates.iterator());
        assert_eq!(numeric.next_doc().unwrap(), 1);
        assert_eq!(numeric.doc_id(), 1);
        assert_eq!(numeric.long_value().unwrap(), 10);
        // `Iterator.advance(int)` is final and throws
        // (`DocValuesFieldUpdates.java:55-57`); the wrapper forwards it.
        assert!(
            matches!(numeric.advance(3), Err(ref __lerr) if matches!(&__lerr.kind, LuceneErrorKind::UnsupportedOperation { .. }))
        );
        assert_eq!(numeric.next_doc().unwrap(), 4);
        assert_eq!(numeric.long_value().unwrap(), 40);
        assert!(is_unsupported(numeric.advance_exact(4)));
        assert_eq!(numeric.next_doc().unwrap(), NO_MORE_DOCS);

        let mut updates = DocValuesFieldUpdates::new(10, 1, "b", DocValuesType::BINARY);
        updates
            .add_binary(3, &BytesRef::new(b"three".to_vec()))
            .unwrap();
        updates.finish().unwrap();
        let mut binary = as_binary_doc_values(merged_iterator(vec![updates.iterator()]));
        assert_eq!(binary.next_doc().unwrap(), 3);
        assert_eq!(binary.binary_value().unwrap().slice(), b"three");
        assert!(is_unsupported(binary.advance_exact(3)));
        assert_eq!(binary.next_doc().unwrap(), NO_MORE_DOCS);
    }
}
