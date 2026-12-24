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
/// # Divergence from Lucene 10.5.0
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
