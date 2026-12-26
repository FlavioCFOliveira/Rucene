//! Scalar-quantized vectors ported from `org.apache.lucene.codecs.lucene104`.
//!
//! Stores each float vector as one byte (or half a byte) per dimension, against
//! a per-field centroid, with the corrections that let the compressed form be
//! scored directly.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::codecs::codec_util::{check_index_header, retrieve_checksum};
use crate::codecs::hnsw::flat_vectors::{
    DocsWithFieldSet, FlatFieldVectorWriter, FlatFieldVectorsWriter, FlatVectorsFormat,
    FlatVectorsReader, FlatVectorsScorer, FlatVectorsWriter, MergeScorerData,
    SharedFlatFieldVectorsWriter,
};
use crate::codecs::knn_vectors::{
    FieldVectorWriter, KnnFieldVectorsWriter, KnnVectorsFormat, KnnVectorsReader, KnnVectorsWriter,
    MergedVectorValues,
};
use crate::codecs::lucene90::indexed_disi::IndexedDISI;
use crate::codecs::lucene95::{HasIndexSlice, IndexSliceRef, OrdToDocDISIReaderConfiguration};
use crate::codecs::lucene99::flat_vectors_format::{
    sparse_accept_ords, EmptyOffHeapFloatVectorValues,
};
use crate::codecs::state::{OwnedSegmentWriteState, SegmentReadState, SegmentWriteState};
use crate::error::{LuceneError, Result};
use crate::index::index_sorter::SorterDocMap;
use crate::index::vector_values::{list_index_out_of_bounds, VectorList};
use crate::index::{
    segment_file_name, ByteVectorValues, DenseDocIndexIterator, DocIndexIterator, FieldInfo,
    FloatVectorValues, KnnVectorValues, MergeState, VectorEncoding, VectorSimilarityFunction,
};
use crate::internal::hppc::FloatArrayList;
use crate::search::vector_scorer::OffHeapVectorScorer;
use crate::search::NO_MORE_DOCS;
use crate::store::SharedIndexInput;
use crate::store::{Directory, IOContext, IndexInput, IndexOutput};
use crate::util::extra::LongValues;
use crate::util::hnsw::scorer::{
    CloseableRandomVectorScorerSupplier, RandomVectorScorer, RandomVectorScorerSupplier,
    UpdateableRandomVectorScorer,
};
use crate::util::java_collections::java_float_hash_code;
use crate::util::packed::{DirectMonotonicMeta, DirectMonotonicReader};
use crate::util::quantization::{
    OptimizedScalarQuantizer, QuantizationResult, QuantizedByteVectorValues,
    QuantizedVectorsReader, ScalarEncoding, ScalarQuantizer,
};
use crate::util::vector_util;
use crate::util::{Bits, IOUtils};

/// Info-stream component name this format reports under.
pub const QUANTIZED_VECTOR_COMPONENT: &str = "QVEC";
/// SPI name of the format.
pub const NAME: &str = "Lucene104ScalarQuantizedVectorsFormat";

/// The SPI name of the HNSW-over-scalar-quantized format.
///
/// Equivalent to `Lucene104HnswScalarQuantizedVectorsFormat.NAME`, which is
/// **not** the class name: Lucene registers it as
/// `Lucene104HnswBinaryQuantizedVectorsFormat`, and a segment written by Lucene
/// carries that string, so the port must answer with it.
pub const HNSW_NAME: &str = "Lucene104HnswBinaryQuantizedVectorsFormat";
/// First format version.
pub const VERSION_START: i32 = 0;
/// Current format version.
pub const VERSION_CURRENT: i32 = VERSION_START;
/// Codec name of the metadata file.
pub const META_CODEC_NAME: &str = "Lucene104ScalarQuantizedVectorsFormatMeta";
/// Codec name of the vector data file.
pub const VECTOR_DATA_CODEC_NAME: &str = "Lucene104ScalarQuantizedVectorsFormatData";
/// Extension of the metadata file.
pub const META_EXTENSION: &str = "vemq";
/// Extension of the vector data file.
pub const VECTOR_DATA_EXTENSION: &str = "veq";
/// Block shift of the monotonic ord-to-doc mapping.
pub const DIRECT_MONOTONIC_BLOCK_SHIFT: i32 = 16;
/// Largest vector dimension this format accepts.
pub const MAX_DIMS: i32 = 1024;

/// Writes the corrective terms that follow a quantized record. Index-side
/// records and query-side records share this layout, so this is the one
/// definition of it.
///
/// Equivalent to `Lucene104ScalarQuantizedVectorsFormat.writeCorrections`.
fn write_corrections(output: &mut dyn IndexOutput, corrections: &QuantizationResult) -> Result<()> {
    // `Float.floatToIntBits`
    // (`Lucene104ScalarQuantizedVectorsFormat.java:118-120`).
    output.write_int(java_float_hash_code(corrections.lower_interval))?;
    output.write_int(java_float_hash_code(corrections.upper_interval))?;
    output.write_int(java_float_hash_code(corrections.additional_correction))?;
    output.write_int(corrections.quantized_component_sum)
}

/// Packs a quantized query-side record from `scratch` into `dest` and writes it
/// with its corrections. The writer and the reader produce query-side records
/// through this function.
///
/// Equivalent to `Lucene104ScalarQuantizedVectorsFormat.writeQueryRecord`.
fn write_query_record(
    out: &mut dyn IndexOutput,
    scratch: &[u8],
    dest: &mut [u8],
    corrections: &QuantizationResult,
) -> Result<()> {
    OptimizedScalarQuantizer::transpose_half_byte(scratch, dest);
    out.write_bytes(dest, 0, dest.len())?;
    write_corrections(out, corrections)
}

/// Returns the buffer an index-side record of `discrete_dims` quantized bytes
/// is packed into: empty for the encodings whose record is the quantized bytes
/// themselves, for which Java aliases the scratch array.
fn index_record_buffer(encoding: ScalarEncoding, discrete_dims: usize) -> Vec<u8> {
    match encoding {
        ScalarEncoding::UnsignedByte | ScalarEncoding::SevenBit => Vec::new(),
        ScalarEncoding::PackedNibble
        | ScalarEncoding::SingleBitQueryNibble
        | ScalarEncoding::DibitQueryNibble => {
            vec![0u8; encoding.get_doc_packed_length(discrete_dims as i32).max(0) as usize]
        }
    }
}

/// Packs a quantized index-side record from `scratch` into `dest`, a buffer
/// [`index_record_buffer`] sized, and returns the bytes to write.
///
/// `UNSIGNED_BYTE` and `SEVEN_BIT` write the quantized bytes as they are, so
/// for them the answer is `scratch` itself and `dest` stays untouched, as when
/// Java's callers pass the same array for both.
///
/// Equivalent to `Lucene104ScalarQuantizedVectorsWriter.packIndexRecord`.
fn pack_index_record<'a>(
    encoding: ScalarEncoding,
    scratch: &'a [u8],
    dest: &'a mut [u8],
) -> Result<&'a [u8]> {
    match encoding {
        ScalarEncoding::PackedNibble => {
            OffHeapScalarQuantizedVectorValues::pack_nibbles(scratch, dest)?;
        }
        ScalarEncoding::SingleBitQueryNibble => {
            OptimizedScalarQuantizer::pack_as_binary(scratch, dest);
        }
        ScalarEncoding::DibitQueryNibble => {
            OptimizedScalarQuantizer::transpose_dibit(scratch, dest);
        }
        ScalarEncoding::UnsignedByte | ScalarEncoding::SevenBit => return Ok(scratch),
    }
    Ok(dest)
}

/// One field's entry in the metadata file.
///
/// Equivalent to `Lucene104ScalarQuantizedVectorsReader.FieldEntry`.
#[derive(Clone, Debug)]
pub struct FieldEntry {
    /// How the field's vectors are scored.
    pub similarity_function: VectorSimilarityFunction,
    /// How the raw vectors were encoded.
    pub vector_encoding: VectorEncoding,
    /// How many components each vector has.
    pub dimension: i32,
    /// Where the field's vectors start in the data file.
    pub vector_data_offset: i64,
    /// How many bytes the field's vectors occupy.
    pub vector_data_length: i64,
    /// How many vectors the field holds.
    pub size: i32,
    /// How the quantized components are packed.
    pub scalar_encoding: ScalarEncoding,
    /// The centroid every vector was quantized against.
    pub centroid: Option<Vec<f32>>,
    /// Dot product of the centroid with itself.
    pub centroid_dp: f32,
    /// How the vector ordinals map back to document ids.
    pub ord_to_doc: OrdToDocDISIReaderConfiguration,
}

impl FieldEntry {
    /// Reads one field's entry.
    ///
    /// Equivalent to `FieldEntry.create(IndexInput, VectorEncoding, VectorSimilarityFunction)`.
    pub fn create(
        input: &mut dyn IndexInput,
        vector_encoding: VectorEncoding,
        similarity_function: VectorSimilarityFunction,
    ) -> Result<Self> {
        let dimension = input.read_v_int()?;
        let vector_data_offset = input.read_v_long()?;
        let vector_data_length = input.read_v_long()?;
        let size = input.read_v_int()?;

        let mut scalar_encoding = ScalarEncoding::UnsignedByte;
        let mut centroid = None;
        let mut centroid_dp = 0.0f32;

        if size > 0 {
            let wire_number = input.read_v_int()?;
            scalar_encoding = ScalarEncoding::from_wire_number(wire_number).ok_or_else(|| {
                LuceneError::illegal_state(format!(
                    "Could not get ScalarEncoding from wire number: {wire_number}"
                ))
            })?;
            let mut values = vec![0f32; dimension.max(0) as usize];
            for slot in values.iter_mut() {
                *slot = f32::from_bits(input.read_int()? as u32);
            }
            centroid = Some(values);
            centroid_dp = f32::from_bits(input.read_int()? as u32);
        }

        let ord_to_doc = OrdToDocDISIReaderConfiguration::read_stored_meta(input, size)?;

        Ok(Self {
            similarity_function,
            vector_encoding,
            dimension,
            vector_data_offset,
            vector_data_length,
            size,
            scalar_encoding,
            centroid,
            centroid_dp,
            ord_to_doc,
        })
    }
}

/// Reads one field's quantized vectors straight out of the data file.
///
/// Equivalent to
/// `org.apache.lucene.codecs.lucene104.OffHeapScalarQuantizedVectorValues`.
pub struct OffHeapScalarQuantizedVectorValues {
    entry: FieldEntry,
    /// The field's region of the data file, which every read seeks inside;
    /// `None`, Java's `null`, for a field without vectors.
    slice: Option<Box<dyn IndexInput>>,
    /// The whole data file, which a sparse field's `copy()` builds its new
    /// disi from; `None` when the field is dense or empty.
    ///
    /// Equivalent to `SparseOffHeapVectorValues.dataIn`
    /// (`OffHeapScalarQuantizedVectorValues.java:348`).
    data_in: Option<Arc<SharedIndexInput>>,
    /// The quantizer the vectors were compressed with, which is fixed by the
    /// field's similarity.
    ///
    /// Equivalent to Lucene's `final OptimizedScalarQuantizer quantizer`, which
    /// the reader builds as `new OptimizedScalarQuantizer(fi.similarityFunction)`
    /// and passes to `load`.
    quantizer: OptimizedScalarQuantizer,
    /// The ordinal-to-document reader of a sparse field, built once at load
    /// and shared between copies; `None` when the field is dense or empty.
    ///
    /// Equivalent to `SparseOffHeapVectorValues.ordToDoc`
    /// (`OffHeapScalarQuantizedVectorValues.java:377`).
    ord_to_doc: Option<Arc<DirectMonotonicReader>>,
    /// The `IndexedDISI disi` of a sparse field, which every `iterator()`
    /// call wraps (`OffHeapScalarQuantizedVectorValues.java:346, 378,
    /// 422-424`); `None` when the field is dense or empty.
    disi: Option<Arc<Mutex<IndexedDISI>>>,
    byte_size: usize,
    /// Scratch holding the vector last read.
    vector: Vec<u8>,
    /// Corrections of the vector last read.
    corrections: QuantizationResult,
    /// Which ordinal `vector` holds, or `-1`.
    loaded_ord: i32,
    /// Whether these are the query-width copies an asymmetric encoding writes
    /// for merge-time scoring, rather than the stored documents.
    ///
    /// Equivalent to `OffHeapScalarQuantizedVectorValues.isQuerySide`
    /// (`OffHeapScalarQuantizedVectorValues.java:57,78-105`).
    is_query_side: bool,
}

impl std::fmt::Debug for OffHeapScalarQuantizedVectorValues {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OffHeapScalarQuantizedVectorValues")
            .field("size", &self.entry.size)
            .field("dimension", &self.entry.dimension)
            .finish_non_exhaustive()
    }
}

impl OffHeapScalarQuantizedVectorValues {
    /// Opens the values of one field over its region of `vector_data`, the
    /// whole data file.
    ///
    /// Equivalent to `OffHeapScalarQuantizedVectorValues.load`.
    ///
    /// Java splits the result into a dense, a sparse and an empty subclass;
    /// they differ only in `ordToDoc` and in the iterator, both of which this
    /// single type derives from the entry's configuration. A sparse field's
    /// ordinal-to-document reader is built here, once, as the sparse
    /// subclass's constructor builds it.
    ///
    /// # Errors
    ///
    /// Returns whatever slicing the data file or reading the
    /// ordinal-to-document addresses raises.
    pub fn load(entry: FieldEntry, vector_data: &Arc<SharedIndexInput>) -> Result<Self> {
        if entry.ord_to_doc.is_empty() {
            return Self::load_with_ord_to_doc(entry, None, None, None, false);
        }
        debug_assert!(entry.centroid.is_some());
        let data = vector_data.read();
        let slice = data.slice(
            "quantized-vector-data",
            entry.vector_data_offset,
            entry.vector_data_length,
        )?;
        if entry.ord_to_doc.is_dense() {
            return Self::load_with_ord_to_doc(entry, Some(slice), None, None, false);
        }
        let ord_to_doc = entry.ord_to_doc.get_direct_monotonic_reader(&**data)?;
        drop(data);
        Self::load_with_ord_to_doc(
            entry,
            Some(slice),
            Some(Arc::clone(vector_data)),
            Some(ord_to_doc),
            false,
        )
    }

    /// Creates dense off-heap scalar quantized vector values over `slice`:
    /// `size` packed vectors, each followed by its corrections, starting at
    /// offset 0, where the ordinal is the document id.
    ///
    /// With `is_query_side`, the vectors are packed at the *query* width of an
    /// asymmetric `encoding`: these are the values a merge stages in a
    /// temporary file to score the vectors of the segment it is writing.
    ///
    /// Equivalent to `new OffHeapScalarQuantizedVectorValues.DenseOffHeapVectorValues(isQuerySide,
    /// dimension, size, centroid, centroidDp, quantizer, encoding,
    /// similarityFunction, vectorsScorer, slice)`. The quantizer is the one
    /// `similarity_function` fixes, and the scorer is this format's only one,
    /// so neither is a parameter.
    ///
    /// # Errors
    ///
    /// None today; the signature is that of the other constructors.
    #[allow(clippy::too_many_arguments)]
    pub fn new_dense(
        is_query_side: bool,
        dimension: i32,
        size: i32,
        centroid: Option<Vec<f32>>,
        centroid_dp: f32,
        encoding: ScalarEncoding,
        similarity_function: VectorSimilarityFunction,
        slice: Box<dyn IndexInput>,
    ) -> Result<Self> {
        let entry = FieldEntry {
            similarity_function,
            vector_encoding: VectorEncoding::FLOAT32,
            dimension,
            vector_data_offset: 0,
            vector_data_length: slice.length(),
            size,
            scalar_encoding: encoding,
            centroid,
            centroid_dp,
            // A dense configuration: the ordinal is the document id.
            ord_to_doc: OrdToDocDISIReaderConfiguration {
                size,
                jump_table_entry_count: -1,
                addresses_offset: 0,
                addresses_length: 0,
                docs_with_field_offset: -1,
                docs_with_field_length: 0,
                dense_rank_power: -1,
                meta: Arc::new(DirectMonotonicMeta {
                    block_shift: 0,
                    num_blocks: 0,
                    mins: Vec::new(),
                    avgs: Vec::new(),
                    offsets: Vec::new(),
                    bpvs: Vec::new(),
                }),
            },
        };
        Self::load_with_ord_to_doc(entry, Some(slice), None, None, is_query_side)
    }

    /// As [`load`](Self::load), with the sparse ordinal-to-document reader
    /// already built; `copy()` shares it this way. A sparse instance builds
    /// its own disi, as the sparse constructor does
    /// (`OffHeapScalarQuantizedVectorValues.java:378`).
    fn load_with_ord_to_doc(
        entry: FieldEntry,
        slice: Option<Box<dyn IndexInput>>,
        data_in: Option<Arc<SharedIndexInput>>,
        ord_to_doc: Option<Arc<DirectMonotonicReader>>,
        is_query_side: bool,
    ) -> Result<Self> {
        debug_assert!(!is_query_side || entry.scalar_encoding.is_asymmetric());
        // The sparse and empty shapes are never query side
        // (`OffHeapScalarQuantizedVectorValues.java:374, 467`).
        debug_assert!(!is_query_side || entry.ord_to_doc.is_dense());
        let disi = match &data_in {
            Some(data_in) => Some(Arc::new(Mutex::new(
                entry.ord_to_doc.get_indexed_disi(&**data_in.read())?,
            ))),
            None => None,
        };
        let dimension = entry.dimension.max(0);
        let dim_bytes = if is_query_side {
            entry.scalar_encoding.get_query_packed_length(dimension)
        } else {
            entry.scalar_encoding.get_doc_packed_length(dimension)
        }
        .max(0) as usize;
        let byte_size = dim_bytes + 3 * std::mem::size_of::<f32>() + std::mem::size_of::<i32>();
        let quantizer = OptimizedScalarQuantizer::new(entry.similarity_function);
        Ok(Self {
            entry,
            slice,
            data_in,
            quantizer,
            ord_to_doc,
            disi,
            byte_size,
            vector: vec![0u8; dim_bytes],
            corrections: QuantizationResult {
                lower_interval: 0.0,
                upper_interval: 0.0,
                additional_correction: 0.0,
                quantized_component_sum: 0,
            },
            loaded_ord: -1,
            is_query_side,
        })
    }

    /// Returns how many vectors the field holds.
    ///
    /// Equivalent to `OffHeapScalarQuantizedVectorValues.size()`.
    pub fn size(&self) -> i32 {
        self.entry.size
    }

    /// Returns how many components each vector has.
    ///
    /// Equivalent to `OffHeapScalarQuantizedVectorValues.dimension()`.
    pub fn dimension(&self) -> i32 {
        self.entry.dimension
    }

    /// Returns the centroid the field was quantized against.
    pub fn get_centroid(&self) -> Option<&[f32]> {
        self.entry.centroid.as_deref()
    }

    /// Returns the dot product of the centroid with itself.
    pub fn get_centroid_dp(&self) -> f32 {
        self.entry.centroid_dp
    }

    /// Returns the corrections of the vector at `ord`: those already read with
    /// it, or the ones stored after its components.
    ///
    /// Equivalent to `OffHeapScalarQuantizedVectorValues.getCorrectiveTerms(int)`
    /// (`OffHeapScalarQuantizedVectorValues.java:148-153`). As there, reading
    /// the corrections of another ordinal replaces those of the vector held.
    ///
    /// # Errors
    ///
    /// The error of the read: past the end of the field's region for an
    /// ordinal outside it.
    pub fn get_corrective_terms(&mut self, ord: i32) -> Result<QuantizationResult> {
        if self.loaded_ord != ord {
            let slice = self
                .slice
                .as_deref_mut()
                .ok_or_else(LuceneError::null_pointer)?;
            slice.seek(i64::from(ord) * self.byte_size as i64 + self.vector.len() as i64)?;
            self.corrections = Self::read_corrections(slice)?;
        }
        Ok(self.corrections)
    }

    /// Reads the three corrective floats and the component sum.
    fn read_corrections(slice: &mut dyn IndexInput) -> Result<QuantizationResult> {
        Ok(QuantizationResult {
            lower_interval: f32::from_bits(slice.read_int()? as u32),
            upper_interval: f32::from_bits(slice.read_int()? as u32),
            additional_correction: f32::from_bits(slice.read_int()? as u32),
            quantized_component_sum: slice.read_int()?,
        })
    }

    /// Returns how the components are packed.
    pub fn encoding(&self) -> ScalarEncoding {
        self.entry.scalar_encoding
    }

    /// Returns the quantizer these vectors were compressed with.
    ///
    /// Equivalent to `OffHeapScalarQuantizedVectorValues.getQuantizer()`.
    pub fn get_quantizer(&self) -> &OptimizedScalarQuantizer {
        &self.quantizer
    }

    /// Maps a vector ordinal back to the document that carried it.
    ///
    /// Equivalent to `KnnVectorValues.ordToDoc(int)` as the dense and sparse
    /// subclasses implement it: the ordinal itself when every document has a
    /// vector, and the stored monotonic mapping otherwise.
    pub fn ord_to_doc(&self, ord: i32) -> i32 {
        match &self.ord_to_doc {
            Some(reader) => reader.get(i64::from(ord)) as i32,
            None => ord,
        }
    }

    /// Returns the accepted ordinals, given the accepted documents.
    ///
    /// Equivalent to the `getAcceptOrds(Bits)` overrides of
    /// `OffHeapScalarQuantizedVectorValues`: `acceptDocs` for a dense field, a
    /// lazy `acceptDocs.get(ordToDoc(ord))` view for a sparse one, and `null`
    /// for an empty one (`OffHeapScalarQuantizedVectorValues.java:308, 404,
    /// 481`).
    pub fn get_accept_ords<'a>(
        &self,
        accept_docs: Option<&'a dyn Bits>,
    ) -> Option<Box<dyn Bits + 'a>> {
        if self.entry.ord_to_doc.is_empty() {
            return None;
        }
        sparse_accept_ords(self.entry.size, self.ord_to_doc.as_ref(), accept_docs)
    }

    /// Returns how many bytes one *packed* vector occupies, without its three
    /// corrective floats and its component sum.
    ///
    /// Equivalent to `OffHeapScalarQuantizedVectorValues.getVectorByteLength()`,
    /// which returns `vectorValue.length` — the buffer sized to
    /// `encoding.getDocPackedLength(dimension)` in the constructor, or
    /// `getQueryPackedLength(dimension)` for query-side values. It is not
    /// the whole on-disk stride, which adds the corrective terms.
    pub fn get_vector_byte_length(&self) -> i32 {
        self.vector.len() as i32
    }

    /// Returns a second view over the same vectors, so that two ordinals can be
    /// read at once without clobbering one scratch buffer.
    ///
    /// # Errors
    ///
    /// Returns whatever cloning the underlying input raises.
    ///
    /// Equivalent to `OffHeapScalarQuantizedVectorValues.copy()`.
    pub fn copy(&self) -> Result<Self> {
        if !self.entry.ord_to_doc.is_dense() {
            // `SparseOffHeapVectorValues.copy()` (`OffHeapScalarQuantizedVectorValues.java:383`).
            debug_assert!(!self.is_query_side);
        }
        Self::load_with_ord_to_doc(
            self.entry.clone(),
            match &self.slice {
                Some(slice) => Some(slice.clone_input()?),
                None => None,
            },
            self.data_in.clone(),
            self.ord_to_doc.clone(),
            self.is_query_side,
        )
    }

    /// Packs a vector of four-bit components, one per byte, into half as many
    /// bytes.
    ///
    /// The two halves of `unpacked` are striped, not adjacent: component `i`
    /// becomes the high nibble of `packed[i]` and component
    /// `packed.len() + i` its low nibble. This is the layout
    /// `VectorUtil.int4DotProductSinglePacked` expects.
    ///
    /// # Errors
    ///
    /// Never: that `unpacked` is exactly twice as long as `packed` is only
    /// asserted, as in Java.
    ///
    /// Equivalent to `OffHeapScalarQuantizedVectorValues.packNibbles`.
    pub fn pack_nibbles(unpacked: &[u8], packed: &mut [u8]) -> Result<()> {
        debug_assert!(unpacked.len() == packed.len() * 2);
        for i in 0..packed.len() {
            let x = (unpacked[i] << 4) | unpacked[packed.len() + i];
            packed[i] = x;
        }
        Ok(())
    }

    /// Expands the striped nibbles [`pack_nibbles`](Self::pack_nibbles) wrote
    /// back to one component per byte.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when `unpacked` is not
    /// exactly twice as long as `packed`.
    ///
    /// Equivalent to `OffHeapScalarQuantizedVectorValues.unpackNibbles`, which
    /// calls `VectorUtil.int4Unpack`.
    pub fn unpack_nibbles(packed: &[u8], unpacked: &mut [u8]) -> Result<()> {
        vector_util::int4_unpack(packed, unpacked)
    }

    /// Reads the vector at `ord` and its corrections, unless already loaded.
    ///
    /// The on-disk layout of one entry is the packed components, then the lower
    /// and upper interval, then the additional correction, then the component
    /// sum as a short.
    fn ensure_loaded(&mut self, ord: i32) -> Result<()> {
        if self.loaded_ord == ord {
            return Ok(());
        }
        let slice = self
            .slice
            .as_deref_mut()
            .ok_or_else(LuceneError::null_pointer)?;
        slice.seek(i64::from(ord) * self.byte_size as i64)?;
        let len = self.vector.len();
        slice.read_bytes(Some(&mut self.vector), 0, len)?;
        self.corrections = Self::read_corrections(slice)?;
        self.loaded_ord = ord;
        Ok(())
    }
}

impl QuantizedByteVectorValues for OffHeapScalarQuantizedVectorValues {
    fn vector_value(&mut self, ord: i32) -> Result<&[u8]> {
        self.ensure_loaded(ord)?;
        Ok(&self.vector)
    }

    fn size(&self) -> i32 {
        self.entry.size
    }

    fn dimension(&self) -> i32 {
        self.entry.dimension
    }

    fn ord_to_doc(&self, ord: i32) -> i32 {
        OffHeapScalarQuantizedVectorValues::ord_to_doc(self, ord)
    }

    /// Equivalent to `OffHeapScalarQuantizedVectorValues.getVectorByteLength()`
    /// (`OffHeapScalarQuantizedVectorValues.java:177-179`), which overrides
    /// `KnnVectorValues.getVectorByteLength()`.
    fn vector_byte_length(&self) -> i32 {
        self.get_vector_byte_length()
    }

    fn get_accept_ords<'a>(&self, accept_docs: Option<&'a dyn Bits>) -> Option<Box<dyn Bits + 'a>> {
        OffHeapScalarQuantizedVectorValues::get_accept_ords(self, accept_docs)
    }

    /// Scores `target` against a copy of these quantized vectors, driven by
    /// the copy's own iterator; a field with no vector has no scorer.
    ///
    /// Equivalent to the `scorer(float[])` overrides of
    /// `OffHeapScalarQuantizedVectorValues.DenseOffHeapVectorValues`,
    /// `SparseOffHeapVectorValues` and `EmptyOffHeapVectorValues`
    /// (`OffHeapScalarQuantizedVectorValues.java:313-335, 427-449, 486-488`):
    /// a `copy()`, its `iterator()`, and
    /// `vectorsScorer.getRandomVectorScorer(similarityFunction, copy, target)`,
    /// whose quantized branch is
    /// [`Lucene104ScalarQuantizedVectorScorer::get_random_vector_scorer_quantized`].
    fn scorer(&self, target: &[f32]) -> Result<Option<Box<dyn crate::search::VectorScorer>>> {
        if self.entry.ord_to_doc.is_empty() {
            return Ok(None);
        }
        debug_assert!(!self.is_query_side);
        let copy = OffHeapScalarQuantizedVectorValues::copy(self)?;
        let iterator = QuantizedByteVectorValues::iterator(&copy)?;
        let dense = self.entry.ord_to_doc.is_dense();
        let random_vector_scorer =
            Lucene104ScalarQuantizedVectorScorer::get_random_vector_scorer_quantized(
                self.entry.similarity_function,
                copy,
                target,
            )?;
        Ok(Some(Box::new(OffHeapVectorScorer::new(
            Box::new(random_vector_scorer),
            iterator,
            dense,
        ))))
    }

    fn get_scalar_encoding(&self) -> ScalarEncoding {
        self.entry.scalar_encoding
    }

    fn get_corrective_terms(&mut self, ord: i32) -> Result<QuantizationResult> {
        OffHeapScalarQuantizedVectorValues::get_corrective_terms(self, ord)
    }

    fn get_centroid(&self) -> Option<&[f32]> {
        OffHeapScalarQuantizedVectorValues::get_centroid(self)
    }

    fn get_centroid_dp(&self) -> f32 {
        OffHeapScalarQuantizedVectorValues::get_centroid_dp(self)
    }

    fn get_quantizer(&self) -> Option<&OptimizedScalarQuantizer> {
        Some(OffHeapScalarQuantizedVectorValues::get_quantizer(self))
    }

    fn copy(&self) -> Result<Box<dyn QuantizedByteVectorValues>> {
        Ok(Box::new(OffHeapScalarQuantizedVectorValues::copy(self)?))
    }

    fn iterator(&self) -> Result<Box<dyn DocIndexIterator>> {
        if self.entry.ord_to_doc.is_empty() {
            return Ok(Box::new(DenseDocIndexIterator::new(0)));
        }
        if self.entry.ord_to_doc.is_dense() {
            return Ok(Box::new(DenseDocIndexIterator::new(self.entry.size)));
        }
        // `IndexedDISI.asDocIndexIterator(disi)` over the instance's one
        // disi (`OffHeapScalarQuantizedVectorValues.java:422-424`).
        Ok(IndexedDISI::as_doc_index_iterator(Arc::clone(
            self.disi
                .as_ref()
                .expect("INVARIANT: a sparse field has its disi"),
        )))
    }
}

/// The class is a `KnnVectorValues` in Java, through
/// `QuantizedByteVectorValues extends ByteVectorValues`, whose
/// `getEncoding()` is `BYTE`.
impl KnnVectorValues for OffHeapScalarQuantizedVectorValues {
    fn dimension(&self) -> i32 {
        self.entry.dimension
    }

    fn size(&self) -> i32 {
        self.entry.size
    }

    fn ord_to_doc(&self, ord: i32) -> i32 {
        OffHeapScalarQuantizedVectorValues::ord_to_doc(self, ord)
    }

    fn get_accept_ords<'a>(&self, accept_docs: Option<&'a dyn Bits>) -> Option<Box<dyn Bits + 'a>> {
        OffHeapScalarQuantizedVectorValues::get_accept_ords(self, accept_docs)
    }

    fn copy(&self) -> Result<Box<dyn KnnVectorValues>> {
        Ok(Box::new(OffHeapScalarQuantizedVectorValues::copy(self)?))
    }

    fn as_has_index_slice(&self) -> Option<&dyn HasIndexSlice> {
        Some(self)
    }

    fn vector_byte_length(&self) -> i32 {
        self.get_vector_byte_length()
    }

    fn encoding(&self) -> VectorEncoding {
        VectorEncoding::BYTE
    }

    fn iterator(&self) -> Result<Box<dyn DocIndexIterator>> {
        QuantizedByteVectorValues::iterator(self)
    }
}

/// Equivalent to `OffHeapScalarQuantizedVectorValues.getSlice()`, which the
/// class inherits from `HasIndexSlice`.
impl HasIndexSlice for OffHeapScalarQuantizedVectorValues {
    fn get_slice(&self) -> Option<IndexSliceRef<'_>> {
        self.slice.as_deref().map(IndexSliceRef::Borrowed)
    }
}

/// Presents one field's quantized vectors as floats, dequantizing on each read.
///
/// Equivalent to
/// `org.apache.lucene.codecs.lucene104.OffHeapScalarQuantizedFloatVectorValues`.
///
/// Java splits this into `DenseOffHeapVectorValues`,
/// `SparseOffHeapVectorValues` and `EmptyOffHeapVectorValues`; the three differ
/// only in how an ordinal maps back to a document and how the iterator is
/// built, so this port carries the sparse configuration in an `Option` — the
/// same shape `OffHeapFloatVectorValues` already uses for the unquantized
/// format.
pub struct OffHeapScalarQuantizedFloatVectorValues {
    dimension: i32,
    size: i32,
    /// The whole on-disk stride of one entry: the packed components, the three
    /// corrective floats and the component sum.
    byte_size: usize,
    /// How many bytes the packed components occupy inside that stride.
    packed_length: usize,
    encoding: ScalarEncoding,
    centroid: Vec<f32>,
    slice: Mutex<Box<dyn IndexInput>>,
    config: Option<OrdToDocDISIReaderConfiguration>,
    data_input: Option<Box<dyn IndexInput>>,
    /// The ordinal-to-document reader of a sparse field, built once at load
    /// and shared between copies; `None` when the field is dense.
    ///
    /// Equivalent to `SparseOffHeapVectorValues.ordToDoc`
    /// (`OffHeapScalarQuantizedFloatVectorValues.java:294`).
    ord_to_doc: Option<Arc<DirectMonotonicReader>>,
    /// The `IndexedDISI disi` of a sparse field, which every `iterator()`
    /// call wraps (`OffHeapScalarQuantizedFloatVectorValues.java:275, 295,
    /// 337-339`); `None` when dense.
    disi: Option<Arc<Mutex<IndexedDISI>>>,
    /// Equivalent to the `final VectorSimilarityFunction similarityFunction`
    /// field.
    similarity_function: VectorSimilarityFunction,
    /// Equivalent to the `final FlatVectorsScorer vectorsScorer` field, which
    /// `scorer` scores through.
    vectors_scorer: Arc<dyn FlatVectorsScorer>,
}

impl std::fmt::Debug for OffHeapScalarQuantizedFloatVectorValues {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OffHeapScalarQuantizedFloatVectorValues")
            .field("size", &self.size)
            .field("dimension", &self.dimension)
            .finish_non_exhaustive()
    }
}

impl OffHeapScalarQuantizedFloatVectorValues {
    /// Opens the dequantizing view of one field's vectors.
    ///
    /// Equivalent to `OffHeapScalarQuantizedFloatVectorValues.load`: an empty
    /// configuration answers the empty values, a dense one indexes ordinals
    /// directly, and a sparse one reads the ordinal-to-document mapping.
    ///
    /// # Errors
    ///
    /// Returns whatever slicing the data file or reading the mapping raises.
    #[allow(clippy::too_many_arguments)]
    pub fn load(
        config: &OrdToDocDISIReaderConfiguration,
        dimension: i32,
        size: i32,
        encoding: ScalarEncoding,
        similarity_function: VectorSimilarityFunction,
        vectors_scorer: Arc<dyn FlatVectorsScorer>,
        centroid: Option<&[f32]>,
        vector_data_offset: i64,
        vector_data_length: i64,
        vector_data: &dyn IndexInput,
    ) -> Result<Box<dyn FloatVectorValues>> {
        if config.is_empty() {
            // Java's `EmptyOffHeapVectorValues`
            // (`OffHeapScalarQuantizedFloatVectorValues.java:367-401`) behaves
            // exactly as the `lucene95` empty values: the field's dimension,
            // no vector, no copy, no scorer.
            return Ok(Box::new(EmptyOffHeapFloatVectorValues { dimension }));
        }
        // Java asserts `centroid != null` here: a non-empty configuration means
        // the metadata carried a centroid.
        debug_assert!(centroid.is_some());
        // Java dereferences the null centroid (an NPE) when assertions are off.
        let centroid = centroid.expect("quantized vectors have no centroid to dequantize against");
        let dims = dimension.max(0) as usize;
        let packed_length = encoding.get_doc_packed_length(dimension.max(0)).max(0) as usize;
        let byte_size = packed_length + 3 * std::mem::size_of::<f32>() + std::mem::size_of::<i32>();
        let slice = Mutex::new(vector_data.slice(
            "scalar-quantized-float-vector-data",
            vector_data_offset,
            vector_data_length,
        )?);
        let (config, data_input, ord_to_doc, disi) = if config.is_dense() {
            (None, None, None, None)
        } else {
            (
                Some(config.clone()),
                Some(vector_data.clone_input()?),
                Some(config.get_direct_monotonic_reader(vector_data)?),
                Some(Arc::new(Mutex::new(config.get_indexed_disi(vector_data)?))),
            )
        };
        let _ = dims;
        Ok(Box::new(Self {
            dimension,
            size,
            byte_size,
            packed_length,
            encoding,
            centroid: centroid.to_vec(),
            slice,
            config,
            data_input,
            ord_to_doc,
            disi,
            similarity_function,
            vectors_scorer,
        }))
    }

    /// Returns how many bytes one *dequantized* vector occupies, which is the
    /// dimension because every component unpacks to one byte.
    ///
    /// Equivalent to
    /// `OffHeapScalarQuantizedFloatVectorValues.getVectorByteLength()`, which
    /// returns `dimension` rather than the packed length.
    pub fn get_vector_byte_length(&self) -> i32 {
        self.dimension
    }

    /// Clones the values together with a fresh view of the data.
    fn clone_values(&self) -> Result<Self> {
        let slice = Mutex::new(self.lock_slice()?.clone_input()?);
        Ok(Self {
            dimension: self.dimension,
            size: self.size,
            byte_size: self.byte_size,
            packed_length: self.packed_length,
            encoding: self.encoding,
            centroid: self.centroid.clone(),
            slice,
            config: self.config.clone(),
            data_input: match &self.data_input {
                Some(input) => Some(input.clone_input()?),
                None => None,
            },
            ord_to_doc: self.ord_to_doc.clone(),
            // `copy()` builds a new sparse instance, with its own disi.
            disi: match (&self.config, &self.data_input) {
                (Some(config), Some(input)) => Some(Arc::new(Mutex::new(
                    config.get_indexed_disi(input.as_ref())?,
                ))),
                _ => None,
            },
            similarity_function: self.similarity_function,
            vectors_scorer: Arc::clone(&self.vectors_scorer),
        })
    }

    fn lock_slice(&self) -> Result<MutexGuard<'_, Box<dyn IndexInput>>> {
        Ok(self
            .slice
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner))
    }
}

/// `OffHeapScalarQuantizedFloatVectorValues implements HasIndexSlice`
/// (`OffHeapScalarQuantizedFloatVectorValues.java:55-56`), for the dense and
/// sparse subclasses alike; the empty one is the shared
/// `EmptyOffHeapFloatVectorValues`, whose slice is `null` as here.
impl HasIndexSlice for OffHeapScalarQuantizedFloatVectorValues {
    /// Equivalent to `OffHeapScalarQuantizedFloatVectorValues.getSlice()`
    /// (`OffHeapScalarQuantizedFloatVectorValues.java:173-176`): the slice the
    /// quantized vectors are read from, handed back through its lock.
    fn get_slice(&self) -> Option<IndexSliceRef<'_>> {
        let guard = self
            .slice
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some(IndexSliceRef::Locked(guard))
    }
}

impl KnnVectorValues for OffHeapScalarQuantizedFloatVectorValues {
    fn dimension(&self) -> i32 {
        self.dimension
    }

    /// `OffHeapScalarQuantizedFloatVectorValues implements HasIndexSlice`.
    fn as_has_index_slice(&self) -> Option<&dyn HasIndexSlice> {
        Some(self)
    }

    fn size(&self) -> i32 {
        self.size
    }

    fn ord_to_doc(&self, ord: i32) -> i32 {
        match &self.ord_to_doc {
            Some(reader) => reader.get(i64::from(ord)) as i32,
            None => ord,
        }
    }

    /// Equivalent to the dense (`acceptDocs`) and sparse (lazy
    /// `acceptDocs.get(ordToDoc(ord))`) `getAcceptOrds` overrides
    /// (`OffHeapScalarQuantizedFloatVectorValues.java:238, 319`).
    fn get_accept_ords<'a>(&self, accept_docs: Option<&'a dyn Bits>) -> Option<Box<dyn Bits + 'a>> {
        sparse_accept_ords(self.size, self.ord_to_doc.as_ref(), accept_docs)
    }

    fn copy(&self) -> Result<Box<dyn KnnVectorValues>> {
        Ok(Box::new(self.clone_values()?))
    }

    fn vector_byte_length(&self) -> i32 {
        self.get_vector_byte_length()
    }

    fn encoding(&self) -> VectorEncoding {
        VectorEncoding::FLOAT32
    }

    fn iterator(&self) -> Result<Box<dyn DocIndexIterator>> {
        match &self.config {
            // `IndexedDISI.asDocIndexIterator(disi)` over the instance's one
            // disi (`OffHeapScalarQuantizedFloatVectorValues.java:337-339`).
            Some(_) => Ok(IndexedDISI::as_doc_index_iterator(Arc::clone(
                self.disi
                    .as_ref()
                    .expect("INVARIANT: a sparse field has its disi"),
            ))),
            None => Ok(Box::new(DenseDocIndexIterator::new(self.size))),
        }
    }
}

impl FloatVectorValues for OffHeapScalarQuantizedFloatVectorValues {
    fn copy_float(&self) -> Result<Box<dyn FloatVectorValues>> {
        Ok(Box::new(self.clone_values()?))
    }

    /// Reads the packed components at `ord`, unpacks them when the encoding
    /// packs more than one component per byte, and dequantizes with the two
    /// interval ends stored alongside them.
    ///
    /// Equivalent to
    /// `OffHeapScalarQuantizedFloatVectorValues.vectorValue(int)`. The unpack
    /// step is what makes `PACKED_NIBBLE` readable: its stored bytes hold two
    /// components each, and `deQuantize` needs one component per byte.
    fn vector_value(&self, ord: i32) -> Result<Vec<f32>> {
        let dims = self.dimension.max(0) as usize;
        let mut packed = vec![0u8; self.packed_length];
        let mut corrective = [0f32; 3];
        {
            let mut slice = self.lock_slice()?;
            slice.seek(i64::from(ord) * self.byte_size as i64)?;
            let len = packed.len();
            slice.read_bytes(Some(&mut packed), 0, len)?;
            slice.read_floats(Some(&mut corrective), 0, 3)?;
        }
        let quantized = match self.encoding {
            ScalarEncoding::UnsignedByte | ScalarEncoding::SevenBit => packed,
            ScalarEncoding::PackedNibble => {
                let mut unpacked = vec![0u8; self.packed_length * 2];
                OffHeapScalarQuantizedVectorValues::unpack_nibbles(&packed, &mut unpacked)?;
                unpacked
            }
            // Java unpacks into `new byte[dimension]`
            // (`OffHeapScalarQuantizedFloatVectorValues.java:96,125-128`).
            ScalarEncoding::SingleBitQueryNibble => {
                let mut unpacked = vec![0u8; dims];
                OptimizedScalarQuantizer::unpack_binary(&packed, &mut unpacked);
                unpacked
            }
            ScalarEncoding::DibitQueryNibble => {
                let mut unpacked = vec![0u8; dims];
                OptimizedScalarQuantizer::untranspose_dibit(&packed, &mut unpacked);
                unpacked
            }
        };
        let result = QuantizationResult {
            lower_interval: corrective[0],
            upper_interval: corrective[1],
            additional_correction: corrective[2],
            quantized_component_sum: 0,
        };
        let mut values = OptimizedScalarQuantizer::de_quantize(
            &quantized,
            self.encoding.get_bits(),
            &result,
            &self.centroid,
        );
        // `getDiscreteDimensions` rounds the packed vector up to a whole number
        // of bytes, so an unpacked nibble vector can carry one padding
        // component past the field's dimension; Java's `deQuantize` writes into
        // a `float[dimension]` and stops there.
        values.truncate(dims);
        Ok(values)
    }

    /// Scores `target` against a copy of these dequantized vectors, driven by
    /// the copy's own iterator.
    ///
    /// Equivalent to `DenseOffHeapVectorValues.scorer(float[])` and
    /// `SparseOffHeapVectorValues.scorer(float[])`
    /// (`OffHeapScalarQuantizedFloatVectorValues.java:243-265, 342-364`): a
    /// `copy()`, its `iterator()`, and
    /// `vectorsScorer.getRandomVectorScorer(similarityFunction, copy, target)`.
    /// The copy is float vector values, not quantized ones, so the reader's
    /// `Lucene104ScalarQuantizedVectorScorer` hands it to its non-quantized
    /// delegate.
    fn scorer(&self, target: &[f32]) -> Result<Option<Box<dyn crate::search::VectorScorer>>> {
        let copy = self.clone_values()?;
        let iterator = copy.iterator()?;
        let dense = copy.config.is_none();
        let random_vector_scorer = self.vectors_scorer.get_random_vector_scorer_float(
            self.similarity_function,
            Box::new(copy),
            target,
        )?;
        Ok(Some(Box::new(OffHeapVectorScorer::new(
            random_vector_scorer,
            iterator,
            dense,
        ))))
    }
}

/// Scores a query against the quantized vectors of one field.
///
/// Equivalent to
/// `org.apache.lucene.codecs.lucene104.Lucene104ScalarQuantizedVectorScorer`.
///
/// **Divergence from Lucene 10.6.1**, forced. The [`FlatVectorsScorer`] impl forwards all four methods to
/// the non-quantized delegate, without the `instanceof
/// QuantizedByteVectorValues` branch of
/// `Lucene104ScalarQuantizedVectorScorer.java:48-100`, because a
/// `Box<dyn FloatVectorValues>` cannot be narrowed to the quantized type; the
/// reader, which knows it holds quantized values, calls the quantized branch
/// directly ([`Self::get_random_vector_scorer_quantized`],
/// [`Self::get_random_vector_scorer_supplier_quantized`]).
pub struct Lucene104ScalarQuantizedVectorScorer {
    non_quantized_delegate: Arc<dyn FlatVectorsScorer>,
}

impl std::fmt::Debug for Lucene104ScalarQuantizedVectorScorer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lucene104ScalarQuantizedVectorScorer")
            .finish_non_exhaustive()
    }
}

impl Lucene104ScalarQuantizedVectorScorer {
    /// Creates the scorer, delegating unquantized fields to `delegate`.
    pub fn new(delegate: Arc<dyn FlatVectorsScorer>) -> Self {
        Self {
            non_quantized_delegate: delegate,
        }
    }

    /// Returns the scorer used for unquantized fields.
    pub fn get_non_quantized_delegate(&self) -> &Arc<dyn FlatVectorsScorer> {
        &self.non_quantized_delegate
    }

    /// Scores an already quantized query against the vector stored at
    /// `target_ord`, applying the four corrective terms both sides carry.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when the query and the stored
    /// vector have different lengths, and whatever reading the stored vector
    /// and its corrections raises.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene104.Lucene104ScalarQuantizedVectorScorer#quantizedScore`.
    pub fn quantized_score(
        quantized_query: &[u8],
        query_corrections: &QuantizationResult,
        target_vectors: &mut dyn QuantizedByteVectorValues,
        target_ord: i32,
        similarity_function: VectorSimilarityFunction,
    ) -> Result<f32> {
        let scalar_encoding = target_vectors.get_scalar_encoding();
        let dimension = target_vectors.dimension();
        let centroid_dp = target_vectors.get_centroid_dp();
        let qc_dist = {
            let quantized_doc = target_vectors.vector_value(target_ord)?;
            match scalar_encoding {
                ScalarEncoding::UnsignedByte => {
                    vector_util::uint8_dot_product(quantized_query, quantized_doc)? as f32
                }
                ScalarEncoding::SevenBit => {
                    vector_util::dot_product_bytes(quantized_query, quantized_doc)? as f32
                }
                ScalarEncoding::PackedNibble => {
                    vector_util::int4_dot_product_single_packed(quantized_query, quantized_doc)?
                        as f32
                }
                ScalarEncoding::SingleBitQueryNibble => {
                    vector_util::int4_bit_dot_product(quantized_query, quantized_doc)? as f32
                }
                ScalarEncoding::DibitQueryNibble => {
                    vector_util::int4_dibit_dot_product(quantized_query, quantized_doc)? as f32
                }
            }
        };
        let index_corrections = target_vectors.get_corrective_terms(target_ord)?;
        let query_scale = SCALE_LUT[usize::from(scalar_encoding.get_query_bits()) - 1];
        let scale = SCALE_LUT[usize::from(scalar_encoding.get_bits()) - 1];
        let x1 = index_corrections.quantized_component_sum as f32;
        let ax = index_corrections.lower_interval;
        // Here we must scale according to the bits.
        let lx = (index_corrections.upper_interval - ax) * scale;
        let ay = query_corrections.lower_interval;
        let ly = (query_corrections.upper_interval - ay) * query_scale;
        let y1 = query_corrections.quantized_component_sum as f32;
        let mut score =
            ax * ay * dimension as f32 + ay * lx * x1 + ax * ly * y1 + lx * ly * qc_dist;
        // For euclidean, we need to invert the score and apply the additional
        // correction, which is assumed to be the squared l2norm of the centroid
        // centered vectors.
        if similarity_function == VectorSimilarityFunction::EUCLIDEAN {
            score = query_corrections.additional_correction
                + index_corrections.additional_correction
                - 2.0 * score;
            // Ensure that 'score' (the squared euclidean distance) is
            // non-negative. The computed value may be negative as a result of
            // quantization loss.
            Ok(1.0 / (1.0 + java_math_max(score, 0.0)))
        } else {
            // For cosine and max inner product, we need to apply the additional
            // correction, which is assumed to be the non-centered dot-product
            // between the vector and the centroid.
            score += query_corrections.additional_correction
                + index_corrections.additional_correction
                - centroid_dp;
            if similarity_function == VectorSimilarityFunction::MAXIMUM_INNER_PRODUCT {
                return Ok(vector_util::scale_max_inner_product_score(score));
            }
            // Ensure that 'score' (a normalized dot product) is in [-1,1]. The
            // computed value may be out of bounds as a result of quantization
            // loss.
            score = score.clamp(-1.0, 1.0);
            Ok((1.0 + score) / 2.0)
        }
    }

    /// Returns a supplier of scorers over one field's quantized vectors.
    ///
    /// # Errors
    ///
    /// Returns whatever copying the values raises.
    ///
    /// **Divergence from Lucene 10.6.1.** Java declares
    /// `getRandomVectorScorerSupplier(VectorSimilarityFunction, KnnVectorValues)`
    /// and narrows to `QuantizedByteVectorValues` with `instanceof`, falling
    /// back to the unquantized delegate otherwise. Rust has no `instanceof`, so
    /// the quantized overload takes the quantized values directly; the
    /// unquantized case is the delegate's own
    /// [`FlatVectorsScorer`] methods, reached through
    /// [`get_non_quantized_delegate`](Self::get_non_quantized_delegate).
    ///
    /// Equivalent to
    /// `Lucene104ScalarQuantizedVectorScorer.getRandomVectorScorerSupplier(VectorSimilarityFunction, KnnVectorValues)`.
    /// Quantizes `target` the way the field's vectors were quantized and binds
    /// it to a scorer over `vector_values`.
    ///
    /// Equivalent to the `instanceof QuantizedByteVectorValues` branch of
    /// `Lucene104ScalarQuantizedVectorScorer.getRandomVectorScorer(VectorSimilarityFunction,
    /// KnnVectorValues, float[])`: the target is copied before quantizing
    /// because quantization mutates it, normalised first when the similarity is
    /// cosine, and quantized at the *query* width against the field's centroid.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when the target's length is not
    /// the field's dimension, [`LuceneErrorKind::IllegalState`](crate::error::LuceneErrorKind::IllegalState) when the field
    /// stored no centroid, and whatever quantizing raises.
    pub fn get_random_vector_scorer_quantized(
        similarity_function: VectorSimilarityFunction,
        vector_values: OffHeapScalarQuantizedVectorValues,
        target: &[f32],
    ) -> Result<Lucene104ScalarQuantizedRandomVectorScorer> {
        let dimension = vector_values.dimension();
        // `FlatVectorsScorer.checkDimensions(target.length, qv.dimension())`
        // (`Lucene104ScalarQuantizedVectorScorer.java:64`).
        crate::codecs::hnsw::flat_vectors::check_dimensions(target.len() as i32, dimension)?;
        let encoding = vector_values.get_scalar_encoding();
        let mut scratch = vec![0u8; encoding.get_discrete_dimensions(dimension).max(0) as usize];
        // An asymmetric encoding packs the quantized query into its own buffer
        // (`Lucene104ScalarQuantizedVectorScorer.java:69-74`).
        let mut target_quantized = if encoding.is_asymmetric() {
            Some(vec![
                0u8;
                encoding
                    .get_query_packed_length(scratch.len() as i32)
                    .max(0) as usize
            ])
        } else {
            None
        };
        // Java copies the target because `scalarQuantize` mutates its input.
        let mut copy = target.to_vec();
        if similarity_function == VectorSimilarityFunction::COSINE {
            vector_util::l2normalize(&mut copy, true)?;
        }
        let centroid = vector_values
            .get_centroid()
            // `qv.getCentroid()` is `null`: the quantizer dereferences
            // it, the JVM's `NullPointerException`.
            .ok_or_else(LuceneError::null_pointer)?
            .to_vec();
        let corrections = vector_values.get_quantizer().scalar_quantize(
            &mut copy,
            &mut scratch,
            encoding.get_query_bits(),
            &centroid,
        )?;
        // For asymmetric encodings with a 4-bit query, the nibbles are
        // transposed for fast scoring (`Lucene104ScalarQuantizedVectorScorer.java:84-89`).
        if matches!(
            encoding,
            ScalarEncoding::SingleBitQueryNibble | ScalarEncoding::DibitQueryNibble
        ) {
            if let Some(packed) = target_quantized.as_mut() {
                OptimizedScalarQuantizer::transpose_half_byte(&scratch, packed);
            }
        }
        Ok(Lucene104ScalarQuantizedRandomVectorScorer::new(
            similarity_function,
            encoding,
            target_quantized.unwrap_or(scratch),
            corrections,
            vector_values,
        ))
    }

    /// Returns a supplier of scorers over `vector_values`, for the merge path,
    /// which scores stored vectors against one another rather than against a
    /// query.
    ///
    /// Equivalent to the `instanceof QuantizedByteVectorValues` branch of
    /// `Lucene104ScalarQuantizedVectorScorer.getRandomVectorScorerSupplier(VectorSimilarityFunction,
    /// KnnVectorValues)`; the unquantized case is the delegate's own
    /// [`FlatVectorsScorer`] methods, reached through
    /// [`get_non_quantized_delegate`](Self::get_non_quantized_delegate).
    ///
    /// # Errors
    ///
    /// Returns whatever duplicating the vector values raises.
    pub fn get_random_vector_scorer_supplier_quantized(
        &self,
        similarity_function: VectorSimilarityFunction,
        vector_values: OffHeapScalarQuantizedVectorValues,
    ) -> Result<ScalarQuantizedVectorScorerSupplier> {
        ScalarQuantizedVectorScorerSupplier::new(vector_values, similarity_function)
    }
}

/// Scores queries against a field's vectors, quantizing the query first.
///
/// Equivalent to `Lucene104ScalarQuantizedVectorScorer implements
/// FlatVectorsScorer`.
///
/// **Divergence from Lucene 10.6.1.** Java dispatches on `vectorValues
/// instanceof QuantizedByteVectorValues` and otherwise forwards to the
/// non-quantized delegate. The trait here is typed on `FloatVectorValues` and
/// `ByteVectorValues`, which cannot be narrowed to the quantized form, so these
/// four methods are exactly the delegate branch; the quantized branch is
/// [`Self::get_random_vector_scorer_quantized`] and
/// [`Self::get_random_vector_scorer_supplier_quantized`], which the reader
/// calls directly because it knows it holds quantized values.
impl FlatVectorsScorer for Lucene104ScalarQuantizedVectorScorer {
    fn get_random_vector_scorer_supplier_float(
        &self,
        similarity_function: VectorSimilarityFunction,
        vector_values: Box<dyn FloatVectorValues>,
    ) -> Result<Box<dyn RandomVectorScorerSupplier>> {
        self.non_quantized_delegate
            .get_random_vector_scorer_supplier_float(similarity_function, vector_values)
    }

    fn get_random_vector_scorer_supplier_byte(
        &self,
        similarity_function: VectorSimilarityFunction,
        vector_values: Box<dyn ByteVectorValues>,
    ) -> Result<Box<dyn RandomVectorScorerSupplier>> {
        self.non_quantized_delegate
            .get_random_vector_scorer_supplier_byte(similarity_function, vector_values)
    }

    fn get_random_vector_scorer_float(
        &self,
        similarity_function: VectorSimilarityFunction,
        vector_values: Box<dyn FloatVectorValues>,
        target: &[f32],
    ) -> Result<Box<dyn RandomVectorScorer>> {
        self.non_quantized_delegate.get_random_vector_scorer_float(
            similarity_function,
            vector_values,
            target,
        )
    }

    fn get_random_vector_scorer_byte(
        &self,
        similarity_function: VectorSimilarityFunction,
        vector_values: Box<dyn ByteVectorValues>,
        target: &[u8],
    ) -> Result<Box<dyn RandomVectorScorer>> {
        // `FlatVectorsScorer.checkDimensions(target.length, vectorValues.dimension())`
        // (`Lucene104ScalarQuantizedVectorScorer.java:106`).
        crate::codecs::hnsw::flat_vectors::check_dimensions(
            target.len() as i32,
            vector_values.dimension(),
        )?;
        self.non_quantized_delegate.get_random_vector_scorer_byte(
            similarity_function,
            vector_values,
            target,
        )
    }
}

/// Presents the raw float vectors of a field alongside its quantized form, so
/// that reads return the full-precision vector while scoring runs off the
/// compressed one.
///
/// Equivalent to the nested
/// `Lucene104ScalarQuantizedVectorsReader.ScalarQuantizedVectorValues`.
pub struct ScalarQuantizedVectorValues {
    raw: Box<dyn FloatVectorValues>,
    quantized: Box<dyn QuantizedByteVectorValues>,
}

impl std::fmt::Debug for ScalarQuantizedVectorValues {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScalarQuantizedVectorValues")
            .finish_non_exhaustive()
    }
}

impl ScalarQuantizedVectorValues {
    /// Pairs the raw vectors with their quantized form.
    pub fn new(
        raw: Box<dyn FloatVectorValues>,
        quantized: Box<dyn QuantizedByteVectorValues>,
    ) -> Self {
        Self { raw, quantized }
    }

    /// Returns the quantized form.
    ///
    /// Equivalent to
    /// `ScalarQuantizedVectorValues.getQuantizedVectorValues()`.
    pub fn get_quantized_vector_values(&self) -> &dyn QuantizedByteVectorValues {
        self.quantized.as_ref()
    }
}

impl KnnVectorValues for ScalarQuantizedVectorValues {
    fn dimension(&self) -> i32 {
        self.raw.dimension()
    }

    fn size(&self) -> i32 {
        self.raw.size()
    }

    fn ord_to_doc(&self, ord: i32) -> i32 {
        self.raw.ord_to_doc(ord)
    }

    fn get_accept_ords<'a>(&self, accept_docs: Option<&'a dyn Bits>) -> Option<Box<dyn Bits + 'a>> {
        self.raw.get_accept_ords(accept_docs)
    }

    fn copy(&self) -> Result<Box<dyn KnnVectorValues>> {
        Ok(Box::new(Self::new(
            self.raw.copy_float()?,
            self.quantized.copy()?,
        )))
    }

    /// A `ScalarQuantizedVectorValues`, for the casts Java tests make on the
    /// values a reader returns.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn encoding(&self) -> VectorEncoding {
        VectorEncoding::FLOAT32
    }

    fn iterator(&self) -> Result<Box<dyn DocIndexIterator>> {
        self.raw.iterator()
    }
}

impl FloatVectorValues for ScalarQuantizedVectorValues {
    fn vector_value(&self, ord: i32) -> Result<Vec<f32>> {
        self.raw.vector_value(ord)
    }

    fn vector_value_into(&self, ord: i32, dest: &mut [f32]) -> Result<()> {
        self.raw.vector_value_into(ord, dest)
    }

    fn copy_float(&self) -> Result<Box<dyn FloatVectorValues>> {
        Ok(Box::new(Self::new(
            self.raw.copy_float()?,
            self.quantized.copy()?,
        )))
    }

    /// Scores against the *quantized* vectors.
    ///
    /// Equivalent to `ScalarQuantizedVectorValues.scorer(float[])`, which is
    /// the whole point of the pairing: reads are full precision, scoring is
    /// compressed.
    fn scorer(&self, target: &[f32]) -> Result<Option<Box<dyn crate::search::VectorScorer>>> {
        self.quantized.scorer(target)
    }

    /// Rescoring uses the raw vectors, which is where the extra precision is.
    ///
    /// Equivalent to `ScalarQuantizedVectorValues.rescorer(float[])`.
    fn rescorer(&self, target: &[f32]) -> Result<Option<Box<dyn crate::search::VectorScorer>>> {
        self.raw.rescorer(target)
    }
}

/// `1 / ((1 << bits) - 1)` for every width a component can be quantized to,
/// indexed by `bits - 1`.
///
/// Equivalent to `Lucene104ScalarQuantizedVectorScorer.SCALE_LUT`.
const SCALE_LUT: [f32; 8] = [
    1.0,
    1.0 / ((1 << 2) - 1) as f32,
    1.0 / ((1 << 3) - 1) as f32,
    1.0 / ((1 << 4) - 1) as f32,
    1.0 / ((1 << 5) - 1) as f32,
    1.0 / ((1 << 6) - 1) as f32,
    1.0 / ((1 << 7) - 1) as f32,
    1.0 / ((1 << 8) - 1) as f32,
];

/// `Math.max(float, float)` as specified by the JLS.
///
/// `f32::max` returns the non-NaN operand when exactly one operand is NaN,
/// whereas Java propagates NaN; a score that quantization turned into NaN must
/// stay NaN here, as it does in Lucene.
#[inline]
fn java_math_max(a: f32, b: f32) -> f32 {
    if a.is_nan() {
        return a;
    }
    if a == 0.0 && b == 0.0 && a.is_sign_negative() {
        return b;
    }
    if a >= b {
        a
    } else {
        b
    }
}

/// Supplies scorers over one field's quantized vectors, for the symmetric
/// encodings.
///
/// Equivalent to the private
/// `Lucene104ScalarQuantizedVectorScorer.ScalarQuantizedVectorScorerSupplier`.
///
/// **Divergence from Lucene 10.6.1.** Java's supplier is not closeable and is
/// wrapped by `CloseableRandomVectorScorerSupplier.create(supplier, size,
/// () -> {})` when a merge asks for one; that wrapper adds nothing but the
/// vector count and an empty clean-up, so this port implements
/// [`CloseableRandomVectorScorerSupplier`] on the supplier itself.
pub struct ScalarQuantizedVectorScorerSupplier {
    target_values: OffHeapScalarQuantizedVectorValues,
    values: OffHeapScalarQuantizedVectorValues,
    similarity: VectorSimilarityFunction,
}

impl std::fmt::Debug for ScalarQuantizedVectorScorerSupplier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScalarQuantizedVectorScorerSupplier")
            .field("similarity", &self.similarity)
            .finish_non_exhaustive()
    }
}

impl ScalarQuantizedVectorScorerSupplier {
    /// Creates a supplier over `values`, which must use a symmetric encoding.
    ///
    /// # Errors
    ///
    /// Returns whatever copying the values raises. An asymmetric encoding is
    /// only asserted against, as in Java.
    ///
    /// Equivalent to the
    /// `ScalarQuantizedVectorScorerSupplier(QuantizedByteVectorValues, VectorSimilarityFunction)`
    /// constructor.
    pub fn new(
        values: OffHeapScalarQuantizedVectorValues,
        similarity: VectorSimilarityFunction,
    ) -> Result<Self> {
        debug_assert!(!values.get_scalar_encoding().is_asymmetric());
        let target_values = values.copy()?;
        Ok(Self {
            target_values,
            values,
            similarity,
        })
    }
}

impl RandomVectorScorerSupplier for ScalarQuantizedVectorScorerSupplier {
    fn scorer(&self) -> Result<Box<dyn UpdateableRandomVectorScorer>> {
        Ok(Box::new(ScalarQuantizedUpdateableScorer {
            target_values: self.target_values.copy()?,
            values: self.values.copy()?,
            similarity: self.similarity,
            target_vector: None,
            target_corrective_terms: None,
        }))
    }

    fn copy(&self) -> Result<Box<dyn RandomVectorScorerSupplier>> {
        Ok(Box::new(Self::new(self.values.copy()?, self.similarity)?))
    }
}

impl CloseableRandomVectorScorerSupplier for ScalarQuantizedVectorScorerSupplier {
    fn total_vector_count(&self) -> i32 {
        self.values.size()
    }
}

/// Supplies merge-time scorers for an asymmetric encoding: each scoring
/// ordinal is read from the query-width copies, and scored against the stored
/// document vectors.
///
/// Equivalent to
/// `Lucene104ScalarQuantizedVectorScorer.AsymmetricQuantizedRandomVectorScorerSupplier`
/// (`Lucene104ScalarQuantizedVectorScorer.java:125-170`), built by
/// `getRandomVectorScorerSupplier(VectorSimilarityFunction, QuantizedByteVectorValues, QuantizedByteVectorValues)`.
pub struct AsymmetricQuantizedRandomVectorScorerSupplier {
    query_vectors: OffHeapScalarQuantizedVectorValues,
    target_vectors: OffHeapScalarQuantizedVectorValues,
    similarity_function: VectorSimilarityFunction,
}

impl std::fmt::Debug for AsymmetricQuantizedRandomVectorScorerSupplier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsymmetricQuantizedRandomVectorScorerSupplier")
            .field("similarity_function", &self.similarity_function)
            .finish_non_exhaustive()
    }
}

impl AsymmetricQuantizedRandomVectorScorerSupplier {
    /// Creates the supplier.
    ///
    /// # Errors
    ///
    /// Never: a symmetric target encoding is only asserted against, as in
    /// Java.
    pub fn new(
        query_vectors: OffHeapScalarQuantizedVectorValues,
        target_vectors: OffHeapScalarQuantizedVectorValues,
        similarity_function: VectorSimilarityFunction,
    ) -> Result<Self> {
        debug_assert!(target_vectors.get_scalar_encoding().is_asymmetric());
        Ok(Self {
            query_vectors,
            target_vectors,
            similarity_function,
        })
    }
}

impl RandomVectorScorerSupplier for AsymmetricQuantizedRandomVectorScorerSupplier {
    fn scorer(&self) -> Result<Box<dyn UpdateableRandomVectorScorer>> {
        Ok(Box::new(AsymmetricQuantizedUpdateableScorer {
            target_vectors: self.target_vectors.copy()?,
            query_vectors: self.query_vectors.copy()?,
            similarity_function: self.similarity_function,
            vector: None,
            query_corrections: None,
        }))
    }

    fn copy(&self) -> Result<Box<dyn RandomVectorScorerSupplier>> {
        Ok(Box::new(Self::new(
            self.query_vectors.copy()?,
            self.target_vectors.copy()?,
            self.similarity_function,
        )?))
    }
}

/// The scorer [`AsymmetricQuantizedRandomVectorScorerSupplier`] hands out.
///
/// Equivalent to the anonymous `AbstractUpdateableRandomVectorScorer` of
/// `AsymmetricQuantizedRandomVectorScorerSupplier.scorer()`.
struct AsymmetricQuantizedUpdateableScorer {
    target_vectors: OffHeapScalarQuantizedVectorValues,
    query_vectors: OffHeapScalarQuantizedVectorValues,
    similarity_function: VectorSimilarityFunction,
    vector: Option<Vec<u8>>,
    query_corrections: Option<QuantizationResult>,
}

impl crate::util::hnsw::HasKnnVectorValues for AsymmetricQuantizedUpdateableScorer {
    /// Equivalent to `AbstractUpdateableRandomVectorScorer.values()`
    /// (`UpdateableRandomVectorScorer.java:68-71`), inherited by the anonymous
    /// scorer of `AsymmetricQuantizedRandomVectorScorerSupplier.scorer()`,
    /// built over `targetVectors`: the values the scorer reads.
    fn values(&self) -> Option<&dyn crate::index::vector_values::KnnVectorValues> {
        Some(&self.target_vectors)
    }
}

impl RandomVectorScorer for AsymmetricQuantizedUpdateableScorer {
    fn score(&mut self, node: i32) -> Result<f32> {
        let (Some(vector), Some(query_corrections)) =
            (self.vector.as_ref(), self.query_corrections)
        else {
            return Err(LuceneError::illegal_state(
                "setScoringOrdinal was not called".to_string(),
            ));
        };
        Lucene104ScalarQuantizedVectorScorer::quantized_score(
            vector,
            &query_corrections,
            &mut self.target_vectors,
            node,
            self.similarity_function,
        )
    }

    fn max_ord(&self) -> i32 {
        self.target_vectors.size()
    }

    fn ord_to_doc(&self, ord: i32) -> i32 {
        self.target_vectors.ord_to_doc(ord)
    }

    fn get_accept_ords<'a>(&self, accept_docs: Option<&'a dyn Bits>) -> Option<Box<dyn Bits + 'a>> {
        self.target_vectors.get_accept_ords(accept_docs)
    }
}

impl UpdateableRandomVectorScorer for AsymmetricQuantizedUpdateableScorer {
    fn set_scoring_ordinal(&mut self, node: i32) -> Result<()> {
        self.vector = Some(self.query_vectors.vector_value(node)?.to_vec());
        self.query_corrections = Some(self.query_vectors.get_corrective_terms(node)?);
        Ok(())
    }
}

/// The scorer [`ScalarQuantizedVectorScorerSupplier`] hands out: it scores the
/// vector last selected with
/// [`set_scoring_ordinal`](UpdateableRandomVectorScorer::set_scoring_ordinal)
/// against every other vector of the field.
///
/// Equivalent to the anonymous
/// `UpdateableRandomVectorScorer.AbstractUpdateableRandomVectorScorer` that
/// `ScalarQuantizedVectorScorerSupplier.scorer()` returns.
struct ScalarQuantizedUpdateableScorer {
    target_values: OffHeapScalarQuantizedVectorValues,
    values: OffHeapScalarQuantizedVectorValues,
    similarity: VectorSimilarityFunction,
    target_vector: Option<Vec<u8>>,
    target_corrective_terms: Option<QuantizationResult>,
}

impl crate::util::hnsw::HasKnnVectorValues for ScalarQuantizedUpdateableScorer {
    /// Equivalent to `AbstractUpdateableRandomVectorScorer.values()`
    /// (`UpdateableRandomVectorScorer.java:68-71`), inherited by the anonymous
    /// scorer of `ScalarQuantizedVectorScorerSupplier.scorer()`, built over
    /// `values`, not `targetValues`: the values the scorer reads.
    fn values(&self) -> Option<&dyn crate::index::vector_values::KnnVectorValues> {
        Some(&self.values)
    }
}

impl RandomVectorScorer for ScalarQuantizedUpdateableScorer {
    fn score(&mut self, node: i32) -> Result<f32> {
        let (Some(target_vector), Some(target_corrective_terms)) =
            (self.target_vector.as_ref(), self.target_corrective_terms)
        else {
            return Err(LuceneError::illegal_state(
                "setScoringOrdinal was not called".to_string(),
            ));
        };
        Lucene104ScalarQuantizedVectorScorer::quantized_score(
            target_vector,
            &target_corrective_terms,
            &mut self.values,
            node,
            self.similarity,
        )
    }

    fn max_ord(&self) -> i32 {
        self.values.size()
    }

    /// Equivalent to `AbstractUpdateableRandomVectorScorer.ordToDoc(int)`,
    /// which forwards to the values the scorer was built over.
    fn ord_to_doc(&self, ord: i32) -> i32 {
        self.values.ord_to_doc(ord)
    }

    /// Equivalent to the `getAcceptOrds` Java's `AbstractUpdateableRandomVectorScorer` provides,
    /// `values.getAcceptOrds(acceptDocs)`: the view shares the values'
    /// ordinal-to-document reader and copies nothing.
    fn get_accept_ords<'a>(&self, accept_docs: Option<&'a dyn Bits>) -> Option<Box<dyn Bits + 'a>> {
        self.values.get_accept_ords(accept_docs)
    }
}

impl UpdateableRandomVectorScorer for ScalarQuantizedUpdateableScorer {
    fn set_scoring_ordinal(&mut self, node: i32) -> Result<()> {
        let raw_target_vector = self.target_values.vector_value(node)?.to_vec();
        match self.values.get_scalar_encoding() {
            ScalarEncoding::UnsignedByte | ScalarEncoding::SevenBit => {
                self.target_vector = Some(raw_target_vector);
            }
            ScalarEncoding::PackedNibble => {
                let width = OptimizedScalarQuantizer::discretize(self.values.dimension(), 2).max(0)
                    as usize;
                let mut unpacked = vec![0u8; width];
                OffHeapScalarQuantizedVectorValues::unpack_nibbles(
                    &raw_target_vector,
                    &mut unpacked,
                )?;
                self.target_vector = Some(unpacked);
            }
            encoding
            @ (ScalarEncoding::SingleBitQueryNibble | ScalarEncoding::DibitQueryNibble) => {
                return Err(LuceneError::illegal_state(format!(
                    "{} encoding is not supported for symmetric quantization",
                    encoding.name()
                )));
            }
        }
        self.target_corrective_terms = Some(self.target_values.get_corrective_terms(node)?);
        Ok(())
    }
}

/// A scorer bound to one query and one field's quantized vectors.
///
/// Equivalent to the anonymous `RandomVectorScorer.AbstractRandomVectorScorer`
/// that `Lucene104ScalarQuantizedVectorScorer.getRandomVectorScorer` returns.
/// It holds no reference to the scorer that built it, because the scoring it
/// performs — `quantizedScore` — is a `private static` method.
pub struct Lucene104ScalarQuantizedRandomVectorScorer {
    similarity_function: VectorSimilarityFunction,
    encoding: ScalarEncoding,
    query: Vec<u8>,
    query_corrections: QuantizationResult,
    values: OffHeapScalarQuantizedVectorValues,
}

impl std::fmt::Debug for Lucene104ScalarQuantizedRandomVectorScorer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lucene104ScalarQuantizedRandomVectorScorer")
            .finish_non_exhaustive()
    }
}

impl Lucene104ScalarQuantizedRandomVectorScorer {
    /// Binds `scorer` to a quantized query and a field's vectors.
    pub fn new(
        similarity_function: VectorSimilarityFunction,
        encoding: ScalarEncoding,
        query: Vec<u8>,
        query_corrections: QuantizationResult,
        values: OffHeapScalarQuantizedVectorValues,
    ) -> Self {
        Self {
            similarity_function,
            encoding,
            query,
            query_corrections,
            values,
        }
    }
}

impl crate::util::hnsw::HasKnnVectorValues for Lucene104ScalarQuantizedRandomVectorScorer {
    /// Equivalent to `AbstractRandomVectorScorer.values()`
    /// (`RandomVectorScorer.java:109-112`), inherited by the anonymous scorer
    /// of `Lucene104ScalarQuantizedVectorScorer.getRandomVectorScorer`, built
    /// over `qv`: the values the scorer reads.
    fn values(&self) -> Option<&dyn crate::index::vector_values::KnnVectorValues> {
        Some(&self.values)
    }
}

impl RandomVectorScorer for Lucene104ScalarQuantizedRandomVectorScorer {
    /// Scores the quantized query against the vector at `node`.
    ///
    /// Equivalent to the anonymous `AbstractRandomVectorScorer` that
    /// `Lucene104ScalarQuantizedVectorScorer.getRandomVectorScorer` returns,
    /// whose `score(int)` is `quantizedScore(targetQuantized,
    /// targetCorrectiveTerms, qv, node, similarityFunction)` — the same
    /// arithmetic the merge-time supplier uses.
    fn score(&mut self, node: i32) -> Result<f32> {
        let _ = self.encoding;
        Lucene104ScalarQuantizedVectorScorer::quantized_score(
            &self.query,
            &self.query_corrections,
            &mut self.values,
            node,
            self.similarity_function,
        )
    }

    fn max_ord(&self) -> i32 {
        self.values.size()
    }

    /// Maps an ordinal back to its document, through the field's stored
    /// ordinal-to-document mapping.
    ///
    /// Equivalent to `AbstractRandomVectorScorer.ordToDoc(int)`, which forwards
    /// to the `KnnVectorValues` it was constructed with.
    fn ord_to_doc(&self, ord: i32) -> i32 {
        self.values.ord_to_doc(ord)
    }

    /// Equivalent to the `getAcceptOrds` Java's `AbstractRandomVectorScorer` provides,
    /// `values.getAcceptOrds(acceptDocs)`: the view shares the values'
    /// ordinal-to-document reader and copies nothing.
    fn get_accept_ords<'a>(&self, accept_docs: Option<&'a dyn Bits>) -> Option<Box<dyn Bits + 'a>> {
        self.values.get_accept_ords(accept_docs)
    }
}

/// The shallow size of `Lucene104ScalarQuantizedVectorsReader` on the JVM.
///
/// Equivalent to Lucene's `SHALLOW_SIZE =
/// RamUsageEstimator.shallowSizeOfInstance(Lucene104ScalarQuantizedVectorsReader.class)`.
/// Measured against `lucene-core-10.5.0.jar`, which answers 32; the Rust struct
/// has a different layout, so the JVM's number is stated rather than derived —
/// `ramBytesUsed` answers what the Java object would cost.
pub const READER_SHALLOW_SIZE: i64 = 32;

/// The shallow size of the reader's `FieldEntry` record on the JVM, which is
/// the per-entry cost `ramBytesUsed` charges for the field map.
///
/// Measured against `lucene-core-10.5.0.jar`: 64.
pub const FIELD_ENTRY_SHALLOW_SIZE: i64 = 64;

/// How many ordinals an exhaustive search scores in one batch.
///
/// Equivalent to
/// `Lucene104ScalarQuantizedVectorsReader.EXHAUSTIVE_BULK_SCORE_ORDS`.
pub const EXHAUSTIVE_BULK_SCORE_ORDS: usize = 64;

/// Reads the quantized vectors of a segment.
///
/// Equivalent to
/// `org.apache.lucene.codecs.lucene104.Lucene104ScalarQuantizedVectorsReader`,
/// which is a `FlatVectorsReader` wrapping the raw `Lucene99FlatVectorsReader`:
/// the byte vectors and the raw float values come from the delegate, while the
/// float view, the scorers and the search run off the quantized form.
pub struct Lucene104ScalarQuantizedVectorsReader {
    /// One entry per field that has quantized vectors, by field name.
    fields: std::collections::BTreeMap<String, FieldEntry>,
    vector_data: Arc<SharedIndexInput>,
    /// The reader of the unquantized vectors this one wraps.
    ///
    /// Equivalent to Lucene's `final FlatVectorsReader rawVectorsReader`.
    raw_vectors_reader: Box<dyn FlatVectorsReader>,
    scorer: Arc<Lucene104ScalarQuantizedVectorScorer>,
}

impl std::fmt::Debug for Lucene104ScalarQuantizedVectorsReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lucene104ScalarQuantizedVectorsReader")
            .field("fields", &self.fields.len())
            .finish_non_exhaustive()
    }
}

impl Lucene104ScalarQuantizedVectorsReader {
    /// Opens the reader of a segment: reads the `.vemq` metadata and opens the
    /// `.veq` data file, keeping `raw_vectors_reader` for everything the
    /// quantized form does not answer.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::CorruptIndex`](crate::error::LuceneErrorKind::CorruptIndex) when either file's header, footer
    /// or version disagrees with what the format writes, and whatever reading
    /// the metadata raises.
    ///
    /// Equivalent to
    /// `Lucene104ScalarQuantizedVectorsReader(SegmentReadState, FlatVectorsReader, Lucene104ScalarQuantizedVectorScorer)`
    /// (`Lucene104ScalarQuantizedVectorsReader.java`): how the vectors are read
    /// is up to whoever wraps this format, through the hints of the state's
    /// context.
    pub fn new(
        state: &SegmentReadState<'_>,
        raw_vectors_reader: Box<dyn FlatVectorsReader>,
        scorer: Arc<Lucene104ScalarQuantizedVectorScorer>,
    ) -> Result<Self> {
        match IOUtils::try_block(|| Self::open(state)) {
            Ok((fields, vector_data)) => Ok(Self {
                fields,
                vector_data: Arc::new(SharedIndexInput::new(vector_data)),
                raw_vectors_reader,
                scorer,
            }),
            Err(t) => {
                // `IOUtils.closeWhileHandlingException(this)`
                // (`Lucene104ScalarQuantizedVectorsReader.java:120-123`), whose
                // `close()` is `IOUtils.close(quantizedVectorData,
                // rawVectorsReader)`; `quantizedVectorData` is assigned last,
                // so it is still null here.
                IOUtils::close_while_handling_exception([Some(|| {
                    IOUtils::close([Some(|| raw_vectors_reader.close())])
                })])?;
                Err(t.rethrow())
            }
        }
    }

    /// The `try` block of the constructor: reads the metadata and opens the
    /// `.veq` input.
    fn open(
        state: &SegmentReadState<'_>,
    ) -> Result<(
        std::collections::BTreeMap<String, FieldEntry>,
        Box<dyn IndexInput>,
    )> {
        let meta_file_name = segment_file_name(
            &state.segment_info.name,
            &state.segment_suffix,
            META_EXTENSION,
        );
        let mut meta = state.directory.open_checksum_input(&meta_file_name)?;
        // The header and the fields are read inside Java's `try`, and
        // `CodecUtil.checkFooter(meta, priorE)` runs in its `finally`
        // (`Lucene104ScalarQuantizedVectorsReader.java:101-115`).
        let (version_meta, fields) = IOUtils::try_with_resource(
            &mut meta,
            |meta| {
                let read = IOUtils::try_block(|| -> Result<_> {
                    let version_meta = check_index_header(
                        meta.as_mut(),
                        META_CODEC_NAME,
                        VERSION_START,
                        VERSION_CURRENT,
                        &state.segment_info.id(),
                        &state.segment_suffix,
                    )?;
                    Ok((
                        version_meta,
                        Self::read_fields(meta.as_mut(), state.field_infos)?,
                    ))
                });
                crate::codecs::codec_util::check_footer_after(meta.as_mut(), read)
            },
            |meta| meta.close(),
        )?;

        let vector_data = Self::open_data_input(
            state,
            version_meta,
            VECTOR_DATA_EXTENSION,
            VECTOR_DATA_CODEC_NAME,
            // how these are read is up to whoever wraps this format
            state
                .context
                .union(&crate::store::knn_vector_data_hints())
                .as_ref(),
        )?;
        Ok((fields, vector_data))
    }

    /// Returns the centroid the vectors of `field` were quantized against.
    ///
    /// Equivalent to `Lucene104ScalarQuantizedVectorsReader.getCentroid(String)`,
    /// which answers `null` for a field this reader holds no entry for.
    pub fn get_centroid(&self, field: &str) -> Option<&[f32]> {
        self.fields
            .get(field)
            .and_then(|entry| entry.centroid.as_deref())
    }

    /// Returns a scorer of `target` against `field`'s quantized vectors, or
    /// `None` when this reader holds no entry for the field.
    ///
    /// Equivalent to
    /// `Lucene104ScalarQuantizedVectorsReader.getRandomVectorScorer(String, float[])`,
    /// keeping Java's `null` return as an `Option`.
    ///
    /// # Errors
    ///
    /// Returns whatever opening the values or quantizing the query raises.
    pub fn random_vector_scorer_float(
        &self,
        field: &str,
        target: &[f32],
    ) -> Result<Option<Box<dyn RandomVectorScorer>>> {
        let Some(entry) = self.fields.get(field) else {
            return Ok(None);
        };
        let values = self.quantized_byte_vector_values(entry)?;
        Ok(Some(Box::new(
            Lucene104ScalarQuantizedVectorScorer::get_random_vector_scorer_quantized(
                entry.similarity_function,
                values,
                target,
            )?,
        )))
    }

    /// Opens `entry`'s quantized vectors over its region of the `.veq` file,
    /// carrying the sparse ordinal-to-document addresses when there are any.
    fn quantized_byte_vector_values(
        &self,
        entry: &FieldEntry,
    ) -> Result<OffHeapScalarQuantizedVectorValues> {
        OffHeapScalarQuantizedVectorValues::load(entry.clone(), &self.vector_data)
    }

    /// Returns a copy of this reader that reads raw vectors through the raw
    /// reader's merge instance.
    ///
    /// Equivalent to `Lucene104ScalarQuantizedVectorsReader.getMergeInstance()`.
    /// The copy reads the quantized vectors through a clone of the input,
    /// where Java's copy shares it, so that closing the copy never closes this
    /// reader's input.
    fn merge_instance(&self) -> Result<Self> {
        Ok(Self {
            fields: self.fields.clone(),
            vector_data: Arc::new(SharedIndexInput::new(self.vector_data.clone_input()?)),
            raw_vectors_reader: self.raw_vectors_reader.get_merge_instance_flat()?,
            scorer: self.scorer.clone(),
        })
    }

    /// The raw vectors of `field` paired with its quantized vectors.
    ///
    /// Equivalent to
    /// `Lucene104ScalarQuantizedVectorsReader.withQuantized(String, IOSupplier)`.
    /// When the delegate stored the raw vectors they are the ones handed back,
    /// paired with the quantized values so that `scorer` runs off the
    /// compressed form; when the delegate stored none, the dequantized view
    /// stands in for them in the same pairing, so that `scorer` stays quantized
    /// while `vector_value` and `rescorer` dequantize. Handing the dequantized
    /// view out alone would score it as plain floats over the quantized slice.
    /// A field this reader holds no entry for answers `None`, Java's `null`.
    fn with_quantized(
        &self,
        field: &str,
        raw_values: impl FnOnce() -> Result<Option<Box<dyn FloatVectorValues>>>,
    ) -> Result<Option<Box<dyn FloatVectorValues>>> {
        let Some(entry) = self.fields.get(field) else {
            return Ok(None);
        };
        if entry.vector_encoding != VectorEncoding::FLOAT32 {
            return Err(LuceneError::illegal_argument(format!(
                "field=\"{field}\" is encoded as: {:?} expected: FLOAT32",
                entry.vector_encoding
            )));
        }
        let raw = raw_values()?;
        // Loaded before the raw values are looked at
        // (`Lucene104ScalarQuantizedVectorsReader.java:276-293`).
        let quantized = Box::new(self.quantized_byte_vector_values(entry)?);
        // Java dereferences the delegate's answer without a `null` check
        // (`Lucene104ScalarQuantizedVectorsReader.java:293`).
        let raw = raw.ok_or_else(|| {
            LuceneError::null_pointer_with_message(
                "Cannot invoke \"org.apache.lucene.index.FloatVectorValues.size()\" because \
                 \"rawFloatVectorValues\" is null",
            )
        })?;
        let raw = if raw.size() == 0 {
            // Full-precision vectors were dropped.
            self.quantized_float_vector_values(field, entry)?
        } else {
            raw
        };
        Ok(Some(Box::new(ScalarQuantizedVectorValues::new(
            raw, quantized,
        ))))
    }

    /// Returns the float view of `field`'s quantized vectors, dequantizing on
    /// each read.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when the field is not encoded
    /// as `FLOAT32`, and whatever opening the values raises.
    fn quantized_float_vector_values(
        &self,
        field: &str,
        entry: &FieldEntry,
    ) -> Result<Box<dyn FloatVectorValues>> {
        if entry.vector_encoding != VectorEncoding::FLOAT32 {
            return Err(LuceneError::illegal_argument(format!(
                "field=\"{field}\" is encoded as: {:?} expected: FLOAT32",
                entry.vector_encoding
            )));
        }
        OffHeapScalarQuantizedFloatVectorValues::load(
            &entry.ord_to_doc,
            entry.dimension,
            entry.size,
            entry.scalar_encoding,
            entry.similarity_function,
            Arc::clone(&self.scorer) as Arc<dyn FlatVectorsScorer>,
            entry.centroid.as_deref(),
            entry.vector_data_offset,
            entry.vector_data_length,
            &**self.vector_data.read(),
        )
    }

    /// Reads the per-field entries of a `.vemq` metadata file.
    ///
    /// Equivalent to `Lucene104ScalarQuantizedVectorsReader.readFields`. The
    /// list ends with the sentinel field number `-1`.
    pub fn read_fields(
        meta: &mut dyn IndexInput,
        field_infos: &crate::index::FieldInfos,
    ) -> Result<std::collections::BTreeMap<String, FieldEntry>> {
        let mut fields = std::collections::BTreeMap::new();
        loop {
            let field_number = meta.read_int()?;
            if field_number == -1 {
                break;
            }
            // `Lucene104ScalarQuantizedVectorsReader.java:166-169`.
            let Some(info) = field_infos.field_info_checked(field_number)? else {
                return Err(LuceneError::corrupt_index(
                    format!("Invalid field number: {field_number}"),
                    meta.to_java_string(),
                ));
            };
            let info = info.clone();

            let field_entry = Self::read_field(meta, &info)?;
            Self::validate_field_entry(&info, &field_entry)?;
            fields.insert(info.name.clone(), field_entry);
        }
        Ok(fields)
    }

    /// Reads one field's entry, checking that the similarity it was written
    /// with is the one the field carries.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::CorruptIndex`](crate::error::LuceneErrorKind::CorruptIndex) when the encoding or similarity
    /// ordinal is not one Lucene writes, [`LuceneErrorKind::IllegalState`](crate::error::LuceneErrorKind::IllegalState) when the
    /// similarity disagrees with the field info, and whatever reading the entry
    /// raises.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene104.Lucene104ScalarQuantizedVectorsReader#readField`.
    pub fn read_field(input: &mut dyn IndexInput, info: &FieldInfo) -> Result<FieldEntry> {
        // `Lucene104ScalarQuantizedVectorsReader.java:454-455`, through the
        // static imports of `Lucene99HnswVectorsReader`.
        let vector_encoding =
            crate::codecs::lucene99::hnsw_vectors_format::read_vector_encoding_input(input)?;
        let similarity_function =
            crate::codecs::lucene99::hnsw_vectors_format::read_similarity_function(input)?;
        if similarity_function != info.vector_similarity_function {
            return Err(LuceneError::illegal_state(format!(
                "Inconsistent vector similarity function for field=\"{}\"; {:?} != {:?}",
                info.name, similarity_function, info.vector_similarity_function
            )));
        }
        FieldEntry::create(input, vector_encoding, info.vector_similarity_function)
    }

    /// Checks that a field's entry agrees with the field info: the same
    /// dimension, and a data length that is exactly the vector count times the
    /// stride one quantized vector occupies.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`](crate::error::LuceneErrorKind::IllegalState) when either check fails, which is
    /// Java's `IllegalStateException`.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene104.Lucene104ScalarQuantizedVectorsReader#validateFieldEntry`.
    pub fn validate_field_entry(info: &FieldInfo, field_entry: &FieldEntry) -> Result<()> {
        let dimension = info.vector_dimension;
        if dimension != field_entry.dimension {
            return Err(LuceneError::illegal_state(format!(
                "Inconsistent vector dimension for field=\"{}\"; {} != {}",
                info.name, dimension, field_entry.dimension
            )));
        }

        let stride = i64::from(field_entry.scalar_encoding.get_doc_packed_length(dimension))
            + (std::mem::size_of::<f32>() as i64) * 3
            + std::mem::size_of::<i32>() as i64;
        let num_quantized_vector_bytes = stride
            .checked_mul(i64::from(field_entry.size))
            // `Math.multiplyExact(long, long)`.
            .ok_or_else(|| {
                LuceneError::from(crate::error::LuceneErrorKind::Arithmetic(
                    "long overflow".to_string(),
                ))
            })?;
        if num_quantized_vector_bytes != field_entry.vector_data_length {
            return Err(LuceneError::illegal_state(format!(
                "vector data length {} not matching size = {} * (dims={} + 16) = {}",
                field_entry.vector_data_length,
                field_entry.size,
                dimension,
                num_quantized_vector_bytes
            )));
        }
        Ok(())
    }

    /// Opens one of the format's data files and checks that its header matches
    /// the version the metadata file declared.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::CorruptIndex`](crate::error::LuceneErrorKind::CorruptIndex) when the header or the version
    /// disagrees with the metadata, and an I/O error when the file cannot be
    /// opened.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene104.Lucene104ScalarQuantizedVectorsReader#openDataInput`.
    pub fn open_data_input(
        state: &SegmentReadState<'_>,
        version_meta: i32,
        file_extension: &str,
        codec_name: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexInput>> {
        let file_name = segment_file_name(
            &state.segment_info.name,
            &state.segment_suffix,
            file_extension,
        );
        let mut input = state.directory.open_input(&file_name, context)?;
        // `IOUtils.closeWhileHandlingException(in)` when a check fails
        // (`Lucene104ScalarQuantizedVectorsReader.java:447-449`).
        IOUtils::try_or_close(
            &mut input,
            |input| {
                let version_vector_data = check_index_header(
                    input.as_mut(),
                    codec_name,
                    VERSION_START,
                    VERSION_CURRENT,
                    &state.segment_info.id(),
                    &state.segment_suffix,
                )?;
                if version_meta != version_vector_data {
                    return Err(LuceneError::corrupt_index(
                    format!(
                        "Format versions mismatch: meta={version_meta}, {codec_name}={version_vector_data}"
                    ),
                    // `Lucene104ScalarQuantizedVectorsReader.java:435-443`: the input.
                    input.to_java_string(),
                ));
                }
                retrieve_checksum(input.as_mut())?;
                Ok(())
            },
            |input| input.close(),
        )?;
        Ok(input)
    }

    /// Returns the quantized vectors of `field`.
    ///
    /// Equivalent to
    /// `Lucene104ScalarQuantizedVectorsReader.getQuantizedVectorValues`.
    pub fn get_quantized_vector_values(
        &self,
        field: &str,
    ) -> Result<Option<OffHeapScalarQuantizedVectorValues>> {
        let Some(entry) = self.fields.get(field) else {
            return Ok(None);
        };
        if entry.vector_encoding != VectorEncoding::FLOAT32 {
            return Err(LuceneError::illegal_argument(format!(
                "field=\"{field}\" is encoded as: {:?} expected: FLOAT32",
                entry.vector_encoding
            )));
        }
        Ok(Some(self.quantized_byte_vector_values(entry)?))
    }

    /// Returns the scorer this reader uses.
    pub fn scorer(&self) -> &Arc<Lucene104ScalarQuantizedVectorScorer> {
        &self.scorer
    }

    /// Returns a supplier of scorers over `field_info`'s quantized vectors, to
    /// score candidates while a merge builds the new graph, or `None` when the
    /// segment has no quantized vectors for that field.
    ///
    /// For an asymmetric encoding, every vector is quantized a second time at
    /// the query width into a temporary `queries` file, and the supplier scores
    /// those query-side copies against the stored documents; closing the
    /// supplier deletes the file. For a cosine field the vectors are normalised
    /// first, as they were when the stored side was quantized.
    ///
    /// # Errors
    ///
    /// Returns whatever opening the values, writing or opening the temporary
    /// file raises.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene104.Lucene104ScalarQuantizedVectorsReader#getRandomVectorScorerSupplierForMerge`
    /// (`Lucene104ScalarQuantizedVectorsReader.java:512-620`).
    pub fn get_random_vector_scorer_supplier_for_merge(
        &self,
        field_info: &FieldInfo,
        segment_write_state: &SegmentWriteState<'_>,
    ) -> Result<Option<Box<dyn CloseableRandomVectorScorerSupplier>>> {
        let Some(fi) = self.fields.get(&field_info.name) else {
            return Ok(None);
        };
        let scalar_encoding = fi.scalar_encoding;
        let Some(vector_values) = self.get_quantized_vector_values(&field_info.name)? else {
            return Ok(None);
        };
        if !scalar_encoding.is_asymmetric() {
            let supplier = self.scorer.get_random_vector_scorer_supplier_quantized(
                field_info.vector_similarity_function,
                vector_values,
            )?;
            return Ok(Some(Box::new(supplier)));
        }
        let mut float_vector_values = self
            .get_float_vector_values(&field_info.name)?
            // A `null` `floatVectorValues`, dereferenced by
            // `writeBinarizedQueryData`: the JVM's `NullPointerException`.
            .ok_or_else(LuceneError::null_pointer)?;
        if field_info.vector_similarity_function == VectorSimilarityFunction::COSINE {
            // the index side of this segment was quantized from normalized
            // vectors, the query side must be too
            float_vector_values = Box::new(NormalizedFloatVectorValues::new(float_vector_values)?);
        }
        let quantizer = OptimizedScalarQuantizer::new(field_info.vector_similarity_function);
        let directory = &segment_write_state.directory;
        // The quantized query vectors staged for the merge scorer. A graph
        // build reads them by ordinal as it walks, so they are read at random.
        let query_data_context = segment_write_state
            .context
            .with_hints(&crate::store::random_knn_vector_data_hints());
        let temp_output = directory.create_temp_output(
            &segment_write_state.segment_info.name,
            "queries",
            query_data_context.as_ref(),
        )?;
        let temp_name = temp_output.name().to_string();
        let docs_with_field =
            write_query_data(directory.as_ref(), temp_output, &temp_name, |output| {
                let docs_with_field = Self::write_binarized_query_data(
                    &vector_values,
                    scalar_encoding,
                    output,
                    float_vector_values.as_ref(),
                    &quantizer,
                )?;
                crate::codecs::codec_util::write_footer(output)?;
                Ok(docs_with_field)
            })?;
        debug_assert!(docs_with_field.cardinality() == vector_values.size());
        Self::merge_scorer_supplier(
            field_info,
            vector_values,
            Arc::clone(directory),
            query_data_context.as_ref(),
            temp_name,
        )
        .map(Some)
    }

    /// Builds a supplier that scores the query-side records in
    /// `query_data_name` against the segment's own `index_vectors`. The query
    /// records use the layout written by
    /// [`write_binarized_query_data`](Self::write_binarized_query_data).
    ///
    /// This function takes ownership of the file. The returned supplier deletes
    /// it when closed, and this function deletes it if supplier construction
    /// fails.
    ///
    /// Equivalent to `Lucene104ScalarQuantizedVectorsReader.mergeScorerSupplier`.
    ///
    /// # Errors
    ///
    /// Returns whatever opening the file or building the scorer raises.
    fn merge_scorer_supplier(
        field_info: &FieldInfo,
        index_vectors: OffHeapScalarQuantizedVectorValues,
        directory: Arc<dyn Directory>,
        context: &dyn IOContext,
        query_data_name: String,
    ) -> Result<Box<dyn CloseableRandomVectorScorerSupplier>> {
        let mut query_data: Option<Box<dyn IndexInput>> = None;
        let size = index_vectors.size();
        let open_query_data = |query_data: &mut Option<Box<dyn IndexInput>>| -> Result<_> {
            let query_data = query_data.insert(directory.open_input(&query_data_name, context)?);
            // Query-side and index-side data contain one record per field
            // vector.
            //
            // Java hands the input itself to the values and closes it from the
            // supplier's close action. The values here own their input, so they
            // read through a clone and the close action keeps the original to
            // close.
            let query_vectors = OffHeapScalarQuantizedVectorValues::new_dense(
                true,
                field_info.vector_dimension,
                size,
                index_vectors.get_centroid().map(<[f32]>::to_vec),
                index_vectors.get_centroid_dp(),
                index_vectors.encoding(),
                field_info.vector_similarity_function,
                query_data.clone_input()?,
            )?;
            AsymmetricQuantizedRandomVectorScorerSupplier::new(
                query_vectors,
                index_vectors,
                field_info.vector_similarity_function,
            )
        };
        let scorer_supplier = IOUtils::try_catch(&mut query_data, open_query_data, |query_data| {
            close_and_delete_query_data(directory.as_ref(), query_data, &query_data_name)
        })?;
        Ok(Box::new(crate::util::hnsw::scorer::create(
            Box::new(scorer_supplier),
            size,
            Box::new(move || {
                close_and_delete_query_data(directory.as_ref(), &mut query_data, &query_data_name)
            }),
        )))
    }

    /// Quantizes every vector of a field a second time, at the *query* width,
    /// into `binarized_query_data`, returning the documents it wrote.
    ///
    /// Only an asymmetric encoding — one that quantizes queries more finely
    /// than documents — has a second width to write, so this refuses a
    /// symmetric one.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when `encoding` is symmetric,
    /// [`LuceneErrorKind::IllegalState`](crate::error::LuceneErrorKind::IllegalState) when the field stores no centroid, and
    /// whatever reading the vectors or writing the output raises.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene104.Lucene104ScalarQuantizedVectorsReader#writeBinarizedQueryData`.
    pub fn write_binarized_query_data(
        quantized_byte_vector_values: &dyn QuantizedByteVectorValues,
        encoding: ScalarEncoding,
        binarized_query_data: &mut dyn IndexOutput,
        float_vector_values: &dyn FloatVectorValues,
        binary_quantizer: &OptimizedScalarQuantizer,
    ) -> Result<DocsWithFieldSet> {
        if !encoding.is_asymmetric() {
            return Err(LuceneError::illegal_argument(
                "encoding and queryEncoding must be different".to_string(),
            ));
        }
        let centroid = quantized_byte_vector_values
            .get_centroid() // `qv.getCentroid()` is `null`: the quantizer dereferences
            // it, the JVM's `NullPointerException`.
            .ok_or_else(LuceneError::null_pointer)?;
        let mut docs_with_field = DocsWithFieldSet::new();
        let discretized_dims = encoding.get_discrete_dimensions(float_vector_values.dimension());
        let mut quantization_scratch = vec![0u8; discretized_dims.max(0) as usize];
        let mut to_query =
            vec![0u8; encoding.get_query_packed_length(discretized_dims).max(0) as usize];
        // Java reads into the values' own array, reused across calls.
        let mut vector = vec![0f32; float_vector_values.dimension().max(0) as usize];
        let mut iterator = float_vector_values.iterator()?;
        loop {
            let doc_v = iterator.next_doc()?;
            if doc_v == NO_MORE_DOCS {
                break;
            }
            // write index vector
            float_vector_values.vector_value_into(iterator.index(), &mut vector)?;
            let r = binary_quantizer.scalar_quantize(
                &mut vector,
                &mut quantization_scratch,
                encoding.get_query_bits(),
                centroid,
            )?;
            docs_with_field.add(doc_v)?;
            write_query_record(
                binarized_query_data,
                &quantization_scratch,
                &mut to_query,
                &r,
            )?;
        }
        Ok(docs_with_field)
    }
}

/// Writes a temporary file of query-side records with `write` and closes it,
/// and deletes the file when either throws, an error or a panic.
///
/// Equivalent to the `try (IndexOutput ...) { ... } catch (Throwable t) {
/// deleteFilesIgnoringExceptions; throw t; }` around both places that write
/// such a file.
fn write_query_data<T>(
    directory: &dyn Directory,
    mut output: Box<dyn IndexOutput>,
    name: &str,
    write: impl FnOnce(&mut dyn IndexOutput) -> Result<T>,
) -> Result<T> {
    IOUtils::try_catch(
        &mut output,
        |output| {
            IOUtils::try_with_resource(
                output,
                |output| write(output.as_mut()),
                |output| output.close(),
            )
        },
        |_| {
            IOUtils::delete_files_ignoring_exceptions_in(directory, [name]);
            Ok(())
        },
    )
}

/// Closes the input of query-side records, when it was opened, and deletes its
/// file whether or not that worked.
///
/// Equivalent to the `try { IOUtils.close(...) } finally {
/// IOUtils.deleteFilesIgnoringExceptions(...) }` of
/// `Lucene104ScalarQuantizedVectorsReader.mergeScorerSupplier`.
fn close_and_delete_query_data(
    directory: &dyn Directory,
    query_data: &mut Option<Box<dyn IndexInput>>,
    name: &str,
) -> Result<()> {
    IOUtils::try_finally(
        query_data,
        |query_data| IOUtils::close([query_data.take().map(|mut input| move || input.close())]),
        |_| {
            IOUtils::delete_files_ignoring_exceptions_in(directory, [name]);
            Ok(())
        },
    )
}

/// Accounts for the field map and the delegate.
///
/// Equivalent to `Lucene104ScalarQuantizedVectorsReader.ramBytesUsed()`:
/// `SHALLOW_SIZE + sizeOfMap(fields, shallowSizeOfInstance(FieldEntry.class)) +
/// rawVectorsReader.ramBytesUsed()`.
impl crate::util::Accountable for Lucene104ScalarQuantizedVectorsReader {
    fn ram_bytes_used(&self) -> i64 {
        let mut size = READER_SHALLOW_SIZE;
        size += crate::util::RamUsageEstimator::size_of_map(
            self.fields.len(),
            FIELD_ENTRY_SHALLOW_SIZE,
        );
        size += self.raw_vectors_reader.ram_bytes_used();
        size
    }
}

impl KnnVectorsReader for Lucene104ScalarQuantizedVectorsReader {
    /// Verifies both the delegate's files and the `.veq` checksum.
    ///
    /// Equivalent to `Lucene104ScalarQuantizedVectorsReader.checkIntegrity()`.
    fn check_integrity(&self) -> Result<()> {
        self.raw_vectors_reader.check_integrity()?;
        let mut data = self.vector_data.clone_input()?;
        crate::codecs::codec_util::checksum_entire_file(data.as_mut())?;
        Ok(())
    }

    /// Returns the float vectors of `field`, paired with its quantized vectors.
    ///
    /// Equivalent to
    /// `Lucene104ScalarQuantizedVectorsReader.getFloatVectorValues(String)`.
    fn get_float_vector_values(&self, field: &str) -> Result<Option<Box<dyn FloatVectorValues>>> {
        self.with_quantized(field, || {
            self.raw_vectors_reader.get_float_vector_values(field)
        })
    }

    /// Equivalent to
    /// `Lucene104ScalarQuantizedVectorsReader.getFloatVectorValues(String, DataAccessHint)`.
    fn get_float_vector_values_with_access(
        &self,
        field: &str,
        access: crate::store::DataAccessHint,
    ) -> Result<Option<Box<dyn FloatVectorValues>>> {
        self.with_quantized(field, || {
            self.raw_vectors_reader
                .get_float_vector_values_with_access(field, access)
        })
    }

    /// Byte-encoded fields are never quantized by this format, so the delegate
    /// answers.
    ///
    /// Equivalent to `Lucene104ScalarQuantizedVectorsReader.getByteVectorValues(String)`.
    fn get_byte_vector_values(&self, field: &str) -> Result<Option<Box<dyn ByteVectorValues>>> {
        self.raw_vectors_reader.get_byte_vector_values(field)
    }

    /// Scores every accepted ordinal against the quantized vectors, in batches.
    ///
    /// Equivalent to `Lucene104ScalarQuantizedVectorsReader.search(String,
    /// float[], KnnCollector, AcceptDocs)`. There is no graph in this format, so
    /// the search is exhaustive; the batching exists so that a whole batch can
    /// be skipped when its best score is not competitive.
    fn search(
        &self,
        field: &str,
        target: &[f32],
        knn_collector: &mut dyn crate::codecs::knn_vectors::KnnCollector,
        accept_docs: &mut dyn crate::search::AcceptDocs,
    ) -> Result<()> {
        if knn_collector.k() == 0 {
            return Ok(());
        }
        let Some(mut scorer) = self.random_vector_scorer_float(field, target)? else {
            return Ok(());
        };
        let accepted = accept_docs.bits()?;
        let accepted_ords = scorer.get_accept_ords(accepted.as_deref());
        let mut ords = [0i32; EXHAUSTIVE_BULK_SCORE_ORDS];
        let mut scores = [0f32; EXHAUSTIVE_BULK_SCORE_ORDS];
        let mut num_ords = 0usize;
        let num_vectors = scorer.max_ord();
        for i in 0..num_vectors {
            if accepted_ords.as_deref().map_or(Ok(false), |accepted| {
                accepted.try_get(i as usize).map(|a| !a)
            })? {
                continue;
            }
            if knn_collector.early_terminated() {
                break;
            }
            ords[num_ords] = i;
            num_ords += 1;
            if num_ords == ords.len() {
                collect_batch(&mut scorer, &ords, &mut scores, num_ords, knn_collector)?;
                num_ords = 0;
            }
        }
        if num_ords > 0 {
            collect_batch(&mut scorer, &ords, &mut scores, num_ords, knn_collector)?;
        }
        Ok(())
    }

    /// Byte queries are not quantized by this format, so the delegate answers.
    ///
    /// Equivalent to `Lucene104ScalarQuantizedVectorsReader.search(String,
    /// byte[], KnnCollector, AcceptDocs)`.
    fn search_byte(
        &self,
        field: &str,
        target: &[u8],
        knn_collector: &mut dyn crate::codecs::knn_vectors::KnnCollector,
        accept_docs: &mut dyn crate::search::AcceptDocs,
    ) -> Result<()> {
        self.raw_vectors_reader
            .search_byte(field, target, knn_collector, accept_docs)
    }

    fn get_merge_instance(&self) -> Result<Box<dyn KnnVectorsReader>> {
        Ok(Box::new(self.merge_instance()?))
    }

    /// Equivalent to `Lucene104ScalarQuantizedVectorsReader.finishMerge()`: the
    /// raw reader's.
    fn finish_merge(&self) -> Result<()> {
        self.raw_vectors_reader.finish_merge()
    }

    /// Equivalent to
    /// `Lucene104ScalarQuantizedVectorsReader.getVectorCount(FieldInfo)`.
    fn get_vector_count(&self, field_info: &FieldInfo) -> Result<i32> {
        match self.fields.get(&field_info.name) {
            Some(entry) => Ok(entry.size),
            None => {
                debug_assert_eq!(field_info.vector_encoding, VectorEncoding::BYTE);
                self.raw_vectors_reader.get_vector_count(field_info)
            }
        }
    }

    /// Closes the `.veq` input and the delegate.
    ///
    /// Equivalent to `IOUtils.close(quantizedVectorData, rawVectorsReader)`.
    fn close(&self) -> Result<()> {
        IOUtils::close([
            // Closed whoever else shares it, as Java closes its one
            // `quantizedVectorData`.
            IOUtils::closeable(|| self.vector_data.close()),
            IOUtils::closeable(|| self.raw_vectors_reader.close()),
        ])
    }

    /// Adds this format's `.veq` bytes to what the delegate reports.
    ///
    /// Equivalent to `Lucene104ScalarQuantizedVectorsReader.getOffHeapByteSize(FieldInfo)`.
    fn get_off_heap_byte_size(&self, field_info: &FieldInfo) -> Result<HashMap<String, i64>> {
        Ok({
            let raw = self.raw_vectors_reader.get_off_heap_byte_size(field_info)?;
            let Some(entry) = self.fields.get(&field_info.name) else {
                // Java asserts the field is byte-encoded here: only float fields
                // are quantized, so only they have an entry.
                debug_assert_eq!(field_info.vector_encoding, VectorEncoding::BYTE);
                return Ok(raw);
            };
            let mut quant = HashMap::new();
            quant.insert(VECTOR_DATA_EXTENSION.to_string(), entry.vector_data_length);
            crate::codecs::knn_vectors::merge_off_heap_byte_size_maps(raw, quant)
        })
    }

    /// This reader is a [`FlatVectorsReader`], so it answers with itself.
    fn as_flat_vectors_reader(&self) -> Option<&dyn FlatVectorsReader> {
        Some(self)
    }

    /// This reader answers with itself: it is the `true` arm of Java's
    /// `vectorsReader instanceof Lucene104ScalarQuantizedVectorsReader`
    /// (`Lucene104ScalarQuantizedVectorsWriter.java:576`).
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
}

impl FlatVectorsReader for Lucene104ScalarQuantizedVectorsReader {
    /// Every field of this format is scored by the quantized scorer.
    ///
    /// Equivalent to `Lucene104ScalarQuantizedVectorsReader.getFlatVectorScorer(String)`,
    /// which ignores the field and returns the one scorer it was built with.
    fn get_flat_vector_scorer(&self, _field: &str) -> Result<Box<dyn FlatVectorsScorer>> {
        Ok(Box::new(Lucene104ScalarQuantizedVectorScorer::new(
            self.scorer.get_non_quantized_delegate().clone(),
        )))
    }

    /// Returns a scorer of `target` against `field`'s quantized vectors, or
    /// `None` for a field this reader holds no entry for.
    ///
    /// Equivalent to `Lucene104ScalarQuantizedVectorsReader.getRandomVectorScorer(String, float[])`
    /// (`Lucene104ScalarQuantizedVectorsReader.java:214-236`).
    fn get_random_vector_scorer_float(
        &self,
        field: &str,
        target: &[f32],
    ) -> Result<Option<Box<dyn RandomVectorScorer>>> {
        self.random_vector_scorer_float(field, target)
    }

    /// Byte queries are not quantized, so the delegate answers.
    ///
    /// Equivalent to `Lucene104ScalarQuantizedVectorsReader.getRandomVectorScorer(String, byte[])`.
    fn get_random_vector_scorer_byte(
        &self,
        field: &str,
        target: &[u8],
    ) -> Result<Option<Box<dyn RandomVectorScorer>>> {
        self.raw_vectors_reader
            .get_random_vector_scorer_byte(field, target)
    }

    fn get_merge_instance_flat(&self) -> Result<Box<dyn FlatVectorsReader>> {
        Ok(Box::new(self.merge_instance()?))
    }

    /// This reader stores quantized vectors, so it answers with itself.
    ///
    /// This is the `true` arm of Java's `flatVectorsReader instanceof
    /// QuantizedVectorsReader`.
    fn as_quantized_vectors_reader(&self) -> Option<&dyn QuantizedVectorsReader> {
        Some(self)
    }
}

/// Scores one batch of ordinals and collects them when the batch is
/// competitive.
///
/// Equivalent to the repeated block inside
/// `Lucene104ScalarQuantizedVectorsReader.search`: the visited count is charged
/// for the whole batch, and the batch is only collected when its best score
/// beats what the collector already holds.
fn collect_batch(
    scorer: &mut Box<dyn RandomVectorScorer>,
    ords: &[i32],
    scores: &mut [f32],
    num_ords: usize,
    knn_collector: &mut dyn crate::codecs::knn_vectors::KnnCollector,
) -> Result<()> {
    knn_collector.inc_visited_count(num_ords as i32);
    let best = scorer.bulk_score(ords, scores, num_ords as i32)?;
    if best > knn_collector.min_competitive_similarity() {
        for j in 0..num_ords {
            knn_collector.collect(scorer.ord_to_doc(ords[j]), scores[j]);
        }
    }
    Ok(())
}

impl QuantizedVectorsReader for Lucene104ScalarQuantizedVectorsReader {
    /// Returns the quantized vectors of `field`.
    ///
    /// Equivalent to
    /// `Lucene104ScalarQuantizedVectorsReader.getQuantizedVectorValues(String)`.
    fn get_quantized_vector_values(
        &self,
        field: &str,
    ) -> Result<Option<Box<dyn QuantizedByteVectorValues>>> {
        Ok(
            Lucene104ScalarQuantizedVectorsReader::get_quantized_vector_values(self, field)?
                .map(|values| Box::new(values) as Box<dyn QuantizedByteVectorValues>),
        )
    }

    /// Returns no quantizer: the 10.4 format stores the interval per vector
    /// rather than one `ScalarQuantizer` per field, so there is no state of
    /// that shape to hand back.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene104.Lucene104ScalarQuantizedVectorsReader#getQuantizationState`.
    fn get_quantization_state(&self, _field_name: &str) -> Result<Option<ScalarQuantizer>> {
        Ok(None)
    }

    /// Returns the merge-time scorer supplier for `field_info`.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene104.Lucene104ScalarQuantizedVectorsReader#getRandomVectorScorerSupplierForMerge`,
    /// forwarding to the inherent method of the same name.
    fn get_random_vector_scorer_supplier_for_merge(
        &self,
        field_info: &FieldInfo,
        segment_write_state: &SegmentWriteState<'_>,
    ) -> Result<Option<Box<dyn CloseableRandomVectorScorerSupplier>>> {
        Lucene104ScalarQuantizedVectorsReader::get_random_vector_scorer_supplier_for_merge(
            self,
            field_info,
            segment_write_state,
        )
    }
}

/// The scalar-quantized vectors format.
///
/// Equivalent to
/// `org.apache.lucene.codecs.lucene104.Lucene104ScalarQuantizedVectorsFormat`:
/// a [`FlatVectorsFormat`] whose reader and writer wrap a
/// `Lucene99FlatVectorsFormat` delegate for the raw vectors.
#[derive(Clone, Copy, Debug)]
pub struct Lucene104ScalarQuantizedVectorsFormat {
    encoding: ScalarEncoding,
}

impl Default for Lucene104ScalarQuantizedVectorsFormat {
    fn default() -> Self {
        Self::new()
    }
}

impl Lucene104ScalarQuantizedVectorsFormat {
    /// Creates the format with Lucene's default one-byte encoding.
    pub fn new() -> Self {
        Self {
            encoding: ScalarEncoding::UnsignedByte,
        }
    }

    /// Creates the format with an explicit encoding.
    pub fn with_encoding(encoding: ScalarEncoding) -> Self {
        Self { encoding }
    }

    /// Returns the SPI name of the format.
    pub fn name(&self) -> &str {
        NAME
    }

    /// Returns how the components are packed.
    pub fn encoding(&self) -> ScalarEncoding {
        self.encoding
    }

    /// Returns the largest dimension the format accepts.
    ///
    /// Equivalent to `getMaxDimensions(String)`.
    pub fn get_max_dimensions(&self, _field_name: &str) -> i32 {
        MAX_DIMS
    }
}

impl std::fmt::Display for Lucene104ScalarQuantizedVectorsFormat {
    /// Port of `Lucene104ScalarQuantizedVectorsFormat.toString()`.
    ///
    /// `scorer` and `rawVectorFormat` are `static final` fields in Java
    /// (`Lucene104ScalarQuantizedVectorsFormat.java:136-140`), so they are the
    /// same two values for every instance; this port builds them where they are
    /// needed rather than holding them in the struct, and renders the same two
    /// here.
    ///
    /// `encoding` goes through the enum's own `toString()`, which for a Java
    /// enum is the constant name — `UNSIGNED_BYTE`, not the Rust variant
    /// spelling.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Java renders its static `flatVectorScorer` and `rawVectorFormat`,
        // both built from `FlatVectorScorerUtil.getLucene99FlatVectorsScorer()`
        // (`Lucene104ScalarQuantizedVectorsFormat.java:136-140`).
        let scorer = Lucene104ScalarQuantizedVectorScorer::new(crate::codecs::hnsw::flat_vectors::FlatVectorScorerUtil::get_lucene99_flat_vectors_scorer());
        let raw = raw_vector_format();
        write!(
            f,
            "Lucene104ScalarQuantizedVectorsFormat(name={NAME}, encoding={}, flatVectorScorer={scorer}, rawVectorFormat={raw})",
            self.encoding
        )
    }
}

/// Builds the readers and writers of the scalar-quantized flat format.
///
/// Equivalent to `Lucene104ScalarQuantizedVectorsFormat extends
/// FlatVectorsFormat`: both halves wrap the raw `Lucene99FlatVectorsFormat`,
/// which keeps the full-precision vectors while this format writes the
/// quantized ones.
impl KnnVectorsFormat for Lucene104ScalarQuantizedVectorsFormat {
    fn name(&self) -> &str {
        NAME
    }

    /// `toString()`: the format's [`Display`](std::fmt::Display).
    fn to_java_string(&self) -> String {
        self.to_string()
    }

    fn fields_writer(&self, state: &OwnedSegmentWriteState) -> Result<Box<dyn KnnVectorsWriter>> {
        Ok(self.fields_writer_flat(state)?)
    }

    fn fields_reader<'a>(&self, state: &SegmentReadState<'a>) -> Result<Box<dyn KnnVectorsReader>> {
        Ok(self.fields_reader_flat(state)?)
    }

    fn get_max_dimensions(&self, field_name: &str) -> i32 {
        Lucene104ScalarQuantizedVectorsFormat::get_max_dimensions(self, field_name)
    }
}

impl FlatVectorsFormat for Lucene104ScalarQuantizedVectorsFormat {
    fn fields_writer_flat(
        &self,
        state: &OwnedSegmentWriteState,
    ) -> Result<Box<dyn FlatVectorsWriter>> {
        let borrowed = state.borrow();
        // The raw vectors are only read back to rescore.
        let rescore_only = state.with_context(Arc::from(
            state.context.union(&[crate::store::NoReuseHint.shared()]),
        ));
        let raw = raw_vector_format().fields_writer_flat(&rescore_only)?;
        Ok(Box::new(Lucene104ScalarQuantizedVectorsWriter::new(
            &borrowed,
            Arc::clone(&state.context),
            Arc::clone(&state.info_stream),
            self.encoding,
            raw,
        )?))
    }

    fn fields_reader_flat<'a>(
        &self,
        state: &SegmentReadState<'a>,
    ) -> Result<Box<dyn FlatVectorsReader>> {
        // The raw vectors are only read back to rescore.
        let context = state.context.union(&[crate::store::NoReuseHint.shared()]);
        let raw = raw_vector_format().fields_reader_flat(&state.with_context(context.as_ref()))?;
        Ok(Box::new(Lucene104ScalarQuantizedVectorsReader::new(
            state,
            raw,
            Arc::new(Lucene104ScalarQuantizedVectorScorer::new(crate::codecs::hnsw::flat_vectors::FlatVectorScorerUtil::get_lucene99_flat_vectors_scorer())),
        )?))
    }
}

/// The format that stores the unquantized vectors underneath this one.
///
/// Equivalent to Lucene's `private static final FlatVectorsFormat
/// rawVectorFormat = new Lucene99FlatVectorsFormat(
/// FlatVectorScorerUtil.getLucene99FlatVectorsScorer())`.
fn raw_vector_format() -> crate::codecs::lucene99::flat_vectors_format::Lucene99FlatVectorsFormat {
    crate::codecs::lucene99::flat_vectors_format::Lucene99FlatVectorsFormat::with_shared_scorer(
        crate::codecs::hnsw::flat_vectors::FlatVectorScorerUtil::get_lucene99_flat_vectors_scorer(),
    )
}

/// An HNSW format whose vectors are scalar-quantized.
///
/// Equivalent to
/// `org.apache.lucene.codecs.lucene104.Lucene104HnswScalarQuantizedVectorsFormat`,
/// which pairs the graph parameters of the HNSW format with the quantized flat
/// format above.
#[derive(Clone, Debug)]
pub struct Lucene104HnswScalarQuantizedVectorsFormat {
    max_conn: i32,
    beam_width: i32,
    /// Equivalent to `Lucene104HnswScalarQuantizedVectorsFormat.numMergeWorkers`.
    num_merge_workers: i32,
    /// Equivalent to `Lucene104HnswScalarQuantizedVectorsFormat.mergeExec`,
    /// the `TaskExecutor` wrapped around the `ExecutorService` the constructor
    /// is given (`Lucene104HnswScalarQuantizedVectorsFormat.java:186-190`).
    merge_exec: Option<Arc<crate::search::TaskExecutor>>,
    /// Equivalent to
    /// `Lucene104HnswScalarQuantizedVectorsFormat.tinySegmentsThreshold`.
    tiny_segments_threshold: i32,
    flat: Lucene104ScalarQuantizedVectorsFormat,
}

/// Default number of connections per graph node.
pub const DEFAULT_MAX_CONN: i32 = 16;
/// Default beam width used while building the graph.
pub const DEFAULT_BEAM_WIDTH: i32 = 100;

impl Default for Lucene104HnswScalarQuantizedVectorsFormat {
    fn default() -> Self {
        Self::new()
    }
}

impl Lucene104HnswScalarQuantizedVectorsFormat {
    /// Creates the format with Lucene's default graph parameters.
    pub fn new() -> Self {
        Self {
            max_conn: DEFAULT_MAX_CONN,
            beam_width: DEFAULT_BEAM_WIDTH,
            num_merge_workers:
                crate::codecs::lucene99::hnsw_vectors_format::DEFAULT_NUM_MERGE_WORKER,
            merge_exec: None,
            tiny_segments_threshold:
                crate::codecs::lucene99::hnsw_vectors_format::HNSW_GRAPH_THRESHOLD,
            flat: Lucene104ScalarQuantizedVectorsFormat::new(),
        }
    }

    /// Creates the format with explicit graph parameters, encoding, merge
    /// workers and merge executor.
    ///
    /// Equivalent to `Lucene104HnswScalarQuantizedVectorsFormat(ScalarEncoding,
    /// int, int, int, ExecutorService)` (`:136-143`) when
    /// `tiny_segments_threshold` is `HNSW_GRAPH_THRESHOLD`, and to the
    /// six-argument constructor (`:155-191`) otherwise; an `ExecutorService`
    /// is an [`Executor`](crate::search::Executor) here.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when `max_conn` or
    /// `beam_width` is out of range, or when `num_merge_workers` is `1` and a
    /// `merge_exec` is given, as Java throws `IllegalArgumentException`.
    pub fn with_merge_exec(
        encoding: ScalarEncoding,
        max_conn: i32,
        beam_width: i32,
        num_merge_workers: i32,
        merge_exec: Option<Arc<dyn crate::search::Executor>>,
        tiny_segments_threshold: i32,
    ) -> Result<Self> {
        let mut format = Self::with_params(max_conn, beam_width, encoding)?;
        format.tiny_segments_threshold = tiny_segments_threshold;
        if num_merge_workers == 1 && merge_exec.is_some() {
            return Err(LuceneError::illegal_argument(
                "No executor service is needed as we'll use single thread to merge".to_string(),
            ));
        }
        format.num_merge_workers = num_merge_workers;
        format.merge_exec =
            merge_exec.map(|executor| Arc::new(crate::search::TaskExecutor::new(executor)));
        Ok(format)
    }

    /// Creates the format with explicit graph parameters and encoding.
    pub fn with_params(max_conn: i32, beam_width: i32, encoding: ScalarEncoding) -> Result<Self> {
        // `Lucene104HnswScalarQuantizedVectorsFormat.java:164-177`.
        if max_conn <= 0 || max_conn > 512 {
            return Err(LuceneError::illegal_argument(format!(
                "maxConn must be positive and less than or equal to 512; maxConn={max_conn}"
            )));
        }
        if beam_width <= 0 || beam_width > 3200 {
            return Err(LuceneError::illegal_argument(format!(
                "beamWidth must be positive and less than or equal to 3200; beamWidth={beam_width}"
            )));
        }
        Ok(Self {
            max_conn,
            beam_width,
            num_merge_workers:
                crate::codecs::lucene99::hnsw_vectors_format::DEFAULT_NUM_MERGE_WORKER,
            merge_exec: None,
            tiny_segments_threshold:
                crate::codecs::lucene99::hnsw_vectors_format::HNSW_GRAPH_THRESHOLD,
            flat: Lucene104ScalarQuantizedVectorsFormat::with_encoding(encoding),
        })
    }

    /// Returns how many connections each graph node keeps.
    pub fn max_conn(&self) -> i32 {
        self.max_conn
    }

    /// Returns the beam width used while building the graph.
    pub fn beam_width(&self) -> i32 {
        self.beam_width
    }

    /// Returns the flat format storing the quantized vectors.
    pub fn flat_format(&self) -> &Lucene104ScalarQuantizedVectorsFormat {
        &self.flat
    }

    /// Returns the largest dimension the format accepts.
    pub fn get_max_dimensions(&self, _field_name: &str) -> i32 {
        MAX_DIMS
    }
}

/// The shallow size of `Lucene104ScalarQuantizedVectorsWriter` on the JVM.
///
/// Equivalent to Lucene's `SHALLOW_RAM_BYTES_USED`. Measured against
/// `lucene-core-10.5.0.jar`: 48.
pub const WRITER_SHALLOW_RAM_BYTES_USED: i64 = 48;

/// The shallow size of the writer's `FieldWriter` on the JVM, the first term of
/// `quantizationOverheadBytesUsed()`.
///
/// Measured against `lucene-core-10.5.0.jar`: 32.
pub const FIELD_WRITER_SHALLOW_SIZE: i64 = 32;

/// One float field this writer quantizes: the raw delegate's writer of the
/// field, which holds its vectors, and the running sums the flush needs.
///
/// Equivalent to `Lucene104ScalarQuantizedVectorsWriter.FieldWriter`
/// (`Lucene104ScalarQuantizedVectorsWriter.java:681-769`), a
/// `FlatFieldVectorsWriter<float[]>` over the field writer the raw delegate's
/// `addField` returned (`Lucene104ScalarQuantizedVectorsWriter.java:133-144`).
struct SqFieldWriter {
    field_info: FieldInfo,
    finished: bool,
    /// Java's `flatFieldVectorsWriter`: the raw delegate's writer of this
    /// field, which the delegate also holds and writes at its own flush.
    flat_field_vectors_writer: SharedFlatFieldVectorsWriter<Vec<f32>>,
    /// Componentwise sum of every vector added, which divided by the count is
    /// the cluster centre. For a cosine field the *normalised* vector is summed.
    ///
    /// Equivalent to Lucene's `float[] dimensionSums`.
    dimension_sums: Vec<f32>,
    /// The magnitude of each vector of a cosine field, kept so that flush can
    /// normalise without recomputing them.
    ///
    /// Equivalent to Lucene's `FloatArrayList magnitudes`.
    magnitudes: FloatArrayList,
}

impl SqFieldWriter {
    /// Equivalent to `FieldWriter(FieldInfo, FlatFieldVectorsWriter<float[]>)`
    /// (`Lucene104ScalarQuantizedVectorsWriter.java:689-693`).
    fn new(
        field_info: &FieldInfo,
        flat_field_vectors_writer: SharedFlatFieldVectorsWriter<Vec<f32>>,
    ) -> Self {
        Self {
            field_info: field_info.clone(),
            finished: false,
            flat_field_vectors_writer,
            dimension_sums: vec![0f32; field_info.vector_dimension.max(0) as usize],
            magnitudes: FloatArrayList::new(),
        }
    }

    /// Locks the raw delegate's writer of this field.
    fn flat(&self) -> MutexGuard<'_, dyn FlatFieldVectorsWriter<Vec<f32>> + 'static> {
        self.flat_field_vectors_writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Reads vector `ord` of `vectors` into `vector`, divided by its magnitude
    /// for a cosine field: what the quantizer consumes.
    ///
    /// Equivalent to `FieldWriter.normalizeVectors()`
    /// (`Lucene104ScalarQuantizedVectorsWriter.java:700-708`) for one vector.
    /// Java normalizes, and `scalarQuantize` then centers, the buffered array
    /// in place, once the raw delegate has written it and nothing reads it
    /// again; here the list is shared, so both work on `vector`, which one
    /// flush reuses for every vector.
    fn read_normalized(
        &self,
        vectors: &dyn VectorList<Vec<f32>>,
        ord: i32,
        vector: &mut Vec<f32>,
    ) -> Result<()> {
        vector.clear();
        vector.extend_from_slice(&vectors.get(ord)?);
        if self.field_info.vector_similarity_function == VectorSimilarityFunction::COSINE {
            if ord < 0 || ord >= self.magnitudes.size() {
                return Err(list_index_out_of_bounds(
                    ord,
                    self.magnitudes.size() as usize,
                ));
            }
            let magnitude = self.magnitudes.get(ord);
            for value in vector.iter_mut() {
                // Java divides; multiplying by the reciprocal is a different
                // float, which would show in the quantized bytes.
                *value /= magnitude;
            }
        }
        Ok(())
    }

    /// The heap this field writer costs beyond the buffered vectors.
    ///
    /// Equivalent to `FieldWriter.quantizationOverheadBytesUsed()`, which
    /// deliberately leaves out the flat field writer: the raw delegate already
    /// accounts for every buffered vector, and adding it here would count it
    /// twice.
    fn quantization_overhead_bytes_used(&self) -> i64 {
        FIELD_WRITER_SHALLOW_SIZE
            + crate::util::Accountable::ram_bytes_used(&self.magnitudes)
            + crate::util::RamUsageEstimator::shallow_size_of_array::<f32>(
                self.dimension_sums.len(),
            )
    }
}

impl KnnFieldVectorsWriter<Vec<f32>> for SqFieldWriter {
    /// Hands the vector to the raw delegate's writer, then folds it into the
    /// running sums.
    ///
    /// Equivalent to `FieldWriter.addValue(int, float[])`
    /// (`Lucene104ScalarQuantizedVectorsWriter.java:729-744`): a cosine field
    /// sums the vector divided by its own magnitude and records that
    /// magnitude, so the flush can normalise; every other similarity sums the
    /// vector as it is. A value the delegate refuses leaves the sums untouched,
    /// as in Java.
    fn add_value(&mut self, doc_id: i32, vector_value: Vec<f32>) -> Result<()> {
        // PERF: the sums read the vector in the list that now holds it, so it
        // is not copied for them.
        let vectors = {
            let mut flat = self
                .flat_field_vectors_writer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            flat.add_value(doc_id, vector_value)?;
            flat.vectors()
        };
        let vector_value = vectors.get(vectors.size() as i32 - 1)?;
        if self.field_info.vector_similarity_function == VectorSimilarityFunction::COSINE {
            let dp = vector_util::dot_product_f32(&vector_value, &vector_value)?;
            let divisor = dp.sqrt();
            self.magnitudes.add(divisor);
            for (i, &v) in vector_value.iter().enumerate() {
                if let Some(slot) = self.dimension_sums.get_mut(i) {
                    *slot += v / divisor;
                }
            }
        } else {
            for (i, &v) in vector_value.iter().enumerate() {
                if let Some(slot) = self.dimension_sums.get_mut(i) {
                    *slot += v;
                }
            }
        }
        Ok(())
    }

    /// Java's `FieldWriter.copyValue` throws `UnsupportedOperationException`;
    /// the vector is already owned here, so there is nothing to copy and the
    /// value is returned unchanged.
    fn copy_value(&self, vector_value: Vec<f32>) -> Vec<f32> {
        vector_value
    }

    /// Equivalent to `FieldWriter.ramBytesUsed()`
    /// (`Lucene104ScalarQuantizedVectorsWriter.java:763-768`): the quantization
    /// overhead plus the raw delegate's writer of the field.
    fn ram_bytes_used(&self) -> i64 {
        self.quantization_overhead_bytes_used() + self.flat().ram_bytes_used()
    }
}

impl FlatFieldVectorsWriter<Vec<f32>> for SqFieldWriter {
    /// The raw delegate's vectors (`FieldWriter.getVectors()`,
    /// `Lucene104ScalarQuantizedVectorsWriter.java:695-698`).
    fn vectors(&self) -> Arc<dyn VectorList<Vec<f32>>> {
        self.flat().vectors()
    }

    /// The raw delegate's documents (`FieldWriter.getDocsWithFieldSet()`,
    /// `Lucene104ScalarQuantizedVectorsWriter.java:710-713`).
    fn docs_with_field_set(&self) -> Arc<DocsWithFieldSet> {
        self.flat().docs_with_field_set()
    }

    /// Equivalent to `FieldWriter.finish()`
    /// (`Lucene104ScalarQuantizedVectorsWriter.java:715-722`), which the
    /// flush calls once the raw delegate has finished its own writer.
    fn finish(&mut self) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        debug_assert!(self.flat().is_finished());
        self.finished = true;
        Ok(())
    }

    /// Equivalent to `FieldWriter.isFinished()`
    /// (`Lucene104ScalarQuantizedVectorsWriter.java:724-727`).
    fn is_finished(&self) -> bool {
        self.finished && self.flat().is_finished()
    }
}

/// Builds the readers and writers that put an HNSW graph over the
/// scalar-quantized vectors.
///
/// Equivalent to `Lucene104HnswScalarQuantizedVectorsFormat extends
/// KnnVectorsFormat`: the graph is Lucene 9.9's, and only the flat format
/// underneath it changes.
impl KnnVectorsFormat for Lucene104HnswScalarQuantizedVectorsFormat {
    fn name(&self) -> &str {
        HNSW_NAME
    }

    /// `toString()`: the format's [`Display`](std::fmt::Display).
    fn to_java_string(&self) -> String {
        self.to_string()
    }

    fn fields_writer(&self, state: &OwnedSegmentWriteState) -> Result<Box<dyn KnnVectorsWriter>> {
        let flat_writer = self.flat.fields_writer_flat(state)?;
        Ok(Box::new(
            crate::codecs::lucene99::hnsw_vectors_format::Lucene99HnswVectorsWriter::with_flat_format(
                state,
                self.max_conn,
                self.beam_width,
                // `Lucene104HnswScalarQuantizedVectorsFormat.java:193-203`.
                self.num_merge_workers,
                self.merge_exec.clone(),
                self.tiny_segments_threshold,
                crate::codecs::lucene99::hnsw_vectors_format::VERSION_CURRENT,
                Box::new(self.flat),
                flat_writer,
            )?,
        ))
    }

    fn fields_reader<'a>(&self, state: &SegmentReadState<'a>) -> Result<Box<dyn KnnVectorsReader>> {
        let context = state
            .context
            .with_hints(&crate::store::random_knn_vector_data_hints());
        let flat_reader = self
            .flat
            .fields_reader_flat(&state.with_context(context.as_ref()))?;
        Ok(Box::new(
            crate::codecs::lucene99::hnsw_vectors_format::Lucene99HnswVectorsReader::new(
                state,
                flat_reader,
            )?,
        ))
    }

    fn get_max_dimensions(&self, field_name: &str) -> i32 {
        Lucene104HnswScalarQuantizedVectorsFormat::get_max_dimensions(self, field_name)
    }
}

/// Writes the quantized vectors of a segment.
///
/// Equivalent to
/// `org.apache.lucene.codecs.lucene104.Lucene104ScalarQuantizedVectorsWriter`.
pub struct Lucene104ScalarQuantizedVectorsWriter {
    encoding: ScalarEncoding,
    meta: Option<Box<dyn IndexOutput>>,
    vector_data: Option<Box<dyn IndexOutput>>,
    /// The writer of the unquantized vectors.
    ///
    /// Equivalent to Lucene's `final FlatVectorsWriter rawVectorDelegate`.
    raw_vector_delegate: Option<Box<dyn FlatVectorsWriter>>,
    /// The `infoStream` of Java's `segmentWriteState`, which `flush` reports
    /// the vector count on (`Lucene104ScalarQuantizedVectorsWriter.java:165-168`).
    info_stream: Arc<dyn crate::util::InfoStream>,
    /// `segmentWriteState.directory`, which a merge stages its query-side
    /// records in.
    directory: Arc<dyn Directory>,
    /// `segmentWriteState.segmentInfo.name`, the prefix of that file.
    segment_name: String,
    /// `segmentWriteState.context`, which that file is written and read with.
    context: Arc<dyn IOContext>,
    /// Java's `List<FieldWriter> fields`: the float fields, each shared with
    /// whoever added it (`Lucene104ScalarQuantizedVectorsWriter.java:133-144`).
    fields: Vec<Arc<Mutex<SqFieldWriter>>>,
    /// `maxDoc` of the segment, when it was already set when this writer was
    /// created; see the identical field on `Lucene99FlatVectorsWriter` for why
    /// it is optional.
    segment_max_doc: Option<i32>,
    finished: bool,
}

impl std::fmt::Debug for Lucene104ScalarQuantizedVectorsWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lucene104ScalarQuantizedVectorsWriter")
            .field("encoding", &self.encoding)
            .field("fields", &self.fields.len())
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl Lucene104ScalarQuantizedVectorsWriter {
    /// Creates the writer of a segment: creates the `.vemq` and `.veq` files
    /// and writes their headers.
    ///
    /// # Errors
    ///
    /// Returns whatever creating the two outputs or writing their headers
    /// raises; both are closed before the error escapes.
    ///
    /// Equivalent to
    /// `Lucene104ScalarQuantizedVectorsWriter(SegmentWriteState, ScalarEncoding, FlatVectorsWriter, Lucene104ScalarQuantizedVectorScorer)`.
    /// `context` and `info_stream` are those of Java's `segmentWriteState`,
    /// which the borrowed `state` cannot lend beyond this call.
    pub fn new(
        state: &SegmentWriteState<'_>,
        context: Arc<dyn IOContext>,
        info_stream: Arc<dyn crate::util::InfoStream>,
        encoding: ScalarEncoding,
        raw_vector_delegate: Box<dyn FlatVectorsWriter>,
    ) -> Result<Self> {
        let meta_file_name = segment_file_name(
            &state.segment_info.name,
            &state.segment_suffix,
            META_EXTENSION,
        );
        let vector_data_file_name = segment_file_name(
            &state.segment_info.name,
            &state.segment_suffix,
            VECTOR_DATA_EXTENSION,
        );
        let mut raw_vector_delegate = raw_vector_delegate;
        let mut meta_opt: Option<Box<dyn IndexOutput>> = None;
        let mut vector_data_opt: Option<Box<dyn IndexOutput>> = None;
        let result = IOUtils::try_block(|| -> Result<()> {
            let meta = meta_opt.insert(
                state
                    .directory
                    .create_output(&meta_file_name, state.context)?,
            );
            let vector_data = vector_data_opt.insert(
                state.directory.create_output(
                    &vector_data_file_name,
                    state
                        .context
                        .union(&crate::store::knn_vector_data_hints())
                        .as_ref(),
                )?,
            );
            crate::codecs::codec_util::write_index_header(
                meta.as_mut(),
                META_CODEC_NAME,
                VERSION_CURRENT,
                &state.segment_info.id(),
                &state.segment_suffix,
            )?;
            crate::codecs::codec_util::write_index_header(
                vector_data.as_mut(),
                VECTOR_DATA_CODEC_NAME,
                VERSION_CURRENT,
                &state.segment_info.id(),
                &state.segment_suffix,
            )?;
            Ok(())
        });
        if let Err(t) = result {
            // `IOUtils.closeWhileHandlingException(this)`
            // (`Lucene104ScalarQuantizedVectorsWriter.java:127-130`), whose
            // `close()` is `IOUtils.close(meta, vectorData, rawVectorDelegate)`.
            IOUtils::close_while_handling_exception([Some(|| {
                IOUtils::close([
                    meta_opt
                        .take()
                        .and_then(|mut o| IOUtils::closeable(move || o.close())),
                    vector_data_opt
                        .take()
                        .and_then(|mut o| IOUtils::closeable(move || o.close())),
                    IOUtils::closeable(|| raw_vector_delegate.close()),
                ])
            })])?;
            return Err(t.rethrow());
        }
        Ok(Self {
            encoding,
            meta: meta_opt,
            vector_data: vector_data_opt,
            raw_vector_delegate: Some(raw_vector_delegate),
            info_stream,
            directory: Arc::clone(&state.directory),
            segment_name: state.segment_info.name.clone(),
            context,
            fields: Vec::new(),
            segment_max_doc: state.segment_info.max_doc().ok(),
            finished: false,
        })
    }

    /// Returns the encoding this writer quantizes with.
    pub fn encoding(&self) -> ScalarEncoding {
        self.encoding
    }

    /// Quantizes one field's buffered vectors and writes both its data and its
    /// metadata entry.
    ///
    /// Equivalent to the private
    /// `Lucene104ScalarQuantizedVectorsWriter.writeField(FieldWriter, float[], int, OptimizedScalarQuantizer)`.
    ///
    /// # Errors
    ///
    /// Returns whatever quantizing or writing raises.
    fn write_field(
        &mut self,
        field_data: &SqFieldWriter,
        cluster_center: &[f32],
        max_doc: i32,
        quantizer: &OptimizedScalarQuantizer,
    ) -> Result<()> {
        self.with_outputs(|writer, meta, vector_data| {
            let vector_data_offset =
                vector_data.align_file_pointer(std::mem::size_of::<f32>() as i32)?;
            writer.write_vectors(field_data, cluster_center, quantizer, vector_data)?;
            let vector_data_length = vector_data.file_pointer() - vector_data_offset;
            // Java: `!fieldData.getVectors().isEmpty() ? dotProduct(c, c) : 0`.
            let centroid_dp = if field_data.vectors().size() == 0 {
                0.0
            } else {
                vector_util::dot_product_f32(cluster_center, cluster_center)?
            };
            let docs_with_field = field_data.docs_with_field_set();
            writer.write_meta(
                &field_data.field_info,
                max_doc,
                vector_data_offset,
                vector_data_length,
                cluster_center,
                centroid_dp,
                docs_with_field.cardinality(),
                &docs_with_field,
                meta,
                vector_data,
            )
        })
    }

    /// Lends both outputs to `write`, together with a shared view of this
    /// writer, and takes them back afterwards.
    ///
    /// Java's `writeVectors`, `writeSortedVectors`, `writeSortingField` and
    /// `writeMeta` are instance methods that read the `meta` and `vectorData`
    /// fields while the instance is shared. A Rust method that borrows `self`
    /// cannot also be handed a mutable borrow of a field of `self`, so the two
    /// outputs are moved out for the duration of the call; this is what lets
    /// the write path call those methods exactly where Java does.
    ///
    /// # Errors
    ///
    /// Returns whatever `write` returns.
    fn with_outputs<R>(
        &mut self,
        write: impl FnOnce(&Self, &mut dyn IndexOutput, &mut dyn IndexOutput) -> Result<R>,
    ) -> Result<R> {
        match (self.meta.take(), self.vector_data.take()) {
            (Some(mut meta), Some(mut vector_data)) => {
                // They return to the writer after a panic too: Java's fields
                // keep them for `close()`
                // (`Lucene104ScalarQuantizedVectorsWriter.java:566-570`).
                let result =
                    IOUtils::try_block(|| write(self, meta.as_mut(), vector_data.as_mut()));
                self.meta = Some(meta);
                self.vector_data = Some(vector_data);
                result.map_err(|t| t.rethrow())
            }
            // The outputs are only taken for the duration of `write`, which
            // cannot re-enter this method.
            _ => unreachable!("INVARIANT: the writer holds its outputs for its whole life"),
        }
    }

    /// Returns the raw-vector delegate, or fails when there is none.
    fn delegate(&mut self) -> Result<&mut (dyn FlatVectorsWriter + 'static)> {
        Ok(self
            .raw_vector_delegate
            .as_deref_mut()
            .expect("INVARIANT: the constructor always installs the raw vector delegate"))
    }

    /// Writes one field's quantized vectors into the data file.
    ///
    /// Equivalent to `Lucene104ScalarQuantizedVectorsWriter.writeVectors`. Each
    /// entry is the packed components, then the lower and upper interval, the
    /// additional correction, and the component sum.
    fn write_vectors(
        &self,
        field_data: &SqFieldWriter,
        cluster_center: &[f32],
        quantizer: &OptimizedScalarQuantizer,
        vector_data: &mut dyn crate::store::IndexOutput,
    ) -> Result<()> {
        let encoding = self.encoding;
        let bits = encoding.get_bits();
        let dimension = cluster_center.len() as i32;
        let mut scratch = vec![0u8; encoding.get_discrete_dimensions(dimension).max(0) as usize];
        let mut packed = index_record_buffer(encoding, scratch.len());
        let vectors = field_data.vectors();
        let mut vector = Vec::with_capacity(dimension.max(0) as usize);
        for ord in 0..vectors.size() {
            field_data.read_normalized(&*vectors, ord as i32, &mut vector)?;
            let corrections =
                quantizer.scalar_quantize(&mut vector, &mut scratch, bits, cluster_center)?;
            let written = pack_index_record(encoding, &scratch, &mut packed)?;
            vector_data.write_bytes(written, 0, written.len())?;
            write_corrections(vector_data, &corrections)?;
        }
        Ok(())
    }

    /// Writes one field's quantized vectors into the data file in the order
    /// `ord_map` gives, which is the order an index sort put their documents
    /// in: `ord_map[n]` is the old ordinal of the vector that becomes ordinal
    /// `n`.
    ///
    /// # Errors
    ///
    /// Raises `IndexOutOfBoundsException` when an entry of `ord_map` is out of
    /// range, and whatever quantizing or writing raises.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene104.Lucene104ScalarQuantizedVectorsWriter#writeSortedVectors`.
    fn write_sorted_vectors(
        &self,
        field_data: &SqFieldWriter,
        cluster_center: &[f32],
        ord_map: &[i32],
        scalar_quantizer: &OptimizedScalarQuantizer,
        vector_data: &mut dyn IndexOutput,
    ) -> Result<()> {
        let encoding = self.encoding;
        let bits = encoding.get_bits();
        let dimension = cluster_center.len() as i32;
        let mut scratch = vec![0u8; encoding.get_discrete_dimensions(dimension).max(0) as usize];
        let mut packed = index_record_buffer(encoding, scratch.len());
        let vectors = field_data.vectors();
        let mut vector = Vec::with_capacity(dimension.max(0) as usize);
        for &ordinal in ord_map {
            field_data.read_normalized(&*vectors, ordinal, &mut vector)?;
            let corrections = scalar_quantizer.scalar_quantize(
                &mut vector,
                &mut scratch,
                bits,
                cluster_center,
            )?;
            let written = pack_index_record(encoding, &scratch, &mut packed)?;
            vector_data.write_bytes(written, 0, written.len())?;
            write_corrections(vector_data, &corrections)?;
        }
        Ok(())
    }

    /// Writes one field of a sorted segment: the vectors in the new ordinal
    /// order, then the field's metadata entry under the new document numbering.
    ///
    /// # Errors
    ///
    /// Returns whatever mapping the ordinals, quantizing, or writing raises.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene104.Lucene104ScalarQuantizedVectorsWriter#writeSortingField`.
    #[allow(clippy::too_many_arguments)]
    fn write_sorting_field(
        &self,
        field_data: &SqFieldWriter,
        max_doc: i32,
        sort_map: &SorterDocMap,
        cluster_center: &[f32],
        scalar_quantizer: &OptimizedScalarQuantizer,
        meta: &mut dyn IndexOutput,
        vector_data: &mut dyn IndexOutput,
    ) -> Result<()> {
        let old_docs = docs_with_field_to_docs(&field_data.docs_with_field_set())?;
        let (_old_to_new, new_to_old) =
            crate::codecs::knn_vectors::map_old_ord_to_new_ord(&old_docs, sort_map)?;
        let new_docs_with_field = new_docs_with_field(&old_docs, sort_map)?;

        let vector_data_offset =
            vector_data.align_file_pointer(std::mem::size_of::<f32>() as i32)?;
        self.write_sorted_vectors(
            field_data,
            cluster_center,
            &new_to_old,
            scalar_quantizer,
            vector_data,
        )?;
        let vector_data_length = vector_data.file_pointer() - vector_data_offset;
        let centroid_dp = vector_util::dot_product_f32(cluster_center, cluster_center)?;
        self.write_meta(
            &field_data.field_info,
            max_doc,
            vector_data_offset,
            vector_data_length,
            cluster_center,
            centroid_dp,
            new_docs_with_field.cardinality(),
            &new_docs_with_field,
            meta,
            vector_data,
        )
    }

    /// Writes one field's entry into the metadata file.
    ///
    /// Equivalent to `Lucene104ScalarQuantizedVectorsWriter.writeMeta`.
    #[allow(clippy::too_many_arguments)]
    pub fn write_meta(
        &self,
        field: &crate::index::FieldInfo,
        max_doc: i32,
        vector_data_offset: i64,
        vector_data_length: i64,
        cluster_center: &[f32],
        centroid_dp: f32,
        count: i32,
        docs_with_field: &crate::codecs::hnsw::flat_vectors::DocsWithFieldSet,
        meta: &mut dyn crate::store::IndexOutput,
        vector_data: &mut dyn crate::store::IndexOutput,
    ) -> Result<()> {
        meta.write_int(field.number)?;
        meta.write_int(match field.vector_encoding {
            VectorEncoding::BYTE => 0,
            VectorEncoding::FLOAT32 => 1,
        })?;
        meta.write_int(match field.vector_similarity_function {
            VectorSimilarityFunction::EUCLIDEAN => 0,
            VectorSimilarityFunction::DOT_PRODUCT => 1,
            VectorSimilarityFunction::COSINE => 2,
            VectorSimilarityFunction::MAXIMUM_INNER_PRODUCT => 3,
        })?;
        meta.write_v_int(field.vector_dimension)?;
        meta.write_v_long(vector_data_offset)?;
        meta.write_v_long(vector_data_length)?;
        meta.write_v_int(count)?;
        if count > 0 {
            meta.write_v_int(self.encoding.get_wire_number())?;
            // The centroid is written as little-endian floats.
            for &c in cluster_center {
                meta.write_int(c.to_bits() as i32)?;
            }
            meta.write_int(java_float_hash_code(centroid_dp))?;
        }
        OrdToDocDISIReaderConfiguration::write_stored_meta(
            DIRECT_MONOTONIC_BLOCK_SHIFT,
            meta,
            vector_data,
            count,
            max_doc,
            docs_with_field,
        )
    }

    /// Writes the quantized vectors `quantized_byte_vector_values` yields into
    /// `output`, one entry per document that has a vector, and returns those
    /// documents.
    ///
    /// This is the merge path, fed by [`QuantizedFloatVectorValues`], which
    /// quantizes each vector as it is asked for.
    ///
    /// # Errors
    ///
    /// Returns whatever reading the values or writing the output raises.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene104.Lucene104ScalarQuantizedVectorsWriter#writeVectorData`.
    pub fn write_vector_data(
        output: &mut dyn IndexOutput,
        quantized_byte_vector_values: &mut dyn QuantizedByteVectorValues,
    ) -> Result<DocsWithFieldSet> {
        let mut docs_with_field = DocsWithFieldSet::new();
        let mut iterator = quantized_byte_vector_values.iterator()?;
        loop {
            let doc_v = iterator.next_doc()?;
            if doc_v == NO_MORE_DOCS {
                break;
            }
            let index = iterator.index();
            // write vector
            let binary_value = quantized_byte_vector_values.vector_value(index)?;
            output.write_bytes(binary_value, 0, binary_value.len())?;
            let corrections = quantized_byte_vector_values.get_corrective_terms(index)?;
            write_corrections(output, &corrections)?;
            docs_with_field.add(doc_v)?;
        }
        Ok(docs_with_field)
    }

    /// Returns the centroid a reader already computed for `field_name`, or
    /// `None` when the reader is not a quantized one.
    ///
    /// Equivalent to
    /// `Lucene104ScalarQuantizedVectorsWriter.getCentroid(KnnVectorsReader, String)`
    /// (`Lucene104ScalarQuantizedVectorsWriter.java:572-580`): when the reader
    /// is a `PerFieldKnnVectorsFormat.FieldsReader` it is replaced by the
    /// reader of the field — `None` when that reader does not know the field,
    /// as Java's `getFieldReader` answers `null` — and when the result is a
    /// [`Lucene104ScalarQuantizedVectorsReader`] its stored centroid is
    /// returned through
    /// [`Lucene104ScalarQuantizedVectorsReader::get_centroid`]. Both
    /// `instanceof` tests are asked through [`KnnVectorsReader::as_any`]; any
    /// other reader yields `None`, and
    /// [`merge_and_recalculate_centroids`](Self::merge_and_recalculate_centroids)
    /// then recomputes the centroid, as in Java. Java returns the reader's own
    /// array; the slice returned here borrows it the same way.
    pub fn get_centroid<'a>(
        vectors_reader: &'a dyn KnnVectorsReader,
        field_name: &str,
    ) -> Option<&'a [f32]> {
        let mut vectors_reader = Some(vectors_reader);
        // `vectorsReader instanceof PerFieldKnnVectorsFormat.FieldsReader candidateReader`
        if let Some(candidate_reader) = vectors_reader
            .and_then(|reader| reader.as_any())
            .and_then(|any| any.downcast_ref::<crate::codecs::per_field::KnnFieldsReader>())
        {
            vectors_reader = candidate_reader.get_field_reader(field_name);
        }
        // `vectorsReader instanceof Lucene104ScalarQuantizedVectorsReader reader`
        if let Some(reader) = vectors_reader
            .and_then(|reader| reader.as_any())
            .and_then(|any| any.downcast_ref::<Lucene104ScalarQuantizedVectorsReader>())
        {
            return reader.get_centroid(field_name);
        }
        None
    }

    /// Combines the centroids of the segments being merged into
    /// `merged_centroid`, recomputing it from the vectors when a segment has no
    /// centroid of its own or has deletions, and returns how many vectors it
    /// covers.
    ///
    /// # Errors
    ///
    /// Returns whatever reading a segment's vectors raises, and
    /// [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when the field's vectors are all zero
    /// and the similarity is cosine.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene104.Lucene104ScalarQuantizedVectorsWriter#mergeAndRecalculateCentroids`.
    pub fn merge_and_recalculate_centroids(
        merge_state: &MergeState,
        field_info: &FieldInfo,
        merged_centroid: &mut [f32],
    ) -> Result<i32> {
        let mut recalculate = false;
        let mut total_vector_count = 0i32;
        for (i, reader_opt) in merge_state.knn_vectors_readers.iter().enumerate() {
            // `Lucene104ScalarQuantizedVectorsWriter.java:588-590`: a segment
            // with no reader, or whose reader has no vectors for the field —
            // the per-field reader of a segment without it — is skipped.
            let Some(knn_vectors_reader) = reader_opt else {
                continue;
            };
            let Some(vector_values) =
                knn_vectors_reader.get_float_vector_values(&field_info.name)?
            else {
                continue;
            };
            let centroid = Self::get_centroid(knn_vectors_reader.as_ref(), &field_info.name);
            let vector_count = vector_values.size();
            if vector_count == 0 {
                continue;
            }
            total_vector_count += vector_count;
            // If there aren't centroids, or previously clustered with more than
            // one cluster or if there are deleted docs, we must recalculate the
            // centroid.
            if centroid.is_none() || merge_state.live_docs.get(i).is_some_and(Option::is_some) {
                recalculate = true;
                break;
            }
            let centroid = centroid.expect("INVARIANT: the None case broke out of the loop above");
            for (j, &c) in centroid.iter().enumerate() {
                merged_centroid[j] += c * vector_count as f32;
            }
        }
        if total_vector_count == 0 {
            Ok(0)
        } else if recalculate {
            Self::calculate_centroid(merge_state, field_info, merged_centroid)
        } else {
            for slot in merged_centroid.iter_mut() {
                *slot /= total_vector_count as f32;
            }
            if field_info.vector_similarity_function == VectorSimilarityFunction::COSINE {
                vector_util::l2normalize(merged_centroid, true)?;
            }
            Ok(total_vector_count)
        }
    }

    /// Computes the centroid of every vector of `field_info` that a live
    /// document carries across the segments being merged, and returns how many
    /// vectors went into it.
    ///
    /// # Errors
    ///
    /// Returns whatever reading a segment's vectors raises, and
    /// [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when the vectors sum to zero and the
    /// similarity is cosine.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene104.Lucene104ScalarQuantizedVectorsWriter#calculateCentroid`.
    pub fn calculate_centroid(
        merge_state: &MergeState,
        field_info: &FieldInfo,
        centroid: &mut [f32],
    ) -> Result<i32> {
        debug_assert_eq!(field_info.vector_encoding, VectorEncoding::FLOAT32);
        // clear out the centroid
        centroid.fill(0.0);
        let mut count = 0i32;
        for (i, reader_opt) in merge_state.knn_vectors_readers.iter().enumerate() {
            let Some(knn_vectors_reader) = reader_opt else {
                continue;
            };
            // `Lucene104ScalarQuantizedVectorsWriter.java:633-636`.
            let Some(vector_values) =
                knn_vectors_reader.get_float_vector_values(&field_info.name)?
            else {
                continue;
            };
            let live_docs = merge_state.live_docs.get(i).and_then(Option::as_ref);
            let mut iterator = vector_values.iterator()?;
            loop {
                let doc = iterator.next_doc()?;
                if doc == NO_MORE_DOCS {
                    break;
                }
                // the merged segment holds only the live documents
                if live_docs.is_some_and(|live_docs| !live_docs.get(doc as usize)) {
                    continue;
                }
                count += 1;
                let vector = vector_values.vector_value(iterator.index())?;
                for (j, &v) in vector.iter().enumerate() {
                    centroid[j] += v;
                }
            }
        }
        if count == 0 {
            return Ok(count);
        }
        for slot in centroid.iter_mut() {
            *slot /= count as f32;
        }
        if field_info.vector_similarity_function == VectorSimilarityFunction::COSINE {
            vector_util::l2normalize(centroid, true)?;
        }
        Ok(count)
    }
}

/// Returns the document ids a field carries, in ordinal order.
///
/// Equivalent to iterating the `DocsWithFieldSet` Java hands to
/// `KnnVectorsWriter.mapOldOrdToNewOrd`.
impl KnnVectorsWriter for Lucene104ScalarQuantizedVectorsWriter {
    /// The writer [`FlatVectorsWriter::add_field`] returns, as Java's
    /// covariant override hands out the same object.
    fn add_field(&mut self, field_info: &FieldInfo) -> Result<FieldVectorWriter> {
        FlatVectorsWriter::add_field(self, field_info).map(FieldVectorWriter::from)
    }

    /// Writes every buffered field: the raw vectors through the delegate, then
    /// the quantized form and its metadata.
    ///
    /// Equivalent to `Lucene104ScalarQuantizedVectorsWriter.flush(int, Sorter.DocMap)`
    /// (`Lucene104ScalarQuantizedVectorsWriter.java:146-178`): the raw delegate
    /// writes every field it holds — the float fields' vectors as they were
    /// added, and the byte fields — then each float field's vectors are
    /// normalised for a cosine field, the cluster centre is the mean of the
    /// running sums, l2-normalised for cosine, and the quantized vectors and
    /// their metadata are written.
    fn flush(&mut self, max_doc: i32, sort_map: Option<&SorterDocMap>) -> Result<()> {
        self.delegate()?.flush(max_doc, sort_map)?;
        for index in 0..self.fields.len() {
            let field = Arc::clone(&self.fields[index]);
            let mut field = field
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let similarity_function = field.field_info.vector_similarity_function;
            // The raw vectors are written; `read_normalized` normalizes each
            // one as it is quantized.
            let vector_count = field.vectors().size();
            let mut cluster_center = vec![0f32; field.dimension_sums.len()];
            if vector_count > 0 {
                for (i, sum) in field.dimension_sums.iter().enumerate() {
                    cluster_center[i] = sum / vector_count as f32;
                }
                if similarity_function == VectorSimilarityFunction::COSINE {
                    vector_util::l2normalize(&mut cluster_center, true)?;
                }
            }
            // `Lucene104ScalarQuantizedVectorsWriter.java:165-168`.
            if self.info_stream.is_enabled(QUANTIZED_VECTOR_COMPONENT) {
                self.info_stream.message(
                    QUANTIZED_VECTOR_COMPONENT,
                    &format!("Vectors' count:{vector_count}"),
                );
            }
            let quantizer = OptimizedScalarQuantizer::new(similarity_function);
            match sort_map {
                None => self.write_field(&field, &cluster_center, max_doc, &quantizer)?,
                Some(sort_map) => self.with_outputs(|writer, meta, vector_data| {
                    writer.write_sorting_field(
                        &field,
                        max_doc,
                        sort_map,
                        &cluster_center,
                        &quantizer,
                        meta,
                        vector_data,
                    )
                })?,
            }
            field.finish()?;
        }
        Ok(())
    }

    /// Writes the end-of-fields marker and both footers, and finishes the
    /// delegate.
    ///
    /// Equivalent to `Lucene104ScalarQuantizedVectorsWriter.finish()`.
    fn finish(&mut self) -> Result<()> {
        if self.finished {
            return Err(LuceneError::illegal_state("already finished".to_string()));
        }
        self.finished = true;
        if self.raw_vector_delegate.is_some() {
            self.delegate()?.finish()?;
        }
        if let Some(meta) = self.meta.as_mut() {
            meta.write_int(-1)?;
            crate::codecs::codec_util::write_footer(meta.as_mut())?;
        }
        if let Some(vector_data) = self.vector_data.as_mut() {
            crate::codecs::codec_util::write_footer(vector_data.as_mut())?;
        }
        Ok(())
    }

    fn merge_one_field<'m>(
        &mut self,
        field_info: &FieldInfo,
        merge_state: &'m MergeState,
    ) -> Result<Option<Box<dyn crate::codecs::knn_vectors::IORunnable + 'm>>> {
        self.merge_one_flat_vector_field(field_info, merge_state)?;
        Ok(None)
    }

    /// Closes both outputs and the delegate.
    ///
    /// Equivalent to `IOUtils.close(meta, vectorData, rawVectorDelegate)`:
    /// everything is closed even when one of them fails, and the first failure
    /// is the one reported.
    fn close(&mut self) -> Result<()> {
        IOUtils::close([
            self.meta
                .as_mut()
                .and_then(|out| IOUtils::closeable(move || out.close())),
            self.vector_data
                .as_mut()
                .and_then(|out| IOUtils::closeable(move || out.close())),
            self.raw_vector_delegate
                .as_mut()
                .and_then(|writer| IOUtils::closeable(move || writer.close())),
        ])
        // Query-side records are deliberately not released here: this writer is
        // closed before the caller can open the reader a merge scorer needs, so
        // every handle it handed out is pending.
    }

    /// Accounts for the delegate and this writer's quantization overhead.
    ///
    /// Equivalent to `Lucene104ScalarQuantizedVectorsWriter.ramBytesUsed()`.
    /// The buffered vectors are charged once, by the delegate; each field adds
    /// only its magnitudes and dimension sums on top.
    fn ram_bytes_used(&self) -> i64 {
        let mut total = WRITER_SHALLOW_RAM_BYTES_USED;
        if let Some(delegate) = self.raw_vector_delegate.as_ref() {
            total += delegate.ram_bytes_used();
        }
        for field in &self.fields {
            total += field
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .quantization_overhead_bytes_used();
        }
        total
    }
}

impl FlatVectorsWriter for Lucene104ScalarQuantizedVectorsWriter {
    /// Has the raw delegate add the field, and wraps a float field's writer in
    /// the quantizing one, which this writer keeps for its flush.
    ///
    /// Equivalent to `Lucene104ScalarQuantizedVectorsWriter.addField(FieldInfo)`
    /// (`Lucene104ScalarQuantizedVectorsWriter.java:133-144`): a byte field
    /// gets the delegate's writer as it is, because this format never
    /// quantizes bytes.
    ///
    /// # Errors
    ///
    /// Whatever the delegate's `add_field` raises, and Java's
    /// `ClassCastException` when the delegate answers a float field with a
    /// writer of byte vectors.
    fn add_field(&mut self, field_info: &FieldInfo) -> Result<FlatFieldVectorWriter> {
        let raw_vector_delegate = FlatVectorsWriter::add_field(self.delegate()?, field_info)?;
        if field_info.vector_encoding != VectorEncoding::FLOAT32 {
            return Ok(raw_vector_delegate);
        }
        // `(FlatFieldVectorsWriter<float[]>) rawVectorDelegate`
        let FlatFieldVectorWriter::Float(raw_vector_delegate) = raw_vector_delegate else {
            // The generic cast is unchecked; the `ClassCastException` comes
            // where a buffered `byte[]` is read as a `float[]`.
            return Err(LuceneError::unchecked(
                "java.lang.ClassCastException",
                "class [B cannot be cast to class [F ([B and [F are in module java.base of \
                 loader 'bootstrap')",
            ));
        };
        let field_writer = Arc::new(Mutex::new(SqFieldWriter::new(
            field_info,
            raw_vector_delegate,
        )));
        self.fields.push(Arc::clone(&field_writer));
        Ok(FlatFieldVectorWriter::Float(field_writer))
    }

    fn get_flat_vector_scorer(&self) -> &dyn FlatVectorsScorer {
        &*QUANTIZED_WRITER_SCORER
    }

    /// Merges one field without preparing merge scorer data.
    ///
    /// Equivalent to
    /// `Lucene104ScalarQuantizedVectorsWriter.mergeOneFlatVectorField(FieldInfo, MergeState)`,
    /// which passes the predicate `vectorCount -> false`.
    fn merge_one_flat_vector_field(
        &mut self,
        field_info: &FieldInfo,
        merge_state: &MergeState,
    ) -> Result<()> {
        self.merge_one_flat_vector_field_impl(field_info, merge_state, &|_| false)
            .map(|_| ())
    }

    /// Merges one field and, for an asymmetric encoding, prepares the
    /// query-side records its graph needs in the same pass over the merged
    /// vectors.
    ///
    /// HNSW merges call this method rather than
    /// [`merge_one_flat_vector_field`](FlatVectorsWriter::merge_one_flat_vector_field).
    ///
    /// Equivalent to
    /// `Lucene104ScalarQuantizedVectorsWriter.mergeOneFlatVectorFieldForMergeScorer`.
    fn merge_one_flat_vector_field_for_merge_scorer(
        &mut self,
        field_info: &FieldInfo,
        merge_state: &MergeState,
        needs_merge_scorer: &dyn Fn(i32) -> bool,
    ) -> Result<Option<Box<dyn MergeScorerData>>> {
        self.merge_one_flat_vector_field_impl(field_info, merge_state, needs_merge_scorer)
    }
}

impl Lucene104ScalarQuantizedVectorsWriter {
    /// Merges one field: the delegate writes the raw vectors, then the merged
    /// centroid is computed and every merged vector is quantized against it.
    ///
    /// Equivalent to the private
    /// `Lucene104ScalarQuantizedVectorsWriter.mergeOneFlatVectorField(FieldInfo, MergeState, IntPredicate)`:
    /// the merged view [`merged_float_vector_values`] builds is wrapped in
    /// [`QuantizedFloatVectorValues`] and streamed through
    /// [`write_vector_data`](Self::write_vector_data), one vector quantized at
    /// a time; or, when `needs_merge_scorer` accepts the number of live vectors
    /// and the encoding has query-side records, through
    /// [`write_vector_and_query_data`](Self::write_vector_and_query_data).
    fn merge_one_flat_vector_field_impl(
        &mut self,
        field_info: &FieldInfo,
        merge_state: &MergeState,
        needs_merge_scorer: &dyn Fn(i32) -> bool,
    ) -> Result<Option<Box<dyn MergeScorerData>>> {
        // Don't need access to the random vectors, we can just use the merged
        self.delegate()?
            .merge_one_flat_vector_field(field_info, merge_state)?;
        if field_info.vector_encoding != VectorEncoding::FLOAT32 {
            return Ok(None);
        }
        let mut merged_centroid = vec![0f32; field_info.vector_dimension.max(0) as usize];
        let vector_count =
            Self::merge_and_recalculate_centroids(merge_state, field_info, &mut merged_centroid)?;
        // Java reports on the write state's info stream, which `SegmentMerger`
        // builds from the merge state's.
        if merge_state
            .info_stream
            .is_enabled(QUANTIZED_VECTOR_COMPONENT)
        {
            merge_state.info_stream.message(
                QUANTIZED_VECTOR_COMPONENT,
                &format!("Vectors' count:{vector_count}"),
            );
        }
        // Only asymmetric encodings have query-side records.
        let prepare_query_data = self.encoding.is_asymmetric() && needs_merge_scorer(vector_count);
        self.with_outputs(|writer, meta, vector_data| {
            let vector_data_offset =
                vector_data.align_file_pointer(std::mem::size_of::<f32>() as i32)?;
            let (docs_with_field, mut merge_scorer_data) = if prepare_query_data {
                let (docs, data) = writer.write_vector_and_query_data(
                    field_info,
                    merge_state,
                    &merged_centroid,
                    vector_data,
                )?;
                (docs, Some(data))
            } else {
                let mut quantized_vector_values = QuantizedFloatVectorValues::new(
                    merged_float_vector_values(field_info, merge_state)?,
                    OptimizedScalarQuantizer::new(field_info.vector_similarity_function),
                    writer.encoding,
                    merged_centroid.clone(),
                )?;
                let docs = Self::write_vector_data(vector_data, &mut quantized_vector_values)?;
                (docs, None)
            };
            let write_meta = |_: &mut Option<PreparedQueryData>| -> Result<()> {
                let vector_data_length = vector_data.file_pointer() - vector_data_offset;
                let centroid_dp = if docs_with_field.cardinality() > 0 {
                    vector_util::dot_product_f32(&merged_centroid, &merged_centroid)?
                } else {
                    0.0
                };
                let max_doc = writer.segment_max_doc.ok_or_else(|| {
                    LuceneError::illegal_state("maxDoc isn't set yet".to_string())
                })?;
                writer.write_meta(
                    field_info,
                    max_doc,
                    vector_data_offset,
                    vector_data_length,
                    &merged_centroid,
                    centroid_dp,
                    docs_with_field.cardinality(),
                    &docs_with_field,
                    meta,
                    vector_data,
                )
            };
            // The handle was never returned, so nobody else can release its
            // records.
            IOUtils::try_catch(&mut merge_scorer_data, write_meta, |data| {
                data.as_mut().map_or(Ok(()), MergeScorerData::close)
            })?;
            Ok(merge_scorer_data.map(|data| Box::new(data) as Box<dyn MergeScorerData>))
        })
    }

    /// Writes merged index-side and query-side records in one pass. Index-side
    /// records go to the quantized vector data file, while query-side records
    /// go to a temporary file owned by the returned handle. Also returns the
    /// documents that were written.
    ///
    /// [`OptimizedScalarQuantizer::multi_scalar_quantize`] centres each vector
    /// once and quantizes it at both bit widths.
    ///
    /// Equivalent to `Lucene104ScalarQuantizedVectorsWriter.writeVectorAndQueryData`.
    fn write_vector_and_query_data(
        &self,
        field_info: &FieldInfo,
        merge_state: &MergeState,
        centroid: &[f32],
        vector_data: &mut dyn IndexOutput,
    ) -> Result<(DocsWithFieldSet, PreparedQueryData)> {
        let encoding = self.encoding;
        debug_assert!(encoding.is_asymmetric());
        let quantizer = OptimizedScalarQuantizer::new(field_info.vector_similarity_function);
        let vector_values = merged_float_vector_values(field_info, merge_state)?;
        let dimension = vector_values.try_dimension()?;
        let discretized_dims = encoding.get_discrete_dimensions(dimension);
        let mut index_quantized = vec![0u8; discretized_dims.max(0) as usize];
        let mut query_quantized = vec![0u8; discretized_dims.max(0) as usize];
        let mut index_packed = index_record_buffer(encoding, index_quantized.len());
        let mut query_packed =
            vec![0u8; encoding.get_query_packed_length(discretized_dims).max(0) as usize];
        let bits = [encoding.get_bits(), encoding.get_query_bits()];
        let mut docs_with_field = DocsWithFieldSet::new();
        // The quantized query vectors staged for the merge scorer. A graph
        // build reads them by ordinal as it walks, so they are read at random.
        let query_data_context: Arc<dyn IOContext> = Arc::from(
            self.context
                .with_hints(&crate::store::random_knn_vector_data_hints()),
        );
        let query_data = self.directory.create_temp_output(
            &self.segment_name,
            "queries",
            query_data_context.as_ref(),
        )?;
        let query_data_name = query_data.name().to_string();
        // Java reads into the values' own array, reused across calls.
        let mut vector = vec![0f32; dimension.max(0) as usize];
        let write = |query_data: &mut dyn IndexOutput| -> Result<()> {
            let mut iterator = vector_values.iterator()?;
            loop {
                let doc_v = iterator.next_doc()?;
                if doc_v == NO_MORE_DOCS {
                    break;
                }
                vector_values.vector_value_into(iterator.index(), &mut vector)?;
                let corrections = quantizer.multi_scalar_quantize(
                    &mut vector,
                    &mut [&mut index_quantized, &mut query_quantized],
                    &bits,
                    centroid,
                )?;
                // the index side, packed as QuantizedFloatVectorValues packs it
                let record = pack_index_record(encoding, &index_quantized, &mut index_packed)?;
                vector_data.write_bytes(record, 0, record.len())?;
                write_corrections(vector_data, &corrections[0])?;
                write_query_record(
                    query_data,
                    &query_quantized,
                    &mut query_packed,
                    &corrections[1],
                )?;
                docs_with_field.add(doc_v)?;
            }
            crate::codecs::codec_util::write_footer(query_data)
        };
        write_query_data(self.directory.as_ref(), query_data, &query_data_name, write)?;
        Ok((
            docs_with_field,
            PreparedQueryData {
                directory: Arc::clone(&self.directory),
                context: query_data_context,
                field_info: field_info.clone(),
                file_name: query_data_name,
                spent: false,
            },
        ))
    }
}

/// The merged float vectors of the field, as the quantizer sees them:
/// normalized for cosine.
///
/// Equivalent to `Lucene104ScalarQuantizedVectorsWriter.mergedFloatVectorValues`:
/// the view [`MergedVectorValues::merge_float_vector_values`] builds — every
/// surviving document, in merged order, under its merged document id — wrapped
/// in [`NormalizedFloatVectorValues`] for cosine.
fn merged_float_vector_values(
    field_info: &FieldInfo,
    merge_state: &MergeState,
) -> Result<Box<dyn FloatVectorValues>> {
    let vector_values = MergedVectorValues::merge_float_vector_values(field_info, merge_state)?;
    if field_info.vector_similarity_function == VectorSimilarityFunction::COSINE {
        return Ok(Box::new(NormalizedFloatVectorValues::new(vector_values)?));
    }
    Ok(vector_values)
}

/// Owns one field's temporary query-side records until its graph scorer takes
/// them over.
///
/// Equivalent to `Lucene104ScalarQuantizedVectorsWriter.PreparedQueryData`.
struct PreparedQueryData {
    directory: Arc<dyn Directory>,
    context: Arc<dyn IOContext>,
    field_info: FieldInfo,
    file_name: String,
    spent: bool,
}

impl PreparedQueryData {
    fn delete_file(&self) {
        IOUtils::delete_files_ignoring_exceptions_in(self.directory.as_ref(), [&self.file_name]);
    }
}

impl MergeScorerData for PreparedQueryData {
    fn scorer_supplier(
        &mut self,
        merged_reader: &dyn FlatVectorsReader,
    ) -> Result<Option<Box<dyn CloseableRandomVectorScorerSupplier>>> {
        if self.spent {
            return Err(LuceneError::illegal_state(format!(
                "already consumed or closed: {}",
                self.file_name
            )));
        }
        self.spent = true;
        // `mergedReader instanceof Lucene104ScalarQuantizedVectorsReader`
        let quantized_reader = merged_reader
            .as_any()
            .and_then(|any| any.downcast_ref::<Lucene104ScalarQuantizedVectorsReader>());
        let index_vectors = IOUtils::try_catch(
            self,
            |data| match quantized_reader {
                Some(reader) => reader.get_quantized_vector_values(&data.field_info.name),
                None => Ok(None),
            },
            |data| {
                data.delete_file();
                Ok(())
            },
        )?;
        let Some(index_vectors) = index_vectors else {
            // not this format's reader
            self.delete_file();
            return Ok(None);
        };
        // `mergeScorerSupplier` takes ownership of the file.
        Lucene104ScalarQuantizedVectorsReader::merge_scorer_supplier(
            &self.field_info,
            index_vectors,
            Arc::clone(&self.directory),
            self.context.as_ref(),
            self.file_name.clone(),
        )
        .map(Some)
    }

    fn close(&mut self) -> Result<()> {
        if !self.spent {
            self.spent = true;
            self.delete_file();
        }
        Ok(())
    }
}

/// Quantizes the vectors of the wrapped values against a centroid, one
/// ordinal at a time, as they are read.
///
/// Equivalent to `Lucene104ScalarQuantizedVectorsWriter.QuantizedFloatVectorValues`
/// (`Lucene104ScalarQuantizedVectorsWriter.java:771-879`). The quantized and
/// packed forms and the corrective terms are those of the last ordinal asked
/// for; [`get_corrective_terms`](QuantizedByteVectorValues::get_corrective_terms)
/// answers only for that ordinal. Java's `getQuantizer()` throws
/// `UnsupportedOperationException`; the port's getter keeps its default, which
/// answers that there is none.
pub struct QuantizedFloatVectorValues {
    corrections: Option<QuantizationResult>,
    quantized: Vec<u8>,
    /// The packed form, for the encodings that pack; for the others Java makes
    /// `packed` the same array as `quantized`, which `vector_value` reproduces
    /// by answering `quantized`.
    packed: Vec<u8>,
    centroid: Vec<f32>,
    centroid_dp: f32,
    values: Box<dyn FloatVectorValues>,
    quantizer: OptimizedScalarQuantizer,
    encoding: ScalarEncoding,
    last_ord: i32,
}

impl QuantizedFloatVectorValues {
    /// Wraps `delegate`, whose vectors are quantized with `quantizer` and
    /// `encoding` against `centroid`.
    ///
    /// Equivalent to `QuantizedFloatVectorValues(FloatVectorValues,
    /// OptimizedScalarQuantizer, ScalarEncoding, float[])`.
    ///
    /// # Errors
    ///
    /// Returns the error of [`KnnVectorValues::try_dimension`] when `delegate`
    /// is a merged view without subs, where Java's `delegate.dimension()`
    /// (`Lucene104ScalarQuantizedVectorsWriter.java:791`) throws
    /// `IndexOutOfBoundsException`. The centroid's dot product with itself
    /// cannot fail: `VectorUtil.dotProduct` rejects only vectors of unequal
    /// length.
    pub fn new(
        delegate: Box<dyn FloatVectorValues>,
        quantizer: OptimizedScalarQuantizer,
        encoding: ScalarEncoding,
        centroid: Vec<f32>,
    ) -> Result<Self> {
        let quantized = vec![
            0u8;
            encoding
                .get_discrete_dimensions(delegate.try_dimension()?)
                .max(0) as usize
        ];
        let packed = index_record_buffer(encoding, quantized.len());
        let centroid_dp = vector_util::dot_product_f32(&centroid, &centroid)?;
        Ok(Self {
            corrections: None,
            quantized,
            packed,
            centroid,
            centroid_dp,
            values: delegate,
            quantizer,
            encoding,
            last_ord: -1,
        })
    }

    /// Quantizes the vector at `ord` into `quantized`, and packs it.
    ///
    /// Equivalent to the private `QuantizedFloatVectorValues.quantize(int)`.
    fn quantize(&mut self, ord: i32) -> Result<()> {
        let mut vector = self.values.vector_value(ord)?;
        self.corrections = Some(self.quantizer.scalar_quantize(
            &mut vector,
            &mut self.quantized,
            self.encoding.get_bits(),
            &self.centroid,
        )?);
        pack_index_record(self.encoding, &self.quantized, &mut self.packed)?;
        Ok(())
    }
}

impl QuantizedByteVectorValues for QuantizedFloatVectorValues {
    /// Equivalent to `QuantizedFloatVectorValues.vectorValue(int)`.
    fn vector_value(&mut self, ord: i32) -> Result<&[u8]> {
        if ord != self.last_ord {
            self.quantize(ord)?;
            self.last_ord = ord;
        }
        Ok(match self.encoding {
            ScalarEncoding::UnsignedByte | ScalarEncoding::SevenBit => &self.quantized,
            ScalarEncoding::PackedNibble
            | ScalarEncoding::SingleBitQueryNibble
            | ScalarEncoding::DibitQueryNibble => &self.packed,
        })
    }

    /// Equivalent to `QuantizedFloatVectorValues.getCorrectiveTerms(int)`.
    fn get_corrective_terms(&mut self, ord: i32) -> Result<QuantizationResult> {
        match self.corrections {
            Some(corrections) if ord == self.last_ord => Ok(corrections),
            _ => Err(LuceneError::illegal_state(format!(
                "attempt to retrieve corrective terms for different ord {ord} than the \
                 quantization was done for: {}",
                self.last_ord
            ))),
        }
    }

    fn size(&self) -> i32 {
        self.values.size()
    }

    fn dimension(&self) -> i32 {
        self.values.dimension()
    }

    /// Equivalent to `QuantizedFloatVectorValues.ordToDoc(int)`, which forwards
    /// to the values being quantized (`Lucene104ScalarQuantizedVectorsWriter.java:875-878`).
    fn ord_to_doc(&self, ord: i32) -> i32 {
        self.values.ord_to_doc(ord)
    }

    /// Equivalent to the inherited `KnnVectorValues.getAcceptOrds(Bits)`,
    /// which maps through the forwarded `ordToDoc`.
    fn get_accept_ords<'a>(&self, accept_docs: Option<&'a dyn Bits>) -> Option<Box<dyn Bits + 'a>> {
        self.values.get_accept_ords(accept_docs)
    }

    /// Equivalent to `QuantizedFloatVectorValues.copy()`.
    fn copy(&self) -> Result<Box<dyn QuantizedByteVectorValues>> {
        Ok(Box::new(Self::new(
            self.values.copy_float()?,
            self.quantizer,
            self.encoding,
            self.centroid.clone(),
        )?))
    }

    fn get_scalar_encoding(&self) -> ScalarEncoding {
        self.encoding
    }

    fn get_centroid(&self) -> Option<&[f32]> {
        Some(&self.centroid)
    }

    fn get_centroid_dp(&self) -> f32 {
        self.centroid_dp
    }

    /// Equivalent to `QuantizedFloatVectorValues.iterator()`: the wrapped
    /// values' iterator.
    fn iterator(&self) -> Result<Box<dyn DocIndexIterator>> {
        self.values.iterator()
    }
}

/// Normalises each vector of the wrapped values to unit length as it is read.
///
/// Equivalent to `org.apache.lucene.codecs.lucene104.NormalizedFloatVectorValues`
/// (`NormalizedFloatVectorValues.java:24-64`).
pub struct NormalizedFloatVectorValues {
    values: Box<dyn FloatVectorValues>,
}

impl NormalizedFloatVectorValues {
    /// Wraps `values`.
    ///
    /// Equivalent to `NormalizedFloatVectorValues(FloatVectorValues)`, which
    /// sizes its scratch vector with `values.dimension()`
    /// (`NormalizedFloatVectorValues.java:28-31`). The port needs
    /// no scratch vector but keeps the lookup, so that the merge fails at the
    /// same point.
    ///
    /// # Errors
    ///
    /// Returns the error of [`KnnVectorValues::try_dimension`] when `values` is
    /// a merged view without subs, where Java's `dimension()` throws
    /// `IndexOutOfBoundsException`.
    pub fn new(values: Box<dyn FloatVectorValues>) -> Result<Self> {
        values.try_dimension()?;
        Ok(Self { values })
    }
}

impl KnnVectorValues for NormalizedFloatVectorValues {
    fn dimension(&self) -> i32 {
        self.values.dimension()
    }

    fn try_dimension(&self) -> Result<i32> {
        self.values.try_dimension()
    }

    fn size(&self) -> i32 {
        self.values.size()
    }

    fn ord_to_doc(&self, ord: i32) -> i32 {
        self.values.ord_to_doc(ord)
    }

    fn get_accept_ords<'a>(&self, accept_docs: Option<&'a dyn Bits>) -> Option<Box<dyn Bits + 'a>> {
        self.values.get_accept_ords(accept_docs)
    }

    fn copy(&self) -> Result<Box<dyn KnnVectorValues>> {
        Ok(Box::new(Self::new(self.values.copy_float()?)?))
    }

    fn encoding(&self) -> VectorEncoding {
        VectorEncoding::FLOAT32
    }

    fn iterator(&self) -> Result<Box<dyn DocIndexIterator>> {
        self.values.iterator()
    }
}

impl FloatVectorValues for NormalizedFloatVectorValues {
    /// Equivalent to `NormalizedFloatVectorValues.vectorValue(int)`: a copy of
    /// the wrapped vector, normalised with `VectorUtil.l2normalize(float[])`.
    fn vector_value(&self, ord: i32) -> Result<Vec<f32>> {
        let mut normalized_vector = self.values.vector_value(ord)?;
        vector_util::l2normalize(&mut normalized_vector, true)?;
        Ok(normalized_vector)
    }

    /// Reads the wrapped vector straight into `dest`, Java's reused
    /// `normalizedVector`, and normalises it there.
    fn vector_value_into(&self, ord: i32, dest: &mut [f32]) -> Result<()> {
        self.values.vector_value_into(ord, dest)?;
        vector_util::l2normalize(dest, true)?;
        Ok(())
    }

    fn copy_float(&self) -> Result<Box<dyn FloatVectorValues>> {
        Ok(Box::new(Self::new(self.values.copy_float()?)?))
    }
}

/// The scorer a quantized writer reports, which is the same one the format
/// builds its readers with.
static QUANTIZED_WRITER_SCORER: std::sync::LazyLock<Lucene104ScalarQuantizedVectorScorer> =
    std::sync::LazyLock::new(|| {
        Lucene104ScalarQuantizedVectorScorer::new(crate::codecs::hnsw::flat_vectors::FlatVectorScorerUtil::get_lucene99_flat_vectors_scorer())
    });

fn docs_with_field_to_docs(docs_with_field: &DocsWithFieldSet) -> Result<Vec<i32>> {
    let mut docs = Vec::with_capacity(docs_with_field.cardinality() as usize);
    let mut iterator = docs_with_field.iterator()?;
    loop {
        let doc = iterator.next_doc()?;
        if doc == NO_MORE_DOCS {
            break;
        }
        docs.push(doc);
    }
    Ok(docs)
}

/// Returns the document set of a field under the new numbering.
///
/// Equivalent to the `newDocsWithField` that
/// `KnnVectorsWriter.mapOldOrdToNewOrd` fills as its fifth argument: the same
/// documents, at the positions the sort moved them to.
fn new_docs_with_field(old_doc_ids: &[i32], sort_map: &SorterDocMap) -> Result<DocsWithFieldSet> {
    let mut new_ids: Vec<i32> = old_doc_ids
        .iter()
        .map(|&doc| sort_map.old_to_new(doc))
        .collect();
    new_ids.sort_unstable();
    let mut set = DocsWithFieldSet::new();
    for doc in new_ids {
        set.add(doc)?;
    }
    Ok(set)
}

impl std::fmt::Display for Lucene104ScalarQuantizedVectorScorer {
    /// Port of `Lucene104ScalarQuantizedVectorScorer.toString()`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Lucene104ScalarQuantizedVectorScorer(nonQuantizedDelegate={})",
            self.non_quantized_delegate
        )
    }
}

impl std::fmt::Display for Lucene104HnswScalarQuantizedVectorsFormat {
    /// Port of `Lucene104HnswScalarQuantizedVectorsFormat.toString()`.
    ///
    /// The `name=` is a literal in Java, not `getName()`, and the flat format
    /// is rendered by its own `toString()`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Lucene104HnswScalarQuantizedVectorsFormat(name=Lucene104HnswScalarQuantizedVectorsFormat, maxConn={}, beamWidth={}, tinySegmentsThreshold={}, flatVectorFormat={})",
            self.max_conn,
            self.beam_width,
            self.tiny_segments_threshold,
            self.flat
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codecs::knn_vectors::MergedFloat32VectorValues;
    use crate::error::LuceneErrorKind;
    use crate::index::vector_values::from_floats;

    /// Writes `max_doc` documents of one three-dimensional field through this
    /// format, every document when `dense`, every third otherwise, and opens
    /// the segment's reader.
    fn dequantized_values(
        dense: bool,
        max_doc: i32,
    ) -> (
        Box<dyn FloatVectorValues>,
        Vec<i32>,
        VectorSimilarityFunction,
    ) {
        use crate::codecs::knn_vectors::FieldVectorWriter;
        use crate::codecs::stub::BufferedUpdates;
        use crate::index::{FieldInfos, SegmentInfo};
        use crate::store::{ByteBuffersDirectory, Directory, DEFAULT_IO_CONTEXT};
        use crate::util::Version;

        let _ = crate::codecs::register_codec("Lucene104", crate::codecs::Lucene104Codec::new());
        let similarity = VectorSimilarityFunction::EUCLIDEAN;
        let directory: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let info = SegmentInfo::new(
            Arc::clone(&directory),
            Version::LATEST,
            Some(Version::LATEST),
            "_dq".to_string(),
            max_doc,
            false,
            false,
            crate::codecs::default_codec().unwrap(),
            HashMap::new(),
            [7u8; 16],
            HashMap::new(),
            Default::default(),
        )
        .unwrap();
        let mut field_info = FieldInfo::new("v", 0);
        field_info.vector_dimension = 3;
        field_info.vector_encoding = VectorEncoding::FLOAT32;
        field_info.vector_similarity_function = similarity;
        let infos = FieldInfos::new(vec![field_info.clone()]).unwrap();
        let write_state = SegmentWriteState::new(
            &crate::util::NoOutputInfoStream,
            Arc::clone(&directory),
            &info,
            &infos,
            Box::leak(Box::new(BufferedUpdates::default())),
            &*DEFAULT_IO_CONTEXT,
        );
        let format = Lucene104ScalarQuantizedVectorsFormat::new();
        let mut writer = format
            .fields_writer_flat(&crate::codecs::state::owned_state(&write_state))
            .unwrap();
        let FieldVectorWriter::Float(mut field_writer) =
            KnnVectorsWriter::add_field(writer.as_mut(), &field_info).unwrap()
        else {
            panic!("a float field writer");
        };
        let mut docs = Vec::new();
        for doc in 0..max_doc {
            if dense || doc % 3 == 0 {
                let f = doc as f32;
                field_writer
                    .add_value(doc, vec![f * 0.5, 2.0 - f * 0.25, (doc % 4) as f32])
                    .unwrap();
                docs.push(doc);
            }
        }
        writer.flush(max_doc, None).unwrap();
        writer.finish().unwrap();
        writer.close().unwrap();

        let read_state =
            SegmentReadState::new(directory.clone(), &info, &infos, &*DEFAULT_IO_CONTEXT);
        let raw = raw_vector_format().fields_reader_flat(&read_state).unwrap();
        let reader = Lucene104ScalarQuantizedVectorsReader::new(
            &read_state,
            raw,
            Arc::new(Lucene104ScalarQuantizedVectorScorer::new(crate::codecs::hnsw::flat_vectors::FlatVectorScorerUtil::get_lucene99_flat_vectors_scorer())),
        )
        .unwrap();
        let entry = reader.fields.get("v").unwrap();
        let values = reader.quantized_float_vector_values("v", entry).unwrap();
        (values, docs, similarity)
    }

    /// `values()` (`RandomVectorScorer.java:109-112`,
    /// `UpdateableRandomVectorScorer.java:68-71`) is the values each scorer was
    /// built over: the target vectors of the asymmetric scorer, and `values`,
    /// not `targetValues`, of the symmetric one.
    #[test]
    fn the_scorers_values_are_the_scored_values() {
        use crate::util::quantization::quantized_byte_vector_values::assert_values_is;
        let similarity = VectorSimilarityFunction::EUCLIDEAN;
        let mut quantized = flushed_quantized_values("_v", None, ScalarEncoding::SevenBit);
        let corrections = quantized.get_corrective_terms(0).unwrap();

        let scorer = AsymmetricQuantizedUpdateableScorer {
            target_vectors: quantized.copy().unwrap(),
            query_vectors: quantized.copy().unwrap(),
            similarity_function: similarity,
            vector: None,
            query_corrections: None,
        };
        assert_values_is(&scorer, &scorer.target_vectors);

        let scorer = ScalarQuantizedUpdateableScorer {
            target_values: quantized.copy().unwrap(),
            values: quantized.copy().unwrap(),
            similarity,
            target_vector: None,
            target_corrective_terms: None,
        };
        assert_values_is(&scorer, &scorer.values);

        let scorer = Lucene104ScalarQuantizedRandomVectorScorer {
            similarity_function: similarity,
            encoding: ScalarEncoding::SevenBit,
            query: vec![0; 3],
            query_corrections: corrections,
            values: quantized,
        };
        assert_values_is(&scorer, &scorer.values);
    }

    /// Flushes a dense four-document field, under `sort_map` when one is
    /// given, and returns the quantized values read back.
    fn flushed_quantized_values(
        name: &str,
        sort_map: Option<&SorterDocMap>,
        encoding: ScalarEncoding,
    ) -> OffHeapScalarQuantizedVectorValues {
        use crate::codecs::knn_vectors::FieldVectorWriter;
        use crate::codecs::stub::BufferedUpdates;
        use crate::index::{FieldInfos, SegmentInfo};
        use crate::store::{ByteBuffersDirectory, Directory, DEFAULT_IO_CONTEXT};
        use crate::util::Version;

        let _ = crate::codecs::register_codec("Lucene104", crate::codecs::Lucene104Codec::new());
        let directory: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let info = SegmentInfo::new(
            Arc::clone(&directory),
            Version::LATEST,
            Some(Version::LATEST),
            name.to_string(),
            4,
            false,
            false,
            crate::codecs::default_codec().unwrap(),
            HashMap::new(),
            [7u8; 16],
            HashMap::new(),
            Default::default(),
        )
        .unwrap();
        let mut field_info = FieldInfo::new("v", 0);
        field_info.vector_dimension = 3;
        field_info.vector_encoding = VectorEncoding::FLOAT32;
        field_info.vector_similarity_function = VectorSimilarityFunction::EUCLIDEAN;
        let infos = FieldInfos::new(vec![field_info.clone()]).unwrap();
        let write_state = SegmentWriteState::new(
            &crate::util::NoOutputInfoStream,
            Arc::clone(&directory),
            &info,
            &infos,
            Box::leak(Box::new(BufferedUpdates::default())),
            &*DEFAULT_IO_CONTEXT,
        );
        let mut writer = Lucene104ScalarQuantizedVectorsFormat::with_encoding(encoding)
            .fields_writer_flat(&crate::codecs::state::owned_state(&write_state))
            .unwrap();
        let FieldVectorWriter::Float(mut field_writer) =
            KnnVectorsWriter::add_field(writer.as_mut(), &field_info).unwrap()
        else {
            panic!("a float field writer");
        };
        for doc in 0..4 {
            let f = doc as f32;
            field_writer
                .add_value(doc, vec![f * 1.5, 3.0 - f, (doc % 3) as f32 * 0.75])
                .unwrap();
        }
        writer.flush(4, sort_map).unwrap();
        writer.finish().unwrap();
        writer.close().unwrap();

        let read_state =
            SegmentReadState::new(directory.clone(), &info, &infos, &*DEFAULT_IO_CONTEXT);
        let raw = raw_vector_format().fields_reader_flat(&read_state).unwrap();
        let reader = Lucene104ScalarQuantizedVectorsReader::new(
            &read_state,
            raw,
            Arc::new(Lucene104ScalarQuantizedVectorScorer::new(crate::codecs::hnsw::flat_vectors::FlatVectorScorerUtil::get_lucene99_flat_vectors_scorer())),
        )
        .unwrap();
        reader
            .get_quantized_vector_values("v")
            .unwrap()
            .expect("the field has quantized vectors")
    }

    /// Writes a segment of one eight-dimensional field with `encoding` and
    /// `similarity`, every document when `dense` and two of three otherwise,
    /// and opens its reader twice: over its raw vectors, and over a raw reader
    /// of the same field that holds none. Also returns the vectors, as the
    /// field compares them: normalised for `COSINE`.
    fn readers_with_and_without_raw_vectors(
        encoding: ScalarEncoding,
        similarity: VectorSimilarityFunction,
        dense: bool,
    ) -> ([Lucene104ScalarQuantizedVectorsReader; 2], Vec<Vec<f32>>) {
        use crate::codecs::knn_vectors::FieldVectorWriter;
        use crate::codecs::stub::BufferedUpdates;
        use crate::index::{FieldInfos, SegmentInfo};
        use crate::store::{ByteBuffersDirectory, Directory, DEFAULT_IO_CONTEXT};
        use crate::util::Version;

        let _ = crate::codecs::register_codec("Lucene104", crate::codecs::Lucene104Codec::new());
        let directory: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let max_doc = 30;
        let mut field_info = FieldInfo::new("v", 0);
        field_info.vector_dimension = 8;
        field_info.vector_encoding = VectorEncoding::FLOAT32;
        field_info.vector_similarity_function = similarity;
        let infos = FieldInfos::new(vec![field_info.clone()]).unwrap();
        let segment = |name: &str| {
            SegmentInfo::new(
                Arc::clone(&directory),
                Version::LATEST,
                Some(Version::LATEST),
                name.to_string(),
                max_doc,
                false,
                false,
                crate::codecs::default_codec().unwrap(),
                HashMap::new(),
                [7u8; 16],
                HashMap::new(),
                Default::default(),
            )
            .unwrap()
        };
        let (info, empty_info) = (segment("_v"), segment("_e"));
        let mut expected = Vec::new();
        for (info, format) in [
            (
                &info,
                Box::new(Lucene104ScalarQuantizedVectorsFormat::with_encoding(
                    encoding,
                )) as Box<dyn FlatVectorsFormat>,
            ),
            (&empty_info, Box::new(raw_vector_format())),
        ] {
            let write_state = SegmentWriteState::new(
                &crate::util::NoOutputInfoStream,
                Arc::clone(&directory),
                info,
                &infos,
                Box::leak(Box::new(BufferedUpdates::default())),
                &*DEFAULT_IO_CONTEXT,
            );
            let mut writer = format
                .fields_writer_flat(&crate::codecs::state::owned_state(&write_state))
                .unwrap();
            let FieldVectorWriter::Float(mut field_writer) =
                KnnVectorsWriter::add_field(writer.as_mut(), &field_info).unwrap()
            else {
                panic!("a float field writer");
            };
            for doc in 0..max_doc {
                if info.name == "_e" || (!dense && doc % 3 == 1) {
                    continue;
                }
                let mut vector: Vec<f32> = (0..8)
                    .map(|i| ((doc * 31 + i * 17) % 23) as f32 / 4.0 - 2.5)
                    .collect();
                if similarity == VectorSimilarityFunction::DOT_PRODUCT {
                    vector_util::l2normalize(&mut vector, true).unwrap();
                }
                field_writer.add_value(doc, vector.clone()).unwrap();
                if similarity == VectorSimilarityFunction::COSINE {
                    vector_util::l2normalize(&mut vector, true).unwrap();
                }
                expected.push(vector);
            }
            writer.flush(max_doc, None).unwrap();
            writer.finish().unwrap();
            writer.close().unwrap();
        }
        let readers = [&info, &empty_info].map(|raw_info| {
            let state =
                |info| SegmentReadState::new(directory.clone(), info, &infos, &*DEFAULT_IO_CONTEXT);
            let raw = raw_vector_format()
                .fields_reader_flat(&state(raw_info))
                .unwrap();
            Lucene104ScalarQuantizedVectorsReader::new(
                &state(&info),
                raw,
                Arc::new(Lucene104ScalarQuantizedVectorScorer::new(
                    crate::codecs::hnsw::flat_vectors::FlatVectorScorerUtil::get_lucene99_flat_vectors_scorer(),
                )),
            )
            .unwrap()
        });
        (readers, expected)
    }

    /// Every document `scorer` visits, with the bits of its score.
    fn all_scores(scorer: Option<Box<dyn crate::search::VectorScorer>>) -> Vec<(i32, u32)> {
        let mut scorer = scorer.expect("a scorer");
        let mut scores = Vec::new();
        loop {
            let doc = scorer.iterator().next_doc().unwrap();
            if doc == crate::search::NO_MORE_DOCS {
                return scores;
            }
            scores.push((doc, scorer.score().unwrap().to_bits()));
        }
    }

    /// rmp #724: a field whose raw vectors were dropped scores like one that
    /// has them, for every encoding, similarity, and dense and sparse fields.
    /// Its `vector_value` is the dequantized vector and `rescorer` scores with
    /// it.
    #[test]
    fn scores_are_the_same_without_raw_vectors() {
        let mut query: Vec<f32> = (0..8).map(|i| 1.5 - i as f32 * 0.4).collect();
        vector_util::l2normalize(&mut query, true).unwrap();
        for (encoding, tolerance) in [
            (ScalarEncoding::UnsignedByte, 0.02),
            (ScalarEncoding::SevenBit, 0.04),
            (ScalarEncoding::PackedNibble, 0.4),
            (ScalarEncoding::DibitQueryNibble, 2.0),
            (ScalarEncoding::SingleBitQueryNibble, 3.0),
        ] {
            for similarity in [
                VectorSimilarityFunction::EUCLIDEAN,
                VectorSimilarityFunction::DOT_PRODUCT,
                VectorSimilarityFunction::COSINE,
                VectorSimilarityFunction::MAXIMUM_INNER_PRODUCT,
            ] {
                for dense in [true, false] {
                    let what = format!("{encoding:?} {similarity:?} dense={dense}");
                    let (readers, vectors) =
                        readers_with_and_without_raw_vectors(encoding, similarity, dense);
                    let [with_raw, without_raw] =
                        readers.map(|r| r.get_float_vector_values("v").unwrap().expect("vectors"));
                    let expected = all_scores(with_raw.scorer(&query).unwrap());
                    assert_eq!(expected.len(), vectors.len(), "{what}");
                    assert_eq!(
                        all_scores(without_raw.scorer(&query).unwrap()),
                        expected,
                        "{what}: the scores"
                    );

                    let mut rescored = Vec::new();
                    for (ord, vector) in vectors.iter().enumerate() {
                        let value = without_raw.vector_value(ord as i32).unwrap();
                        for (a, b) in value.iter().zip(vector) {
                            assert!(
                                (a - b).abs() <= tolerance,
                                "{what}: ordinal {ord} is {value:?}, not {vector:?}"
                            );
                        }
                        let score = similarity.compare_f32(&query, &value).unwrap();
                        rescored.push((without_raw.ord_to_doc(ord as i32), score.to_bits()));
                    }
                    assert_eq!(
                        all_scores(without_raw.rescorer(&query).unwrap()),
                        rescored,
                        "{what}: the rescorer"
                    );
                }
            }
        }
    }

    /// Quantized values are read inside the field's own slice
    /// (`OffHeapScalarQuantizedVectorValues.java:213-215`), so the ordinal past
    /// the last is an `EOFException` and not the bytes that follow the field;
    /// and the corrections of an ordinal are its own, whichever vector was
    /// loaded before.
    #[test]
    fn a_bad_ordinal_is_past_eof_and_corrections_follow_their_ordinal() {
        for encoding in [
            ScalarEncoding::UnsignedByte,
            ScalarEncoding::PackedNibble,
            ScalarEncoding::SingleBitQueryNibble,
        ] {
            let ([reader, _], _) = readers_with_and_without_raw_vectors(
                encoding,
                VectorSimilarityFunction::EUCLIDEAN,
                true,
            );
            let open = || reader.get_quantized_vector_values("v").unwrap().unwrap();
            let mut values = open();
            let size = QuantizedByteVectorValues::size(&values);
            let error = QuantizedByteVectorValues::vector_value(&mut values, size).unwrap_err();
            let LuceneErrorKind::Io(io) = error.kind() else {
                panic!("{encoding:?}: {error:?}");
            };
            assert_eq!(io.kind(), std::io::ErrorKind::UnexpectedEof, "{encoding:?}");

            let corrections = |values: &mut OffHeapScalarQuantizedVectorValues, ord| {
                let r = values.get_corrective_terms(ord).unwrap();
                [
                    r.lower_interval.to_bits(),
                    r.upper_interval.to_bits(),
                    r.additional_correction.to_bits(),
                    r.quantized_component_sum as u32,
                ]
            };
            let alone: Vec<_> = (0..size).map(|ord| corrections(&mut open(), ord)).collect();
            assert_ne!(alone[3], alone[4], "{encoding:?}: the ordinals differ");
            for ord in 0..size {
                let mut values = open();
                QuantizedByteVectorValues::vector_value(&mut values, (ord + 1) % size).unwrap();
                assert_eq!(corrections(&mut values, ord), alone[ord as usize]);
            }
        }
    }

    /// rmp #734: `unpackNibbles` runs the vector implementation when the
    /// provider has one, and the scalar one when it does not. The provider is
    /// chosen once per process, so each case is a child of this test.
    #[cfg(feature = "mmap")]
    #[test]
    fn unpack_nibbles_runs_the_vector_implementation() {
        use crate::internal::vectorization::panama_vector_util_support::INT4_UNPACK_CALLS;
        const CHILD: &str = "RUCENE_TEST_UNPACK_NIBBLES_CHILD";
        if let Ok(expected) = std::env::var(CHILD) {
            let mut unpacked = [0; 6];
            OffHeapScalarQuantizedVectorValues::unpack_nibbles(&[0x12, 0x34, 0x5F], &mut unpacked)
                .unwrap();
            assert_eq!(unpacked, [1, 3, 5, 2, 4, 15]);
            assert_eq!(INT4_UNPACK_CALLS.get().to_string(), expected);
            return;
        }
        let test_name = concat!(
            module_path!(),
            "::unpack_nibbles_runs_the_vector_implementation"
        )
        .split_once("::")
        .expect("INVARIANT: module_path! starts with the crate name")
        .1;
        for (module, calls) in [("true", "1"), ("false", "0")] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([test_name, "--exact", "--nocapture", "--test-threads=1"])
                .env(CHILD, calls)
                .env(
                    crate::internal::vectorization::ADD_VECTOR_MODULE_SYSPROP,
                    module,
                )
                .output()
                .unwrap();
            assert!(output.status.success(), "module {module}: {output:?}");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(stdout.contains("1 passed"), "module {module}: {stdout}");
        }
    }

    /// `Lucene104ScalarQuantizedVectorsReader` does not override
    /// `getMergeInstance()`, so its merge instance is the reader itself and
    /// the raw `.vec` is never re-advised (`FlatVectorsReader.java:90-93`),
    /// unlike `Lucene99FlatVectorsReader.getMergeInstance()`, which advises it
    /// sequential.
    #[test]
    fn the_merge_instance_leaves_the_raw_vectors_advice_alone() {
        use crate::codecs::knn_vectors::FieldVectorWriter;
        use crate::codecs::lucene99::flat_vectors_format::tests::RecordingDirectory;
        use crate::codecs::stub::BufferedUpdates;
        use crate::index::{FieldInfos, SegmentInfo};
        use crate::store::{Directory, DEFAULT_IO_CONTEXT};
        use crate::util::Version;

        let _ = crate::codecs::register_codec("Lucene104", crate::codecs::Lucene104Codec::new());
        let recording = Arc::new(RecordingDirectory::default());
        let directory = Arc::clone(&recording) as Arc<dyn Directory>;
        let info = SegmentInfo::new(
            Arc::clone(&directory),
            Version::LATEST,
            Some(Version::LATEST),
            "_m".to_string(),
            2,
            false,
            false,
            crate::codecs::default_codec().unwrap(),
            HashMap::new(),
            [7u8; 16],
            HashMap::new(),
            Default::default(),
        )
        .unwrap();
        let mut field_info = FieldInfo::new("v", 0);
        field_info.vector_dimension = 2;
        field_info.vector_encoding = VectorEncoding::FLOAT32;
        field_info.vector_similarity_function = VectorSimilarityFunction::EUCLIDEAN;
        let infos = FieldInfos::new(vec![field_info.clone()]).unwrap();
        let write_state = SegmentWriteState::new(
            &crate::util::NoOutputInfoStream,
            Arc::clone(&directory),
            &info,
            &infos,
            Box::leak(Box::new(BufferedUpdates::default())),
            &*DEFAULT_IO_CONTEXT,
        );
        let format = Lucene104ScalarQuantizedVectorsFormat::new();
        let mut writer = format
            .fields_writer_flat(&crate::codecs::state::owned_state(&write_state))
            .unwrap();
        let FieldVectorWriter::Float(mut field_writer) =
            KnnVectorsWriter::add_field(writer.as_mut(), &field_info).unwrap()
        else {
            panic!("a float field writer");
        };
        field_writer.add_value(0, vec![1.0, 2.0]).unwrap();
        field_writer.add_value(1, vec![3.0, 4.0]).unwrap();
        writer.flush(2, None).unwrap();
        writer.finish().unwrap();
        writer.close().unwrap();

        let read_state =
            SegmentReadState::new(directory.clone(), &info, &infos, &*DEFAULT_IO_CONTEXT);
        let reader = format.fields_reader_flat(&read_state).unwrap();
        // The `.veq` is opened with `FileTypeHint.DATA` and
        // `FileDataHint.KNN_VECTORS`; since 10.6 the flat reader claims no
        // access pattern (`Lucene104ScalarQuantizedVectorsReader.java:126`).
        assert_eq!(
            recording.events(".veq", "open"),
            vec![vec!["Data".to_string(), "KnnVectors".to_string()]]
        );
        let _merge_instance = reader.get_merge_instance().unwrap();
        assert!(
            recording.events(".vec", "update").is_empty(),
            "the raw vectors were re-advised: {:?}",
            recording.events(".vec", "update")
        );
    }

    /// `OffHeapScalarQuantizedVectorValues.getVectorByteLength()` overrides
    /// `KnnVectorValues.getVectorByteLength()` with the packed length
    /// (`OffHeapScalarQuantizedVectorValues.java:177-179`), so a caller
    /// holding the values as `QuantizedByteVectorValues` sees half the
    /// dimension for packed nibbles, not the inherited one byte per dimension.
    #[test]
    fn quantized_values_report_their_packed_vector_byte_length() {
        let values = flushed_quantized_values("_p", None, ScalarEncoding::PackedNibble);
        let as_quantized: &dyn QuantizedByteVectorValues = &values;
        assert_eq!(
            as_quantized.vector_byte_length(),
            ScalarEncoding::PackedNibble.get_doc_packed_length(3)
        );
        assert_ne!(as_quantized.vector_byte_length(), as_quantized.dimension());
    }

    /// A flush under an index sort goes through `writeSortingField`, which
    /// writes the vectors with `writeSortedVectors` in the new ordinal order
    /// and the entry with `writeMeta` (`Lucene104ScalarQuantizedVectorsWriter`
    /// `flush` → `writeSortingField` → `writeSortedVectors`, `writeMeta`): the
    /// vector at new ordinal `n` is the one the unsorted flush wrote at the
    /// old ordinal the sort maps to `n`, with the same corrections.
    #[test]
    fn a_sorted_flush_writes_the_vectors_in_the_new_ordinal_order() {
        let reverse: crate::index::index_sorter::DocComparator =
            Box::new(|left: i32, right: i32| right.cmp(&left));
        let sort_map = crate::index::index_sorter::Sorter::sort(4, &reverse)
            .expect("the reverse order is not the index order");
        let mut unsorted = flushed_quantized_values("_u", None, ScalarEncoding::UnsignedByte);
        let mut sorted =
            flushed_quantized_values("_s", Some(&sort_map), ScalarEncoding::UnsignedByte);
        assert_eq!(sorted.size(), 4);
        for new_ord in 0..4 {
            let old_ord = sort_map.new_to_old(new_ord);
            assert_ne!(old_ord, new_ord);
            assert_eq!(
                sorted.vector_value(new_ord).unwrap().to_vec(),
                unsorted.vector_value(old_ord).unwrap().to_vec(),
                "new ordinal {new_ord}"
            );
            let (expected, actual) = (
                unsorted.get_corrective_terms(old_ord).unwrap(),
                sorted.get_corrective_terms(new_ord).unwrap(),
            );
            assert_eq!(
                (
                    actual.lower_interval.to_bits(),
                    actual.upper_interval.to_bits(),
                    actual.additional_correction.to_bits(),
                    actual.quantized_component_sum
                ),
                (
                    expected.lower_interval.to_bits(),
                    expected.upper_interval.to_bits(),
                    expected.additional_correction.to_bits(),
                    expected.quantized_component_sum
                ),
                "new ordinal {new_ord}"
            );
        }
    }

    /// The dequantized view of the 10.4 format, which stands in for the raw
    /// vectors when they are absent (`Lucene104ScalarQuantizedVectorsReader.java:293-312`),
    /// scores its own values through `OffHeapScalarQuantizedFloatVectorValues.scorer`
    /// (`OffHeapScalarQuantizedFloatVectorValues.java:243-265, 342-364`): the
    /// reader's scorer hands the float copy to its unquantized delegate, so
    /// every document scores `similarity(target, vectorValue(ord))`, one by one
    /// and in bulk, dense and sparse; and `getAcceptOrds` maps through the
    /// ordinal-to-document reader. The reader pairs the view with the quantized
    /// values, so the reader's `scorer` stays quantized.
    #[test]
    fn the_dequantized_values_score_their_own_vectors() {
        use crate::search::NO_MORE_DOCS;
        let target = [3.0f32, 1.0, 2.0];
        for dense in [true, false] {
            let (values, docs, similarity) = dequantized_values(dense, 20);
            assert_eq!(values.size() as usize, docs.len());
            let expected: Vec<(i32, f32)> = (0..values.size())
                .map(|ord| {
                    let vector = values.vector_value(ord).unwrap();
                    (
                        docs[ord as usize],
                        similarity.compare_f32(&target, &vector).unwrap(),
                    )
                })
                .collect();

            let mut scorer = values.scorer(&target).unwrap().expect("a scorer");
            let mut one = Vec::new();
            loop {
                let doc = scorer.iterator().next_doc().unwrap();
                if doc == NO_MORE_DOCS {
                    break;
                }
                one.push((doc, scorer.score().unwrap()));
            }
            assert_eq!(one, expected, "dense={dense}: one by one");

            let mut bulk = values.scorer(&target).unwrap().unwrap().bulk(None).unwrap();
            let mut buffer = crate::index::DocAndFloatFeatureBuffer::new();
            let mut all = Vec::new();
            loop {
                let max = bulk
                    .next_docs_and_scores(NO_MORE_DOCS, None, &mut buffer)
                    .unwrap();
                if buffer.size == 0 {
                    break;
                }
                let batch: Vec<(i32, f32)> = (0..buffer.size)
                    .map(|i| (buffer.docs[i], buffer.features[i]))
                    .collect();
                let batch_max = batch
                    .iter()
                    .map(|(_, s)| *s)
                    .fold(f32::NEG_INFINITY, f32::max);
                assert_eq!(max, batch_max, "dense={dense}: bulk max");
                all.extend(batch);
            }
            assert_eq!(all, expected, "dense={dense}: bulk");

            let accept = crate::util::MatchAllBits::new(20);
            let view = values.get_accept_ords(Some(&accept)).unwrap();
            assert_eq!(view.length(), docs.len());
            #[derive(Debug)]
            struct Only(i32);
            impl crate::util::Bits for Only {
                fn get(&self, index: usize) -> bool {
                    index as i32 == self.0
                }
                fn length(&self) -> usize {
                    20
                }
            }
            let last = *docs.last().unwrap();
            let only_last = Only(last);
            let view = values.get_accept_ords(Some(&only_last)).unwrap();
            let accepted: Vec<usize> = (0..docs.len()).filter(|&ord| view.get(ord)).collect();
            assert_eq!(accepted, vec![docs.len() - 1], "dense={dense}");
        }
    }

    /// Regression for rmp #660 (round 2): the dense and sparse
    /// `OffHeapScalarQuantizedFloatVectorValues` are a `HasIndexSlice`
    /// (`OffHeapScalarQuantizedFloatVectorValues.java:55-56`) whose
    /// `getSlice()` is the quantized data they read, one stride per vector
    /// (`:173-176`).
    #[test]
    fn the_dequantized_values_have_an_index_slice() {
        for dense in [true, false] {
            let (values, _docs, _similarity) = dequantized_values(dense, 20);
            let sliceable = values
                .as_has_index_slice()
                .unwrap_or_else(|| panic!("dense={dense}: not a HasIndexSlice"));
            let slice = sliceable
                .get_slice()
                .unwrap_or_else(|| panic!("dense={dense}: null slice"));
            assert!(slice.length() > 0, "dense={dense}");
            assert_eq!(
                slice.length() % i64::from(values.size()),
                0,
                "dense={dense}: whole strides"
            );
        }
    }

    /// Wrapping a merged view without subs fails where Java's constructors
    /// call `dimension()` on it and throw: `NormalizedFloatVectorValues`
    /// (`NormalizedFloatVectorValues.java:28-31`) and
    /// `QuantizedFloatVectorValues` (`Lucene104ScalarQuantizedVectorsWriter.java:791`); over values that have vectors,
    /// both wrappers build.
    #[test]
    fn the_merge_wrappers_refuse_an_empty_merged_view() {
        let state = MergeState::from_fields_producers(Vec::new(), Vec::new());
        let empty = || {
            Box::new(MergedFloat32VectorValues::new(Vec::new(), &state).unwrap())
                as Box<dyn FloatVectorValues>
        };
        let quantize = |values: Box<dyn FloatVectorValues>| {
            QuantizedFloatVectorValues::new(
                values,
                OptimizedScalarQuantizer::new(VectorSimilarityFunction::EUCLIDEAN),
                ScalarEncoding::UnsignedByte,
                vec![0.0, 0.0],
            )
        };
        assert!(
            matches!(NormalizedFloatVectorValues::new(empty()), Err(ref __lerr) if matches!(&__lerr.kind, LuceneErrorKind::IllegalArgument { .. }))
        );
        assert!(
            matches!(quantize(empty()), Err(ref __lerr) if matches!(&__lerr.kind, LuceneErrorKind::IllegalArgument { .. }))
        );

        // Positive control: one vector of two dimensions.
        let values =
            || Box::new(from_floats(vec![vec![3.0, 4.0]], 2)) as Box<dyn FloatVectorValues>;
        let normalized = NormalizedFloatVectorValues::new(values()).unwrap();
        let mut expected = vec![3.0, 4.0];
        vector_util::l2normalize(&mut expected, true).unwrap();
        assert_eq!(normalized.vector_value(0).unwrap(), expected);
        assert_eq!(quantize(values()).unwrap().dimension(), 2);
    }

    /// `Lucene104HnswScalarQuantizedVectorsFormat(ScalarEncoding, int, int,
    /// int, ExecutorService, int)` (`:155-191`) rejects an executor for a
    /// single worker, keeps one for several, and prints its threshold.
    #[test]
    fn hnsw_sq_format_takes_merge_workers_and_executor_as_lucene_does() {
        let executor: Arc<dyn crate::search::Executor> =
            Arc::new(crate::util::SameThreadExecutorService::new());
        let error = Lucene104HnswScalarQuantizedVectorsFormat::with_merge_exec(
            ScalarEncoding::UnsignedByte,
            16,
            100,
            1,
            Some(Arc::clone(&executor)),
            100,
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            LuceneError::illegal_argument(
                "No executor service is needed as we'll use single thread to merge".to_string()
            )
            .to_string()
        );
        let format = Lucene104HnswScalarQuantizedVectorsFormat::with_merge_exec(
            ScalarEncoding::UnsignedByte,
            16,
            100,
            2,
            Some(executor),
            7,
        )
        .unwrap();
        assert_eq!(format.num_merge_workers, 2);
        assert!(format.merge_exec.is_some());
        assert!(format.to_string().contains("tinySegmentsThreshold=7,"));
        assert!(Lucene104HnswScalarQuantizedVectorsFormat::new()
            .to_string()
            .contains("tinySegmentsThreshold=100,"));
    }

    /// Writes a dense four-document field `v` through this format and opens
    /// the segment's quantized reader.
    fn centroid_reader() -> Lucene104ScalarQuantizedVectorsReader {
        use crate::codecs::knn_vectors::FieldVectorWriter;
        use crate::codecs::stub::BufferedUpdates;
        use crate::index::{FieldInfos, SegmentInfo};
        use crate::store::{ByteBuffersDirectory, Directory, DEFAULT_IO_CONTEXT};
        use crate::util::Version;

        let _ = crate::codecs::register_codec("Lucene104", crate::codecs::Lucene104Codec::new());
        let directory: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let info = SegmentInfo::new(
            Arc::clone(&directory),
            Version::LATEST,
            Some(Version::LATEST),
            "_c".to_string(),
            4,
            false,
            false,
            crate::codecs::default_codec().unwrap(),
            HashMap::new(),
            [7u8; 16],
            HashMap::new(),
            Default::default(),
        )
        .unwrap();
        let mut field_info = FieldInfo::new("v", 0);
        field_info.vector_dimension = 3;
        field_info.vector_encoding = VectorEncoding::FLOAT32;
        field_info.vector_similarity_function = VectorSimilarityFunction::EUCLIDEAN;
        let infos = FieldInfos::new(vec![field_info.clone()]).unwrap();
        let write_state = SegmentWriteState::new(
            &crate::util::NoOutputInfoStream,
            Arc::clone(&directory),
            &info,
            &infos,
            Box::leak(Box::new(BufferedUpdates::default())),
            &*DEFAULT_IO_CONTEXT,
        );
        let mut writer = Lucene104ScalarQuantizedVectorsFormat::new()
            .fields_writer_flat(&crate::codecs::state::owned_state(&write_state))
            .unwrap();
        let FieldVectorWriter::Float(mut field_writer) =
            KnnVectorsWriter::add_field(writer.as_mut(), &field_info).unwrap()
        else {
            panic!("a float field writer");
        };
        for doc in 0..4 {
            let f = doc as f32;
            field_writer
                .add_value(doc, vec![f * 1.5, 3.0 - f, (doc % 3) as f32 * 0.75])
                .unwrap();
        }
        writer.flush(4, None).unwrap();
        writer.finish().unwrap();
        writer.close().unwrap();

        let read_state =
            SegmentReadState::new(directory.clone(), &info, &infos, &*DEFAULT_IO_CONTEXT);
        let raw = raw_vector_format().fields_reader_flat(&read_state).unwrap();
        Lucene104ScalarQuantizedVectorsReader::new(
            &read_state,
            raw,
            Arc::new(Lucene104ScalarQuantizedVectorScorer::new(crate::codecs::hnsw::flat_vectors::FlatVectorScorerUtil::get_lucene99_flat_vectors_scorer())),
        )
        .unwrap()
    }

    /// The quantized vectors are loaded before the raw values are looked at
    /// (`Lucene104ScalarQuantizedVectorsReader.java:276-293`): with quantized
    /// vectors that lie outside the data file and no raw values, the failure
    /// is that of the load, not the `NullPointerException` of the raw values.
    #[test]
    fn the_quantized_vectors_are_loaded_before_the_raw_values_are_used() {
        let mut reader = centroid_reader();
        let missing = reader
            .with_quantized("v", || Ok(None))
            .err()
            .expect("no raw values");
        assert!(
            missing.to_string().contains("rawFloatVectorValues"),
            "{missing}"
        );

        reader.fields.get_mut("v").unwrap().vector_data_offset = 1 << 40;
        let load = reader
            .quantized_byte_vector_values(&reader.fields["v"])
            .expect_err("a slice outside the file");
        let both = reader
            .with_quantized("v", || Ok(None))
            .err()
            .expect("neither input can be read");
        assert_eq!(both.to_string(), load.to_string());
    }

    /// `getCentroid` narrows the reader to
    /// `Lucene104ScalarQuantizedVectorsReader` and returns that reader's own
    /// centroid array (`Lucene104ScalarQuantizedVectorsWriter.java:576-578`):
    /// the very slice `Lucene104ScalarQuantizedVectorsReader::get_centroid`
    /// answers.
    #[test]
    fn get_centroid_returns_the_quantized_readers_own_centroid() {
        let reader = centroid_reader();
        let own = reader
            .get_centroid("v")
            .expect("a quantized float field has a centroid");
        let centroid = Lucene104ScalarQuantizedVectorsWriter::get_centroid(&reader, "v")
            .expect("the reader is quantized");
        assert_eq!(
            centroid.as_ptr(),
            own.as_ptr(),
            "the reader's array, not a copy"
        );
        assert_eq!(centroid, own);
        assert!(
            Lucene104ScalarQuantizedVectorsWriter::get_centroid(&reader, "missing").is_none(),
            "`fields.get(field)` is null for a field the reader does not hold"
        );
    }

    /// Through `PerFieldKnnVectorsFormat.FieldsReader`, `getCentroid` asks the
    /// field's own reader (`Lucene104ScalarQuantizedVectorsWriter.java:573-575`),
    /// and a field the per-field reader does not know yields `null`.
    #[test]
    fn get_centroid_unwraps_the_per_field_reader() {
        let reader = centroid_reader();
        let own = reader.get_centroid("v").unwrap().to_vec();
        let per_field = crate::codecs::per_field::KnnFieldsReader::with_one_format_for_tests(
            &[(0, "v")],
            Box::new(reader),
        );
        let centroid = Lucene104ScalarQuantizedVectorsWriter::get_centroid(&per_field, "v")
            .expect("the field's reader is quantized");
        assert_eq!(centroid, own.as_slice());
        let inner = per_field.get_field_reader("v").unwrap();
        let inner_centroid = inner
            .as_any()
            .and_then(|any| any.downcast_ref::<Lucene104ScalarQuantizedVectorsReader>())
            .unwrap()
            .get_centroid("v")
            .unwrap();
        assert_eq!(centroid.as_ptr(), inner_centroid.as_ptr());
        assert!(
            Lucene104ScalarQuantizedVectorsWriter::get_centroid(&per_field, "missing").is_none()
        );
    }

    /// Any other reader fails both `instanceof` tests and yields `null`.
    #[test]
    fn get_centroid_is_none_for_a_reader_of_another_format() {
        let reader = crate::codecs::knn_vectors::EmptyKnnVectorsReader;
        assert!(Lucene104ScalarQuantizedVectorsWriter::get_centroid(&reader, "v").is_none());
    }

    /// An info stream that keeps the `QVEC` messages.
    struct QvecInfoStream(Mutex<Vec<String>>);

    impl crate::util::InfoStream for QvecInfoStream {
        fn java_class_name(&self) -> &'static str {
            "org.apache.lucene.tests.util.RecordingInfoStream"
        }

        fn message(&self, component: &str, message: &str) {
            assert_eq!(component, QUANTIZED_VECTOR_COMPONENT);
            self.0.lock().unwrap().push(message.to_string());
        }

        fn is_enabled(&self, component: &str) -> bool {
            component == QUANTIZED_VECTOR_COMPONENT
        }

        fn close(&self) {}
    }

    /// rmp #232 (a): the flush reports `Vectors' count:<n>` on the `QVEC`
    /// component of the segment's info stream, as
    /// `Lucene104ScalarQuantizedVectorsWriter.flush` does
    /// (`Lucene104ScalarQuantizedVectorsWriter.java:165-168`), for the
    /// writer the vectors chain builds (`fieldsWriter` on the owning state).
    #[test]
    fn flush_reports_the_vector_count_on_the_info_stream() {
        use crate::codecs::knn_vectors::FieldVectorWriter;
        use crate::codecs::stub::BufferedUpdates;
        use crate::index::{FieldInfos, SegmentInfo};
        use crate::store::{ByteBuffersDirectory, DefaultIOContext, Directory};
        use crate::util::Version;

        let _ = crate::codecs::register_codec("Lucene104", crate::codecs::Lucene104Codec::new());
        let directory: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let info = SegmentInfo::new(
            Arc::clone(&directory),
            Version::LATEST,
            Some(Version::LATEST),
            "_qv".to_string(),
            5,
            false,
            false,
            crate::codecs::default_codec().unwrap(),
            HashMap::new(),
            [3u8; 16],
            HashMap::new(),
            Default::default(),
        )
        .unwrap();
        let mut field_info = FieldInfo::new("v", 0);
        field_info.vector_dimension = 2;
        field_info.vector_encoding = VectorEncoding::FLOAT32;
        field_info.vector_similarity_function = VectorSimilarityFunction::EUCLIDEAN;
        let infos = FieldInfos::new(vec![field_info.clone()]).unwrap();
        let stream = Arc::new(QvecInfoStream(Mutex::new(Vec::new())));
        let state = OwnedSegmentWriteState::new(
            Arc::clone(&stream) as Arc<dyn crate::util::InfoStream>,
            Arc::clone(&directory),
            info,
            infos,
            BufferedUpdates::default(),
            Arc::new(DefaultIOContext::default()),
        );
        let format = Lucene104ScalarQuantizedVectorsFormat::new();
        let mut writer = format.fields_writer(&state).unwrap();
        let FieldVectorWriter::Float(mut field_writer) = writer.add_field(&field_info).unwrap()
        else {
            panic!("a float field writer");
        };
        for doc in [0, 2, 4] {
            field_writer
                .add_value(doc, vec![doc as f32, 1.0 - doc as f32])
                .unwrap();
        }
        writer.flush(5, None).unwrap();
        writer.finish().unwrap();
        writer.close().unwrap();
        assert_eq!(*stream.0.lock().unwrap(), vec!["Vectors' count:3"]);
    }

    /// rmp #232 (a): the writer `FlatVectorsFormat.fieldsWriter` builds holds
    /// `state.infoStream` (`Lucene104ScalarQuantizedVectorsWriter.java:96,
    /// 165-168`) on the flat path too, as it does through `fieldsWriter` of
    /// the `KnnVectorsFormat`: its flush reports the vector count there.
    #[test]
    fn the_flat_writer_holds_the_state_info_stream() {
        use crate::codecs::knn_vectors::FieldVectorWriter;
        use crate::codecs::stub::BufferedUpdates;
        use crate::index::{FieldInfos, SegmentInfo};
        use crate::store::{ByteBuffersDirectory, DefaultIOContext, Directory};
        use crate::util::Version;

        let _ = crate::codecs::register_codec("Lucene104", crate::codecs::Lucene104Codec::new());
        let directory: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let info = SegmentInfo::new(
            Arc::clone(&directory),
            Version::LATEST,
            Some(Version::LATEST),
            "_qf".to_string(),
            5,
            false,
            false,
            crate::codecs::default_codec().unwrap(),
            HashMap::new(),
            [3u8; 16],
            HashMap::new(),
            Default::default(),
        )
        .unwrap();
        let mut field_info = FieldInfo::new("v", 0);
        field_info.vector_dimension = 2;
        field_info.vector_encoding = VectorEncoding::FLOAT32;
        field_info.vector_similarity_function = VectorSimilarityFunction::EUCLIDEAN;
        let infos = FieldInfos::new(vec![field_info.clone()]).unwrap();
        let stream = Arc::new(QvecInfoStream(Mutex::new(Vec::new())));
        let state = OwnedSegmentWriteState::new(
            Arc::clone(&stream) as Arc<dyn crate::util::InfoStream>,
            Arc::clone(&directory),
            info,
            infos,
            BufferedUpdates::default(),
            Arc::new(DefaultIOContext::default()),
        );
        let format = Lucene104ScalarQuantizedVectorsFormat::new();
        let mut writer = FlatVectorsFormat::fields_writer_flat(&format, &state).unwrap();
        let FieldVectorWriter::Float(mut field_writer) =
            KnnVectorsWriter::add_field(writer.as_mut(), &field_info).unwrap()
        else {
            panic!("a float field writer");
        };
        for doc in [0, 2, 4] {
            field_writer
                .add_value(doc, vec![doc as f32, 1.0 - doc as f32])
                .unwrap();
        }
        writer.flush(5, None).unwrap();
        writer.finish().unwrap();
        writer.close().unwrap();
        assert_eq!(*stream.0.lock().unwrap(), vec!["Vectors' count:3"]);
    }
}

/// The `IOUtils` close family at the scalar-quantized vectors call sites (#308).
#[cfg(test)]
mod close_family_tests {
    use super::Lucene104ScalarQuantizedVectorsFormat;
    use crate::codecs::knn_vectors::KnnVectorsFormat;
    use crate::codecs::tests::{
        owned_write_state, read_state, rewrite_file, test_segment_info, tracking_directory,
    };
    use crate::index::FieldInfos;

    const ALL: [&str; 4] = ["_0.vemq", "_0.veq", "_0.vemf", "_0.vec"];

    fn closed_of(log: &crate::codecs::tests::CloseLog) -> Vec<String> {
        log.closed()
            .into_iter()
            .filter(|n| ALL.contains(&n.as_str()))
            .collect()
    }

    /// The writer's constructor runs `IOUtils.closeWhileHandlingException(this)`
    /// (`Lucene104ScalarQuantizedVectorsWriter.java:127-130`): `close()` is
    /// `IOUtils.close(meta, vectorData, rawVectorDelegate)`, so the `.vemq`
    /// and the raw writer it was handed close.
    #[test]
    fn a_failed_writer_constructor_closes_meta_and_the_raw_writer() {
        let (dir, _tracking, log) = tracking_directory();
        let info = test_segment_info("_0", 10);
        log.fail_open("_0.veq");
        Lucene104ScalarQuantizedVectorsFormat::new()
            .fields_writer(&owned_write_state(&dir, &info))
            .unwrap_err();
        assert_eq!(closed_of(&log), ["_0.vemq", "_0.vemf", "_0.vec"]);
    }

    /// A bad `.veq` header closes the `.veq` input
    /// (`Lucene104ScalarQuantizedVectorsReader.java:447-450`), then
    /// `IOUtils.closeWhileHandlingException(this)` closes the raw reader the
    /// constructor was handed (`Lucene104ScalarQuantizedVectorsReader.java:127-129`).
    #[test]
    fn a_failed_reader_constructor_closes_the_data_and_the_raw_reader() {
        let (dir, tracking, log) = tracking_directory();
        let info = test_segment_info("_0", 10);
        let fis = FieldInfos::default();
        let mut writer = Lucene104ScalarQuantizedVectorsFormat::new()
            .fields_writer(&owned_write_state(&dir, &info))
            .unwrap();
        writer.finish().unwrap();
        writer.close().unwrap();
        let before = closed_of(&log).len();
        rewrite_file(&tracking, "_0.veq", |bytes| bytes[6] ^= 0xff);
        Lucene104ScalarQuantizedVectorsFormat::new()
            .fields_reader(&read_state(&dir, &info, &fis))
            .unwrap_err();
        // `meta` closes as its `try`-with-resources ends, before the `.veq`
        // is opened.
        // The metadata input is closed first, by its try-with-resources.
        assert_eq!(
            closed_of(&log)[before..],
            ["_0.vemf", "_0.vemq", "_0.veq", "_0.vec"]
        );
    }
}
