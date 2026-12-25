//! Port of `org.apache.lucene.internal.vectorization.DocValuesRangeSupport`.

#![deny(unsafe_code)]

use std::fmt::Debug;

use crate::util::{FixedBitSet, LongValues};

/// Backend for SIMD-accelerated doc values range operations.
///
/// Equivalent to `org.apache.lucene.internal.vectorization.DocValuesRangeSupport`.
///
/// Implementations fill a [`FixedBitSet`] with the doc IDs in a range whose
/// values satisfy a numeric range predicate. Lucene uses the default scalar
/// implementation when the Panama Vector API is unavailable, and a
/// SIMD-accelerated one otherwise; only the scalar one exists in this port (see
/// the [module docs](super)).
///
/// # Divergence from Lucene 10.6.1
///
/// The `Send + Sync + Debug` bounds are not in the Java interface. Rust needs
/// them because
/// [`VectorizationProvider::get_doc_values_range_support`](super::VectorizationProvider::get_doc_values_range_support)
/// hands out a `'static` reference to a shared singleton.
pub trait DocValuesRangeSupport: Send + Sync + Debug {
    /// Fills `bit_set` with the doc IDs in `[from_doc, to_doc)` whose values
    /// (read via `values`) are in `[min_value, max_value]`.
    ///
    /// Equivalent to
    /// `DocValuesRangeSupport.rangeIntoBitSet(LongValues, int, int, long, long, FixedBitSet, int)`.
    /// `offset` is subtracted from each doc ID before the bit is set.
    ///
    /// # Panics
    ///
    /// Panics when a matching doc ID falls outside `bit_set` after `offset` is
    /// subtracted, standing in for Java's `IndexOutOfBoundsException`.
    #[allow(clippy::too_many_arguments)]
    fn range_into_bit_set(
        &self,
        values: &dyn LongValues,
        from_doc: i32,
        to_doc: i32,
        min_value: i64,
        max_value: i64,
        bit_set: &mut FixedBitSet,
        offset: i32,
    );

    /// Fills `bit_set` with the doc IDs in `[from_doc, to_doc)` that have at
    /// least one value in `[min_value, max_value]`, over a dense field that
    /// stores exactly `cardinality` sorted values per document. The values of
    /// `doc` are at `doc * cardinality` and the positions after it.
    ///
    /// Equivalent to
    /// `DocValuesRangeSupport.sortedNumericRangeIntoBitSet(LongValues, int, int, int, long, long, FixedBitSet, int)`,
    /// whose default is this scalar loop: the values of a document are sorted,
    /// so its first one at or above `min_value` decides.
    ///
    /// # Panics
    ///
    /// As [`range_into_bit_set`](Self::range_into_bit_set).
    #[allow(clippy::too_many_arguments)]
    fn sorted_numeric_range_into_bit_set(
        &self,
        values: &dyn LongValues,
        from_doc: i32,
        to_doc: i32,
        cardinality: i32,
        min_value: i64,
        max_value: i64,
        bit_set: &mut FixedBitSet,
        offset: i32,
    ) {
        sorted_numeric_scalar_range_into_bit_set(
            values,
            from_doc,
            to_doc,
            cardinality,
            min_value,
            max_value,
            bit_set,
            offset,
        );
    }
}

/// The loop of `rangeIntoBitSet` both supports run.
///
/// Java's vector support loads the values of one vector into a scratch buffer,
/// compares them against both bounds and ORs the mask into the bit set; its
/// scalar support compares and sets one document at a time. Both set the same
/// bits. This loop is the first one over the documents of one bit set word at
/// a time: the values are read through [`LongValues::fill`], in document
/// order, with one dynamic call per batch of four words.
#[allow(clippy::too_many_arguments)]
pub(super) fn batched_range_into_bit_set(
    values: &dyn LongValues,
    from_doc: i32,
    to_doc: i32,
    min_value: i64,
    max_value: i64,
    bit_set: &mut FixedBitSet,
    offset: i32,
) {
    const BATCH_SIZE: usize = 4 * 64;
    let mut scratch = [0i64; BATCH_SIZE];
    let mut doc = from_doc;
    while doc < to_doc {
        let count = (to_doc - doc).min(BATCH_SIZE as i32);
        let batch = &mut scratch[..count as usize];
        values.fill(i64::from(doc), batch);
        for word in batch.chunks(64) {
            let mask = range_mask(word, min_value, max_value);
            if mask != 0 {
                bit_set.or_mask((doc - offset) as usize, mask, word.len());
            }
            doc += word.len() as i32;
        }
    }
}

/// The mask of the at most 64 `values` that are in `[min_value, max_value]`.
#[inline]
pub(crate) fn range_mask(values: &[i64], min_value: i64, max_value: i64) -> u64 {
    debug_assert!(values.len() <= 64);
    values.iter().enumerate().fold(0, |mask, (i, &v)| {
        mask | u64::from(v >= min_value && v <= max_value) << (i & 63)
    })
}

/// The default of [`DocValuesRangeSupport::sorted_numeric_range_into_bit_set`],
/// which an override calls as `DocValuesRangeSupport.super`.
#[allow(clippy::too_many_arguments)]
pub(super) fn sorted_numeric_scalar_range_into_bit_set(
    values: &dyn LongValues,
    from_doc: i32,
    to_doc: i32,
    cardinality: i32,
    min_value: i64,
    max_value: i64,
    bit_set: &mut FixedBitSet,
    offset: i32,
) {
    for doc in from_doc..to_doc {
        let value_offset = i64::from(doc) * i64::from(cardinality);
        for i in 0..i64::from(cardinality) {
            let value = values.get(value_offset + i);
            if value >= min_value {
                if value <= max_value {
                    bit_set.set((doc - offset) as usize);
                }
                break;
            }
        }
    }
}
