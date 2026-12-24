//! Port of `org.apache.lucene.internal.vectorization.PanamaDocValuesRangeSupport`.

#![deny(unsafe_code)]

use super::doc_values_range_support::sorted_numeric_scalar_range_into_bit_set;
use crate::internal::vectorization::{DocValuesRangeSupport, PanamaVectorConstants};
use crate::util::{FixedBitSet, LongValues};

/// Panama Vector API implementation of [`DocValuesRangeSupport`].
///
/// Equivalent to `org.apache.lucene.internal.vectorization.PanamaDocValuesRangeSupport`.
///
/// Java loads `LONG_SPECIES.length()` values (`LongVector.SPECIES_PREFERRED`,
/// [`PanamaVectorConstants::long_lanes`]) into a scratch buffer, compares them
/// against both bounds at once, and ORs the lane mask into the bit set with
/// [`FixedBitSet::or_mask`]; a scalar loop then covers the documents past
/// `fromDoc + LONG_SPECIES.loopBound(toDoc - fromDoc)`. This port runs the
/// same loop over a lane array of that length.
#[derive(Debug, Default, Clone, Copy)]
pub struct PanamaDocValuesRangeSupport;

impl PanamaDocValuesRangeSupport {
    /// The singleton instance.
    ///
    /// Equivalent to `PanamaDocValuesRangeSupport.INSTANCE`.
    pub const INSTANCE: Self = Self;
}

impl DocValuesRangeSupport for PanamaDocValuesRangeSupport {
    fn range_into_bit_set(
        &self,
        values: &dyn LongValues,
        from_doc: i32,
        to_doc: i32,
        min_value: i64,
        max_value: i64,
        bit_set: &mut FixedBitSet,
        offset: i32,
    ) {
        let vector_len = PanamaVectorConstants::long_lanes() as i32;
        // VectorSpecies.loopBound(length) is `length & -lanes`.
        let loop_bound = from_doc + ((to_doc - from_doc) & -vector_len);

        // SIMD loop: load vector_len values into scratch, compare all at once.
        let mut d = from_doc;
        while d < loop_bound {
            let mut mask_bits = 0u64;
            for i in 0..vector_len {
                let v = values.get(i64::from(d + i));
                if v >= min_value && v <= max_value {
                    mask_bits |= 1u64 << i;
                }
            }
            if mask_bits != 0 {
                bit_set.or_mask((d - offset) as usize, mask_bits, vector_len as usize);
            }
            d += vector_len;
        }

        // Scalar tail for remaining docs.
        let mut d = loop_bound;
        while d < to_doc {
            let v = values.get(i64::from(d));
            if v >= min_value && v <= max_value {
                bit_set.set((d - offset) as usize);
            }
            d += 1;
        }
    }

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
        debug_assert!(
            cardinality > 0,
            "cardinality must be positive: {cardinality}"
        );
        let vector_len = PanamaVectorConstants::long_lanes() as i32;
        let docs_per_vector = vector_len / cardinality;
        if docs_per_vector == 0 || vector_len % cardinality != 0 {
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
            return;
        }

        let vector_doc_end = from_doc + (to_doc - from_doc) / docs_per_vector * docs_per_vector;
        let mut doc = from_doc;
        while doc < vector_doc_end {
            let value_offset = i64::from(doc) * i64::from(cardinality);
            // Flat range check on all lanes, equivalent to the scalar early break
            // on sorted values: a value outside [min, max] that is >= min must be
            // > max, so its lane stays unset, and the collapse ORs the lanes of
            // each doc to match "any value in range".
            let mut in_range = 0u64;
            for lane in 0..vector_len {
                let v = values.get(value_offset + i64::from(lane));
                if v >= min_value && v <= max_value {
                    in_range |= 1u64 << lane;
                }
            }
            let doc_mask = collapse_to_doc_mask(in_range, cardinality, docs_per_vector);
            if doc_mask != 0 {
                bit_set.or_mask((doc - offset) as usize, doc_mask, docs_per_vector as usize);
            }
            doc += docs_per_vector;
        }

        sorted_numeric_scalar_range_into_bit_set(
            values,
            doc,
            to_doc,
            cardinality,
            min_value,
            max_value,
            bit_set,
            offset,
        );
    }
}

/// Sets bit `d` when one of the `cardinality` lanes of document `d` is set.
///
/// Equivalent to `PanamaDocValuesRangeSupport.collapseToDocMask(long, int, int)`.
fn collapse_to_doc_mask(value_mask: u64, cardinality: i32, docs_per_vector: i32) -> u64 {
    let value_mask_per_doc = (1u64 << cardinality) - 1;
    let mut doc_mask = 0u64;
    for d in 0..docs_per_vector {
        let per_doc = (value_mask >> (d * cardinality)) & value_mask_per_doc;
        if per_doc != 0 {
            doc_mask |= 1u64 << d;
        }
    }
    doc_mask
}
