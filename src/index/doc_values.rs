//! Doc-values value accessors ported from `org.apache.lucene.index`.
//!
//! Equivalent to `org.apache.lucene.index.NumericDocValues`, `BinaryDocValues`,
//! `SortedDocValues`, `SortedNumericDocValues`, `SortedSetDocValues`,
//! `DocValuesSkipper`, the `DocValues` utility helper, the filter adapters,
//! `EmptyDocValuesProducer`, the singleton wrappers, `OrdinalMap`, and the
//! `SortedDocValuesTermsEnum` / `SortedSetDocValuesTermsEnum` term iterators.
//!
//! The doc-value iterators extend [`DocIdSetIterator`] and add an
//! `advance_exact` positioning method. Value accessors follow the Java
//! contract: they must only be called after the iterator has been positioned
//! on a document that has a value.

#![deny(unsafe_code)]

use std::cmp::Ordering;

use crate::codecs::doc_values::DocValuesProducer;
use crate::codecs::stub::FieldInfo;
use crate::error::{LuceneError, Result};
use std::fmt::Debug;

use crate::index::automaton_terms_enum::AutomatonTermsEnum;
use crate::index::index_reader::{CacheKey, IndexReader};
use crate::index::leaf_reader::LeafReader;
use crate::index::postings_enum::{ImpactsEnum, PostingsEnum};
use crate::index::reader_context::LeafReaderContext;
use crate::index::terms::{
    EmptyTermsEnum, OrdTermState, SeekStatus, SingleTermsEnum, TermState, TermsEnum,
};
use crate::index::terms_enum_index::{TermsEnumIndex, TermsEnumIndexState};
use crate::index::DocValuesType;
use crate::search::{DocIdSetIterator, NO_MORE_DOCS};
use crate::util::attribute::AttributeSource;
use crate::util::automaton::{AutomatonType, CompiledAutomaton};
use crate::util::extra::{
    IdentityLongValues, LongValues, PriorityQueue, PriorityQueueComparator, ZeroesLongValues,
};
use crate::util::packed::{PackedInts, PackedLongValues, PackedLongValuesBuilderOps};
use crate::util::{Accountable, BytesRef, BytesRefBuilder, FixedBitSet, RamUsageEstimator};

// -----------------------------------------------------------------------------
// Doc-values iterator base trait
// -----------------------------------------------------------------------------

/// Base trait for all doc-value iterators.
///
/// Equivalent to `org.apache.lucene.index.DocValuesIterator`.
///
/// Extends [`DocIdSetIterator`] with `advance_exact`, which positions the
/// iterator exactly on `target` and reports whether that document has a value
/// for the field.
pub trait DocValuesIterator: DocIdSetIterator {
    /// Advance the iterator to exactly `target` and return `true` if `target`
    /// has a value.
    ///
    /// `target` must be greater than or equal to the current doc ID and must
    /// be a valid doc ID (`>= 0`). After this method returns, [`doc_id`](DocIdSetIterator::doc_id)
    /// returns `target`.
    fn advance_exact(&mut self, target: i32) -> Result<bool>;
}

// -----------------------------------------------------------------------------
// Numeric doc values
// -----------------------------------------------------------------------------

/// The body of [`NumericDocValues::long_values`], which an override reaches as
/// Java's does through `super.longValues`.
pub(crate) fn default_long_values<T: NumericDocValues + ?Sized>(
    values_iterator: &mut T,
    size: i32,
    docs: &[i32],
    docs_offset: i32,
    values: &mut [i64],
    values_offset: i32,
    default_value: i64,
) -> Result<()> {
    let aioobe = |index: i32, length: usize| {
        LuceneError::unchecked(
            "java.lang.ArrayIndexOutOfBoundsException",
            format!("Index {index} out of bounds for length {length}"),
        )
    };
    // `for (int di = docsOffset, vi = valuesOffset, end = docsOffset + size;
    // di < end; di++, vi++)`: `int` arithmetic, which wraps.
    let end = docs_offset.wrapping_add(size);
    let (mut di, mut vi) = (docs_offset, values_offset);
    while di < end {
        let doc = usize::try_from(di)
            .ok()
            .and_then(|i| docs.get(i).copied())
            .ok_or_else(|| aioobe(di, docs.len()))?;
        let value = if values_iterator.advance_exact(doc)? {
            values_iterator.long_value()?
        } else {
            default_value
        };
        let length = values.len();
        *usize::try_from(vi)
            .ok()
            .and_then(|i| values.get_mut(i))
            .ok_or_else(|| aioobe(vi, length))? = value;
        di += 1;
        vi = vi.wrapping_add(1);
    }
    Ok(())
}

/// Iterator over the numeric doc values of a single field.
///
/// Equivalent to `org.apache.lucene.index.NumericDocValues`.
pub trait NumericDocValues: DocValuesIterator {
    /// Returns the numeric value for the current document ID.
    ///
    /// It is illegal to call this method after [`advance_exact`](DocValuesIterator::advance_exact)
    /// returned `false`.
    fn long_value(&self) -> Result<i64>;

    /// Bulk retrieval of numeric doc values, reading the doc IDs from the
    /// start of `docs` and writing the values from the start of `values`.
    ///
    /// Equivalent to `NumericDocValues.longValues(int, int[], long[], long)`
    /// (`NumericDocValues.java:82-85`): `longValues(size, docs, 0, values, 0,
    /// defaultValue)`. Rust has no overloading, hence the name.
    ///
    /// # Errors
    ///
    /// As [`long_values`](Self::long_values).
    fn long_values_no_offsets(
        &mut self,
        size: i32,
        docs: &[i32],
        values: &mut [i64],
        default_value: i64,
    ) -> Result<()> {
        self.long_values(size, docs, 0, values, 0, default_value)
    }

    /// Bulk retrieval of numeric doc values.
    ///
    /// Equivalent to `NumericDocValues.longValues(int, int[], int, long[], int, long)`.
    ///
    /// The `docs` array must be sorted in ascending order with no duplicates.
    /// For each doc ID, if it has a value, the value is written into `values`;
    /// otherwise `default_value` is written.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of a read, and the JVM's
    /// `ArrayIndexOutOfBoundsException` where Java's `docs[di]` or
    /// `values[vi]` runs outside its array. A negative `size` reads nothing,
    /// as Java's loop does.
    fn long_values(
        &mut self,
        size: i32,
        docs: &[i32],
        docs_offset: i32,
        values: &mut [i64],
        values_offset: i32,
        default_value: i64,
    ) -> Result<()> {
        default_long_values(
            self,
            size,
            docs,
            docs_offset,
            values,
            values_offset,
            default_value,
        )
    }

    /// Fills a [`FixedBitSet`] with the doc IDs in `[from_doc, to_doc)` whose
    /// values are in `[min_value, max_value]`.
    ///
    /// Equivalent to `NumericDocValues.rangeIntoBitSet`.
    ///
    /// The default implementation falls back to per-doc evaluation via
    /// [`advance_exact`](DocValuesIterator::advance_exact) and [`long_value`](Self::long_value).
    fn range_into_bit_set(
        &mut self,
        from_doc: i32,
        to_doc: i32,
        min_value: i64,
        max_value: i64,
        bit_set: &mut FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        for doc in from_doc..to_doc {
            if self.advance_exact(doc)? {
                let v = self.long_value()?;
                if v >= min_value && v <= max_value {
                    bit_set.set((doc - offset) as usize);
                }
            }
        }
        Ok(())
    }
}

// -----------------------------------------------------------------------------
// Binary doc values
// -----------------------------------------------------------------------------

/// Iterator over the binary doc values of a single field.
///
/// Equivalent to `org.apache.lucene.index.BinaryDocValues`.
pub trait BinaryDocValues: DocValuesIterator {
    /// Returns the binary value for the current document ID.
    ///
    /// It is illegal to call this method after [`advance_exact`](DocValuesIterator::advance_exact)
    /// returned `false`.
    fn binary_value(&self) -> Result<BytesRef>;

    /// Bulk retrieval of binary doc values, reading the doc IDs from the start
    /// of `docs` and writing the values from the start of `values`.
    ///
    /// Equivalent to `BinaryDocValues.binaryValues(int, int[], BytesRef[])`:
    /// `binaryValues(size, docs, 0, values, 0)`. Rust has no overloading, hence
    /// the name.
    ///
    /// # Errors
    ///
    /// As [`binary_values`](Self::binary_values).
    fn binary_values_no_offsets(
        &mut self,
        size: i32,
        docs: &[i32],
        values: &mut [Option<BytesRef>],
    ) -> Result<()> {
        self.binary_values(size, docs, 0, values, 0)
    }

    /// Bulk retrieval of binary doc values.
    ///
    /// Equivalent to
    /// `BinaryDocValues.binaryValues(int, int[], int, BytesRef[], int)`.
    ///
    /// The `docs` array must be sorted in ascending order with no duplicates.
    /// The entry of a document without a value is set to `None`; every other one
    /// receives a value the caller owns, which stays valid after later calls.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of a read, and the JVM's
    /// `ArrayIndexOutOfBoundsException` where Java's `docs[di]` or
    /// `values[vi]` runs outside its array. A negative `size` reads nothing,
    /// as Java's loop does.
    fn binary_values(
        &mut self,
        size: i32,
        docs: &[i32],
        docs_offset: i32,
        values: &mut [Option<BytesRef>],
        values_offset: i32,
    ) -> Result<()> {
        binary_values_one_by_one(self, size, docs, docs_offset, values, values_offset)
    }
}

/// The body of `BinaryDocValues.binaryValues`'s default, which an override falls
/// back to where Java's class does not override the method.
pub(crate) fn binary_values_one_by_one<D: BinaryDocValues + ?Sized>(
    dv: &mut D,
    size: i32,
    docs: &[i32],
    docs_offset: i32,
    values: &mut [Option<BytesRef>],
    values_offset: i32,
) -> Result<()> {
    let aioobe = |index: i32, length: usize| {
        LuceneError::unchecked(
            "java.lang.ArrayIndexOutOfBoundsException",
            format!("Index {index} out of bounds for length {length}"),
        )
    };
    // `for (int di = docsOffset, vi = valuesOffset, end = docsOffset + size;
    // di < end; di++, vi++)`: `int` arithmetic, which wraps.
    let end = docs_offset.wrapping_add(size);
    let (mut di, mut vi) = (docs_offset, values_offset);
    while di < end {
        let doc = usize::try_from(di)
            .ok()
            .and_then(|i| docs.get(i).copied())
            .ok_or_else(|| aioobe(di, docs.len()))?;
        // `BytesRef.deepCopyOf(binaryValue())`: this port's `binary_value`
        // already returns a value the caller owns.
        let value = if dv.advance_exact(doc)? {
            Some(dv.binary_value()?)
        } else {
            None
        };
        let length = values.len();
        *usize::try_from(vi)
            .ok()
            .and_then(|i| values.get_mut(i))
            .ok_or_else(|| aioobe(vi, length))? = value;
        di += 1;
        vi = vi.wrapping_add(1);
    }
    Ok(())
}

// -----------------------------------------------------------------------------
// Sorted doc values
// -----------------------------------------------------------------------------

/// Iterator over the sorted binary doc values of a single field.
///
/// Equivalent to `org.apache.lucene.index.SortedDocValues`.
pub trait SortedDocValues: DocValuesIterator + Send {
    /// Returns the ordinal for the current document ID.
    ///
    /// Ordinals are dense, start at `0`, and increase by one for the next
    /// value in sorted order.
    fn ord_value(&self) -> Result<i32>;

    /// Returns the number of unique values.
    fn get_value_count(&self) -> Result<i32>;

    /// Looks up the binary value for the given ordinal.
    ///
    /// Equivalent to `SortedDocValues.lookupOrd(int)`
    /// (`SortedDocValues.java:45-53`): the returned [`BytesRef`] is lent from
    /// these values and may be reused by the next call, so a caller that keeps
    /// it copies it ([`BytesRef::deep_copy_of`], or into its own
    /// [`BytesRefBuilder`]), as a Java caller
    /// does. The borrow ends at the next call on these values.
    fn lookup_ord(&mut self, ord: i32) -> Result<&BytesRef>;

    /// If `key` exists, returns its ordinal, else returns `-insertion_point - 1`,
    /// like a binary search.
    ///
    /// Equivalent to `SortedDocValues.lookupTerm(BytesRef)`
    /// (`SortedDocValues.java:69-88`), which reads each probed value through
    /// [`lookup_ord`](Self::lookup_ord).
    fn lookup_term(&mut self, key: &BytesRef) -> Result<i32> {
        let mut low = 0i32;
        let mut high = self.get_value_count()? - 1;
        while low <= high {
            let mid = ((low as u32 + high as u32) >> 1) as i32;
            let term = self.lookup_ord(mid)?;
            match term.cmp(key) {
                Ordering::Less => low = mid + 1,
                Ordering::Greater => high = mid - 1,
                Ordering::Equal => return Ok(mid),
            }
        }
        Ok(-(low + 1))
    }

    /// Returns a [`TermsEnum`] over the values.
    ///
    /// The enum supports [`TermsEnum::ord`] and [`TermsEnum::seek_ord`].
    ///
    /// Equivalent to `org.apache.lucene.index.SortedDocValues#termsEnum`:
    /// the enum holds a reference to these values, here the borrow it lends.
    fn terms_enum(&mut self) -> Result<Box<dyn TermsEnum + '_>> {
        Ok(SortedDocValuesTermsEnum::new(self))
    }

    /// `termsEnum()` for a caller that shares these values by handle instead of
    /// lending them: the implementation's own enum, when it reads nothing of
    /// these values (Lucene90's `TermsDict`, built from the field's entry and
    /// a clone of the data input), and `None` when Java's `termsEnum()` is the
    /// default `new SortedDocValuesTermsEnum(this)`, which the caller builds over its
    /// handle.
    ///
    /// The dispatch a shared values object needs: [`terms_enum`](Self::terms_enum)
    /// lends a borrow, which a shared handle cannot keep. An implementation
    /// that overrides `terms_enum` with an enum independent of these values
    /// overrides this too; a wrapper forwards it.
    ///
    /// # Errors
    ///
    /// Whatever building the implementation's enum raises.
    fn independent_terms_enum(&self) -> Result<Option<Box<dyn TermsEnum>>> {
        Ok(None)
    }

    /// Returns a [`TermsEnum`] over the values, filtered by a
    /// [`CompiledAutomaton`]. The enum supports [`TermsEnum::ord`].
    ///
    /// Equivalent to `org.apache.lucene.index.SortedDocValues#intersect`.
    fn intersect(&mut self, automaton: &CompiledAutomaton) -> Result<Box<dyn TermsEnum + '_>> {
        let terms = self.terms_enum()?;
        match automaton.automaton_type {
            AutomatonType::None => Ok(Box::new(EmptyTermsEnum::new())),
            AutomatonType::All => Ok(terms),
            AutomatonType::Single => {
                let term = automaton
                    .term
                    .as_ref()
                    .expect("INVARIANT: a SINGLE CompiledAutomaton carries its term");
                Ok(SingleTermsEnum::new(terms, term.clone()))
            }
            AutomatonType::Normal => AutomatonTermsEnum::new(terms, automaton.clone()),
        }
    }

    /// Fills a [`FixedBitSet`] with the doc IDs in `[from_doc, to_doc)` whose
    /// ordinals are in `[min_ord, max_ord]`; `offset` is subtracted from each
    /// doc ID before its bit is set.
    ///
    /// Equivalent to `SortedDocValues.ordinalRangeIntoBitSet`, whose default
    /// walks the documents that have a value.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of a read.
    fn ordinal_range_into_bit_set(
        &mut self,
        from_doc: i32,
        to_doc: i32,
        min_ord: i64,
        max_ord: i64,
        bit_set: &mut FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        ordinal_range_one_by_one(self, from_doc, to_doc, min_ord, max_ord, bit_set, offset)
    }
}

/// The body of `SortedDocValues.ordinalRangeIntoBitSet`'s default, which an
/// override falls back to where Java's class does not override the method.
pub(crate) fn ordinal_range_one_by_one<D: SortedDocValues + ?Sized>(
    dv: &mut D,
    from_doc: i32,
    to_doc: i32,
    min_ord: i64,
    max_ord: i64,
    bit_set: &mut FixedBitSet,
    offset: i32,
) -> Result<()> {
    let mut doc = dv.doc_id();
    if doc < from_doc {
        doc = dv.advance(from_doc)?;
    }
    while doc < to_doc {
        let ord = i64::from(dv.ord_value()?);
        if ord >= min_ord && ord <= max_ord {
            bit_set.set((doc - offset) as usize);
        }
        doc = dv.next_doc()?;
    }
    Ok(())
}

// -----------------------------------------------------------------------------
// Sorted numeric doc values
// -----------------------------------------------------------------------------

/// Iterator over the sorted numeric doc values of a single field.
///
/// Equivalent to `org.apache.lucene.index.SortedNumericDocValues`.
pub trait SortedNumericDocValues: DocValuesIterator {
    /// Returns the next numeric value for the current document.
    ///
    /// Do not call this more than [`doc_value_count`](Self::doc_value_count)
    /// times for the current document.
    fn next_value(&mut self) -> Result<i64>;

    /// Returns the number of values for the current document.
    fn doc_value_count(&self) -> Result<i32>;

    /// Returns the single-valued iterator this one wraps, when it is a
    /// singleton view.
    ///
    /// Equivalent to the `instanceof SingletonSortedNumericDocValues` test in
    /// `DocValues.unwrapSingleton(SortedNumericDocValues)`. Rust cannot
    /// downcast a trait object without a concrete type, so the question is
    /// asked of the implementation instead: only
    /// [`SingletonSortedNumericDocValues`] answers with its inner iterator.
    ///
    /// # Errors
    ///
    /// `IllegalState` from a singleton view whose iterator was already used
    /// (`SingletonSortedNumericDocValues.getNumericDocValues()`).
    fn into_singleton<'s>(self: Box<Self>) -> Result<Option<Box<dyn NumericDocValues + 's>>>
    where
        Self: 's,
    {
        Ok(None)
    }

    /// Returns whether this iterator is a singleton view.
    ///
    /// The non-consuming counterpart of [`into_singleton`](Self::into_singleton),
    /// for deciding before committing the box.
    fn is_singleton(&self) -> bool {
        false
    }

    /// Fills a [`FixedBitSet`] with the doc IDs in `[from_doc, to_doc)` whose
    /// sorted numeric values contain at least one value in `[min_value, max_value]`.
    ///
    /// Equivalent to `SortedNumericDocValues.rangeIntoBitSet`.
    fn range_into_bit_set(
        &mut self,
        from_doc: i32,
        to_doc: i32,
        min_value: i64,
        max_value: i64,
        bit_set: &mut FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        for doc in from_doc..to_doc {
            if self.advance_exact(doc)? {
                let count = self.doc_value_count()?;
                for _ in 0..count {
                    let value = self.next_value()?;
                    if value >= min_value {
                        if value <= max_value {
                            bit_set.set((doc - offset) as usize);
                        }
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

// -----------------------------------------------------------------------------
// Sorted set doc values
// -----------------------------------------------------------------------------

/// Iterator over the sorted set doc values of a single field.
///
/// Equivalent to `org.apache.lucene.index.SortedSetDocValues`.
pub trait SortedSetDocValues: DocValuesIterator + Send {
    /// Returns the next ordinal for the current document.
    ///
    /// Do not call this more than [`doc_value_count`](Self::doc_value_count)
    /// times for the current document. Ordinals are dense, start at `0`, and
    /// increase by one for the next value in sorted order.
    fn next_ord(&mut self) -> Result<i64>;

    /// Returns the number of values for the current document.
    fn doc_value_count(&self) -> Result<i32>;

    /// Looks up the binary value for the given ordinal.
    ///
    /// Equivalent to `SortedSetDocValues.lookupOrd(long)`
    /// (`SortedSetDocValues.java:52-60`): the returned [`BytesRef`] is lent
    /// from these values and may be reused by the next call; see
    /// [`SortedDocValues::lookup_ord`].
    fn lookup_ord(&mut self, ord: i64) -> Result<&BytesRef>;

    /// Returns the number of unique values.
    fn get_value_count(&self) -> Result<i64>;

    /// Returns the single-valued iterator this one wraps, when it is a
    /// singleton view.
    ///
    /// Equivalent to the `instanceof SingletonSortedSetDocValues` test in
    /// `DocValues.unwrapSingleton(SortedSetDocValues)`.
    ///
    /// # Errors
    ///
    /// `IllegalState` from a singleton view whose iterator was already used
    /// (`SingletonSortedSetDocValues.getSortedDocValues()`).
    fn into_singleton<'s>(self: Box<Self>) -> Result<Option<Box<dyn SortedDocValues + 's>>>
    where
        Self: 's,
    {
        Ok(None)
    }

    /// Returns whether this iterator is a singleton view.
    fn is_singleton(&self) -> bool {
        false
    }

    /// If `key` exists, returns its ordinal, else returns `-insertion_point - 1`,
    /// like a binary search.
    ///
    /// Equivalent to `SortedSetDocValues.lookupTerm(BytesRef)`
    /// (`SortedSetDocValues.java:76-95`), which reads each probed value
    /// through [`lookup_ord`](Self::lookup_ord).
    fn lookup_term(&mut self, key: &BytesRef) -> Result<i64> {
        let mut low = 0i64;
        let mut high = self.get_value_count()? - 1;
        while low <= high {
            let mid = ((low as u64 + high as u64) >> 1) as i64;
            let term = self.lookup_ord(mid)?;
            match term.cmp(key) {
                Ordering::Less => low = mid + 1,
                Ordering::Greater => high = mid - 1,
                Ordering::Equal => return Ok(mid),
            }
        }
        Ok(-(low + 1))
    }

    /// Returns a [`TermsEnum`] over the values.
    ///
    /// The enum supports [`TermsEnum::ord`] and [`TermsEnum::seek_ord`].
    ///
    /// Equivalent to `org.apache.lucene.index.SortedSetDocValues#termsEnum`:
    /// the enum holds a reference to these values, here the borrow it lends.
    fn terms_enum(&mut self) -> Result<Box<dyn TermsEnum + '_>> {
        Ok(SortedSetDocValuesTermsEnum::new(self))
    }

    /// `termsEnum()` for a caller that shares these values by handle instead of
    /// lending them: the implementation's own enum, when it reads nothing of
    /// these values (Lucene90's `TermsDict`, built from the field's entry and
    /// a clone of the data input), and `None` when Java's `termsEnum()` is the
    /// default `new SortedSetDocValuesTermsEnum(this)`, which the caller builds over its
    /// handle.
    ///
    /// The dispatch a shared values object needs: [`terms_enum`](Self::terms_enum)
    /// lends a borrow, which a shared handle cannot keep. An implementation
    /// that overrides `terms_enum` with an enum independent of these values
    /// overrides this too; a wrapper forwards it.
    ///
    /// # Errors
    ///
    /// Whatever building the implementation's enum raises.
    fn independent_terms_enum(&self) -> Result<Option<Box<dyn TermsEnum>>> {
        Ok(None)
    }

    /// Returns a [`TermsEnum`] over the values, filtered by a
    /// [`CompiledAutomaton`]. The enum supports [`TermsEnum::ord`].
    ///
    /// Equivalent to `org.apache.lucene.index.SortedSetDocValues#intersect`.
    fn intersect(&mut self, automaton: &CompiledAutomaton) -> Result<Box<dyn TermsEnum + '_>> {
        let terms = self.terms_enum()?;
        match automaton.automaton_type {
            AutomatonType::None => Ok(Box::new(EmptyTermsEnum::new())),
            AutomatonType::All => Ok(terms),
            AutomatonType::Single => {
                let term = automaton
                    .term
                    .as_ref()
                    .expect("INVARIANT: a SINGLE CompiledAutomaton carries its term");
                Ok(SingleTermsEnum::new(terms, term.clone()))
            }
            AutomatonType::Normal => AutomatonTermsEnum::new(terms, automaton.clone()),
        }
    }
}

// -----------------------------------------------------------------------------
// Doc-values skipper
// -----------------------------------------------------------------------------

/// Skip index for fast-forwarding inside a doc-values field.
///
/// Equivalent to `org.apache.lucene.index.DocValuesSkipper`.
///
/// A skipper has a position that can only be advanced via [`advance`](Self::advance).
/// The next advance position must be greater than `max_doc_id(0)`.
pub trait DocValuesSkipper: Send + Sync {
    /// Advance this skipper so that all levels contain the next document on or
    /// after `target`.
    ///
    /// The behavior is undefined if `target` is less than or equal to
    /// `max_doc_id(0)`.
    fn advance(&mut self, target: i32) -> Result<()>;

    /// Return the number of levels.
    fn num_levels(&self) -> i32;

    /// Return the minimum doc ID of the interval on the given level, inclusive.
    fn min_doc_id(&self, level: i32) -> i32;

    /// Return the maximum doc ID of the interval on the given level, inclusive.
    fn max_doc_id(&self, level: i32) -> i32;

    /// Return the minimum value of the interval at the given level, inclusive.
    fn min_value(&self, level: i32) -> i64;

    /// Return the maximum value of the interval at the given level, inclusive.
    fn max_value(&self, level: i32) -> i64;

    /// Return the number of documents that have a value in the interval
    /// associated with the given level.
    fn doc_count(&self, level: i32) -> i32;

    /// Return the global minimum value.
    fn global_min_value(&self) -> i64;

    /// Return the global maximum value.
    fn global_max_value(&self) -> i64;

    /// Return the global number of documents with a value for the field.
    fn global_doc_count(&self) -> i32;

    /// Return the global maximum number of values that any single document has
    /// for the field.
    ///
    /// Returns `-1` if the exact value is unavailable. Returns `0` if
    /// `global_doc_count()` is `0`.
    fn max_value_count(&self) -> i32 {
        if self.global_doc_count() == 0 {
            0
        } else {
            -1
        }
    }

    /// Advance this skipper so that all levels intersect the range given by
    /// `min_value` and `max_value`. If there are no intersecting levels, the
    /// skipper is exhausted.
    ///
    /// Equivalent to the `final DocValuesSkipper.advance(long, long)`, which
    /// climbs the levels to skip as many documents at once as it can. Rust has
    /// no overloading; the `_range` suffix names the two-bound form, as the
    /// crate's other range overloads do (`FixedBitSet::set_range`,
    /// `FixedBitSet::clear_range`, `FixedBitSet::cardinality_range`).
    ///
    /// # Errors
    ///
    /// Propagates whatever advancing the skipper raises.
    fn advance_range(&mut self, min_value: i64, max_value: i64) -> Result<()> {
        if self.min_doc_id(0) == -1 {
            // #advance has not been called yet
            self.advance(0)?;
        }
        // check if the current interval intersects the provided range
        while self.min_doc_id(0) != NO_MORE_DOCS
            && (self.min_value(0) > max_value || self.max_value(0) < min_value)
        {
            let mut max_doc_id = self.max_doc_id(0);
            let mut next_level = 1;
            // check if the next levels intersects to skip as many docs as possible
            while next_level < self.num_levels()
                && (self.min_value(next_level) > max_value
                    || self.max_value(next_level) < min_value)
            {
                max_doc_id = self.max_doc_id(next_level);
                next_level += 1;
            }
            self.advance(max_doc_id + 1)?;
        }
        Ok(())
    }
}

/// Returns the minimum value for a field across all segments, or [`i64::MIN`]
/// if it is not available, which is when a segment has the field without a
/// skipper.
///
/// Equivalent to the static
/// `DocValuesSkipper.globalMinValue(IndexReader, String)`, named after the
/// reader it covers because
/// [`DocValuesSkipper::global_min_value`] is Java's per-segment `minValue()`.
///
/// # Errors
///
/// Propagates reader errors.
pub fn reader_global_min_value(
    reader: std::sync::Arc<dyn IndexReader>,
    field: &str,
) -> Result<i64> {
    let mut min_value = i64::MAX;
    for ctx in reader.leaves()? {
        let leaf = ctx.leaf_reader();
        if leaf.get_field_infos().field_info(field).is_none() {
            // No field values in this segment, so it can be ignored.
            continue;
        }
        match leaf.get_doc_values_skipper(field)? {
            // The minimum cannot be computed correctly, since the skipper is
            // not enabled for some leaf.
            None => return Ok(i64::MIN),
            Some(skipper) => min_value = min_value.min(skipper.global_min_value()),
        }
    }
    Ok(min_value)
}

/// Returns the maximum value for a field across all segments, or [`i64::MAX`]
/// if it is not available, which is when a segment has the field without a
/// skipper.
///
/// Equivalent to the static
/// `DocValuesSkipper.globalMaxValue(IndexReader, String)`; see
/// [`reader_global_min_value`] for the name.
///
/// # Errors
///
/// Propagates reader errors.
pub fn reader_global_max_value(
    reader: std::sync::Arc<dyn IndexReader>,
    field: &str,
) -> Result<i64> {
    let mut max_value = i64::MIN;
    for ctx in reader.leaves()? {
        let leaf = ctx.leaf_reader();
        if leaf.get_field_infos().field_info(field).is_none() {
            // No field values in this segment, so it can be ignored.
            continue;
        }
        match leaf.get_doc_values_skipper(field)? {
            // The maximum cannot be computed correctly, since the skipper is
            // not enabled for some leaf.
            None => return Ok(i64::MAX),
            Some(skipper) => max_value = max_value.max(skipper.global_max_value()),
        }
    }
    Ok(max_value)
}

/// Returns the total skipper document count for a field across all segments.
///
/// Equivalent to the static
/// `DocValuesSkipper.globalDocCount(IndexReader, String)`; see
/// [`reader_global_min_value`] for the name.
///
/// # Errors
///
/// Propagates reader errors.
pub fn reader_global_doc_count(
    reader: std::sync::Arc<dyn IndexReader>,
    field: &str,
) -> Result<i32> {
    let mut doc_count = 0;
    for ctx in reader.leaves()? {
        if let Some(skipper) = ctx.leaf_reader().get_doc_values_skipper(field)? {
            doc_count += skipper.global_doc_count();
        }
    }
    Ok(doc_count)
}

// -----------------------------------------------------------------------------
// DocValues utility helper
// -----------------------------------------------------------------------------

/// Utility helper for doc values.
///
/// Equivalent to the static helpers on `org.apache.lucene.index.DocValues`.
///
/// This type has no fields; it only provides constructor-style helpers and
/// empty-iterator factories.
#[derive(Debug, Default, Clone, Copy)]
pub struct DocValues;

impl DocValues {
    /// Returns an empty [`BinaryDocValues`] which returns no documents.
    pub fn empty_binary() -> EmptyBinaryDocValues {
        EmptyBinaryDocValues::new()
    }

    /// Returns an empty [`NumericDocValues`] which returns no documents.
    pub fn empty_numeric() -> EmptyNumericDocValues {
        EmptyNumericDocValues::new()
    }

    /// Returns an empty [`SortedDocValues`] which returns no documents.
    pub fn empty_sorted() -> EmptySortedDocValues {
        EmptySortedDocValues::new()
    }

    /// Returns an empty [`SortedNumericDocValues`] which returns zero values
    /// for every document.
    ///
    /// Equivalent to `DocValues.emptySortedNumeric()`, which is
    /// `singleton(emptyNumeric())`.
    pub fn empty_sorted_numeric() -> SingletonSortedNumericDocValues<'static> {
        // The constructor's check cannot fail: a new iterator is on `-1`.
        SingletonSortedNumericDocValues {
            inner: Box::new(Self::empty_numeric()),
        }
    }

    /// Returns an empty [`SortedSetDocValues`] which returns zero values for
    /// every document.
    ///
    /// Equivalent to `DocValues.emptySortedSet()`, which is
    /// `singleton(emptySorted())`.
    pub fn empty_sorted_set() -> SingletonSortedSetDocValues<'static> {
        // The constructor's check cannot fail: a new iterator is on `-1`.
        SingletonSortedSetDocValues {
            inner: Box::new(Self::empty_sorted()),
            ord: -1,
        }
    }

    /// Returns a multi-valued view over the provided [`NumericDocValues`].
    ///
    /// Equivalent to `DocValues.singleton(NumericDocValues)`
    /// (`DocValues.java:197-200`).
    ///
    /// # Errors
    ///
    /// As [`SingletonSortedNumericDocValues::new`].
    pub fn singleton_numeric<'a>(
        dv: Box<dyn NumericDocValues + 'a>,
    ) -> Result<SingletonSortedNumericDocValues<'a>> {
        SingletonSortedNumericDocValues::new(dv)
    }

    /// Returns a multi-valued view over the provided [`SortedDocValues`].
    ///
    /// Equivalent to `DocValues.singleton(SortedDocValues)`.
    ///
    /// # Errors
    ///
    /// As [`SingletonSortedSetDocValues::new`].
    pub fn singleton_sorted<'a>(
        dv: Box<dyn SortedDocValues + 'a>,
    ) -> Result<SingletonSortedSetDocValues<'a>> {
        SingletonSortedSetDocValues::new(dv)
    }

    /// Returns whether `dv` is a single-valued view of a [`NumericDocValues`].
    ///
    /// Equivalent to the package-private
    /// `DocValues.isSingleton(SortedNumericDocValues)`.
    pub fn is_singleton(dv: &dyn SortedNumericDocValues) -> bool {
        dv.is_singleton()
    }

    /// Returns the single-valued [`NumericDocValues`] wrapped by
    /// [`SingletonSortedNumericDocValues`], if any.
    ///
    /// Equivalent to `DocValues.unwrapSingleton(SortedNumericDocValues)`
    /// (`DocValues.java:189-195`).
    ///
    /// # Errors
    ///
    /// As [`SingletonSortedNumericDocValues::get_numeric_doc_values`].
    pub fn unwrap_singleton_numeric<'a>(
        dv: Box<dyn SortedNumericDocValues + 'a>,
    ) -> Result<Option<Box<dyn NumericDocValues + 'a>>> {
        dv.into_singleton()
    }

    /// Returns the single-valued [`SortedDocValues`] wrapped by
    /// [`SingletonSortedSetDocValues`], if any.
    ///
    /// Equivalent to `DocValues.unwrapSingleton(SortedSetDocValues)`
    /// (`DocValues.java:177-183`).
    ///
    /// # Errors
    ///
    /// As [`SingletonSortedSetDocValues::get_sorted_doc_values`].
    pub fn unwrap_singleton_sorted<'a>(
        dv: Box<dyn SortedSetDocValues + 'a>,
    ) -> Result<Option<Box<dyn SortedDocValues + 'a>>> {
        dv.into_singleton()
    }

    /// Refuses a field that exists but does not carry doc values of one of the
    /// `expected` types.
    ///
    /// Equivalent to the private `DocValues.checkField(LeafReader, String,
    /// DocValuesType...)`. A field the reader does not know about is not an
    /// error: the caller returns an empty instance for it.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`](crate::error::LuceneErrorKind::IllegalState) naming the actual and the expected
    /// types, as Java's `IllegalStateException` does.
    pub fn check_field(
        reader: &dyn LeafReader,
        field: &str,
        expected: &[DocValuesType],
    ) -> Result<()> {
        let field_infos = reader.get_field_infos();
        let Some(fi) = field_infos.field_info(field) else {
            return Ok(());
        };
        let actual = fi.get_doc_values_type();
        let expectation = if expected.len() == 1 {
            format!("(expected={:?}", expected[0])
        } else {
            format!("(expected one of {expected:?}")
        };
        Err(LuceneError::illegal_state(format!(
            "unexpected docvalues type {actual:?} for field '{field}' {expectation}). \
             Re-index with correct docvalues type."
        )))
    }

    /// Returns the numeric doc values of `field`, or an empty instance when the
    /// reader has none.
    ///
    /// Equivalent to `DocValues.getNumeric(LeafReader, String)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`](crate::error::LuceneErrorKind::IllegalState) when the field exists with another
    /// doc-values type, and propagates any I/O error.
    pub fn get_numeric(reader: &dyn LeafReader, field: &str) -> Result<Box<dyn NumericDocValues>> {
        match reader.get_numeric_doc_values(field)? {
            Some(dv) => Ok(dv),
            None => {
                Self::check_field(reader, field, &[DocValuesType::NUMERIC])?;
                Ok(Box::new(Self::empty_numeric()))
            }
        }
    }

    /// Returns the binary doc values of `field`, or an empty instance when the
    /// reader has none.
    ///
    /// Equivalent to `DocValues.getBinary(LeafReader, String)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`](crate::error::LuceneErrorKind::IllegalState) when the field exists with another
    /// doc-values type, and propagates any I/O error.
    pub fn get_binary(reader: &dyn LeafReader, field: &str) -> Result<Box<dyn BinaryDocValues>> {
        match reader.get_binary_doc_values(field)? {
            Some(dv) => Ok(dv),
            None => {
                Self::check_field(reader, field, &[DocValuesType::BINARY])?;
                Ok(Box::new(Self::empty_binary()))
            }
        }
    }

    /// Returns the sorted doc values of `field`, or an empty instance when the
    /// reader has none.
    ///
    /// Equivalent to `DocValues.getSorted(LeafReader, String)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`](crate::error::LuceneErrorKind::IllegalState) when the field exists with another
    /// doc-values type, and propagates any I/O error.
    pub fn get_sorted(reader: &dyn LeafReader, field: &str) -> Result<Box<dyn SortedDocValues>> {
        match reader.get_sorted_doc_values(field)? {
            Some(dv) => Ok(dv),
            None => {
                Self::check_field(reader, field, &[DocValuesType::SORTED])?;
                Ok(Box::new(Self::empty_sorted()))
            }
        }
    }

    /// Returns the sorted-numeric doc values of `field`, promoting a
    /// single-valued numeric field, or an empty instance when the reader has
    /// none.
    ///
    /// Equivalent to `DocValues.getSortedNumeric(LeafReader, String)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`](crate::error::LuceneErrorKind::IllegalState) when the field exists with another
    /// doc-values type, and propagates any I/O error.
    pub fn get_sorted_numeric(
        reader: &dyn LeafReader,
        field: &str,
    ) -> Result<Box<dyn SortedNumericDocValues>> {
        if let Some(dv) = reader.get_sorted_numeric_doc_values(field)? {
            return Ok(dv);
        }
        match reader.get_numeric_doc_values(field)? {
            Some(single) => Ok(Box::new(Self::singleton_numeric(single)?)),
            None => {
                Self::check_field(
                    reader,
                    field,
                    &[DocValuesType::SORTED_NUMERIC, DocValuesType::NUMERIC],
                )?;
                Ok(Box::new(Self::empty_sorted_numeric()))
            }
        }
    }

    /// Returns the sorted-set doc values of `field`, promoting a single-valued
    /// sorted field, or an empty instance when the reader has none.
    ///
    /// Equivalent to `DocValues.getSortedSet(LeafReader, String)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`](crate::error::LuceneErrorKind::IllegalState) when the field exists with another
    /// doc-values type, and propagates any I/O error.
    pub fn get_sorted_set(
        reader: &dyn LeafReader,
        field: &str,
    ) -> Result<Box<dyn SortedSetDocValues>> {
        if let Some(dv) = reader.get_sorted_set_doc_values(field)? {
            return Ok(dv);
        }
        match reader.get_sorted_doc_values(field)? {
            Some(sorted) => Ok(Box::new(Self::singleton_sorted(sorted)?)),
            None => {
                Self::check_field(
                    reader,
                    field,
                    &[DocValuesType::SORTED, DocValuesType::SORTED_SET],
                )?;
                Ok(Box::new(Self::empty_sorted_set()))
            }
        }
    }

    /// Returns whether the given doc-values fields have not been updated, and
    /// so may be cached against.
    ///
    /// Equivalent to `DocValues.isCacheable(LeafReaderContext, String...)`.
    pub fn is_cacheable(ctx: &LeafReaderContext, fields: &[&str]) -> bool {
        let field_infos = ctx.leaf_reader().get_field_infos();
        for field in fields {
            if let Some(fi) = field_infos.field_info(field) {
                if fi.get_doc_values_gen() > -1 {
                    return false;
                }
            }
        }
        true
    }
}

// -----------------------------------------------------------------------------
// Empty implementations
// -----------------------------------------------------------------------------

/// Shared internal state for empty doc-values iterators.
#[derive(Debug, Clone, Copy)]
struct EmptyDocValuesIterator {
    doc: i32,
}

impl Default for EmptyDocValuesIterator {
    fn default() -> Self {
        Self { doc: -1 }
    }
}

impl DocIdSetIterator for EmptyDocValuesIterator {
    fn doc_id(&self) -> i32 {
        self.doc
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.doc = NO_MORE_DOCS;
        Ok(NO_MORE_DOCS)
    }

    fn advance(&mut self, _target: i32) -> Result<i32> {
        self.doc = NO_MORE_DOCS;
        Ok(NO_MORE_DOCS)
    }

    fn cost(&self) -> i64 {
        0
    }
}

impl DocValuesIterator for EmptyDocValuesIterator {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.doc = target;
        Ok(false)
    }
}

/// A no-op numeric doc-values iterator that returns no documents.
#[derive(Debug, Default, Clone, Copy)]
pub struct EmptyNumericDocValues {
    inner: EmptyDocValuesIterator,
}

impl EmptyNumericDocValues {
    /// Creates a new empty numeric doc-values iterator.
    pub fn new() -> Self {
        Self::default()
    }
}

impl DocIdSetIterator for EmptyNumericDocValues {
    /// `DocValues.emptyNumeric()` returns an anonymous class (`DocValues$2`) that declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.index.DocValues$2",
        )
    }
    fn doc_id(&self) -> i32 {
        self.inner.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.inner.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.inner.advance(target)
    }

    fn cost(&self) -> i64 {
        self.inner.cost()
    }
}

impl DocValuesIterator for EmptyNumericDocValues {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.inner.advance_exact(target)
    }
}

impl NumericDocValues for EmptyNumericDocValues {
    fn long_value(&self) -> Result<i64> {
        // `assert false; return 0;` (`DocValues.java:100-103`).
        debug_assert!(false);
        Ok(0)
    }
}

/// A no-op binary doc-values iterator that returns no documents.
#[derive(Debug, Default, Clone, Copy)]
pub struct EmptyBinaryDocValues {
    inner: EmptyDocValuesIterator,
}

impl EmptyBinaryDocValues {
    /// Creates a new empty binary doc-values iterator.
    pub fn new() -> Self {
        Self::default()
    }
}

impl DocIdSetIterator for EmptyBinaryDocValues {
    /// `DocValues.emptyBinary()` returns an anonymous class (`DocValues$1`) that declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.index.DocValues$1",
        )
    }
    fn doc_id(&self) -> i32 {
        self.inner.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.inner.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.inner.advance(target)
    }

    fn cost(&self) -> i64 {
        self.inner.cost()
    }
}

impl DocValuesIterator for EmptyBinaryDocValues {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.inner.advance_exact(target)
    }
}

impl BinaryDocValues for EmptyBinaryDocValues {
    fn binary_value(&self) -> Result<BytesRef> {
        // `assert false; return null;` (`DocValues.java:61-64`): the caller's
        // dereference of that `null` is Java's `NullPointerException`, which
        // the port raises here because a `BytesRef` cannot be `null`.
        debug_assert!(false);
        Err(LuceneError::null_pointer())
    }
}

/// The value every ordinal of [`EmptySortedDocValues`] looks up: Java's `final BytesRef empty = new
/// BytesRef()` of `DocValues.emptySorted()` (`DocValues.java:108-109`). One
/// shared value instead of one per instance: it is only ever lent, so no
/// caller can tell them apart, and the empty iterators stay `Copy`.
static EMPTY_VALUE: BytesRef = BytesRef {
    bytes: Vec::new(),
    offset: 0,
    length: 0,
};

/// A no-op sorted doc-values iterator that returns no documents.
#[derive(Debug, Default, Clone, Copy)]
pub struct EmptySortedDocValues {
    inner: EmptyDocValuesIterator,
}

impl EmptySortedDocValues {
    /// Creates a new empty sorted doc-values iterator.
    pub fn new() -> Self {
        Self::default()
    }
}

impl DocIdSetIterator for EmptySortedDocValues {
    /// `DocValues.emptySorted()` returns an anonymous class (`DocValues$3`) that declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.index.DocValues$3",
        )
    }
    fn doc_id(&self) -> i32 {
        self.inner.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.inner.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.inner.advance(target)
    }

    fn cost(&self) -> i64 {
        self.inner.cost()
    }
}

impl DocValuesIterator for EmptySortedDocValues {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.inner.advance_exact(target)
    }
}

impl SortedDocValues for EmptySortedDocValues {
    fn ord_value(&self) -> Result<i32> {
        // `assert false; return -1;` (`DocValues.java:141-144`).
        debug_assert!(false);
        Ok(-1)
    }

    fn get_value_count(&self) -> Result<i32> {
        Ok(0)
    }

    /// `return empty;` (`DocValues.java:146-149`): the one empty value.
    fn lookup_ord(&mut self, _ord: i32) -> Result<&BytesRef> {
        Ok(&EMPTY_VALUE)
    }
}

// -----------------------------------------------------------------------------
// Singleton wrappers
// -----------------------------------------------------------------------------

/// Multi-valued view over a single-valued [`NumericDocValues`].
///
/// Equivalent to `org.apache.lucene.index.SingletonSortedNumericDocValues`.
pub struct SingletonSortedNumericDocValues<'a> {
    inner: Box<dyn NumericDocValues + 'a>,
}

/// `IllegalStateException("iterator has already been used: docID=" +
/// in.docID())` unless `doc_id` is `-1`, the check every constructor and
/// getter of the singleton views makes.
fn check_unused_iterator(doc_id: i32) -> Result<()> {
    if doc_id != -1 {
        return Err(LuceneError::illegal_state(format!(
            "iterator has already been used: docID={doc_id}"
        )));
    }
    Ok(())
}

impl<'a> SingletonSortedNumericDocValues<'a> {
    /// Creates a multi-valued view over the provided numeric doc values.
    ///
    /// Equivalent to `SingletonSortedNumericDocValues(NumericDocValues)`
    /// (`SingletonSortedNumericDocValues.java:31-36`).
    ///
    /// # Errors
    ///
    /// `IllegalState("iterator has already been used: docID=...")` when
    /// `inner` is already positioned.
    pub fn new(inner: Box<dyn NumericDocValues + 'a>) -> Result<Self> {
        check_unused_iterator(inner.doc_id())?;
        Ok(Self { inner })
    }

    /// Returns the wrapped numeric doc values.
    ///
    /// Equivalent to `SingletonSortedNumericDocValues.getNumericDocValues()`
    /// (`SingletonSortedNumericDocValues.java:38-44`).
    ///
    /// # Errors
    ///
    /// `IllegalState("iterator has already been used: docID=...")` once
    /// the view was advanced.
    pub fn get_numeric_doc_values(&self) -> Result<&dyn NumericDocValues> {
        check_unused_iterator(self.inner.doc_id())?;
        Ok(self.inner.as_ref())
    }
}

impl DocIdSetIterator for SingletonSortedNumericDocValues<'_> {
    /// `SingletonSortedNumericDocValues` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.index.SingletonSortedNumericDocValues",
        )
    }
    fn doc_id(&self) -> i32 {
        self.inner.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.inner.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.inner.advance(target)
    }

    fn cost(&self) -> i64 {
        self.inner.cost()
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        self.inner.into_bit_set(up_to, bit_set, offset)
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        self.inner.doc_id_run_end()
    }
}

impl DocValuesIterator for SingletonSortedNumericDocValues<'_> {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.inner.advance_exact(target)
    }
}

impl SortedNumericDocValues for SingletonSortedNumericDocValues<'_> {
    /// `((SingletonSortedNumericDocValues) dv).getNumericDocValues()`.
    fn into_singleton<'s>(self: Box<Self>) -> Result<Option<Box<dyn NumericDocValues + 's>>>
    where
        Self: 's,
    {
        check_unused_iterator(self.inner.doc_id())?;
        Ok(Some(self.inner))
    }

    fn is_singleton(&self) -> bool {
        true
    }

    fn next_value(&mut self) -> Result<i64> {
        self.inner.long_value()
    }

    fn doc_value_count(&self) -> Result<i32> {
        Ok(1)
    }

    /// Equivalent to `SingletonSortedNumericDocValues.rangeIntoBitSet`, which
    /// delegates to the wrapped values so that the codec's bulk evaluation is
    /// reached through the view.
    fn range_into_bit_set(
        &mut self,
        from_doc: i32,
        to_doc: i32,
        min_value: i64,
        max_value: i64,
        bit_set: &mut FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        self.inner
            .range_into_bit_set(from_doc, to_doc, min_value, max_value, bit_set, offset)
    }
}

/// Multi-valued view over a single-valued [`SortedDocValues`].
///
/// Equivalent to `org.apache.lucene.index.SingletonSortedSetDocValues`.
pub struct SingletonSortedSetDocValues<'a> {
    inner: Box<dyn SortedDocValues + 'a>,
    ord: i64,
}

impl<'a> SingletonSortedSetDocValues<'a> {
    /// Creates a multi-valued view over the provided sorted doc values.
    ///
    /// Equivalent to `SingletonSortedSetDocValues(SortedDocValues)`
    /// (`SingletonSortedSetDocValues.java:34-39`).
    ///
    /// # Errors
    ///
    /// `IllegalState("iterator has already been used: docID=...")` when
    /// `inner` is already positioned.
    pub fn new(inner: Box<dyn SortedDocValues + 'a>) -> Result<Self> {
        check_unused_iterator(inner.doc_id())?;
        Ok(Self { inner, ord: -1 })
    }

    /// Returns the wrapped sorted doc values.
    ///
    /// Equivalent to `SingletonSortedSetDocValues.getSortedDocValues()`
    /// (`SingletonSortedSetDocValues.java:41-47`).
    ///
    /// # Errors
    ///
    /// `IllegalState("iterator has already been used: docID=...")` once
    /// the view was advanced.
    pub fn get_sorted_doc_values(&self) -> Result<&dyn SortedDocValues> {
        check_unused_iterator(self.inner.doc_id())?;
        Ok(self.inner.as_ref())
    }
}

impl DocIdSetIterator for SingletonSortedSetDocValues<'_> {
    /// `SingletonSortedSetDocValues` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.index.SingletonSortedSetDocValues",
        )
    }
    fn doc_id(&self) -> i32 {
        self.inner.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        let doc = self.inner.next_doc()?;
        if doc != NO_MORE_DOCS {
            self.ord = self.inner.ord_value()? as i64;
        }
        Ok(doc)
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        let doc = self.inner.advance(target)?;
        if doc != NO_MORE_DOCS {
            self.ord = self.inner.ord_value()? as i64;
        }
        Ok(doc)
    }

    fn cost(&self) -> i64 {
        self.inner.cost()
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        self.inner.into_bit_set(up_to, bit_set, offset)
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        self.inner.doc_id_run_end()
    }
}

impl DocValuesIterator for SingletonSortedSetDocValues<'_> {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        if self.inner.advance_exact(target)? {
            self.ord = self.inner.ord_value()? as i64;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

impl SortedSetDocValues for SingletonSortedSetDocValues<'_> {
    /// `((SingletonSortedSetDocValues) dv).getSortedDocValues()`.
    fn into_singleton<'s>(self: Box<Self>) -> Result<Option<Box<dyn SortedDocValues + 's>>>
    where
        Self: 's,
    {
        check_unused_iterator(self.inner.doc_id())?;
        Ok(Some(self.inner))
    }

    fn is_singleton(&self) -> bool {
        true
    }

    fn next_ord(&mut self) -> Result<i64> {
        Ok(self.ord)
    }

    fn doc_value_count(&self) -> Result<i32> {
        Ok(1)
    }

    fn lookup_ord(&mut self, ord: i64) -> Result<&BytesRef> {
        self.inner.lookup_ord(ord as i32)
    }

    fn get_value_count(&self) -> Result<i64> {
        self.inner.get_value_count().map(|v| v as i64)
    }

    fn lookup_term(&mut self, key: &BytesRef) -> Result<i64> {
        self.inner.lookup_term(key).map(|v| v as i64)
    }

    /// Equivalent to `org.apache.lucene.index.SingletonSortedSetDocValues#termsEnum`.
    ///
    /// `SingletonSortedSetDocValues` does not override `intersect`; the
    /// inherited default runs over this enum, exactly as in Java.
    fn terms_enum(&mut self) -> Result<Box<dyn TermsEnum + '_>> {
        self.inner.terms_enum()
    }

    /// `in.termsEnum()`, for a shared handle.
    fn independent_terms_enum(&self) -> Result<Option<Box<dyn TermsEnum>>> {
        self.inner.independent_terms_enum()
    }
}

// -----------------------------------------------------------------------------
// Box forwarding impls
// -----------------------------------------------------------------------------

/// Forwarding implementations so that `Box<dyn Trait>` can be used wherever
/// `dyn Trait` is expected. This mirrors Java's polymorphic references and
/// avoids manual unboxing at every call site.
impl<T: DocIdSetIterator + ?Sized> DocIdSetIterator for Box<T> {
    /// The boxed iterator's `toString()`: a Java reference has no box.
    fn java_to_string(&self) -> String {
        (**self).java_to_string()
    }

    /// Forwarded: `TwoPhaseIterator.unwrap` tests the boxed iterator itself
    /// (`ConstantScoreBulkScorer.java:54-56` among its callers).
    fn wraps_two_phase_iterator(&self) -> bool {
        (**self).wraps_two_phase_iterator()
    }

    fn doc_id(&self) -> i32 {
        (**self).doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        (**self).next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        (**self).advance(target)
    }

    fn cost(&self) -> i64 {
        (**self).cost()
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        (**self).into_bit_set(up_to, bit_set, offset)
    }

    fn into_array(&mut self, up_to: i32, docs: &mut [i32]) -> Result<usize> {
        (**self).into_array(up_to, docs)
    }

    /// Forwarded as every overridable member is: Java calls the iterator's
    /// own `docIDRunEnd()` (`BlockPostingsEnum` overrides it,
    /// `Lucene104PostingsReader.java:1100-1128`), which the trait default
    /// would hide behind the box.
    fn doc_id_run_end(&mut self) -> Result<i32> {
        (**self).doc_id_run_end()
    }

    /// The box is a Rust handle Java does not have: the boxed iterator is the
    /// one Java's `instanceof` tests.
    fn disi_as_any(&self) -> Option<&dyn std::any::Any> {
        (**self).disi_as_any()
    }

    fn disi_as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        (**self).disi_as_any_mut()
    }

    fn conjunction_parts(&mut self) -> crate::search::conjunction_disi::ConjunctionParts {
        (**self).conjunction_parts()
    }

    fn conjunction_part(
        &mut self,
        part: Option<usize>,
        op: crate::search::conjunction_disi::ConjunctionOp<'_>,
    ) -> Result<i32> {
        (**self).conjunction_part(part, op)
    }

    fn conjunction_confirm(&mut self, two_phase: usize) -> Result<bool> {
        (**self).conjunction_confirm(two_phase)
    }
}

impl<T: DocValuesIterator + ?Sized> DocValuesIterator for Box<T> {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        (**self).advance_exact(target)
    }
}

impl<T: NumericDocValues + ?Sized> NumericDocValues for Box<T> {
    fn long_value(&self) -> Result<i64> {
        (**self).long_value()
    }

    /// Forwarded, so that a call through the box reaches the boxed values'
    /// own `longValues`, as Java's virtual call does (an override such as
    /// `Lucene90DocValuesProducer`'s, or the trait body instantiated for the
    /// concrete type), instead of the trait body over the box, which would
    /// make two dynamic calls per document.
    fn long_values(
        &mut self,
        size: i32,
        docs: &[i32],
        docs_offset: i32,
        values: &mut [i64],
        values_offset: i32,
        default_value: i64,
    ) -> Result<()> {
        (**self).long_values(
            size,
            docs,
            docs_offset,
            values,
            values_offset,
            default_value,
        )
    }

    /// Forwarded, so that a call through the box reaches the boxed values' own
    /// `rangeIntoBitSet`, as Java's virtual call does, instead of the trait
    /// body over the box, which would hide the codec's bulk evaluation behind
    /// one `advance_exact` per document.
    fn range_into_bit_set(
        &mut self,
        from_doc: i32,
        to_doc: i32,
        min_value: i64,
        max_value: i64,
        bit_set: &mut FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        (**self).range_into_bit_set(from_doc, to_doc, min_value, max_value, bit_set, offset)
    }
}

// -----------------------------------------------------------------------------
// Filter adapters
// -----------------------------------------------------------------------------

/// Delegates all methods to a wrapped [`NumericDocValues`].
///
/// Equivalent to `org.apache.lucene.index.FilterNumericDocValues`.
pub struct FilterNumericDocValues {
    inner: Box<dyn NumericDocValues>,
}

impl FilterNumericDocValues {
    /// Creates a filter wrapping the provided numeric doc values.
    pub fn new(inner: Box<dyn NumericDocValues>) -> Self {
        Self { inner }
    }

    /// Returns the wrapped numeric doc values.
    pub fn get_inner(&self) -> &dyn NumericDocValues {
        self.inner.as_ref()
    }
}

impl DocIdSetIterator for FilterNumericDocValues {
    /// `FilterNumericDocValues` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.index.FilterNumericDocValues",
        )
    }
    fn doc_id(&self) -> i32 {
        self.inner.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.inner.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.inner.advance(target)
    }

    fn cost(&self) -> i64 {
        self.inner.cost()
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        self.inner.into_bit_set(up_to, bit_set, offset)
    }
}

impl DocValuesIterator for FilterNumericDocValues {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.inner.advance_exact(target)
    }
}

impl NumericDocValues for FilterNumericDocValues {
    fn long_value(&self) -> Result<i64> {
        self.inner.long_value()
    }
}

/// Delegates all methods to a wrapped [`BinaryDocValues`].
///
/// Equivalent to `org.apache.lucene.index.FilterBinaryDocValues`.
pub struct FilterBinaryDocValues {
    inner: Box<dyn BinaryDocValues>,
}

impl FilterBinaryDocValues {
    /// Creates a filter wrapping the provided binary doc values.
    pub fn new(inner: Box<dyn BinaryDocValues>) -> Self {
        Self { inner }
    }

    /// Returns the wrapped binary doc values.
    pub fn get_inner(&self) -> &dyn BinaryDocValues {
        self.inner.as_ref()
    }
}

impl DocIdSetIterator for FilterBinaryDocValues {
    /// `FilterBinaryDocValues` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.index.FilterBinaryDocValues",
        )
    }
    fn doc_id(&self) -> i32 {
        self.inner.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.inner.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.inner.advance(target)
    }

    fn cost(&self) -> i64 {
        self.inner.cost()
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        self.inner.into_bit_set(up_to, bit_set, offset)
    }
}

impl DocValuesIterator for FilterBinaryDocValues {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.inner.advance_exact(target)
    }
}

impl BinaryDocValues for FilterBinaryDocValues {
    fn binary_value(&self) -> Result<BytesRef> {
        self.inner.binary_value()
    }
}

/// Delegates all methods to a wrapped [`SortedDocValues`].
///
/// Equivalent to `org.apache.lucene.index.FilterSortedDocValues`.
pub struct FilterSortedDocValues {
    inner: Box<dyn SortedDocValues>,
}

impl FilterSortedDocValues {
    /// Creates a filter wrapping the provided sorted doc values.
    pub fn new(inner: Box<dyn SortedDocValues>) -> Self {
        Self { inner }
    }

    /// Returns the wrapped sorted doc values.
    pub fn get_inner(&self) -> &dyn SortedDocValues {
        self.inner.as_ref()
    }
}

impl DocIdSetIterator for FilterSortedDocValues {
    /// `FilterSortedDocValues` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.index.FilterSortedDocValues",
        )
    }
    fn doc_id(&self) -> i32 {
        self.inner.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.inner.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.inner.advance(target)
    }

    fn cost(&self) -> i64 {
        self.inner.cost()
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        self.inner.into_bit_set(up_to, bit_set, offset)
    }
}

impl DocValuesIterator for FilterSortedDocValues {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.inner.advance_exact(target)
    }
}

impl SortedDocValues for FilterSortedDocValues {
    fn ord_value(&self) -> Result<i32> {
        self.inner.ord_value()
    }

    fn get_value_count(&self) -> Result<i32> {
        self.inner.get_value_count()
    }

    fn lookup_ord(&mut self, ord: i32) -> Result<&BytesRef> {
        self.inner.lookup_ord(ord)
    }

    fn lookup_term(&mut self, key: &BytesRef) -> Result<i32> {
        self.inner.lookup_term(key)
    }

    /// Equivalent to `org.apache.lucene.index.FilterSortedDocValues#termsEnum`.
    fn terms_enum(&mut self) -> Result<Box<dyn TermsEnum + '_>> {
        self.inner.terms_enum()
    }

    /// `in.termsEnum()`, for a shared handle.
    fn independent_terms_enum(&self) -> Result<Option<Box<dyn TermsEnum>>> {
        self.inner.independent_terms_enum()
    }

    /// Equivalent to `org.apache.lucene.index.FilterSortedDocValues#intersect`.
    fn intersect(&mut self, automaton: &CompiledAutomaton) -> Result<Box<dyn TermsEnum + '_>> {
        self.inner.intersect(automaton)
    }
}

/// Delegates all methods to a wrapped [`SortedNumericDocValues`].
///
/// Equivalent to `org.apache.lucene.index.FilterSortedNumericDocValues`.
pub struct FilterSortedNumericDocValues {
    inner: Box<dyn SortedNumericDocValues>,
}

impl FilterSortedNumericDocValues {
    /// Creates a filter wrapping the provided sorted-numeric doc values.
    pub fn new(inner: Box<dyn SortedNumericDocValues>) -> Self {
        Self { inner }
    }

    /// Returns the wrapped sorted-numeric doc values.
    pub fn get_inner(&self) -> &dyn SortedNumericDocValues {
        self.inner.as_ref()
    }
}

impl DocIdSetIterator for FilterSortedNumericDocValues {
    /// `FilterSortedNumericDocValues` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.index.FilterSortedNumericDocValues",
        )
    }
    fn doc_id(&self) -> i32 {
        self.inner.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.inner.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.inner.advance(target)
    }

    fn cost(&self) -> i64 {
        self.inner.cost()
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        self.inner.into_bit_set(up_to, bit_set, offset)
    }
}

impl DocValuesIterator for FilterSortedNumericDocValues {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.inner.advance_exact(target)
    }
}

impl SortedNumericDocValues for FilterSortedNumericDocValues {
    fn next_value(&mut self) -> Result<i64> {
        self.inner.next_value()
    }

    fn doc_value_count(&self) -> Result<i32> {
        self.inner.doc_value_count()
    }
}

/// Delegates all methods to a wrapped [`SortedSetDocValues`].
///
/// Equivalent to `org.apache.lucene.index.FilterSortedSetDocValues`.
pub struct FilterSortedSetDocValues {
    inner: Box<dyn SortedSetDocValues>,
}

impl FilterSortedSetDocValues {
    /// Creates a filter wrapping the provided sorted-set doc values.
    pub fn new(inner: Box<dyn SortedSetDocValues>) -> Self {
        Self { inner }
    }

    /// Returns the wrapped sorted-set doc values.
    pub fn get_inner(&self) -> &dyn SortedSetDocValues {
        self.inner.as_ref()
    }
}

impl DocIdSetIterator for FilterSortedSetDocValues {
    /// `FilterSortedSetDocValues` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.index.FilterSortedSetDocValues",
        )
    }
    fn doc_id(&self) -> i32 {
        self.inner.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.inner.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.inner.advance(target)
    }

    fn cost(&self) -> i64 {
        self.inner.cost()
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        self.inner.into_bit_set(up_to, bit_set, offset)
    }
}

impl DocValuesIterator for FilterSortedSetDocValues {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.inner.advance_exact(target)
    }
}

impl SortedSetDocValues for FilterSortedSetDocValues {
    fn next_ord(&mut self) -> Result<i64> {
        self.inner.next_ord()
    }

    fn doc_value_count(&self) -> Result<i32> {
        self.inner.doc_value_count()
    }

    fn lookup_ord(&mut self, ord: i64) -> Result<&BytesRef> {
        self.inner.lookup_ord(ord)
    }

    fn get_value_count(&self) -> Result<i64> {
        self.inner.get_value_count()
    }

    fn lookup_term(&mut self, key: &BytesRef) -> Result<i64> {
        self.inner.lookup_term(key)
    }

    /// Equivalent to `org.apache.lucene.index.FilterSortedSetDocValues#termsEnum`.
    fn terms_enum(&mut self) -> Result<Box<dyn TermsEnum + '_>> {
        self.inner.terms_enum()
    }

    /// `in.termsEnum()`, for a shared handle.
    fn independent_terms_enum(&self) -> Result<Option<Box<dyn TermsEnum>>> {
        self.inner.independent_terms_enum()
    }

    /// Equivalent to `org.apache.lucene.index.FilterSortedSetDocValues#intersect`.
    fn intersect(&mut self, automaton: &CompiledAutomaton) -> Result<Box<dyn TermsEnum + '_>> {
        self.inner.intersect(automaton)
    }
}

// -----------------------------------------------------------------------------
// Empty doc-values producer
// -----------------------------------------------------------------------------

/// Abstract base class implementing a [`DocValuesProducer`] that has no doc values.
///
/// Equivalent to `org.apache.lucene.index.EmptyDocValuesProducer`
/// (`index/EmptyDocValuesProducer.java:22-70`). Every member throws
/// `UnsupportedOperationException` there: the class only exists so that an
/// anonymous subclass overrides the one getter it serves. Here every member
/// returns [`LuceneErrorKind::UnsupportedOperation`](crate::error::LuceneErrorKind::UnsupportedOperation) for the same reason; a Rust
/// producer that serves one kind of values implements [`DocValuesProducer`]
/// itself.
#[derive(Debug, Default, Clone, Copy)]
pub struct EmptyDocValuesProducer;

impl EmptyDocValuesProducer {
    /// The `UnsupportedOperationException` every member throws.
    fn unsupported(method: &str) -> LuceneError {
        // `throw new UnsupportedOperationException()`: no message.
        let _ = method;
        LuceneError::unsupported_operation(String::new())
    }
}

impl DocValuesProducer for EmptyDocValuesProducer {
    /// Equivalent to `EmptyDocValuesProducer.getNumeric(FieldInfo)`
    /// (`index/EmptyDocValuesProducer.java:29-32`).
    ///
    /// # Errors
    ///
    /// Always returns [`LuceneErrorKind::UnsupportedOperation`](crate::error::LuceneErrorKind::UnsupportedOperation).
    fn get_numeric(&self, _field: &FieldInfo) -> Result<Option<Box<dyn NumericDocValues>>> {
        let values: Result<Box<dyn NumericDocValues>> = { Err(Self::unsupported("getNumeric")) };
        Ok(Some(values?))
    }

    /// Equivalent to `EmptyDocValuesProducer.getBinary(FieldInfo)`
    /// (`index/EmptyDocValuesProducer.java:34-37`).
    ///
    /// # Errors
    ///
    /// Always returns [`LuceneErrorKind::UnsupportedOperation`](crate::error::LuceneErrorKind::UnsupportedOperation).
    fn get_binary(&self, _field: &FieldInfo) -> Result<Option<Box<dyn BinaryDocValues>>> {
        let values: Result<Box<dyn BinaryDocValues>> = { Err(Self::unsupported("getBinary")) };
        Ok(Some(values?))
    }

    /// Equivalent to `EmptyDocValuesProducer.getSorted(FieldInfo)`
    /// (`index/EmptyDocValuesProducer.java:39-42`).
    ///
    /// # Errors
    ///
    /// Always returns [`LuceneErrorKind::UnsupportedOperation`](crate::error::LuceneErrorKind::UnsupportedOperation).
    fn get_sorted(&self, _field: &FieldInfo) -> Result<Option<Box<dyn SortedDocValues>>> {
        let values: Result<Box<dyn SortedDocValues>> = { Err(Self::unsupported("getSorted")) };
        Ok(Some(values?))
    }

    /// Equivalent to `EmptyDocValuesProducer.getSortedNumeric(FieldInfo)`
    /// (`index/EmptyDocValuesProducer.java:44-47`).
    ///
    /// # Errors
    ///
    /// Always returns [`LuceneErrorKind::UnsupportedOperation`](crate::error::LuceneErrorKind::UnsupportedOperation).
    fn get_sorted_numeric(
        &self,
        _field: &FieldInfo,
    ) -> Result<Option<Box<dyn SortedNumericDocValues>>> {
        let values: Result<Box<dyn SortedNumericDocValues>> =
            { Err(Self::unsupported("getSortedNumeric")) };
        Ok(Some(values?))
    }

    /// Equivalent to `EmptyDocValuesProducer.getSortedSet(FieldInfo)`
    /// (`index/EmptyDocValuesProducer.java:49-52`).
    ///
    /// # Errors
    ///
    /// Always returns [`LuceneErrorKind::UnsupportedOperation`](crate::error::LuceneErrorKind::UnsupportedOperation).
    fn get_sorted_set(&self, _field: &FieldInfo) -> Result<Option<Box<dyn SortedSetDocValues>>> {
        let values: Result<Box<dyn SortedSetDocValues>> =
            { Err(Self::unsupported("getSortedSet")) };
        Ok(Some(values?))
    }

    /// Equivalent to `EmptyDocValuesProducer.getSkipper(FieldInfo)`
    /// (`index/EmptyDocValuesProducer.java:54-57`).
    ///
    /// # Errors
    ///
    /// Always returns [`LuceneErrorKind::UnsupportedOperation`](crate::error::LuceneErrorKind::UnsupportedOperation).
    fn get_skipper(&self, _field: &FieldInfo) -> Result<Option<Box<dyn DocValuesSkipper>>> {
        Err(Self::unsupported("getSkipper"))
    }

    /// Equivalent to `EmptyDocValuesProducer.checkIntegrity()`
    /// (`index/EmptyDocValuesProducer.java:59-62`).
    ///
    /// # Errors
    ///
    /// Always returns [`LuceneErrorKind::UnsupportedOperation`](crate::error::LuceneErrorKind::UnsupportedOperation).
    fn check_integrity(&self) -> Result<()> {
        Err(Self::unsupported("checkIntegrity"))
    }

    /// Inherited from `DocValuesProducer.getMergeInstance()`, which returns
    /// `this`.
    fn get_merge_instance(&self) -> Result<Box<dyn DocValuesProducer>> {
        Ok(Box::new(*self))
    }

    /// Equivalent to `EmptyDocValuesProducer.close()`
    /// (`index/EmptyDocValuesProducer.java:64-68`).
    ///
    /// # Errors
    ///
    /// Always returns [`LuceneErrorKind::UnsupportedOperation`](crate::error::LuceneErrorKind::UnsupportedOperation).
    fn close(&self) -> Result<()> {
        Err(Self::unsupported("close"))
    }
}

// -----------------------------------------------------------------------------
// Ordinal map
// -----------------------------------------------------------------------------

/// Maps per-segment ordinals to/from global ordinal space.
///
/// Equivalent to `org.apache.lucene.index.OrdinalMap`.
///
/// This is a costly operation that merge-sorts all terms. It is better to operate
/// in segment-private ordinal space when possible.
pub struct OrdinalMap {
    /// Cache key of the reader this map was built for, `None` for Java's
    /// `null`.
    ///
    /// Equivalent to the public final field `OrdinalMap.owner`
    /// (`OrdinalMap.java:183`).
    pub owner: Option<CacheKey>,
    value_count: i64,
    global_ord_deltas: Box<dyn LongValues + Send + Sync>,
    first_segments: Box<dyn LongValues + Send + Sync>,
    segment_to_global_ords: Vec<Box<dyn LongValues + Send + Sync>>,
    segment_map: SegmentMap,
    /// Heap cost accumulated while building, the way Java accumulates it into
    /// its `final long ramBytesUsed` field (`OrdinalMap.java:334-397`).
    ram_bytes_used: i64,
}

impl Debug for OrdinalMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrdinalMap")
            .field("value_count", &self.value_count)
            .field("segment_map", &self.segment_map)
            .field("num_segments", &self.segment_to_global_ords.len())
            .finish()
    }
}

impl OrdinalMap {
    /// Build an ordinal map using the value counts of each [`SortedDocValues`]
    /// instance as weights.
    ///
    /// Equivalent to `OrdinalMap.build(IndexReader.CacheKey, SortedDocValues[], float)`
    /// (`OrdinalMap.java:127-137`); `owner` is `None` for Java's `null`.
    pub fn build_sorted(
        owner: Option<CacheKey>,
        values: &mut [Box<dyn SortedDocValues>],
        acceptable_overhead_ratio: f32,
    ) -> Result<Self> {
        let mut subs: Vec<Box<dyn TermsEnum + '_>> = Vec::with_capacity(values.len());
        let mut weights = Vec::with_capacity(values.len());
        // `subs[i] = dv.termsEnum(); weights[i] = dv.getValueCount();`: the
        // caller keeps `values`, as Java's caller keeps its array.
        for dv in values.iter_mut() {
            let weight = dv.get_value_count()? as i64;
            subs.push(dv.terms_enum()?);
            weights.push(weight);
        }
        Self::build(owner, subs, &weights, acceptable_overhead_ratio)
    }

    /// Build an ordinal map using the value counts of each [`SortedSetDocValues`]
    /// instance as weights.
    ///
    /// Equivalent to `OrdinalMap.build(IndexReader.CacheKey, SortedSetDocValues[], float)`
    /// (`OrdinalMap.java:145-155`); `owner` is `None` for Java's `null`.
    pub fn build_sorted_set(
        owner: Option<CacheKey>,
        values: &mut [Box<dyn SortedSetDocValues>],
        acceptable_overhead_ratio: f32,
    ) -> Result<Self> {
        let mut subs: Vec<Box<dyn TermsEnum + '_>> = Vec::with_capacity(values.len());
        let mut weights = Vec::with_capacity(values.len());
        // `subs[i] = dv.termsEnum(); weights[i] = dv.getValueCount();`: the
        // caller keeps `values`, as Java's caller keeps its array.
        for dv in values.iter_mut() {
            let weight = dv.get_value_count()?;
            subs.push(dv.terms_enum()?);
            weights.push(weight);
        }
        Self::build(owner, subs, &weights, acceptable_overhead_ratio)
    }

    /// Build an ordinal map that maps ords to/from a merged space from `subs`.
    ///
    /// Equivalent to `OrdinalMap.build(IndexReader.CacheKey, TermsEnum[], long[], float)`
    /// (`OrdinalMap.java:167-177`); `owner`, `None` for Java's `null`, is kept
    /// in [`owner`](Self::owner).
    ///
    /// `subs` must support [`TermsEnum::ord`]. They need not be dense (for example,
    /// they may be filtered terms enums).
    pub fn build(
        owner: Option<CacheKey>,
        subs: Vec<Box<dyn TermsEnum + '_>>,
        weights: &[i64],
        acceptable_overhead_ratio: f32,
    ) -> Result<Self> {
        if subs.len() != weights.len() {
            return Err(LuceneError::illegal_argument(
                "subs and weights must have the same length".to_string(),
            ));
        }

        // Enums are not sorted, so sort them to save memory.
        let segment_map = SegmentMap::new(weights);
        let num_subs = subs.len();

        // Even though an overhead ratio is accepted, these two are kept COMPACT
        // since they only resolve values given a global ord, which is slow
        // anyway.
        let page_size = PackedLongValues::DEFAULT_PAGE_SIZE as usize;
        let mut global_ord_deltas =
            PackedLongValues::monotonic_builder(page_size, PackedInts::COMPACT)?;
        let mut first_segments = PackedLongValues::packed_builder(page_size, PackedInts::COMPACT)?;
        let mut first_segment_bits = 0i64;
        let mut ord_deltas = Vec::with_capacity(num_subs);
        for _ in 0..num_subs {
            ord_deltas.push(PackedLongValues::monotonic_builder(
                page_size,
                acceptable_overhead_ratio,
            )?);
        }
        let mut ord_delta_bits = vec![0i64; num_subs];
        let mut segment_ords = vec![0i64; num_subs];

        let mut subs: Vec<Option<Box<dyn TermsEnum + '_>>> = subs.into_iter().map(Some).collect();
        let mut queue = PriorityQueue::new(num_subs, TermsEnumIndexComparator)?;
        for i in 0..num_subs {
            let old_index = segment_map.new_to_old(i);
            // `segmentMap.newToOld` is a permutation: each enum is taken once.
            let terms_enum = subs[old_index]
                .take()
                .expect("INVARIANT: segmentMap.newToOld is a permutation");
            let mut tei = TermsEnumIndex::new(terms_enum, i);
            if tei.next()?.is_some() {
                queue.add(tei);
            }
        }

        // PERF: one state per build, refilled per global ordinal
        // (`OrdinalMap.java:277, 282`).
        let mut top_state = TermsEnumIndexState::default();
        let mut global_ord = 0i64;
        while queue.size() > 0 {
            top_state.copy_from(queue.top().unwrap());
            let mut first_segment_index = usize::MAX;
            let mut global_ord_delta = i64::MAX;

            // Advance past this term, recording the per-segment ord deltas.
            loop {
                let mut top = queue.pop().unwrap();
                // Java reads `top.termsEnum.ord()`; every wrapper here was
                // built over an enum, so the `None` arm is unreachable.
                let segment_ord = top
                    .terms_enum()
                    .ok_or_else(|| {
                        LuceneError::illegal_state(
                            "INVARIANT: OrdinalMap wraps every segment's terms enum".to_string(),
                        )
                    })?
                    .ord()?;
                let segment_index = top.sub_index();
                let delta = global_ord - segment_ord;
                // The least segment where the term occurs: when the first
                // segment holds most (or all) values, this saves memory.
                if segment_index < first_segment_index {
                    first_segment_index = segment_index;
                    global_ord_delta = delta;
                }
                ord_delta_bits[segment_index] |= delta;

                // For each per-segment ord, map it back to the global term; the
                // loop covers enums whose ordinals are not compact.
                debug_assert!(segment_ords[segment_index] <= segment_ord);
                loop {
                    ord_deltas[segment_index].add(delta)?;
                    segment_ords[segment_index] += 1;
                    if segment_ords[segment_index] > segment_ord {
                        break;
                    }
                }

                let advanced = top.next()?.is_some();
                if advanced {
                    queue.add(top);
                }

                match queue.top() {
                    Some(next_top) if next_top.term_equals(&top_state) => continue,
                    _ => break,
                }
            }

            // For each unique term, mark the first segment index/delta where
            // it occurs.
            first_segments.add(first_segment_index as i64)?;
            first_segment_bits |= first_segment_index as i64;
            global_ord_deltas.add(global_ord_delta)?;
            global_ord += 1;
        }

        let mut ram_bytes_used = ORDINAL_MAP_BASE_RAM_BYTES_USED + segment_map.ram_bytes_used();
        let value_count = global_ord;

        // When the first segment holds every global ord, the first segment
        // indices and global ord deltas are all zeroes.
        let (global_ord_deltas, first_segments): (
            Box<dyn LongValues + Send + Sync>,
            Box<dyn LongValues + Send + Sync>,
        ) = if num_subs > 0 && ord_delta_bits[0] == 0 && first_segment_bits == 0 {
            (Box::new(ZeroesLongValues), Box::new(ZeroesLongValues))
        } else {
            let packed_first_segments = first_segments.build()?;
            let packed_global_ord_deltas = global_ord_deltas.build()?;
            ram_bytes_used +=
                packed_first_segments.ram_bytes_used() + packed_global_ord_deltas.ram_bytes_used();
            (
                Box::new(packed_global_ord_deltas),
                Box::new(packed_first_segments),
            )
        };

        // `ordDeltas` is typically the bottleneck, so see what can make it
        // faster.
        let mut segment_to_global_ords: Vec<Box<dyn LongValues + Send + Sync>> =
            Vec::with_capacity(num_subs);
        ram_bytes_used += RamUsageEstimator::align_object_size(
            RamUsageEstimator::NUM_BYTES_ARRAY_HEADER
                + RamUsageEstimator::NUM_BYTES_OBJECT_REF * num_subs as i64,
        );
        for (i, builder) in ord_deltas.into_iter().enumerate() {
            let deltas = builder.build()?;
            if ord_delta_bits[i] == 0 {
                // Segment ords perfectly match global ordinals, likely for low
                // cardinalities and large segments.
                segment_to_global_ords.push(Box::new(IdentityLongValues));
            } else {
                let bits_required = if ord_delta_bits[i] < 0 {
                    64
                } else {
                    PackedInts::bits_required(ord_delta_bits[i])?
                };
                let monotonic_bits = deltas.ram_bytes_used() * 8;
                let packed_bits = i64::from(bits_required) * deltas.size();
                // Java compares the `long` with a `float` product, so both
                // sides are `float`s.
                if deltas.size() <= i64::from(i32::MAX)
                    && (packed_bits as f32)
                        <= (monotonic_bits as f32) * (1.0 + acceptable_overhead_ratio)
                {
                    // Monotonic compression mostly adds overhead: keep the
                    // mapping in plain packed ints.
                    let size = deltas.size() as i32;
                    let mut new_deltas =
                        PackedInts::get_mutable(size, bits_required, acceptable_overhead_ratio)?;
                    let mut it = deltas.iterator();
                    for ord in 0..size {
                        new_deltas.set(ord, it.next_value());
                    }
                    debug_assert!(!it.has_next());
                    ram_bytes_used += new_deltas.ram_bytes_used();
                    segment_to_global_ords.push(Box::new(PackedDeltaLongValues(new_deltas)));
                } else {
                    ram_bytes_used += deltas.ram_bytes_used();
                    segment_to_global_ords.push(Box::new(MonotonicDeltaLongValues(deltas)));
                }
                ram_bytes_used += DELTA_LONG_VALUES_SHALLOW_RAM_BYTES_USED;
            }
        }

        Ok(Self {
            owner,
            value_count,
            global_ord_deltas,
            first_segments,
            segment_to_global_ords,
            segment_map,
            ram_bytes_used,
        })
    }

    /// Returns a [`LongValues`] instance that maps segment ordinals to global
    /// ordinals for the given segment number.
    pub fn get_global_ords(&self, segment_index: usize) -> &dyn LongValues {
        let new_index = self.segment_map.old_to_new(segment_index);
        self.segment_to_global_ords[new_index].as_ref()
    }

    /// Returns the ordinal of the first segment that contains the given global
    /// ordinal.
    pub fn get_first_segment_ord(&self, global_ord: i64) -> i64 {
        global_ord - self.global_ord_deltas.get(global_ord)
    }

    /// Returns the original segment index of the first segment that contains the
    /// given global ordinal.
    pub fn get_first_segment_number(&self, global_ord: i64) -> usize {
        let new_index = self.first_segments.get(global_ord) as usize;
        self.segment_map.new_to_old(new_index)
    }

    /// Returns the total number of unique values in global ordinal space.
    pub fn get_value_count(&self) -> i64 {
        self.value_count
    }
    /// Returns the map from global ordinal to the index of the first segment
    /// holding it, in the weight-sorted segment order.
    ///
    /// Equivalent to reading the package-private `firstSegments` field
    /// (`OrdinalMap.java`); public here so the tests of the `index` package
    /// can read it.
    pub fn first_segments(&self) -> &(dyn LongValues + Send + Sync) {
        self.first_segments.as_ref()
    }

    /// Returns the map from global ordinal to the delta to its first
    /// segment's ordinal.
    ///
    /// Equivalent to reading the package-private `globalOrdDeltas` field
    /// (`OrdinalMap.java`); public here so the tests of the `index` package
    /// can read it.
    pub fn global_ord_deltas(&self) -> &(dyn LongValues + Send + Sync) {
        self.global_ord_deltas.as_ref()
    }

    /// Returns, for every segment in the weight-sorted order, the map from
    /// segment ordinal to global ordinal.
    ///
    /// Equivalent to reading the package-private `segmentToGlobalOrds` field
    /// (`OrdinalMap.java:193`); public so that the test framework can model
    /// the Java object.
    pub fn segment_to_global_ords(&self) -> &[Box<dyn LongValues + Send + Sync>] {
        &self.segment_to_global_ords
    }

    /// Returns `segmentMap.newToOld`, the segments by descending weight.
    ///
    /// Equivalent to reading the private field `SegmentMap.newToOld`
    /// (`OrdinalMap.java:97`); public so that the test framework can model
    /// the Java object.
    pub fn segment_map_new_to_old(&self) -> &[i32] {
        &self.segment_map.new_to_old
    }

    /// Returns `segmentMap.oldToNew`, the inverse of `newToOld`.
    ///
    /// Equivalent to reading the private field `SegmentMap.oldToNew`
    /// (`OrdinalMap.java:97`); public so that the test framework can model
    /// the Java object.
    pub fn segment_map_old_to_new(&self) -> &[i32] {
        &self.segment_map.old_to_new
    }
}

/// Segment ordering by descending weight.
///
/// Equivalent to `OrdinalMap.SegmentMap`, whose two maps are `int[]`.
#[derive(Debug)]
struct SegmentMap {
    new_to_old: Vec<i32>,
    old_to_new: Vec<i32>,
}

/// Shallow size of an `OrdinalMap` instance.
///
/// Equivalent to `OrdinalMap.BASE_RAM_BYTES_USED`, which is
/// `RamUsageEstimator.shallowSizeOfInstance(OrdinalMap.class)`. Running that
/// expression against `lucene-core-10.5.0.jar` prints 48, so 48 is the value
/// Java starts its accumulation from.
const ORDINAL_MAP_BASE_RAM_BYTES_USED: i64 = 48;

/// Shallow size of a `SegmentMap` instance.
///
/// Equivalent to `OrdinalMap.SegmentMap.BASE_RAM_BYTES_USED`;
/// `RamUsageEstimator.shallowSizeOfInstance(OrdinalMap$SegmentMap.class)` prints
/// 24 against `lucene-core-10.5.0.jar`.
const SEGMENT_MAP_BASE_RAM_BYTES_USED: i64 = 24;

/// Shallow size of the per-segment ordinal mapper.
///
/// Java adds `RamUsageEstimator.shallowSizeOf(segmentToGlobalOrds[i])` for each
/// segment whose ordinals are not the identity (`OrdinalMap.java:393`); the
/// instance it sizes is an anonymous `LongValues` holding one reference, the
/// deltas it reads, which this port's [`PackedDeltaLongValues`] and
/// [`MonotonicDeltaLongValues`] hold too.
const DELTA_LONG_VALUES_SHALLOW_RAM_BYTES_USED: i64 = RamUsageEstimator::align_object_size(
    RamUsageEstimator::NUM_BYTES_OBJECT_HEADER + RamUsageEstimator::NUM_BYTES_OBJECT_REF,
);

impl Accountable for SegmentMap {
    /// Equivalent to `OrdinalMap.SegmentMap.ramBytesUsed()`: the shallow size
    /// plus `RamUsageEstimator.sizeOf` of both `int[]` maps.
    fn ram_bytes_used(&self) -> i64 {
        SEGMENT_MAP_BASE_RAM_BYTES_USED
            + RamUsageEstimator::size_of_int(&self.new_to_old)
            + RamUsageEstimator::size_of_int(&self.old_to_new)
    }

    /// `OrdinalMap.SegmentMap` does not override `toString()`, so Java renders
    /// it as `Object.toString()` does, with the binary class name.
    fn accountable_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string(
            "org.apache.lucene.index.OrdinalMap$SegmentMap",
            self,
        )
    }
}

impl Accountable for OrdinalMap {
    /// Equivalent to `OrdinalMap.ramBytesUsed()`, which returns the total
    /// accumulated while the map was built: the deltas live in monotonic
    /// `PackedLongValues`, or in a `PackedInts.Mutable` when plain packing
    /// costs no more, as Java chooses (`OrdinalMap.java:334-397`).
    fn ram_bytes_used(&self) -> i64 {
        self.ram_bytes_used
    }

    /// Equivalent to `OrdinalMap.getChildResources()` (`OrdinalMap.java:431-438`):
    /// `Accountables.namedAccountable("segment map", segmentMap)` and, as its
    /// own comment notes, nothing for the ordinal maps, whose build-time
    /// optimisations make them hard to describe.
    fn child_resources(&self) -> Vec<Box<dyn Accountable + '_>> {
        vec![Box::new(crate::util::Accountables::named_accountable_of(
            "segment map",
            &self.segment_map,
        ))]
    }
}

impl SegmentMap {
    /// Equivalent to `SegmentMap(long[])`: `newToOld` lists the segments by
    /// descending weight — Java's `InPlaceMergeSorter` is stable, and so is
    /// `sort_by` — and `oldToNew` is its inverse.
    fn new(weights: &[i64]) -> Self {
        let mut new_to_old: Vec<i32> = (0..weights.len() as i32).collect();
        new_to_old.sort_by(|&a, &b| weights[b as usize].cmp(&weights[a as usize]));
        let mut old_to_new = vec![0i32; weights.len()];
        for (new, &old) in new_to_old.iter().enumerate() {
            old_to_new[old as usize] = new as i32;
        }
        // `assert Arrays.equals(newToOld, inverse(oldToNew))`.
        debug_assert!({
            let mut inverse = vec![0i32; old_to_new.len()];
            for (old, &new) in old_to_new.iter().enumerate() {
                inverse[new as usize] = old as i32;
            }
            inverse == new_to_old
        });
        Self {
            new_to_old,
            old_to_new,
        }
    }

    fn new_to_old(&self, segment: usize) -> usize {
        self.new_to_old[segment] as usize
    }

    fn old_to_new(&self, segment: usize) -> usize {
        self.old_to_new[segment] as usize
    }
}

/// Priority queue ordering for [`TermsEnumIndex`] by current term.
struct TermsEnumIndexComparator;

impl<'a> PriorityQueueComparator<TermsEnumIndex<'a>> for TermsEnumIndexComparator {
    fn less_than(&self, a: &TermsEnumIndex<'a>, b: &TermsEnumIndex<'a>) -> bool {
        // `compare_term_to` already sorts exhausted enums last, so no separate
        // emptiness check is needed here.
        a.compare_term_to(b) == Ordering::Less
    }
}

/// The anonymous `LongValues` of `OrdinalMap` over plain packed deltas:
/// `ord + newDeltas.get((int) ord)` (`OrdinalMap.java:376-382`), the Java
/// class `OrdinalMap$1`.
pub struct PackedDeltaLongValues(Box<dyn crate::util::packed::PackedIntsMutable>);

impl PackedDeltaLongValues {
    /// Returns the deltas, the anonymous class's captured `newDeltas`; public
    /// so that the test framework can model the Java object.
    pub fn deltas(&self) -> &dyn crate::util::packed::PackedIntsMutable {
        self.0.as_ref()
    }
}

impl LongValues for PackedDeltaLongValues {
    fn get(&self, index: i64) -> i64 {
        index + self.0.get(index as i32)
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
}

/// The anonymous `LongValues` of `OrdinalMap` over monotonic deltas:
/// `ord + deltas.get(ord)` (`OrdinalMap.java:385-391`), the Java class
/// `OrdinalMap$2`.
pub struct MonotonicDeltaLongValues(crate::util::packed::MonotonicLongValues);

impl MonotonicDeltaLongValues {
    /// Returns the deltas, the anonymous class's captured `deltas`; public so
    /// that the test framework can model the Java object.
    pub fn deltas(&self) -> &crate::util::packed::MonotonicLongValues {
        &self.0
    }
}

impl LongValues for MonotonicDeltaLongValues {
    fn get(&self, index: i64) -> i64 {
        index + LongValues::get(&self.0, index)
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
}

// -----------------------------------------------------------------------------
// Sorted doc-values terms enums
// -----------------------------------------------------------------------------

/// The reference a [`SortedDocValuesTermsEnum`] or [`SortedSetDocValuesTermsEnum`]
/// holds to the values it walks, as Java's terms enums hold their `values`
/// field.
///
/// `&mut V` is the borrow [`SortedDocValues::terms_enum`] lends; `Box<V>` is
/// values the enum alone holds; `Rc<RefCell<Box<V>>>` and
/// `Arc<Mutex<Box<V>>>` are one values object shared with another user, which
/// Java shares by reference (`TermOrdValComparator.java:273`,
/// `DocValuesRewriteMethod.java:104`).
pub trait DocValuesRef {
    /// The doc values referred to.
    type Values: ?Sized;

    /// The values, for the duration of one call on them.
    fn values(&mut self) -> impl std::ops::DerefMut<Target = Self::Values> + '_;
}

impl<V: ?Sized> DocValuesRef for &mut V {
    type Values = V;

    fn values(&mut self) -> impl std::ops::DerefMut<Target = V> + '_ {
        &mut **self
    }
}

impl<V: ?Sized> DocValuesRef for Box<V> {
    type Values = V;

    fn values(&mut self) -> impl std::ops::DerefMut<Target = V> + '_ {
        &mut **self
    }
}

/// One values object shared with another user across threads, which Java
/// shares by reference (`DocValuesRewriteMethod.java:104`), locked for each
/// call. Java has no lock poisoning, so a poisoned lock continues with the
/// values it guards.
impl<V: ?Sized> DocValuesRef for std::sync::Arc<std::sync::Mutex<Box<V>>> {
    type Values = V;

    fn values(&mut self) -> impl std::ops::DerefMut<Target = V> + '_ {
        LockedValues(
            self.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

/// The values behind a locked [`DocValuesRef`].
struct LockedValues<'a, V: ?Sized>(std::sync::MutexGuard<'a, Box<V>>);

impl<V: ?Sized> std::ops::Deref for LockedValues<'_, V> {
    type Target = V;

    fn deref(&self) -> &V {
        &self.0
    }
}

impl<V: ?Sized> std::ops::DerefMut for LockedValues<'_, V> {
    fn deref_mut(&mut self) -> &mut V {
        &mut self.0
    }
}

impl<V: ?Sized> DocValuesRef for std::rc::Rc<std::cell::RefCell<Box<V>>> {
    type Values = V;

    /// The shared object, borrowed for the call: two users of it never call
    /// it at the same time, as in Java's single-threaded use.
    fn values(&mut self) -> impl std::ops::DerefMut<Target = V> + '_ {
        std::cell::RefMut::map(self.borrow_mut(), |values| &mut **values)
    }
}

/// Implements a [`TermsEnum`] wrapping a provided [`SortedDocValues`].
///
/// Equivalent to `org.apache.lucene.index.SortedDocValuesTermsEnum`.
///
/// Java's class holds a reference to the values it wraps. `P` is that
/// reference ([`DocValuesRef`]): `&mut V` for the enum [`SortedDocValues::terms_enum`] lends over its
/// own values, or `Box<V>` for one that keeps values nobody else holds.
pub struct SortedDocValuesTermsEnum<P> {
    values: P,
    current_ord: i64,
    scratch: BytesRefBuilder,
    atts: AttributeSource,
}

impl<P> SortedDocValuesTermsEnum<P>
where
    P: DocValuesRef,
    P::Values: SortedDocValues,
{
    /// Creates a new terms enum over the provided sorted doc values.
    ///
    /// Equivalent to `new SortedDocValuesTermsEnum(SortedDocValues values)`.
    #[allow(clippy::new_ret_no_self)]
    pub fn new<'a>(values: P) -> Box<dyn TermsEnum + 'a>
    where
        P: 'a,
    {
        Box::new(SortedDocValuesTermsEnum {
            values,
            current_ord: -1,
            scratch: BytesRefBuilder::new(),
            atts: AttributeSource::new(),
        })
    }
}

impl<P> std::fmt::Display for SortedDocValuesTermsEnum<P> {
    /// `org.apache.lucene.index.SortedDocValuesTermsEnum` declares no
    /// `toString()`, so `java.lang.Object`'s applies.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&crate::index::index_reader::java_object_to_string(
            "org.apache.lucene.index.SortedDocValuesTermsEnum",
            self,
        ))
    }
}

impl<P> TermsEnum for SortedDocValuesTermsEnum<P>
where
    P: DocValuesRef,
    P::Values: SortedDocValues,
{
    fn attributes(&mut self) -> &mut AttributeSource {
        &mut self.atts
    }

    fn seek_ceil(&mut self, text: &BytesRef) -> Result<SeekStatus> {
        let ord = self.values.values().lookup_term(text)?;
        if ord >= 0 {
            self.current_ord = ord as i64;
            self.scratch.copy_ref(text);
            Ok(SeekStatus::FOUND)
        } else {
            self.current_ord = -ord as i64 - 1;
            let value_count = self.values.values().get_value_count()? as i64;
            if self.current_ord == value_count {
                Ok(SeekStatus::END)
            } else {
                let mut values = self.values.values();
                let term = values.lookup_ord(self.current_ord as i32)?;
                self.scratch.copy_ref(term);
                Ok(SeekStatus::NOT_FOUND)
            }
        }
    }

    fn seek_exact(&mut self, text: &BytesRef) -> Result<bool> {
        let ord = self.values.values().lookup_term(text)?;
        if ord >= 0 {
            self.current_ord = ord as i64;
            self.scratch.copy_ref(text);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn seek_ord(&mut self, ord: i64) -> Result<()> {
        // `assert ord >= 0 && ord < values.getValueCount(); currentOrd = (int) ord;`
        // (`SortedDocValuesTermsEnum.java:67-71`): no check without assertions.
        debug_assert!(ord >= 0 && ord < i64::from(self.values.values().get_value_count()?));
        let ord = ord as i32;
        self.current_ord = i64::from(ord);
        let mut values = self.values.values();
        let term = values.lookup_ord(ord)?;
        self.scratch.copy_ref(term);
        Ok(())
    }

    fn term(&self) -> Result<Option<&BytesRef>> {
        Ok(Some(self.scratch.get_ref()))
    }

    fn ord(&self) -> Result<i64> {
        Ok(self.current_ord)
    }

    fn doc_freq(&mut self) -> Result<i32> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn total_term_freq(&mut self) -> Result<i64> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn postings(
        &mut self,
        _reuse: Option<Box<dyn PostingsEnum>>,
        _flags: i32,
    ) -> Result<Option<Box<dyn PostingsEnum>>> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn impacts(&mut self, _flags: i32) -> Result<Box<dyn ImpactsEnum>> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn seek_term_state(&mut self, _text: &BytesRef, state: &dyn TermState) -> Result<()> {
        debug_assert!(state.as_any().is::<OrdTermState>());
        let state = state
            .as_any()
            .downcast_ref::<OrdTermState>()
            .ok_or_else(ord_term_state_cast_error)?;
        self.seek_ord(state.ord)
    }

    fn term_state(&mut self) -> Result<Box<dyn TermState>> {
        Ok(Box::new(OrdTermState {
            ord: self.current_ord,
        }))
    }

    fn next(&mut self) -> Result<Option<&BytesRef>> {
        self.current_ord += 1;
        let value_count = self.values.values().get_value_count()? as i64;
        if self.current_ord >= value_count {
            return Ok(None);
        }
        let mut values = self.values.values();
        let term = values.lookup_ord(self.current_ord as i32)?;
        self.scratch.copy_ref(term);
        Ok(Some(self.scratch.get_ref()))
    }
}

/// Implements a [`TermsEnum`] wrapping a provided [`SortedSetDocValues`].
///
/// Equivalent to `org.apache.lucene.index.SortedSetDocValuesTermsEnum`.
///
/// Java's class holds a reference to the values it wraps. `P` is that
/// reference ([`DocValuesRef`]): `&mut V` for the enum [`SortedSetDocValues::terms_enum`] lends over its
/// own values, or `Box<V>` for one that keeps values nobody else holds.
pub struct SortedSetDocValuesTermsEnum<P> {
    values: P,
    current_ord: i64,
    scratch: BytesRefBuilder,
    atts: AttributeSource,
}

impl<P> SortedSetDocValuesTermsEnum<P>
where
    P: DocValuesRef,
    P::Values: SortedSetDocValues,
{
    /// Creates a new terms enum over the provided sorted-set doc values.
    ///
    /// Equivalent to `new SortedSetDocValuesTermsEnum(SortedSetDocValues values)`.
    #[allow(clippy::new_ret_no_self)]
    pub fn new<'a>(values: P) -> Box<dyn TermsEnum + 'a>
    where
        P: 'a,
    {
        Box::new(SortedSetDocValuesTermsEnum {
            values,
            current_ord: -1,
            scratch: BytesRefBuilder::new(),
            atts: AttributeSource::new(),
        })
    }
}

impl<P> std::fmt::Display for SortedSetDocValuesTermsEnum<P> {
    /// `org.apache.lucene.index.SortedSetDocValuesTermsEnum` declares no
    /// `toString()`, so `java.lang.Object`'s applies.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&crate::index::index_reader::java_object_to_string(
            "org.apache.lucene.index.SortedSetDocValuesTermsEnum",
            self,
        ))
    }
}

impl<P> TermsEnum for SortedSetDocValuesTermsEnum<P>
where
    P: DocValuesRef,
    P::Values: SortedSetDocValues,
{
    fn attributes(&mut self) -> &mut AttributeSource {
        &mut self.atts
    }

    fn seek_ceil(&mut self, text: &BytesRef) -> Result<SeekStatus> {
        let ord = self.values.values().lookup_term(text)?;
        if ord >= 0 {
            self.current_ord = ord;
            self.scratch.copy_ref(text);
            Ok(SeekStatus::FOUND)
        } else {
            self.current_ord = -ord - 1;
            let value_count = self.values.values().get_value_count()?;
            if self.current_ord == value_count {
                Ok(SeekStatus::END)
            } else {
                let mut values = self.values.values();
                let term = values.lookup_ord(self.current_ord)?;
                self.scratch.copy_ref(term);
                Ok(SeekStatus::NOT_FOUND)
            }
        }
    }

    fn seek_exact(&mut self, text: &BytesRef) -> Result<bool> {
        let ord = self.values.values().lookup_term(text)?;
        if ord >= 0 {
            self.current_ord = ord;
            self.scratch.copy_ref(text);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn seek_ord(&mut self, ord: i64) -> Result<()> {
        // `assert ord >= 0 && ord < values.getValueCount(); currentOrd = (int) ord;`
        // (`SortedSetDocValuesTermsEnum.java:67-71`): no check without
        // assertions, and the ordinal is narrowed to `int`.
        debug_assert!(ord >= 0 && ord < self.values.values().get_value_count()?);
        self.current_ord = i64::from(ord as i32);
        let mut values = self.values.values();
        let term = values.lookup_ord(self.current_ord)?;
        self.scratch.copy_ref(term);
        Ok(())
    }

    fn term(&self) -> Result<Option<&BytesRef>> {
        Ok(Some(self.scratch.get_ref()))
    }

    fn ord(&self) -> Result<i64> {
        Ok(self.current_ord)
    }

    fn doc_freq(&mut self) -> Result<i32> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn total_term_freq(&mut self) -> Result<i64> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn postings(
        &mut self,
        _reuse: Option<Box<dyn PostingsEnum>>,
        _flags: i32,
    ) -> Result<Option<Box<dyn PostingsEnum>>> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn impacts(&mut self, _flags: i32) -> Result<Box<dyn ImpactsEnum>> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn seek_term_state(&mut self, _text: &BytesRef, state: &dyn TermState) -> Result<()> {
        debug_assert!(state.as_any().is::<OrdTermState>());
        let state = state
            .as_any()
            .downcast_ref::<OrdTermState>()
            .ok_or_else(ord_term_state_cast_error)?;
        self.seek_ord(state.ord)
    }

    fn term_state(&mut self) -> Result<Box<dyn TermState>> {
        Ok(Box::new(OrdTermState {
            ord: self.current_ord,
        }))
    }

    fn next(&mut self) -> Result<Option<&BytesRef>> {
        self.current_ord += 1;
        let value_count = self.values.values().get_value_count()?;
        if self.current_ord >= value_count {
            return Ok(None);
        }
        let mut values = self.values.values();
        let term = values.lookup_ord(self.current_ord)?;
        self.scratch.copy_ref(term);
        Ok(Some(self.scratch.get_ref()))
    }
}

// -----------------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------------

/// The `ClassCastException` of `((OrdTermState) state)` in
/// `Sorted(Set)DocValuesTermsEnum.seekExact(BytesRef, TermState)`
/// (`SortedDocValuesTermsEnum.java:114-117`), after its
/// `assert state instanceof OrdTermState`.
///
/// **Divergence from Lucene 10.5.0.** The JVM's message names the runtime
/// class of `state`, which a `dyn TermState` cannot report; the message names
/// the target class only.
fn ord_term_state_cast_error() -> LuceneError {
    debug_assert!(false, "state must be an OrdTermState");
    LuceneError::unchecked(
        "java.lang.ClassCastException",
        "cannot be cast to class org.apache.lucene.index.OrdTermState",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::DocIdSetIterator;

    /// Numeric doc values backed by a sorted list of `(doc_id, value)` pairs.
    struct VecNumericDocValues {
        docs: Vec<(i32, i64)>,
        current_doc: i32,
        idx: i32,
    }

    impl VecNumericDocValues {
        fn new(docs: Vec<(i32, i64)>) -> Self {
            Self {
                docs,
                current_doc: -1,
                idx: -1,
            }
        }

        fn find(&self, target: i32) -> i32 {
            self.docs
                .iter()
                .position(|(d, _)| *d >= target)
                .map(|p| p as i32)
                .unwrap_or(self.docs.len() as i32)
        }
    }

    impl DocIdSetIterator for VecNumericDocValues {
        fn doc_id(&self) -> i32 {
            self.current_doc
        }

        fn next_doc(&mut self) -> Result<i32> {
            let start = (self.idx + 1).max(0) as usize;
            if let Some(p) = self.docs[start..]
                .iter()
                .position(|(d, _)| *d > self.current_doc)
            {
                self.idx = (start + p) as i32;
                self.current_doc = self.docs[self.idx as usize].0;
            } else {
                self.idx = self.docs.len() as i32;
                self.current_doc = NO_MORE_DOCS;
            }
            Ok(self.current_doc)
        }

        fn advance(&mut self, target: i32) -> Result<i32> {
            self.idx = self.find(target);
            self.current_doc = if (self.idx as usize) < self.docs.len() {
                self.docs[self.idx as usize].0
            } else {
                NO_MORE_DOCS
            };
            Ok(self.current_doc)
        }

        fn cost(&self) -> i64 {
            self.docs.len() as i64
        }
    }

    impl DocValuesIterator for VecNumericDocValues {
        fn advance_exact(&mut self, target: i32) -> Result<bool> {
            self.current_doc = target;
            self.idx = self.find(target);
            let found =
                (self.idx as usize) < self.docs.len() && self.docs[self.idx as usize].0 == target;
            if !found {
                self.idx = -1;
            }
            Ok(found)
        }
    }

    impl NumericDocValues for VecNumericDocValues {
        fn long_value(&self) -> Result<i64> {
            if self.idx < 0 || self.idx as usize >= self.docs.len() {
                return Err(LuceneError::illegal_state(
                    "long_value called with no current document".to_string(),
                ));
            }
            Ok(self.docs[self.idx as usize].1)
        }
    }

    /// Binary doc values backed by a sorted list of `(doc_id, value)` pairs.
    struct VecBinaryDocValues {
        docs: Vec<(i32, Vec<u8>)>,
        idx: i32,
    }

    impl VecBinaryDocValues {
        fn new(docs: Vec<(i32, Vec<u8>)>) -> Self {
            Self { docs, idx: -1 }
        }

        fn find(&self, target: i32) -> i32 {
            self.docs
                .iter()
                .position(|(d, _)| *d >= target)
                .map(|p| p as i32)
                .unwrap_or(self.docs.len() as i32)
        }
    }

    impl DocIdSetIterator for VecBinaryDocValues {
        fn doc_id(&self) -> i32 {
            if self.idx < 0 {
                -1
            } else if self.idx as usize >= self.docs.len() {
                NO_MORE_DOCS
            } else {
                self.docs[self.idx as usize].0
            }
        }

        fn next_doc(&mut self) -> Result<i32> {
            self.idx += 1;
            Ok(self.doc_id())
        }

        fn advance(&mut self, target: i32) -> Result<i32> {
            self.idx = self.find(target);
            Ok(self.doc_id())
        }

        fn cost(&self) -> i64 {
            self.docs.len() as i64
        }
    }

    impl DocValuesIterator for VecBinaryDocValues {
        fn advance_exact(&mut self, target: i32) -> Result<bool> {
            self.idx = self.find(target);
            Ok(self.doc_id() == target)
        }
    }

    impl BinaryDocValues for VecBinaryDocValues {
        fn binary_value(&self) -> Result<BytesRef> {
            if self.idx < 0 || self.idx as usize >= self.docs.len() {
                return Err(LuceneError::illegal_state(
                    "binary_value called with no current document".to_string(),
                ));
            }
            Ok(BytesRef::new(self.docs[self.idx as usize].1.clone()))
        }
    }

    /// Sorted doc values backed by a dictionary and per-document ordinals.
    pub(super) struct VecSortedDocValues {
        dictionary: Vec<BytesRef>,
        ords: Vec<i32>,
        idx: i32,
    }

    impl VecSortedDocValues {
        pub(super) fn new(dictionary: Vec<Vec<u8>>, ords: Vec<i32>) -> Self {
            Self {
                dictionary: dictionary.into_iter().map(BytesRef::new).collect(),
                ords,
                idx: -1,
            }
        }
    }

    impl DocIdSetIterator for VecSortedDocValues {
        fn doc_id(&self) -> i32 {
            if self.idx < 0 {
                -1
            } else if self.idx as usize >= self.ords.len() {
                NO_MORE_DOCS
            } else {
                self.idx
            }
        }

        fn next_doc(&mut self) -> Result<i32> {
            self.idx += 1;
            while self.idx < self.ords.len() as i32 && self.ords[self.idx as usize] == -1 {
                self.idx += 1;
            }
            Ok(self.doc_id())
        }

        fn advance(&mut self, target: i32) -> Result<i32> {
            self.idx = target.max(0) - 1;
            self.next_doc()
        }

        fn cost(&self) -> i64 {
            self.ords.iter().filter(|o| **o != -1).count() as i64
        }
    }

    impl DocValuesIterator for VecSortedDocValues {
        fn advance_exact(&mut self, target: i32) -> Result<bool> {
            self.idx = target;
            if self.idx < 0 || self.idx as usize >= self.ords.len() {
                self.idx = self.ords.len() as i32;
                return Ok(false);
            }
            Ok(self.ords[self.idx as usize] != -1)
        }
    }

    impl SortedDocValues for VecSortedDocValues {
        fn ord_value(&self) -> Result<i32> {
            if self.idx < 0 || self.idx as usize >= self.ords.len() {
                return Err(LuceneError::illegal_state(
                    "ord_value called with no current document".to_string(),
                ));
            }
            Ok(self.ords[self.idx as usize])
        }

        fn get_value_count(&self) -> Result<i32> {
            Ok(self.dictionary.len() as i32)
        }

        fn lookup_ord(&mut self, ord: i32) -> Result<&BytesRef> {
            if ord < 0 || ord as usize >= self.dictionary.len() {
                return Err(LuceneError::illegal_argument(format!(
                    "ordinal {ord} out of range [0, {})",
                    self.dictionary.len()
                )));
            }
            Ok(&self.dictionary[ord as usize])
        }
    }

    /// Sorted-numeric doc values backed by per-document value lists.
    struct VecSortedNumericDocValues {
        values: Vec<Vec<i64>>,
        idx: i32,
        value_idx: usize,
    }

    impl VecSortedNumericDocValues {
        fn new(values: Vec<Vec<i64>>) -> Self {
            Self {
                values,
                idx: -1,
                value_idx: 0,
            }
        }
    }

    impl DocIdSetIterator for VecSortedNumericDocValues {
        fn doc_id(&self) -> i32 {
            if self.idx < 0 {
                -1
            } else if self.idx as usize >= self.values.len() {
                NO_MORE_DOCS
            } else {
                self.idx
            }
        }

        fn next_doc(&mut self) -> Result<i32> {
            self.value_idx = 0;
            loop {
                self.idx += 1;
                if self.idx as usize >= self.values.len() {
                    return Ok(NO_MORE_DOCS);
                }
                if !self.values[self.idx as usize].is_empty() {
                    return Ok(self.idx);
                }
            }
        }

        fn advance(&mut self, target: i32) -> Result<i32> {
            self.value_idx = 0;
            self.idx = target - 1;
            self.next_doc()
        }

        fn cost(&self) -> i64 {
            self.values.iter().filter(|v| !v.is_empty()).count() as i64
        }
    }

    impl DocValuesIterator for VecSortedNumericDocValues {
        fn advance_exact(&mut self, target: i32) -> Result<bool> {
            self.value_idx = 0;
            self.idx = target;
            if self.idx < 0 || self.idx as usize >= self.values.len() {
                self.idx = self.values.len() as i32;
                return Ok(false);
            }
            Ok(!self.values[self.idx as usize].is_empty())
        }
    }

    impl SortedNumericDocValues for VecSortedNumericDocValues {
        fn next_value(&mut self) -> Result<i64> {
            if self.idx < 0 || self.idx as usize >= self.values.len() {
                return Err(LuceneError::illegal_state(
                    "next_value called with no current document".to_string(),
                ));
            }
            if self.value_idx >= self.values[self.idx as usize].len() {
                return Err(LuceneError::illegal_state(
                    "next_value called more than doc_value_count times".to_string(),
                ));
            }
            let v = self.values[self.idx as usize][self.value_idx];
            self.value_idx += 1;
            Ok(v)
        }

        fn doc_value_count(&self) -> Result<i32> {
            if self.idx < 0 || self.idx as usize >= self.values.len() {
                return Err(LuceneError::illegal_state(
                    "doc_value_count called with no current document".to_string(),
                ));
            }
            Ok(self.values[self.idx as usize].len() as i32)
        }
    }

    /// Sorted-set doc values backed by a dictionary and per-document ord lists.
    struct VecSortedSetDocValues {
        dictionary: Vec<BytesRef>,
        ords: Vec<Vec<i64>>,
        idx: i32,
        ord_idx: usize,
    }

    impl VecSortedSetDocValues {
        fn new(dictionary: Vec<Vec<u8>>, ords: Vec<Vec<i64>>) -> Self {
            Self {
                dictionary: dictionary.into_iter().map(BytesRef::new).collect(),
                ords,
                idx: -1,
                ord_idx: 0,
            }
        }
    }

    impl DocIdSetIterator for VecSortedSetDocValues {
        fn doc_id(&self) -> i32 {
            if self.idx < 0 {
                -1
            } else if self.idx as usize >= self.ords.len() {
                NO_MORE_DOCS
            } else {
                self.idx
            }
        }

        fn next_doc(&mut self) -> Result<i32> {
            self.ord_idx = 0;
            loop {
                self.idx += 1;
                if self.idx as usize >= self.ords.len() {
                    return Ok(NO_MORE_DOCS);
                }
                if !self.ords[self.idx as usize].is_empty() {
                    return Ok(self.idx);
                }
            }
        }

        fn advance(&mut self, target: i32) -> Result<i32> {
            self.ord_idx = 0;
            self.idx = target - 1;
            self.next_doc()
        }

        fn cost(&self) -> i64 {
            self.ords.iter().filter(|o| !o.is_empty()).count() as i64
        }
    }

    impl DocValuesIterator for VecSortedSetDocValues {
        fn advance_exact(&mut self, target: i32) -> Result<bool> {
            self.ord_idx = 0;
            self.idx = target;
            if self.idx < 0 || self.idx as usize >= self.ords.len() {
                self.idx = self.ords.len() as i32;
                return Ok(false);
            }
            Ok(!self.ords[self.idx as usize].is_empty())
        }
    }

    impl SortedSetDocValues for VecSortedSetDocValues {
        fn next_ord(&mut self) -> Result<i64> {
            if self.idx < 0 || self.idx as usize >= self.ords.len() {
                return Err(LuceneError::illegal_state(
                    "next_ord called with no current document".to_string(),
                ));
            }
            if self.ord_idx >= self.ords[self.idx as usize].len() {
                return Err(LuceneError::illegal_state(
                    "next_ord called more than doc_value_count times".to_string(),
                ));
            }
            let ord = self.ords[self.idx as usize][self.ord_idx];
            self.ord_idx += 1;
            Ok(ord)
        }

        fn doc_value_count(&self) -> Result<i32> {
            if self.idx < 0 || self.idx as usize >= self.ords.len() {
                return Err(LuceneError::illegal_state(
                    "doc_value_count called with no current document".to_string(),
                ));
            }
            Ok(self.ords[self.idx as usize].len() as i32)
        }

        fn lookup_ord(&mut self, ord: i64) -> Result<&BytesRef> {
            if ord < 0 || ord as usize >= self.dictionary.len() {
                return Err(LuceneError::illegal_argument(format!(
                    "ordinal {ord} out of range [0, {})",
                    self.dictionary.len()
                )));
            }
            Ok(&self.dictionary[ord as usize])
        }

        fn get_value_count(&self) -> Result<i64> {
            Ok(self.dictionary.len() as i64)
        }
    }

    #[test]
    fn numeric_doc_values_iterator_contract() {
        let mut values = VecNumericDocValues::new(vec![(0, 10), (2, 30), (5, 60)]);
        assert_eq!(values.doc_id(), -1);
        assert_eq!(values.cost(), 3);
        assert_eq!(values.next_doc().unwrap(), 0);
        assert_eq!(values.long_value().unwrap(), 10);
        assert_eq!(values.advance(4).unwrap(), 5);
        assert_eq!(values.long_value().unwrap(), 60);
        assert_eq!(values.advance(6).unwrap(), NO_MORE_DOCS);
    }

    #[test]
    fn numeric_doc_values_advance_exact() {
        let mut values = VecNumericDocValues::new(vec![(0, 10), (2, 30), (5, 60)]);
        assert!(values.advance_exact(2).unwrap());
        assert_eq!(values.doc_id(), 2);
        assert_eq!(values.long_value().unwrap(), 30);
        assert!(!values.advance_exact(3).unwrap());
        assert_eq!(values.doc_id(), 3);
    }

    #[test]
    fn numeric_doc_values_long_values_bulk() {
        let mut values = VecNumericDocValues::new(vec![(0, 10), (2, 30), (5, 60)]);
        let docs = vec![0, 1, 2, 3, 5];
        let mut out = vec![0i64; 5];
        values.long_values(5, &docs, 0, &mut out, 0, -1).unwrap();
        assert_eq!(out, vec![10, -1, 30, -1, 60]);
    }

    #[test]
    fn numeric_doc_values_range_into_bit_set() {
        let mut values = VecNumericDocValues::new(vec![(0, 10), (2, 30), (5, 60)]);
        let mut bits = FixedBitSet::new(10);
        values
            .range_into_bit_set(0, 6, 20, 50, &mut bits, 0)
            .unwrap();
        assert!(bits.get(2));
        assert!(!bits.get(0));
        assert!(!bits.get(5));
    }

    #[test]
    fn binary_doc_values_iterator_contract() {
        let mut values =
            VecBinaryDocValues::new(vec![(0, vec![b'a']), (2, vec![b'b']), (5, vec![b'c'])]);
        assert_eq!(values.next_doc().unwrap(), 0);
        assert_eq!(values.binary_value().unwrap().slice(), b"a");
        assert_eq!(values.advance(3).unwrap(), 5);
        assert_eq!(values.binary_value().unwrap().slice(), b"c");
        assert_eq!(values.next_doc().unwrap(), NO_MORE_DOCS);
    }

    #[test]
    fn sorted_doc_values_iterator_and_lookup() {
        let dict = vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()];
        // doc 0 -> a (ord 0), doc 1 -> missing, doc 2 -> c (ord 2), doc 3 -> b (ord 1)
        let ords = vec![0, -1, 2, 1];
        let mut values = VecSortedDocValues::new(dict, ords);
        assert_eq!(values.next_doc().unwrap(), 0);
        assert_eq!(values.ord_value().unwrap(), 0);
        assert_eq!(values.lookup_ord(0).unwrap().slice(), b"a");
        assert_eq!(values.advance(2).unwrap(), 2);
        assert_eq!(values.ord_value().unwrap(), 2);
        assert_eq!(
            values.lookup_term(&BytesRef::new(b"b".to_vec())).unwrap(),
            1
        );
        assert_eq!(
            values.lookup_term(&BytesRef::new(b"z".to_vec())).unwrap(),
            -4
        );
    }

    #[test]
    fn sorted_numeric_doc_values_iterator() {
        let values_data: Vec<Vec<i64>> =
            vec![vec![10, 20], vec![], vec![30], vec![], vec![40, 50, 60]];
        let mut values = VecSortedNumericDocValues::new(values_data);
        assert_eq!(values.next_doc().unwrap(), 0);
        assert_eq!(values.doc_value_count().unwrap(), 2);
        assert_eq!(values.next_value().unwrap(), 10);
        assert_eq!(values.next_value().unwrap(), 20);
        assert_eq!(values.advance(3).unwrap(), 4);
        assert_eq!(values.doc_value_count().unwrap(), 3);
        assert_eq!(values.next_value().unwrap(), 40);
    }

    #[test]
    fn sorted_set_doc_values_iterator() {
        let dict = vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()];
        let ords: Vec<Vec<i64>> = vec![vec![0, 2], vec![], vec![1], vec![]];
        let mut values = VecSortedSetDocValues::new(dict, ords);
        assert_eq!(values.next_doc().unwrap(), 0);
        assert_eq!(values.doc_value_count().unwrap(), 2);
        assert_eq!(values.next_ord().unwrap(), 0);
        assert_eq!(values.next_ord().unwrap(), 2);
        assert_eq!(values.lookup_ord(2).unwrap().slice(), b"c");
        assert_eq!(values.advance(2).unwrap(), 2);
        assert_eq!(values.next_ord().unwrap(), 1);
    }

    /// Java's empty doc values `longValue()` body is `assert false`
    /// (`DocValues.java:100-101`): under `-ea` (debug builds) the call fails the
    /// assertion; without assertions it returns `0`.
    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "assertion failed: false"))]
    fn empty_numeric_doc_values_returns_no_docs() {
        let mut values = EmptyNumericDocValues::new();
        assert_eq!(values.doc_id(), -1);
        assert_eq!(values.cost(), 0);
        assert_eq!(values.next_doc().unwrap(), NO_MORE_DOCS);
        assert!(!values.advance_exact(0).unwrap());
        assert_eq!(values.doc_id(), 0);
        assert_eq!(values.long_value().unwrap(), 0);
    }

    /// Java's empty doc values `binaryValue()` body is `assert false`
    /// (`DocValues.java:61-62`): under `-ea` (debug builds) the call fails the
    /// assertion; without assertions it returns `null`, which the port
    /// reports as the `NullPointerException` of its use.
    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "assertion failed: false"))]
    fn empty_binary_doc_values_returns_no_docs() {
        let mut values = EmptyBinaryDocValues::new();
        assert_eq!(values.advance(10).unwrap(), NO_MORE_DOCS);
        assert!(values.binary_value().is_err());
    }

    /// Java's empty doc values `ordValue()` body is `assert false`
    /// (`DocValues.java:141-142`): under `-ea` (debug builds) the call fails the
    /// assertion; without assertions it returns `-1`.
    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "assertion failed: false"))]
    fn empty_sorted_doc_values_has_empty_dictionary() {
        let mut values = EmptySortedDocValues::new();
        assert_eq!(values.get_value_count().unwrap(), 0);
        assert_eq!(values.lookup_ord(0).unwrap().length, 0);
        assert_eq!(values.ord_value().unwrap(), -1);
    }

    #[test]
    fn empty_sorted_numeric_doc_values_counts_one_value() {
        // `singleton(emptyNumeric()).docValueCount()` is `1`.
        let values = DocValues::empty_sorted_numeric();
        assert_eq!(values.doc_value_count().unwrap(), 1);
    }

    #[test]
    fn empty_sorted_set_doc_values_has_empty_dictionary() {
        let mut values = DocValues::empty_sorted_set();
        assert_eq!(values.get_value_count().unwrap(), 0);
        assert_eq!(values.lookup_ord(0).unwrap().length, 0);
    }

    #[test]
    fn doc_values_helper_factory_functions() {
        let mut numeric = DocValues::empty_numeric();
        assert_eq!(numeric.next_doc().unwrap(), NO_MORE_DOCS);
        let mut binary = DocValues::empty_binary();
        assert_eq!(binary.next_doc().unwrap(), NO_MORE_DOCS);
        let mut sorted = DocValues::empty_sorted();
        assert_eq!(sorted.next_doc().unwrap(), NO_MORE_DOCS);
        let mut sorted_numeric = DocValues::empty_sorted_numeric();
        assert_eq!(sorted_numeric.next_doc().unwrap(), NO_MORE_DOCS);
        let mut sorted_set = DocValues::empty_sorted_set();
        assert_eq!(sorted_set.next_doc().unwrap(), NO_MORE_DOCS);
    }

    #[test]
    fn singleton_numeric_wrapper() {
        let inner = Box::new(VecNumericDocValues::new(vec![(1, 100), (3, 300)]));
        let mut values = DocValues::singleton_numeric(inner).unwrap();
        assert_eq!(values.next_doc().unwrap(), 1);
        assert_eq!(values.doc_value_count().unwrap(), 1);
        assert_eq!(values.next_value().unwrap(), 100);
        assert_eq!(values.advance(3).unwrap(), 3);
        assert_eq!(values.next_value().unwrap(), 300);
    }

    /// `DocValues.unwrapSingleton` (`DocValues.java`, 10.6.1): the empty views
    /// unwrap too, and an advanced view of either kind throws
    /// `IllegalStateException`.
    #[test]
    fn empty_views_unwrap_and_advanced_ones_fail() {
        let numeric =
            DocValues::unwrap_singleton_numeric(Box::new(DocValues::empty_sorted_numeric()))
                .unwrap()
                .expect("a singleton");
        assert_eq!((numeric.doc_id(), numeric.cost()), (-1, 0));
        let sorted = DocValues::unwrap_singleton_sorted(Box::new(DocValues::empty_sorted_set()))
            .unwrap()
            .expect("a singleton");
        assert_eq!(
            (sorted.doc_id(), sorted.get_value_count().unwrap()),
            (-1, 0)
        );

        let inner = Box::new(VecNumericDocValues::new(vec![(1, 100)]));
        let mut numeric = DocValues::singleton_numeric(inner).unwrap();
        numeric.next_doc().unwrap();
        let error = DocValues::unwrap_singleton_numeric(Box::new(numeric))
            .err()
            .expect("an advanced view");
        assert_eq!(
            error.to_string(),
            "illegal state: iterator has already been used: docID=1"
        );
        let inner = Box::new(VecSortedDocValues::new(
            vec![b"x".to_vec()],
            vec![-1, -1, 0],
        ));
        let mut sorted = DocValues::singleton_sorted(inner).unwrap();
        sorted.next_doc().unwrap();
        let error = DocValues::unwrap_singleton_sorted(Box::new(sorted))
            .err()
            .expect("an advanced view");
        assert_eq!(
            error.to_string(),
            "illegal state: iterator has already been used: docID=2"
        );
    }

    #[test]
    fn singleton_sorted_wrapper() {
        let dict = vec![b"x".to_vec(), b"y".to_vec()];
        let ords = vec![-1, 0, 1];
        let inner = Box::new(VecSortedDocValues::new(dict, ords));
        let mut values = DocValues::singleton_sorted(inner).unwrap();
        assert_eq!(values.next_doc().unwrap(), 1);
        assert_eq!(values.doc_value_count().unwrap(), 1);
        assert_eq!(values.next_ord().unwrap(), 0);
        assert_eq!(values.get_value_count().unwrap(), 2);
    }

    #[test]
    fn doc_values_skipper_advance_range_exhausts_when_no_overlap() {
        // A simple skipper with a single level whose interval is [0, 5] and
        // value range [0, 10]. Advancing to a disjoint value range should
        // exhaust it (min_doc_id becomes NO_MORE_DOCS).
        struct StubSkipper {
            min_doc: i32,
            max_doc: i32,
        }
        impl DocValuesSkipper for StubSkipper {
            fn advance(&mut self, target: i32) -> Result<()> {
                if target > self.max_doc {
                    self.min_doc = NO_MORE_DOCS;
                    self.max_doc = NO_MORE_DOCS;
                } else {
                    self.min_doc = target.max(self.min_doc);
                }
                Ok(())
            }
            fn num_levels(&self) -> i32 {
                1
            }
            fn min_doc_id(&self, _level: i32) -> i32 {
                self.min_doc
            }
            fn max_doc_id(&self, _level: i32) -> i32 {
                self.max_doc
            }
            fn min_value(&self, _level: i32) -> i64 {
                0
            }
            fn max_value(&self, _level: i32) -> i64 {
                10
            }
            fn doc_count(&self, _level: i32) -> i32 {
                1
            }
            fn global_min_value(&self) -> i64 {
                0
            }
            fn global_max_value(&self) -> i64 {
                10
            }
            fn global_doc_count(&self) -> i32 {
                1
            }
        }
        let mut skipper = StubSkipper {
            min_doc: -1,
            max_doc: 5,
        };
        skipper.advance_range(20, 30).unwrap();
        assert_eq!(skipper.min_doc_id(0), NO_MORE_DOCS);
    }

    #[test]
    /// Every member of `EmptyDocValuesProducer` throws
    /// `UnsupportedOperationException` (`index/EmptyDocValuesProducer.java:28-69`);
    /// none hands out values.
    fn empty_doc_values_producer_is_unsupported_throughout() {
        use crate::codecs::doc_values::DocValuesProducer;
        use crate::error::LuceneErrorKind;

        fn unsupported<T>(result: Result<T>) -> bool {
            matches!(result, Err(ref __lerr) if matches!(&__lerr.kind, LuceneErrorKind::UnsupportedOperation { .. }))
        }

        let producer = EmptyDocValuesProducer;
        let field = crate::index::FieldInfo::default();
        assert!(unsupported(producer.get_numeric(&field)));
        assert!(unsupported(producer.get_binary(&field)));
        assert!(unsupported(producer.get_sorted(&field)));
        assert!(unsupported(producer.get_sorted_numeric(&field)));
        assert!(unsupported(producer.get_sorted_set(&field)));
        assert!(unsupported(producer.get_skipper(&field)));
        assert!(unsupported(producer.check_integrity()));
        let clone = producer.get_merge_instance().unwrap();
        assert!(unsupported(clone.close()));
    }

    #[test]
    fn filter_numeric_doc_values_forwards_calls() {
        let inner = Box::new(VecNumericDocValues::new(vec![(0, 10), (2, 30)]));
        let mut filtered = FilterNumericDocValues::new(inner);
        assert_eq!(filtered.next_doc().unwrap(), 0);
        assert_eq!(filtered.long_value().unwrap(), 10);
        assert_eq!(filtered.advance(2).unwrap(), 2);
        assert!(filtered.advance_exact(2).unwrap());
        assert_eq!(filtered.long_value().unwrap(), 30);
        assert_eq!(filtered.get_inner().doc_id(), 2);
    }

    #[test]
    fn filter_binary_doc_values_forwards_calls() {
        let inner = Box::new(VecBinaryDocValues::new(vec![
            (0, b"a".to_vec()),
            (2, b"b".to_vec()),
        ]));
        let mut filtered = FilterBinaryDocValues::new(inner);
        assert_eq!(filtered.next_doc().unwrap(), 0);
        assert_eq!(filtered.binary_value().unwrap().slice(), b"a");
        assert_eq!(filtered.advance(2).unwrap(), 2);
        assert_eq!(filtered.binary_value().unwrap().slice(), b"b");
    }

    #[test]
    fn filter_sorted_doc_values_forwards_calls() {
        let dict = vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()];
        let ords = vec![0, -1, 2, 1];
        let inner = Box::new(VecSortedDocValues::new(dict, ords));
        let mut filtered = FilterSortedDocValues::new(inner);
        assert_eq!(filtered.next_doc().unwrap(), 0);
        assert_eq!(filtered.ord_value().unwrap(), 0);
        assert_eq!(filtered.lookup_ord(2).unwrap().slice(), b"c");
        assert_eq!(
            filtered.lookup_term(&BytesRef::new(b"b".to_vec())).unwrap(),
            1
        );
        assert_eq!(filtered.get_value_count().unwrap(), 3);
    }

    #[test]
    fn filter_sorted_numeric_doc_values_forwards_calls() {
        let values_data: Vec<Vec<i64>> = vec![vec![10, 20], vec![], vec![30]];
        let inner = Box::new(VecSortedNumericDocValues::new(values_data));
        let mut filtered = FilterSortedNumericDocValues::new(inner);
        assert_eq!(filtered.next_doc().unwrap(), 0);
        assert_eq!(filtered.doc_value_count().unwrap(), 2);
        assert_eq!(filtered.next_value().unwrap(), 10);
        assert_eq!(filtered.next_value().unwrap(), 20);
    }

    #[test]
    fn filter_sorted_set_doc_values_forwards_calls() {
        let dict = vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()];
        let ords: Vec<Vec<i64>> = vec![vec![0, 2], vec![], vec![1]];
        let inner = Box::new(VecSortedSetDocValues::new(dict, ords));
        let mut filtered = FilterSortedSetDocValues::new(inner);
        assert_eq!(filtered.next_doc().unwrap(), 0);
        assert_eq!(filtered.doc_value_count().unwrap(), 2);
        assert_eq!(filtered.next_ord().unwrap(), 0);
        assert_eq!(filtered.next_ord().unwrap(), 2);
        assert_eq!(filtered.lookup_ord(1).unwrap().slice(), b"b");
        assert_eq!(filtered.get_value_count().unwrap(), 3);
    }

    #[test]
    fn sorted_doc_values_terms_enum_iteration_and_seek() {
        let dict = vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()];
        let ords = vec![0, -1, 2, 1];
        let values = Box::new(VecSortedDocValues::new(dict, ords));
        let mut terms = SortedDocValuesTermsEnum::new(values);
        assert_eq!(terms.next().unwrap().unwrap().slice(), b"a");
        assert_eq!(terms.ord().unwrap(), 0);
        assert_eq!(terms.term().unwrap().unwrap().slice(), b"a");
        assert_eq!(
            terms.seek_ceil(&BytesRef::new(b"bb".to_vec())).unwrap(),
            SeekStatus::NOT_FOUND
        );
        assert_eq!(terms.term().unwrap().unwrap().slice(), b"c");
        assert!(terms.seek_exact(&BytesRef::new(b"b".to_vec())).unwrap());
        assert_eq!(terms.ord().unwrap(), 1);
        terms.seek_ord(2).unwrap();
        assert_eq!(terms.term().unwrap().unwrap().slice(), b"c");
        let state = terms.term_state().unwrap();
        terms
            .seek_term_state(&BytesRef::new(Vec::new()), state.as_ref())
            .unwrap();
        assert_eq!(terms.ord().unwrap(), 2);
        assert!(terms.next().unwrap().is_none());
    }

    #[test]
    fn sorted_set_doc_values_terms_enum_iteration_and_seek() {
        let dict = vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()];
        let ords: Vec<Vec<i64>> = vec![vec![0, 2], vec![], vec![1], vec![]];
        let values = Box::new(VecSortedSetDocValues::new(dict, ords));
        let mut terms = SortedSetDocValuesTermsEnum::new(values);
        assert_eq!(terms.next().unwrap().unwrap().slice(), b"a");
        assert_eq!(terms.ord().unwrap(), 0);
        assert_eq!(terms.term().unwrap().unwrap().slice(), b"a");
        assert!(!terms.seek_exact(&BytesRef::new(b"z".to_vec())).unwrap());
        assert_eq!(
            terms.seek_ceil(&BytesRef::new(b"b".to_vec())).unwrap(),
            SeekStatus::FOUND
        );
        assert_eq!(terms.ord().unwrap(), 1);
        terms.seek_ord(2).unwrap();
        assert_eq!(terms.term().unwrap().unwrap().slice(), b"c");
        let state = terms.term_state().unwrap();
        terms
            .seek_term_state(&BytesRef::new(Vec::new()), state.as_ref())
            .unwrap();
        assert_eq!(terms.ord().unwrap(), 2);
    }

    /// `OrdinalMap.ramBytesUsed()` returns the total accumulated at build time,
    /// which always carries the instance's own shallow size and its segment
    /// map's, and grows with the ordinal deltas it had to store.
    #[test]
    fn ordinal_map_accounts_for_its_base_its_segment_map_and_its_deltas() {
        let seg0 = Box::new(VecSortedDocValues::new(
            vec![b"a".to_vec(), b"c".to_vec()],
            vec![0, 1],
        )) as Box<dyn SortedDocValues>;
        let seg1 = Box::new(VecSortedDocValues::new(
            vec![b"b".to_vec(), b"d".to_vec()],
            vec![0, 1],
        )) as Box<dyn SortedDocValues>;
        let map = OrdinalMap::build_sorted(None, &mut [seg0, seg1], 0.0).unwrap();

        let floor = ORDINAL_MAP_BASE_RAM_BYTES_USED + SEGMENT_MAP_BASE_RAM_BYTES_USED;
        assert!(
            map.ram_bytes_used() > floor,
            "{} should exceed the two shallow sizes {floor}",
            map.ram_bytes_used()
        );

        // Java reports the segment map and, by its own comment, nothing else.
        let children = map.child_resources();
        assert_eq!(children.len(), 1);
        assert_eq!(
            children[0].ram_bytes_used(),
            map.segment_map.ram_bytes_used()
        );
        assert!(children[0].ram_bytes_used() > SEGMENT_MAP_BASE_RAM_BYTES_USED);
    }

    /// A single segment maps every ordinal to itself, so Java stores no deltas
    /// at all: the `ordDeltaBits[0] == 0` branch installs `LongValues.ZEROES`
    /// and `LongValues.IDENTITY` and adds nothing beyond the array of
    /// references.
    #[test]
    fn ordinal_map_over_one_segment_stores_no_deltas() {
        let only = Box::new(VecSortedDocValues::new(
            vec![b"a".to_vec(), b"b".to_vec()],
            vec![0, 1],
        )) as Box<dyn SortedDocValues>;
        let map = OrdinalMap::build_sorted(None, &mut [only], 0.0).unwrap();
        let expected = ORDINAL_MAP_BASE_RAM_BYTES_USED
            + map.segment_map.ram_bytes_used()
            + RamUsageEstimator::align_object_size(
                RamUsageEstimator::NUM_BYTES_ARRAY_HEADER + RamUsageEstimator::NUM_BYTES_OBJECT_REF,
            );
        assert_eq!(map.ram_bytes_used(), expected);
    }

    #[test]
    fn ordinal_map_merge_sorted_doc_values() {
        // Segment 0: values {a, c} -> ords [0, 1]
        // Segment 1: values {b, d} -> ords [0, 1]
        // Segment 2: values {a, e} -> ords [0, 1]
        let seg0 = Box::new(VecSortedDocValues::new(
            vec![b"a".to_vec(), b"c".to_vec()],
            vec![0, 1],
        )) as Box<dyn SortedDocValues>;
        let seg1 = Box::new(VecSortedDocValues::new(
            vec![b"b".to_vec(), b"d".to_vec()],
            vec![0, 1],
        )) as Box<dyn SortedDocValues>;
        let seg2 = Box::new(VecSortedDocValues::new(
            vec![b"a".to_vec(), b"e".to_vec()],
            vec![0, 1],
        )) as Box<dyn SortedDocValues>;

        let map = OrdinalMap::build_sorted(None, &mut [seg0, seg1, seg2], 0.0).unwrap();
        // Global order: a, b, c, d, e -> 5 unique values
        assert_eq!(map.get_value_count(), 5);

        // Segment 0 (weight 2) maps local ords 0->a->global 0, 1->c->global 2
        let g0 = map.get_global_ords(0);
        assert_eq!(g0.get(0), 0);
        assert_eq!(g0.get(1), 2);

        // Segment 1 (weight 2) maps local ords 0->b->global 1, 1->d->global 3
        let g1 = map.get_global_ords(1);
        assert_eq!(g1.get(0), 1);
        assert_eq!(g1.get(1), 3);

        // Segment 2 (weight 2) maps local ords 0->a->global 0, 1->e->global 4
        let g2 = map.get_global_ords(2);
        assert_eq!(g2.get(0), 0);
        assert_eq!(g2.get(1), 4);

        // First segment for each global ord
        assert_eq!(map.get_first_segment_number(0), 0); // a first in seg0
        assert_eq!(map.get_first_segment_number(1), 1); // b first in seg1
        assert_eq!(map.get_first_segment_number(2), 0); // c first in seg0
        assert_eq!(map.get_first_segment_number(3), 1); // d first in seg1
        assert_eq!(map.get_first_segment_number(4), 2); // e first in seg2
        assert_eq!(map.get_first_segment_ord(0), 0);
        assert_eq!(map.get_first_segment_ord(1), 0);
        assert_eq!(map.get_first_segment_ord(2), 1);
        assert_eq!(map.get_first_segment_ord(3), 1);
        assert_eq!(map.get_first_segment_ord(4), 1);
    }

    #[test]
    fn ordinal_map_merge_sorted_set_doc_values() {
        // Segment 0: values {a, c}
        // Segment 1: values {a, b, c}
        let seg0 = Box::new(VecSortedSetDocValues::new(
            vec![b"a".to_vec(), b"c".to_vec()],
            vec![vec![0, 1], vec![]],
        )) as Box<dyn SortedSetDocValues>;
        let seg1 = Box::new(VecSortedSetDocValues::new(
            vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()],
            vec![vec![0, 1, 2], vec![]],
        )) as Box<dyn SortedSetDocValues>;

        let map = OrdinalMap::build_sorted_set(None, &mut [seg0, seg1], 0.0).unwrap();
        // Global order: a, b, c -> 3 unique values
        assert_eq!(map.get_value_count(), 3);

        let g0 = map.get_global_ords(0);
        assert_eq!(g0.get(0), 0);
        assert_eq!(g0.get(1), 2);

        let g1 = map.get_global_ords(1);
        assert_eq!(g1.get(0), 0);
        assert_eq!(g1.get(1), 1);
        assert_eq!(g1.get(2), 2);

        assert_eq!(map.get_first_segment_number(0), 1); // a: seg1 has weight 3, sorted first
        assert_eq!(map.get_first_segment_number(1), 1); // b: only in seg1
        assert_eq!(map.get_first_segment_number(2), 1); // c: seg1 first by weight
    }

    /// rmp #676: `long_values` through a `Box<dyn NumericDocValues>` reaches
    /// the boxed values' own `long_values`, as Java's virtual call does.
    #[test]
    fn boxed_long_values_reaches_the_override() {
        struct Overriding(std::cell::Cell<bool>);
        impl DocIdSetIterator for Overriding {
            fn doc_id(&self) -> i32 {
                -1
            }
            fn next_doc(&mut self) -> Result<i32> {
                Ok(crate::search::NO_MORE_DOCS)
            }
            fn advance(&mut self, _target: i32) -> Result<i32> {
                Ok(crate::search::NO_MORE_DOCS)
            }
            fn cost(&self) -> i64 {
                0
            }
        }
        impl DocValuesIterator for Overriding {
            fn advance_exact(&mut self, _target: i32) -> Result<bool> {
                Ok(false)
            }
        }
        impl NumericDocValues for Overriding {
            fn long_value(&self) -> Result<i64> {
                Ok(0)
            }
            fn long_values(
                &mut self,
                size: i32,
                _docs: &[i32],
                _docs_offset: i32,
                values: &mut [i64],
                values_offset: i32,
                _default_value: i64,
            ) -> Result<()> {
                self.0.set(true);
                for v in &mut values[values_offset as usize..(values_offset + size) as usize] {
                    *v = 42;
                }
                Ok(())
            }
        }
        let mut boxed: Box<dyn NumericDocValues> =
            Box::new(Overriding(std::cell::Cell::new(false)));
        let mut values = [0i64; 3];
        boxed
            .long_values(3, &[0, 1, 2], 0, &mut values, 0, 7)
            .unwrap();
        assert_eq!(values, [42, 42, 42]);
        boxed
            .long_values_no_offsets(2, &[0, 1], &mut values, 7)
            .unwrap();
        let mut double: Box<Box<dyn NumericDocValues>> = Box::new(boxed);
        double.long_values(1, &[5], 0, &mut values, 2, 7).unwrap();
        assert_eq!(values, [42, 42, 42]);
    }

    /// rmp #711: `emptySortedNumeric()` is `singleton(emptyNumeric())` and
    /// `emptySortedSet()` is `singleton(emptySorted())`, so both unwrap to a
    /// single-valued view, unless they have moved
    /// (`SingletonSortedNumericDocValues.getNumericDocValues`).
    #[test]
    fn empty_multi_valued_views_unwrap_as_singletons() {
        let mut numeric =
            DocValues::unwrap_singleton_numeric(Box::new(DocValues::empty_sorted_numeric()))
                .unwrap()
                .expect("a singleton");
        assert_eq!(numeric.next_doc().unwrap(), NO_MORE_DOCS);
        let mut sorted =
            DocValues::unwrap_singleton_sorted(Box::new(DocValues::empty_sorted_set()))
                .unwrap()
                .expect("a singleton");
        assert_eq!(sorted.get_value_count().unwrap(), 0);
        assert_eq!(sorted.next_doc().unwrap(), NO_MORE_DOCS);

        let mut numeric = DocValues::empty_sorted_numeric();
        numeric.next_doc().unwrap();
        let error = DocValues::unwrap_singleton_numeric(Box::new(numeric))
            .err()
            .expect("the view has moved");
        assert!(
            error.to_string().contains(&format!(
                "iterator has already been used: docID={NO_MORE_DOCS}"
            )),
            "{error}"
        );
        let mut sorted = DocValues::empty_sorted_set();
        sorted.next_doc().unwrap();
        let error = DocValues::unwrap_singleton_sorted(Box::new(sorted))
            .err()
            .expect("the view has moved");
        assert!(
            error.to_string().contains("iterator has already been used"),
            "{error}"
        );
    }

    /// Numeric values that count the calls to their own `range_into_bit_set`.
    struct CountingRange {
        inner: VecNumericDocValues,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl DocIdSetIterator for CountingRange {
        fn doc_id(&self) -> i32 {
            self.inner.doc_id()
        }

        fn next_doc(&mut self) -> Result<i32> {
            self.inner.next_doc()
        }

        fn advance(&mut self, target: i32) -> Result<i32> {
            self.inner.advance(target)
        }

        fn cost(&self) -> i64 {
            self.inner.cost()
        }
    }

    impl DocValuesIterator for CountingRange {
        fn advance_exact(&mut self, target: i32) -> Result<bool> {
            self.inner.advance_exact(target)
        }
    }

    impl NumericDocValues for CountingRange {
        fn long_value(&self) -> Result<i64> {
            self.inner.long_value()
        }

        fn range_into_bit_set(
            &mut self,
            from_doc: i32,
            to_doc: i32,
            min_value: i64,
            max_value: i64,
            bit_set: &mut FixedBitSet,
            offset: i32,
        ) -> Result<()> {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.inner
                .range_into_bit_set(from_doc, to_doc, min_value, max_value, bit_set, offset)
        }
    }

    /// rmp #755: an override of `rangeIntoBitSet` answers through a box and
    /// through the multi-valued view.
    #[test]
    fn a_box_forwards_range_into_bit_set() {
        // A generic caller sees the box itself as the values.
        fn load<V: NumericDocValues>(values: &mut V, bits: &mut FixedBitSet) {
            values.range_into_bit_set(0, 5, 6, 8, bits, 0).unwrap();
        }
        let (values, calls) = counting_range();
        let mut boxed: Box<dyn NumericDocValues> = Box::new(values);
        let mut bits = FixedBitSet::new(8);
        load(&mut boxed, &mut bits);
        assert_eq!(bits_of(&bits), [1, 3]);
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    /// rmp #755: see [`a_box_forwards_range_into_bit_set`].
    #[test]
    fn a_singleton_forwards_range_into_bit_set() {
        let (values, calls) = counting_range();
        let mut singleton = DocValues::singleton_numeric(Box::new(values)).unwrap();
        let mut bits = FixedBitSet::new(8);
        SortedNumericDocValues::range_into_bit_set(&mut singleton, 0, 5, 6, 8, &mut bits, 0)
            .unwrap();
        assert_eq!(bits_of(&bits), [1, 3]);
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    fn counting_range() -> (
        CountingRange,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let values = CountingRange {
            inner: VecNumericDocValues::new(vec![(0, 5), (1, 7), (3, 6), (4, 9)]),
            calls: std::sync::Arc::clone(&calls),
        };
        (values, calls)
    }

    fn bits_of(bits: &FixedBitSet) -> Vec<usize> {
        (0..8).filter(|&bit| bits.get(bit)).collect()
    }

    /// rmp #712: the statics `DocValuesSkipper.globalMinValue`,
    /// `globalMaxValue` and `globalDocCount` over a reader of two segments.
    #[test]
    fn reader_statistics_come_from_the_skippers_of_every_leaf() {
        use crate::document::{Document, NumericDocValuesField};
        use crate::index::index_writer::IndexWriter;
        use crate::index::index_writer_config::IndexWriterConfig;
        use crate::index::merge_policy::NoMergePolicy;
        use crate::store::{ByteBuffersDirectory, Directory};
        use std::sync::Arc;

        let _ = crate::codecs::register_codec("Lucene104", crate::codecs::Lucene104Codec::new());
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let config = IndexWriterConfig::new();
        config
            .set_merge_policy(Some(NoMergePolicy::instance()))
            .unwrap();
        let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
        for segment in 0..2 {
            for i in 0..10 {
                let mut doc = Document::new();
                doc.add(NumericDocValuesField::indexed_field(
                    "both",
                    segment * 100 + i,
                ));
                doc.add(NumericDocValuesField::new("none", i));
                if segment == 0 && i < 7 {
                    doc.add(NumericDocValuesField::indexed_field("first", i - 3));
                }
                writer.add_document(&doc).unwrap();
            }
            writer.commit().unwrap();
        }
        writer.close().unwrap();
        let reader = crate::index::directory_reader::open(dir).unwrap() as Arc<dyn IndexReader>;
        assert_eq!(Arc::clone(&reader).leaves().unwrap().len(), 2);
        let statistics = |field: &str| {
            (
                reader_global_min_value(Arc::clone(&reader), field).unwrap(),
                reader_global_max_value(Arc::clone(&reader), field).unwrap(),
                reader_global_doc_count(Arc::clone(&reader), field).unwrap(),
            )
        };
        assert_eq!(statistics("absent"), (i64::MAX, i64::MIN, 0));
        assert_eq!(statistics("both"), (0, 109, 20));
        assert_eq!(statistics("first"), (-3, 3, 7));
        assert_eq!(statistics("none"), (i64::MIN, i64::MAX, 0));
    }

    /// rmp #712: a leaf that has the field without a skipper hides the
    /// statistics of the other leaves, but not their document count.
    #[test]
    fn a_leaf_without_a_skipper_hides_the_bounds_of_a_reader() {
        use crate::document::{Document, NumericDocValuesField};
        use crate::index::index_writer::IndexWriter;
        use crate::index::index_writer_config::IndexWriterConfig;
        use crate::store::{ByteBuffersDirectory, Directory};
        use std::sync::Arc;

        let _ = crate::codecs::register_codec("Lucene104", crate::codecs::Lucene104Codec::new());
        // One writer refuses a field with and without a skipper, so the two
        // leaves come from two indexes.
        let reader_of = |skipper: bool| -> Arc<dyn IndexReader> {
            let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
            let writer = IndexWriter::new(Arc::clone(&dir), IndexWriterConfig::new()).unwrap();
            for i in 0..5 {
                let mut doc = Document::new();
                doc.add(if skipper {
                    NumericDocValuesField::indexed_field("f", i)
                } else {
                    NumericDocValuesField::new("f", i)
                });
                writer.add_document(&doc).unwrap();
            }
            writer.commit().unwrap();
            writer.close().unwrap();
            crate::index::directory_reader::open(dir).unwrap()
        };
        let reader: Arc<dyn IndexReader> = Arc::new(
            crate::index::multi_reader::MultiReader::new_closing(vec![
                reader_of(true),
                reader_of(false),
            ])
            .unwrap(),
        );
        assert_eq!(
            reader_global_min_value(Arc::clone(&reader), "f").unwrap(),
            i64::MIN
        );
        assert_eq!(
            reader_global_max_value(Arc::clone(&reader), "f").unwrap(),
            i64::MAX
        );
        assert_eq!(reader_global_doc_count(reader, "f").unwrap(), 5);
    }
}

#[cfg(test)]
mod ordinal_map_packed_tests {
    use super::*;

    fn segment(terms: Vec<Vec<u8>>) -> Box<dyn SortedDocValues> {
        let ords = (0..terms.len() as i32).collect();
        Box::new(tests::VecSortedDocValues::new(terms, ords))
    }

    fn letters(terms: &[&str]) -> Box<dyn SortedDocValues> {
        segment(terms.iter().map(|t| t.as_bytes().to_vec()).collect())
    }

    /// `String.format("%06d", i)` for `i` in `[from, to)` by `step`, sorted.
    fn numbers(from: usize, to: usize, step: usize) -> Box<dyn SortedDocValues> {
        let mut terms: Vec<Vec<u8>> = (from..to)
            .step_by(step)
            .map(|i| format!("{i:06}").into_bytes())
            .collect();
        terms.sort();
        segment(terms)
    }

    /// rmp #321: `OrdinalMap` keeps its global-ordinal deltas and first
    /// segments in COMPACT `PackedLongValues`, each segment's deltas in a
    /// monotonic one or in a `PackedInts.Mutable` when plain packing costs no
    /// more, and its segment map in two `int[]`; `ramBytesUsed` adds up those
    /// structures (`OrdinalMap.java:236-397`). Measured against
    /// `lucene-core-10.5.0.jar` (`oracle/passD/Oracle.java`, `ORDMAP`).
    #[test]
    fn ram_bytes_used_is_javas() {
        let ram = |mut values: Vec<Box<dyn SortedDocValues>>, ratio: f32| {
            let map = OrdinalMap::build_sorted(None, &mut values, ratio).unwrap();
            (map.ram_bytes_used(), map.get_value_count())
        };
        assert_eq!(
            ram(vec![letters(&["a", "c"]), letters(&["b", "d"])], 0.0),
            (616, 4)
        );
        assert_eq!(ram(vec![letters(&["a", "b"])], 0.0), (144, 2));
        assert_eq!(
            ram(
                vec![
                    letters(&["a", "c"]),
                    letters(&["b", "d"]),
                    letters(&["a", "e"])
                ],
                0.0
            ),
            (720, 5)
        );
        assert_eq!(
            ram(vec![letters(&["a", "c"]), letters(&["a", "b", "c"])], 0.0),
            (224, 3)
        );
        let big = || {
            vec![
                numbers(0, 4000, 2),
                numbers(1, 2000, 2),
                numbers(0, 3000, 3),
            ]
        };
        assert_eq!(ram(big(), 0.0), (5088, 3167));
        assert_eq!(ram(big(), PackedInts::DEFAULT), (5088, 3167));
        assert_eq!(ram(big(), 7.0), (11960, 3167));
        assert_eq!(
            ram(
                vec![numbers(0, 100_000, 7), numbers(3, 100_000, 1013)],
                PackedInts::DEFAULT
            ),
            (38560, 14371)
        );
        // The mappings still resolve as before.
        let map = OrdinalMap::build_sorted(None, &mut big(), PackedInts::DEFAULT).unwrap();
        let mut seen = 0;
        for (segment, len) in [(0usize, 2000i64), (1, 1000), (2, 1000)] {
            for ord in 0..len {
                let global = map.get_global_ords(segment).get(ord);
                assert!(global >= ord);
                seen += 1;
            }
        }
        assert_eq!(seen, 4000);
        assert_eq!(map.get_first_segment_number(0), 0);
    }

    /// rmp #307: `OrdinalMap.getChildResources()` is
    /// `Accountables.namedAccountable("segment map", segmentMap)`
    /// (`OrdinalMap.java:431-438`): `segment map [<SegmentMap.toString()>]`,
    /// the segment map's bytes, and its (empty) children. Measured against
    /// `lucene-core-10.5.0.jar`: `segment map
    /// [org.apache.lucene.index.OrdinalMap$SegmentMap@292d1c71]`, 72 bytes for
    /// two segments.
    #[test]
    fn child_resources_are_javas_named_segment_map() {
        let map =
            OrdinalMap::build_sorted(None, &mut [letters(&["a", "c"]), letters(&["b", "d"])], 0.0)
                .unwrap();
        let children = map.child_resources();
        assert_eq!(children.len(), 1);
        let description = children[0].accountable_to_string();
        let hex = description
            .strip_prefix("segment map [org.apache.lucene.index.OrdinalMap$SegmentMap@")
            .and_then(|rest| rest.strip_suffix(']'))
            .unwrap_or_else(|| panic!("unexpected description {description:?}"));
        assert!(!hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(children[0].ram_bytes_used(), 72);
        assert!(children[0].child_resources().is_empty());
    }
}
