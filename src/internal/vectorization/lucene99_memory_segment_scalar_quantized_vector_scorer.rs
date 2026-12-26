//! Port of
//! `org.apache.lucene.internal.vectorization.Lucene99MemorySegmentScalarQuantizedVectorScorer`.

#![deny(unsafe_code)]

use std::sync::Arc;

use crate::codecs::hnsw::scalar_quantized_scorer::quantize_query;
use crate::codecs::hnsw::{DefaultFlatVectorScorer, FlatVectorsScorer};
use crate::codecs::lucene99::scalar_quantized_scorer::Lucene99ScalarQuantizedVectorScorer;
use crate::error::{LuceneError, Result};
use crate::index::vector_values::{ByteVectorValues, FloatVectorValues, KnnVectorValues};
use crate::index::VectorSimilarityFunction;
use crate::internal::vectorization::lucene99_memory_segment_byte_vector_scorer::{
    check_ordinal, load_vector,
};
use crate::internal::vectorization::PanamaVectorUtilSupport;
use crate::store::MemorySegmentAccessInput;
use crate::util::hnsw::{
    HasKnnVectorValues, RandomVectorScorer, RandomVectorScorerSupplier,
    UpdateableRandomVectorScorer,
};
use crate::util::quantization::quantized_byte_vector_values::LegacyKnnVectorValues;
use crate::util::quantization::{LegacyQuantizedByteVectorValues, ScalarQuantizer};
use crate::util::vector_util;
use crate::util::Bits;

/// Scores Lucene 9.9 scalar-quantized vectors straight out of a mapped segment.
///
/// Equivalent to
/// `org.apache.lucene.internal.vectorization.Lucene99MemorySegmentScalarQuantizedVectorScorer`.
///
/// Each stored node is the quantized vector followed by its four-byte
/// corrective offset. This scorer reads both in place from the memory-mapped
/// file instead of copying the vector to the heap, and only falls back to a
/// scratch buffer for a node that straddles a segment boundary.
///
/// Java tests `vectorValues instanceof LegacyQuantizedByteVectorValues
/// quantized && quantized.getSlice() instanceof MemorySegmentAccessInput`
/// inside the `FlatVectorsScorer` methods and delegates when either test fails.
/// The first test is the pair of `*_legacy_quantized` [`FlatVectorsScorer`]
/// methods, which this type overrides; the second is
/// [`IndexInput::as_memory_segment_access_input`](crate::store::IndexInput::as_memory_segment_access_input).
///
/// # Divergences from Lucene 10.6.1
///
/// * **Enum dispatch instead of method references.** Java picks a `Scorer`
///   functional-interface implementation and a `FloatToFloatFunction` scaler in
///   the constructor; the port stores the same two choices as
///   [`VectorSimilarityFunction`] plus a private kernel discriminant.
/// * **The kernels are scalar**, as explained on [`PanamaVectorUtilSupport`].
#[derive(Debug, Clone, Copy)]
pub struct Lucene99MemorySegmentScalarQuantizedVectorScorer;

impl Lucene99MemorySegmentScalarQuantizedVectorScorer {
    /// The singleton instance.
    ///
    /// Equivalent to `Lucene99MemorySegmentScalarQuantizedVectorScorer.INSTANCE`.
    pub const INSTANCE: Self = Self;

    /// Returns the scorer Lucene delegates to when the memory-segment path does
    /// not apply.
    ///
    /// Equivalent to the private static `DELEGATE` field, which is
    /// `new Lucene99ScalarQuantizedVectorScorer(DefaultFlatVectorScorer.INSTANCE)`.
    fn delegate() -> Lucene99ScalarQuantizedVectorScorer {
        Lucene99ScalarQuantizedVectorScorer::new(Arc::new(DefaultFlatVectorScorer::INSTANCE))
    }

    /// Returns a scorer for a float `target`, reading the stored vectors in
    /// place from `input`.
    ///
    /// Equivalent to the `RandomVectorScorerImpl` branch of
    /// `getRandomVectorScorer(VectorSimilarityFunction, KnnVectorValues, float[])`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when `input` is shorter than
    /// the node data it is supposed to hold, and propagates any error raised
    /// while quantizing the query or cloning the input.
    pub fn random_vector_scorer(
        similarity_function: VectorSimilarityFunction,
        values: Box<dyn LegacyQuantizedByteVectorValues>,
        input: Box<dyn MemorySegmentAccessInput>,
        target: &[f32],
    ) -> Result<Box<dyn RandomVectorScorer>> {
        let base = QuantizedScorerBase::new(similarity_function, values, input)?;
        let mut target_bytes = vec![0u8; target.len()];
        let query_offset = quantize_query(
            target,
            &mut target_bytes,
            similarity_function,
            base.get_quantizer(),
        )?;
        Ok(Box::new(HeapQueryScorer {
            base,
            target_bytes,
            query_offset,
        }))
    }

    /// Returns a scorer supplier that scores stored vectors against each other,
    /// both read in place from `input`.
    ///
    /// Equivalent to the `RandomVectorScorerSupplierImpl` branch of
    /// `getRandomVectorScorerSupplier(VectorSimilarityFunction, KnnVectorValues)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when `input` is shorter than
    /// the node data it is supposed to hold, and propagates any error raised
    /// while cloning the input.
    pub fn random_vector_scorer_supplier(
        similarity_function: VectorSimilarityFunction,
        values: Box<dyn LegacyQuantizedByteVectorValues>,
        input: Box<dyn MemorySegmentAccessInput>,
    ) -> Result<Box<dyn RandomVectorScorerSupplier>> {
        Ok(Box::new(SegmentQuerySupplier {
            base: QuantizedScorerBase::new(similarity_function, values, input)?,
        }))
    }
}

impl FlatVectorsScorer for Lucene99MemorySegmentScalarQuantizedVectorScorer {
    fn get_random_vector_scorer_supplier_float(
        &self,
        similarity_function: VectorSimilarityFunction,
        vector_values: Box<dyn FloatVectorValues>,
    ) -> Result<Box<dyn RandomVectorScorerSupplier>> {
        Self::delegate().get_random_vector_scorer_supplier_float(similarity_function, vector_values)
    }

    fn get_random_vector_scorer_supplier_byte(
        &self,
        similarity_function: VectorSimilarityFunction,
        vector_values: Box<dyn ByteVectorValues>,
    ) -> Result<Box<dyn RandomVectorScorerSupplier>> {
        Self::delegate().get_random_vector_scorer_supplier_byte(similarity_function, vector_values)
    }

    fn get_random_vector_scorer_float(
        &self,
        similarity_function: VectorSimilarityFunction,
        vector_values: Box<dyn FloatVectorValues>,
        target: &[f32],
    ) -> Result<Box<dyn RandomVectorScorer>> {
        Self::delegate().get_random_vector_scorer_float(similarity_function, vector_values, target)
    }

    fn get_random_vector_scorer_byte(
        &self,
        similarity_function: VectorSimilarityFunction,
        vector_values: Box<dyn ByteVectorValues>,
        target: &[u8],
    ) -> Result<Box<dyn RandomVectorScorer>> {
        // Java routes the byte query straight to the delegate too.
        Self::delegate().get_random_vector_scorer_byte(similarity_function, vector_values, target)
    }

    /// Equivalent to `getRandomVectorScorerSupplier` called with a
    /// `LegacyQuantizedByteVectorValues`: the memory-segment supplier when the
    /// values' slice is a `MemorySegmentAccessInput`, the delegate otherwise
    /// (`Lucene99MemorySegmentScalarQuantizedVectorScorer.java:50-58`).
    fn get_random_vector_scorer_supplier_legacy_quantized(
        &self,
        similarity_function: VectorSimilarityFunction,
        vector_values: Box<dyn LegacyQuantizedByteVectorValues>,
    ) -> Result<Box<dyn RandomVectorScorerSupplier>> {
        match memory_segment_input(vector_values.as_ref())? {
            Some(input) => {
                Self::random_vector_scorer_supplier(similarity_function, vector_values, input)
            }
            None => Self::delegate().get_random_vector_scorer_supplier_legacy_quantized(
                similarity_function,
                vector_values,
            ),
        }
    }

    /// Equivalent to `getRandomVectorScorer(…, float[])` called with a
    /// `LegacyQuantizedByteVectorValues`: the memory-segment scorer when the
    /// values' slice is a `MemorySegmentAccessInput`, the delegate otherwise
    /// (`Lucene99MemorySegmentScalarQuantizedVectorScorer.java:61-69`).
    fn get_random_vector_scorer_legacy_quantized(
        &self,
        similarity_function: VectorSimilarityFunction,
        vector_values: Box<dyn LegacyQuantizedByteVectorValues>,
        target: &[f32],
    ) -> Result<Box<dyn RandomVectorScorer>> {
        match memory_segment_input(vector_values.as_ref())? {
            Some(input) => {
                Self::random_vector_scorer(similarity_function, vector_values, input, target)
            }
            None => Self::delegate().get_random_vector_scorer_legacy_quantized(
                similarity_function,
                vector_values,
                target,
            ),
        }
    }
}

/// `quantized.getSlice() instanceof MemorySegmentAccessInput input`: returns a
/// handle on the values' slice when it is a memory-segment input.
///
/// Java keeps the slice the values hold; the scorer here takes its own handle
/// (`clone()`), because it then takes ownership of the values too.
fn memory_segment_input(
    values: &dyn LegacyQuantizedByteVectorValues,
) -> Result<Option<Box<dyn MemorySegmentAccessInput>>> {
    match values
        .get_slice()
        .and_then(|slice| slice.as_memory_segment_access_input())
    {
        Some(input) => Ok(Some(input.clone_access_input()?)),
        None => Ok(None),
    }
}

/// Which integer kernel scores one quantized vector against another.
///
/// Equivalent to the `Scorer` functional interface Lucene binds in
/// `RandomVectorScorerBase`'s constructor with a method reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuantizedKernel {
    /// `euclidean`: unsigned-byte square distance.
    Euclidean,
    /// `int4Euclidean`: one component per byte.
    Int4Euclidean,
    /// `compressedInt4Euclidean`: two components packed per byte.
    CompressedInt4Euclidean,
    /// `dotProduct`: unsigned-byte dot product.
    DotProduct,
    /// `int4DotProduct`: one component per byte.
    Int4DotProduct,
    /// `compressedInt4DotProduct`: two components packed per byte.
    CompressedInt4DotProduct,
}

/// The state every memory-segment quantized scorer carries.
///
/// Equivalent to the private abstract
/// `Lucene99MemorySegmentScalarQuantizedVectorScorer.RandomVectorScorerBase`.
struct QuantizedScorerBase {
    quantizer: ScalarQuantizer,
    const_multiplier: f32,
    similarity_function: VectorSimilarityFunction,
    kernel: QuantizedKernel,
    input: Box<dyn MemorySegmentAccessInput>,
    vector_byte_size: usize,
    node_size: usize,
    max_ord: i32,
    scratch: Vec<u8>,
    /// The values the scorer was built over, which answer `ordToDoc` and
    /// `getAcceptOrds` as Java's `AbstractRandomVectorScorer` does.
    values: LegacyKnnVectorValues,
}

impl QuantizedScorerBase {
    /// Equivalent to
    /// `RandomVectorScorerBase(VectorSimilarityFunction, LegacyQuantizedByteVectorValues, MemorySegmentAccessInput)`.
    fn new(
        similarity_function: VectorSimilarityFunction,
        values: Box<dyn LegacyQuantizedByteVectorValues>,
        input: Box<dyn MemorySegmentAccessInput>,
    ) -> Result<Self> {
        let quantizer = *values.scalar_quantizer();
        let dimension = values.dimension();
        // Equivalent to `this.vectorByteSize = values.getVectorByteLength()`.
        let vector_byte_size = values.vector_byte_length().max(0) as usize;
        let node_size = vector_byte_size + std::mem::size_of::<f32>();
        let max_ord = values.size();

        let compressed = vector_byte_size != dimension as usize;
        let kernel = match similarity_function {
            VectorSimilarityFunction::EUCLIDEAN => {
                if quantizer.get_bits() <= 4 {
                    if compressed {
                        QuantizedKernel::CompressedInt4Euclidean
                    } else {
                        QuantizedKernel::Int4Euclidean
                    }
                } else {
                    QuantizedKernel::Euclidean
                }
            }
            _ => {
                if quantizer.get_bits() <= 4 {
                    if compressed {
                        QuantizedKernel::CompressedInt4DotProduct
                    } else {
                        QuantizedKernel::Int4DotProduct
                    }
                } else {
                    QuantizedKernel::DotProduct
                }
            }
        };

        let base = Self {
            const_multiplier: quantizer.get_constant_multiplier(),
            quantizer,
            similarity_function,
            kernel,
            input,
            vector_byte_size,
            node_size,
            max_ord,
            scratch: Vec::new(),
            values: LegacyKnnVectorValues::new(values),
        };
        base.check_invariants()?;
        Ok(base)
    }

    /// Equivalent to the final `RandomVectorScorerBase.checkInvariants()`.
    ///
    /// # Errors
    ///
    /// `IllegalArgumentException("input length is less than expected vector
    /// data")` when the input cannot hold `maxOrd` nodes.
    fn check_invariants(&self) -> Result<()> {
        if self.input.length() < (self.node_size as i64) * i64::from(self.max_ord) {
            return Err(LuceneError::illegal_argument(
                "input length is less than expected vector data".to_string(),
            ));
        }
        Ok(())
    }

    /// Equivalent to `RandomVectorScorerBase.getQuantizer()`.
    fn get_quantizer(&self) -> &ScalarQuantizer {
        &self.quantizer
    }

    /// Equivalent to `AbstractRandomVectorScorer.ordToDoc(int)`.
    fn ord_to_doc(&self, ord: i32) -> i32 {
        self.values.ord_to_doc(ord)
    }

    /// Equivalent to `AbstractRandomVectorScorer.getAcceptOrds(Bits)`,
    /// `values.getAcceptOrds(acceptDocs)`.
    fn get_accept_ords<'a>(&self, accept_docs: Option<&'a dyn Bits>) -> Option<Box<dyn Bits + 'a>> {
        self.values.get_accept_ords(accept_docs)
    }

    /// Returns the quantized vector and corrective offset stored at `ord`.
    ///
    /// Equivalent to `RandomVectorScorerBase.getNode(int)`. The vector is
    /// returned as an owned buffer rather than as a view; see the divergence
    /// note on [`SegmentQueryScorer`].
    fn get_node(&mut self, ord: i32) -> Result<(Vec<u8>, f32)> {
        check_ordinal(ord, self.max_ord)?;
        let byte_offset = i64::from(ord) * self.node_size as i64;
        let located = load_vector(
            self.input.as_mut(),
            &mut self.scratch,
            byte_offset,
            self.node_size,
        )?;
        let node = located.resolve(&self.scratch);
        let vector = node[..self.vector_byte_size].to_vec();
        let offset = f32::from_le_bytes([
            node[self.vector_byte_size],
            node[self.vector_byte_size + 1],
            node[self.vector_byte_size + 2],
            node[self.vector_byte_size + 3],
        ]);
        Ok((vector, offset))
    }

    /// Scores `doc` against `query` with the kernel chosen for this similarity.
    ///
    /// Equivalent to calling the bound `Scorer.score(MemorySegment)`. `packed`
    /// says whether the query is itself a packed stored vector, which selects
    /// between Lucene's `*SinglePacked` and `*BothPacked` kernels.
    fn kernel_score(&self, query: &[u8], doc: &[u8], query_is_packed: bool) -> Result<i32> {
        match self.kernel {
            QuantizedKernel::Euclidean => {
                PanamaVectorUtilSupport::uint8_square_distance(query, doc)
            }
            QuantizedKernel::Int4Euclidean => {
                PanamaVectorUtilSupport::int4_square_distance(query, doc)
            }
            QuantizedKernel::CompressedInt4Euclidean => {
                if query_is_packed {
                    PanamaVectorUtilSupport::int4_square_distance_both_packed(query, doc)
                } else {
                    PanamaVectorUtilSupport::int4_square_distance_single_packed(query, doc)
                }
            }
            QuantizedKernel::DotProduct => PanamaVectorUtilSupport::uint8_dot_product(query, doc),
            QuantizedKernel::Int4DotProduct => {
                PanamaVectorUtilSupport::int4_dot_product(query, doc)
            }
            QuantizedKernel::CompressedInt4DotProduct => {
                if query_is_packed {
                    PanamaVectorUtilSupport::int4_dot_product_both_packed(query, doc)
                } else {
                    PanamaVectorUtilSupport::int4_dot_product_single_packed(query, doc)
                }
            }
        }
    }

    /// Applies the score scaler bound for this similarity.
    ///
    /// Equivalent to the `FloatToFloatFunction scaler` field.
    fn scale(&self, value: f32) -> f32 {
        match self.similarity_function {
            VectorSimilarityFunction::EUCLIDEAN => {
                vector_util::normalize_distance_to_unit_interval(value)
            }
            VectorSimilarityFunction::DOT_PRODUCT | VectorSimilarityFunction::COSINE => {
                vector_util::normalize_to_unit_interval(value)
            }
            VectorSimilarityFunction::MAXIMUM_INNER_PRODUCT => {
                vector_util::scale_max_inner_product_score(value)
            }
        }
    }

    /// Equivalent to `RandomVectorScorerBase.scoreBody(int, float)`.
    fn score_body(
        &mut self,
        ord: i32,
        query: &[u8],
        query_is_packed: bool,
        query_offset: f32,
    ) -> Result<f32> {
        check_ordinal(ord, self.max_ord)?;
        let (vector, node_offset) = self.get_node(ord)?;
        let raw = self.kernel_score(query, &vector, query_is_packed)? as f32;
        Ok(self.scale(raw * self.const_multiplier + node_offset + query_offset))
    }
}

/// Scores stored vectors against a quantized float query held on the heap.
///
/// Equivalent to the private
/// `Lucene99MemorySegmentScalarQuantizedVectorScorer.RandomVectorScorerImpl`.
struct HeapQueryScorer {
    base: QuantizedScorerBase,
    target_bytes: Vec<u8>,
    query_offset: f32,
}

impl HasKnnVectorValues for HeapQueryScorer {
    /// Equivalent to `AbstractRandomVectorScorer.values()`
    /// (`RandomVectorScorer.java:109-112`), inherited through
    /// `RandomVectorScorerBase`, `super(values)`: the values the scorer reads.
    fn values(&self) -> Option<&dyn KnnVectorValues> {
        Some(&self.base.values)
    }
}

impl RandomVectorScorer for HeapQueryScorer {
    fn score(&mut self, node: i32) -> Result<f32> {
        self.base
            .score_body(node, &self.target_bytes, false, self.query_offset)
    }

    fn max_ord(&self) -> i32 {
        self.base.max_ord
    }

    fn ord_to_doc(&self, ord: i32) -> i32 {
        self.base.ord_to_doc(ord)
    }

    fn get_accept_ords<'a>(&self, accept_docs: Option<&'a dyn Bits>) -> Option<Box<dyn Bits + 'a>> {
        self.base.get_accept_ords(accept_docs)
    }
}

/// Supplies scorers that compare two stored vectors.
///
/// Equivalent to the private record
/// `Lucene99MemorySegmentScalarQuantizedVectorScorer.RandomVectorScorerSupplierImpl`.
struct SegmentQuerySupplier {
    base: QuantizedScorerBase,
}

impl RandomVectorScorerSupplier for SegmentQuerySupplier {
    fn scorer(&self) -> Result<Box<dyn UpdateableRandomVectorScorer>> {
        Ok(Box::new(SegmentQueryScorer {
            base: self.base.try_clone()?,
            query: Vec::new(),
            query_offset: 0.0,
        }))
    }

    fn copy(&self) -> Result<Box<dyn RandomVectorScorerSupplier>> {
        Ok(Box::new(Self {
            base: self.base.try_clone()?,
        }))
    }
}

impl QuantizedScorerBase {
    /// Clones the state, giving the copy its own handle on the input.
    ///
    /// Java shares the `MemorySegmentAccessInput` between a supplier and every
    /// scorer it creates; Rust needs one owner per scorer because reading
    /// through the input takes `&mut self`.
    fn try_clone(&self) -> Result<Self> {
        Ok(Self {
            quantizer: self.quantizer,
            const_multiplier: self.const_multiplier,
            similarity_function: self.similarity_function,
            kernel: self.kernel,
            input: self.input.clone_access_input()?,
            vector_byte_size: self.vector_byte_size,
            node_size: self.node_size,
            max_ord: self.max_ord,
            scratch: Vec::new(),
            values: LegacyKnnVectorValues::new(self.values.copy_legacy()?),
        })
    }
}

/// Scores one stored vector against another, both read from the segment.
///
/// Equivalent to the private
/// `Lucene99MemorySegmentScalarQuantizedVectorScorer.UpdateableRandomVectorScorerImpl`.
///
/// # Divergence from Lucene 10.6.1
///
/// Java stores the query as the `MemorySegment` that `getNode` returned. When
/// the query node straddles a segment boundary that segment *is* the scratch
/// buffer, which the next `getNode` call overwrites, so the query silently
/// changes underneath the scorer. Rust's ownership rules forbid that alias, and
/// reproducing it would mean reproducing a latent correctness hazard, so this
/// port copies the query vector when the scoring ordinal is set.
struct SegmentQueryScorer {
    base: QuantizedScorerBase,
    query: Vec<u8>,
    query_offset: f32,
}

impl HasKnnVectorValues for SegmentQueryScorer {
    /// Equivalent to `AbstractRandomVectorScorer.values()`
    /// (`RandomVectorScorer.java:109-112`), inherited through
    /// `RandomVectorScorerBase`, `super(values)`: the values the scorer reads.
    fn values(&self) -> Option<&dyn KnnVectorValues> {
        Some(&self.base.values)
    }
}

impl RandomVectorScorer for SegmentQueryScorer {
    fn score(&mut self, node: i32) -> Result<f32> {
        self.base
            .score_body(node, &self.query, true, self.query_offset)
    }

    fn max_ord(&self) -> i32 {
        self.base.max_ord
    }

    fn ord_to_doc(&self, ord: i32) -> i32 {
        self.base.ord_to_doc(ord)
    }

    fn get_accept_ords<'a>(&self, accept_docs: Option<&'a dyn Bits>) -> Option<Box<dyn Bits + 'a>> {
        self.base.get_accept_ords(accept_docs)
    }
}

impl UpdateableRandomVectorScorer for SegmentQueryScorer {
    fn set_scoring_ordinal(&mut self, ord: i32) -> Result<()> {
        check_ordinal(ord, self.base.max_ord)?;
        let (vector, offset) = self.base.get_node(ord)?;
        self.query = vector;
        self.query_offset = offset;
        Ok(())
    }
}

impl std::fmt::Display for Lucene99MemorySegmentScalarQuantizedVectorScorer {
    /// Port of `Lucene99MemorySegmentScalarQuantizedVectorScorer.toString()`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Lucene99MemorySegmentScalarQuantizedVectorScorer()")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::mmap::MMapDirectory;
    use crate::store::{Directory, DEFAULT_IO_CONTEXT};
    use crate::util::quantization::quantized_byte_vector_values::{
        assert_values_is, TwoLegacyVectors,
    };

    /// `AbstractRandomVectorScorer.values()` (`RandomVectorScorer.java:109-112`)
    /// is the values each scorer was built over.
    #[test]
    fn the_scorers_values_are_the_scored_values() {
        let temp = tempfile::tempdir().unwrap();
        let dir = MMapDirectory::open(temp.path()).unwrap();
        let mut out = dir.create_output("vectors", &*DEFAULT_IO_CONTEXT).unwrap();
        // Two nodes of three components and a four-byte offset.
        out.write_bytes(&[0; 14], 0, 14).unwrap();
        out.close().unwrap();
        let input = dir.open_input("vectors", &*DEFAULT_IO_CONTEXT).unwrap();
        let base = || {
            QuantizedScorerBase::new(
                VectorSimilarityFunction::EUCLIDEAN,
                TwoLegacyVectors::boxed(7),
                input
                    .as_memory_segment_access_input()
                    .expect("a mapped input")
                    .clone_access_input()
                    .unwrap(),
            )
            .unwrap()
        };

        let scorer = HeapQueryScorer {
            base: base(),
            target_bytes: vec![0; 3],
            query_offset: 0.0,
        };
        assert_values_is(&scorer, &scorer.base.values);

        let scorer = SegmentQueryScorer {
            base: base(),
            query: vec![0; 3],
            query_offset: 0.0,
        };
        assert_values_is(&scorer, &scorer.base.values);
    }
}
