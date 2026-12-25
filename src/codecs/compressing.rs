//! Generic compression engine for stored-fields and term-vectors formats.
//!
//! Ported from `org.apache.lucene.codecs.compressing`. This module provides
//! [`CompressionMode`], [`Compressor`], [`Decompressor`] and [`MatchingReaders`],
//! the shared engine used by `Lucene90CompressingStoredFieldsFormat` and
//! `Lucene90CompressingTermVectorsFormat`.
//!
//! **Divergence from Lucene 10.5.0.** Lucene declares two more modes outside
//! this package: `org.apache.lucene.codecs.lucene90.LZ4WithPresetDictCompressionMode`
//! and `DeflateWithPresetDictCompressionMode`, each a file of its own, and the
//! anonymous `SortingStoredFieldsConsumer.NO_COMPRESSION`
//! (`SortingStoredFieldsConsumer.java:42-79`). Their compressors share this
//! module's LZ4 and deflate framing helpers, so their implementations live
//! here; the public types are re-exported from
//! [`codecs::lucene90`](crate::codecs::lucene90), and the singletons Java
//! declares elsewhere are declared where Java declares them
//! ([`BEST_SPEED_MODE`](crate::codecs::lucene90::stored_fields::BEST_SPEED_MODE),
//! [`BEST_COMPRESSION_MODE`](crate::codecs::lucene90::stored_fields::BEST_COMPRESSION_MODE),
//! and `sorting_consumers::NO_COMPRESSION`). Only the location of the code
//! differs; the types, constants and bytes are Lucene's.

#![deny(unsafe_code)]

use std::sync::{Arc, LazyLock};

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};

use crate::codecs::MergeState;
use crate::error::{LuceneError, LuceneErrorKind, Result};
use crate::store::{
    array_index_out_of_bounds, read_bytes_java, ByteBuffersDataInput, ByteBuffersDataOutput,
    DataInput, DataOutput, IndexInput,
};
use crate::util::compress::{
    FastCompressionHashTable, HighCompressionHashTable, Lz4, LZ4_MAX_DISTANCE,
};
use crate::util::{java_byte_arraycopy, ArrayUtil, BytesRef};

/// A compression mode describing the speed/ratio trade-off.
///
/// Equivalent to the abstract class
/// `org.apache.lucene.codecs.compressing.CompressionMode`
/// (`CompressionMode.java:37,118,121`): a mode is anything that hands out a
/// [`Compressor`] and a matching [`Decompressor`], and a user may implement it
/// for a mode of their own. Lucene's constants are [`FAST`],
/// [`HIGH_COMPRESSION`] and [`FAST_DECOMPRESSION`].
///
/// Holders keep a mode as an `Arc<dyn CompressionMode>`, Java's reference;
/// [`same_mode`] is Java's `==` between two of them.
///
/// [`to_string`](Self::to_string) is Java's `toString()`: a mode that does
/// not override it inherits `Object.toString()`, and Lucene's own modes
/// override it exactly where Java's do.
pub trait CompressionMode: Send + Sync + std::fmt::Debug {
    /// Creates a new compressor for this mode.
    ///
    /// Equivalent to `CompressionMode.newCompressor()`.
    fn new_compressor(&self) -> Box<dyn Compressor>;

    /// Creates a new decompressor for this mode.
    ///
    /// Equivalent to `CompressionMode.newDecompressor()`.
    fn new_decompressor(&self) -> Box<dyn Decompressor>;

    /// Returns this mode's string form.
    ///
    /// Equivalent to `toString()`. The default is the `Object.toString()` a
    /// Java mode inherits when it declares none:
    /// `getClass().getName() + "@" + hex identity`, rendered by
    /// [`java_object_to_string`](crate::index::index_reader::java_object_to_string)
    /// with the implementing type's name standing in for the Java class name,
    /// since a Rust type has no Java binary name.
    fn to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string(std::any::type_name::<Self>(), self)
    }
}

/// Whether `a` and `b` are the same mode object, Java's `a == b`.
///
/// The writers compare the reader's mode with their own by reference
/// (`Lucene90CompressingStoredFieldsWriter.java:531,692`,
/// `Lucene90CompressingTermVectorsWriter.java:819,964`); the singletons below make
/// that hold for the same constant, as Java's `static final` fields do.
pub fn same_mode(a: &Arc<dyn CompressionMode>, b: &Arc<dyn CompressionMode>) -> bool {
    std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
}

/// The anonymous mode behind [`FAST`] (`CompressionMode.java:44-62`).
#[derive(Debug)]
struct FastMode;

impl CompressionMode for FastMode {
    fn new_compressor(&self) -> Box<dyn Compressor> {
        Box::new(Lz4FastCompressor::new())
    }

    fn new_decompressor(&self) -> Box<dyn Decompressor> {
        Box::new(Lz4Decompressor)
    }

    /// Equivalent to `toString()`.
    fn to_string(&self) -> String {
        "FAST".to_string()
    }
}

/// The anonymous mode behind [`HIGH_COMPRESSION`] (`CompressionMode.java:68-89`).
#[derive(Debug)]
struct HighCompressionMode;

impl CompressionMode for HighCompressionMode {
    fn new_compressor(&self) -> Box<dyn Compressor> {
        // 3 is the highest level that doesn't have lazy match evaluation;
        // 6 is the default, higher than that is just a waste of cpu.
        Box::new(DeflateCompressor::new(6))
    }

    fn new_decompressor(&self) -> Box<dyn Decompressor> {
        Box::new(DeflateDecompressor::new())
    }

    /// Equivalent to `toString()`.
    fn to_string(&self) -> String {
        "HIGH_COMPRESSION".to_string()
    }
}

/// The anonymous mode behind [`FAST_DECOMPRESSION`] (`CompressionMode.java:95-113`).
#[derive(Debug)]
struct FastDecompressionMode;

impl CompressionMode for FastDecompressionMode {
    fn new_compressor(&self) -> Box<dyn Compressor> {
        Box::new(Lz4HighCompressor::new())
    }

    fn new_decompressor(&self) -> Box<dyn Decompressor> {
        Box::new(Lz4Decompressor)
    }

    /// Equivalent to `toString()`.
    fn to_string(&self) -> String {
        "FAST_DECOMPRESSION".to_string()
    }
}

/// A compression mode that compresses and decompresses fast, at a lower ratio.
///
/// Equivalent to `CompressionMode.FAST` (`CompressionMode.java:44`): LZ4 fast
/// compressor with LZ4 decompressor.
pub static FAST: LazyLock<Arc<dyn CompressionMode>> = LazyLock::new(|| Arc::new(FastMode));

/// A compression mode that trades speed for compression ratio.
///
/// Equivalent to `CompressionMode.HIGH_COMPRESSION` (`CompressionMode.java:68`):
/// deflate compressor with deflate decompressor.
pub static HIGH_COMPRESSION: LazyLock<Arc<dyn CompressionMode>> =
    LazyLock::new(|| Arc::new(HighCompressionMode));

/// A compression mode that compresses slowly but decompresses fast.
///
/// Equivalent to `CompressionMode.FAST_DECOMPRESSION` (`CompressionMode.java:95`):
/// LZ4 high-compression compressor with LZ4 decompressor.
pub static FAST_DECOMPRESSION: LazyLock<Arc<dyn CompressionMode>> =
    LazyLock::new(|| Arc::new(FastDecompressionMode));

/// LZ4 over a preset dictionary, splitting each chunk into sub blocks.
///
/// Equivalent to `org.apache.lucene.codecs.lucene90.LZ4WithPresetDictCompressionMode`,
/// which is what `Lucene90StoredFieldsFormat` uses for
/// [`Mode::BestSpeed`](crate::codecs::lucene90::stored_fields::Mode). It is
/// **not** interchangeable with [`FAST`]: the bytes it writes have a different
/// framing, so a segment written with one cannot be read with the other.
#[derive(Debug, Default)]
#[allow(clippy::upper_case_acronyms)]
pub struct LZ4WithPresetDictCompressionMode;

impl LZ4WithPresetDictCompressionMode {
    /// Equivalent to `LZ4WithPresetDictCompressionMode()`.
    pub fn new() -> Self {
        Self
    }
}

impl CompressionMode for LZ4WithPresetDictCompressionMode {
    fn new_compressor(&self) -> Box<dyn Compressor> {
        Box::new(Lz4WithPresetDictCompressor::new())
    }

    fn new_decompressor(&self) -> Box<dyn Decompressor> {
        Box::new(Lz4WithPresetDictDecompressor::new())
    }

    /// Equivalent to `LZ4WithPresetDictCompressionMode.toString()`.
    fn to_string(&self) -> String {
        "BEST_SPEED".to_string()
    }
}

/// Raw deflate over a preset dictionary, splitting each chunk into sub blocks.
///
/// Equivalent to `org.apache.lucene.codecs.lucene90.DeflateWithPresetDictCompressionMode`,
/// which is what `Lucene90StoredFieldsFormat` uses for
/// [`Mode::BestCompression`](crate::codecs::lucene90::stored_fields::Mode).
/// It is **not** interchangeable with [`HIGH_COMPRESSION`].
#[derive(Debug, Default)]
pub struct DeflateWithPresetDictCompressionMode;

impl DeflateWithPresetDictCompressionMode {
    /// Equivalent to `DeflateWithPresetDictCompressionMode()`.
    pub fn new() -> Self {
        Self
    }
}

impl CompressionMode for DeflateWithPresetDictCompressionMode {
    fn new_compressor(&self) -> Box<dyn Compressor> {
        Box::new(DeflateWithPresetDictCompressor::new(
            DEFLATE_PRESET_DICT_LEVEL,
        ))
    }

    fn new_decompressor(&self) -> Box<dyn Decompressor> {
        Box::new(DeflateWithPresetDictDecompressor::new())
    }

    /// Equivalent to `DeflateWithPresetDictCompressionMode.toString()`.
    fn to_string(&self) -> String {
        "BEST_COMPRESSION".to_string()
    }
}

/// No compression at all: the compressor copies its input, the decompressor
/// reads the requested slice.
///
/// Equivalent to the anonymous `CompressionMode` behind
/// `SortingStoredFieldsConsumer.NO_COMPRESSION`
/// (`SortingStoredFieldsConsumer.java:42-79`), which the temporary
/// stored-fields and term-vectors formats of an index-sorted flush use, since
/// their files are read back once and deleted. The singleton is
/// `sorting_consumers::NO_COMPRESSION`.
#[derive(Debug)]
pub(crate) struct NoCompressionMode;

impl CompressionMode for NoCompressionMode {
    fn new_compressor(&self) -> Box<dyn Compressor> {
        Box::new(NoCompressionCompressor)
    }

    fn new_decompressor(&self) -> Box<dyn Decompressor> {
        Box::new(NoCompressionDecompressor)
    }

    /// The anonymous class declares no `toString()`, so `Object`'s applies;
    /// see `java_object_to_string` for the identity suffix.
    fn to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string(
            "org.apache.lucene.index.SortingStoredFieldsConsumer$1",
            self,
        )
    }
}

/// Compresses a stream of bytes.
///
/// Equivalent to `org.apache.lucene.codecs.compressing.Compressor`.
pub trait Compressor: Send + Sync + std::fmt::Debug {
    /// Compresses the content of `input` into `out`.
    ///
    /// Equivalent to `Compressor.compress(ByteBuffersDataInput, DataOutput)`
    /// (`Compressor.java:35-36`).
    fn compress(
        &mut self,
        input: &mut ByteBuffersDataInput,
        out: &mut dyn DataOutput,
    ) -> Result<()>;

    /// Closes this compressor, releasing any native resources.
    fn close(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Decompresses a stream of bytes.
///
/// Equivalent to `org.apache.lucene.codecs.compressing.Decompressor`.
pub trait Decompressor: Send + Sync + std::fmt::Debug {
    /// Decompresses bytes from `input` into `bytes`.
    ///
    /// Only the slice `[offset, offset + length)` of the original (uncompressed)
    /// stream is exposed. The implementation must ensure that `bytes.length`
    /// equals `length` after the call.
    ///
    /// Equivalent to `Decompressor.decompress(DataInput, int, int, int,
    /// BytesRef)` (`Decompressor.java:36-40`). The three lengths are Java's
    /// `int`s: a corrupt file can make any of them negative, and the
    /// decompressor then fails, or not, where Java's does. The `offset` and
    /// `length` of `bytes` hold a negative `int` in two's complement, as
    /// [`ByteArrayDataInput`](crate::store::ByteArrayDataInput) holds its
    /// position.
    fn decompress(
        &mut self,
        input: &mut dyn DataInput,
        original_length: i32,
        offset: i32,
        length: i32,
        bytes: &mut BytesRef,
    ) -> Result<()>;

    /// Returns an independent decompressor over the same algorithm, so that a
    /// cloned reader gets its own decompression state.
    ///
    /// Equivalent to the abstract `Decompressor.clone()`. Rust's [`Clone`] is
    /// not object safe, so the contract is expressed as a boxed factory method,
    /// exactly as [`IndexInput::clone_input`](crate::store::IndexInput::clone_input)
    /// expresses `IndexInput.clone()`.
    fn clone_decompressor(&self) -> Box<dyn Decompressor>;
}

/// `assert offset + length <= originalLength`, the first statement of every
/// decompressor but [`NoCompressionMode`]'s.
fn assert_within(original_length: i32, offset: i32, length: i32) -> Result<()> {
    if cfg!(debug_assertions) && offset.wrapping_add(length) > original_length {
        return Err(LuceneError::from(LuceneErrorKind::AssertionError(
            String::new(),
        )));
    }
    Ok(())
}

/// `assert minSize >= 0 : "size must be positive (got " + minSize + "): likely
/// integer overflow?"` of `ArrayUtil.grow` and `ArrayUtil.growNoCopy`.
fn assert_positive_size(min_size: i32) -> Result<()> {
    if cfg!(debug_assertions) && min_size < 0 {
        return Err(LuceneError::from(LuceneErrorKind::AssertionError(format!(
            "size must be positive (got {min_size}): likely integer overflow?"
        ))));
    }
    Ok(())
}

/// `array = ArrayUtil.growNoCopy(array, minSize)` with Java's `int` size: a
/// negative one trips the assertion, and leaves the array as it is where
/// assertions are disabled.
fn grow_no_copy(array: &mut Vec<u8>, min_size: i32) -> Result<()> {
    assert_positive_size(min_size)?;
    if (array.len() as i64) < i64::from(min_size) {
        *array = vec![0; ArrayUtil::oversize_int(min_size, 1)?];
    }
    Ok(())
}

/// `array = ArrayUtil.grow(array, minSize)` with Java's `int` size; see
/// [`grow_no_copy`].
pub(crate) fn grow(array: &mut Vec<u8>, min_size: i32) -> Result<()> {
    assert_positive_size(min_size)?;
    if (array.len() as i64) < i64::from(min_size) {
        let new_length = ArrayUtil::oversize_int(min_size, 1)?;
        array.reserve_exact(new_length - array.len());
        array.resize(new_length, 0);
    }
    Ok(())
}

/// Stores a decompressor's `bytes.offset = offset; bytes.length = length`,
/// a negative `int` in two's complement.
fn set_slice(bytes: &mut BytesRef, offset: i32, length: i32) {
    bytes.offset = offset as isize as usize;
    bytes.length = length as isize as usize;
}

/// `assert bytes.isValid()` on a slice of Java `int`s: `BytesRef.isValid`
/// throws its `IllegalStateException` for the first check that fails, a
/// negative length or offset included (`BytesRef.java:207-236`).
fn assert_valid(bytes: &BytesRef) -> Result<()> {
    if !cfg!(debug_assertions) {
        return Ok(());
    }
    let length = bytes.length as isize;
    if length < 0 {
        return Err(LuceneError::illegal_state(format!(
            "length is negative: {length}"
        )));
    }
    let offset = bytes.offset as isize;
    if length as usize <= bytes.bytes.len() && offset < 0 {
        return Err(LuceneError::illegal_state(format!(
            "offset is negative: {offset}"
        )));
    }
    bytes.is_valid()
}

// -----------------------------------------------------------------------------
// LZ4
// -----------------------------------------------------------------------------

#[derive(Default)]
struct Lz4FastCompressor {
    ht: FastCompressionHashTable,
}

impl std::fmt::Debug for Lz4FastCompressor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lz4FastCompressor").finish_non_exhaustive()
    }
}

impl Lz4FastCompressor {
    fn new() -> Self {
        Self::default()
    }
}

impl Compressor for Lz4FastCompressor {
    fn compress(
        &mut self,
        input: &mut ByteBuffersDataInput,
        out: &mut dyn DataOutput,
    ) -> Result<()> {
        // `CompressionMode.java:160-163`.
        let len = input.length();
        let mut bytes = vec![0u8; len];
        input.read_bytes(Some(&mut bytes), 0, len)?;
        Lz4::compress(&bytes, 0, len, out, &mut self.ht)
    }
}

#[derive(Default)]
struct Lz4HighCompressor {
    ht: HighCompressionHashTable,
}

impl std::fmt::Debug for Lz4HighCompressor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lz4HighCompressor").finish_non_exhaustive()
    }
}

impl Lz4HighCompressor {
    fn new() -> Self {
        Self::default()
    }
}

impl Compressor for Lz4HighCompressor {
    fn compress(
        &mut self,
        input: &mut ByteBuffersDataInput,
        out: &mut dyn DataOutput,
    ) -> Result<()> {
        // `CompressionMode.java:160-163`.
        let len = input.length();
        let mut bytes = vec![0u8; len];
        input.read_bytes(Some(&mut bytes), 0, len)?;
        Lz4::compress(&bytes, 0, len, out, &mut self.ht)
    }
}

/// The compressor of [`NoCompressionMode`]: `out.copyBytes(buffersInput,
/// buffersInput.length())`.
#[derive(Debug, Default, Clone, Copy)]
struct NoCompressionCompressor;

impl Compressor for NoCompressionCompressor {
    fn compress(
        &mut self,
        input: &mut ByteBuffersDataInput,
        out: &mut dyn DataOutput,
    ) -> Result<()> {
        // `out.copyBytes(buffersInput, buffersInput.length())`.
        let len = input.length() as i64;
        out.copy_bytes(input, len)
    }
}

/// The decompressor of [`NoCompressionMode`]: skip `offset`
/// bytes and read `length`; `originalLength` is not needed.
#[derive(Debug, Default, Clone, Copy)]
struct NoCompressionDecompressor;

impl Decompressor for NoCompressionDecompressor {
    /// Java's `clone()` returns `this`; this returns an equal copy of the unit
    /// struct.
    fn clone_decompressor(&self) -> Box<dyn Decompressor> {
        Box::new(*self)
    }

    fn decompress(
        &mut self,
        input: &mut dyn DataInput,
        _original_length: i32,
        offset: i32,
        length: i32,
        bytes: &mut BytesRef,
    ) -> Result<()> {
        grow_no_copy(&mut bytes.bytes, length)?;
        input.skip_bytes(i64::from(offset))?;
        read_bytes_java(input, &mut bytes.bytes, 0, length)?;
        set_slice(bytes, 0, length);
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct Lz4Decompressor;

impl Decompressor for Lz4Decompressor {
    /// Java's LZ4 decompressor is stateless, and its `clone()` returns `this`
    /// (`CompressionMode.java:145`); this returns an equal copy of the unit
    /// struct, which is the same thing without shared ownership.
    fn clone_decompressor(&self) -> Box<dyn Decompressor> {
        Box::new(*self)
    }

    fn decompress(
        &mut self,
        input: &mut dyn DataInput,
        original_length: i32,
        offset: i32,
        length: i32,
        bytes: &mut BytesRef,
    ) -> Result<()> {
        assert_within(original_length, offset, length)?;
        // Add 7 padding bytes; not required but may help decompression speed.
        let buffer_len = original_length.wrapping_add(7);
        if (bytes.bytes.len() as i64) < i64::from(buffer_len) {
            bytes.bytes = vec![0; ArrayUtil::oversize_int(buffer_len, 1)?];
        }
        let decompressed_length = Lz4::decompress(
            input,
            lz4_length(offset.wrapping_add(length)),
            &mut bytes.bytes,
            0,
        )?;
        // `CompressionMode.java:135-138`.
        if decompressed_length as i64 > i64::from(original_length) {
            return Err(LuceneError::corrupt_index(
                format!("Corrupted: lengths mismatch: {decompressed_length} > {original_length}"),
                input.to_java_string(),
            ));
        }
        set_slice(bytes, offset, length);
        Ok(())
    }
}

/// The `decompressedLen` argument of `LZ4.decompress`: a negative `int` decodes
/// what zero does, one token and its literals, as the loop ends once `dOff`
/// reaches `dOff + decompressedLen` (`LZ4.java:88-107`).
fn lz4_length(decompressed_len: i32) -> usize {
    decompressed_len.max(0) as usize
}

// -----------------------------------------------------------------------------
// LZ4 with a preset dictionary
// -----------------------------------------------------------------------------

/// Number of sub blocks a chunk is split into.
///
/// Equivalent to `LZ4WithPresetDictCompressionMode.NUM_SUB_BLOCKS`.
const NUM_SUB_BLOCKS: usize = 10;

/// The dictionary is about this many times smaller than a sub block.
///
/// Equivalent to `LZ4WithPresetDictCompressionMode.DICT_SIZE_FACTOR`.
const DICT_SIZE_FACTOR: usize = 2;

/// Compresses a chunk as a dictionary plus [`NUM_SUB_BLOCKS`] sub blocks, each
/// LZ4-compressed against that dictionary.
///
/// Equivalent to `LZ4WithPresetDictCompressionMode.LZ4WithPresetDictCompressor`.
///
/// The layout it writes is: the dictionary length, the block length, one
/// `vInt` per compressed block (the dictionary first), and finally every
/// compressed block back to back. Writing all the lengths before all the data
/// is what lets the decompressor skip straight to the blocks it needs.
struct Lz4WithPresetDictCompressor {
    compressed: ByteBuffersDataOutput,
    hash_table: FastCompressionHashTable,
    buffer: Vec<u8>,
}

impl std::fmt::Debug for Lz4WithPresetDictCompressor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lz4WithPresetDictCompressor")
            .finish_non_exhaustive()
    }
}

impl Lz4WithPresetDictCompressor {
    fn new() -> Self {
        Self {
            compressed: ByteBuffersDataOutput::new_resettable_instance(),
            hash_table: FastCompressionHashTable::new(),
            buffer: Vec::new(),
        }
    }

    /// Compresses `buffer[dict_len..dict_len + len]` against
    /// `buffer[0..dict_len]` and writes the resulting length to `out`.
    fn do_compress(&mut self, dict_len: usize, len: usize, out: &mut dyn DataOutput) -> Result<()> {
        let before = self.compressed.size();
        Lz4::compress_with_dictionary(
            &self.buffer,
            0,
            dict_len,
            len,
            &mut self.compressed,
            &mut self.hash_table,
        )?;
        // `out.writeVInt(Math.toIntExact(compressed.size() - prevCompressedSize))`
        // (`LZ4WithPresetDictCompressionMode.java:169`).
        let written = crate::error::to_int_exact((self.compressed.size() - before) as i64)?;
        out.write_v_int(written)
    }
}

impl Compressor for Lz4WithPresetDictCompressor {
    fn compress(
        &mut self,
        input: &mut ByteBuffersDataInput,
        out: &mut dyn DataOutput,
    ) -> Result<()> {
        // `len = buffersInput.length() - buffersInput.position()`; the bytes
        // are read up front instead of block by block, which consumes the
        // same bytes in the same order.
        let len = input.length() - input.position();
        let mut bytes = vec![0u8; len];
        input.read_bytes(Some(&mut bytes), 0, len)?;
        let dict_length =
            std::cmp::min(LZ4_MAX_DISTANCE, len / (NUM_SUB_BLOCKS * DICT_SIZE_FACTOR));
        let block_length = (len - dict_length).div_ceil(NUM_SUB_BLOCKS);
        self.buffer.clear();
        self.buffer.resize(dict_length + block_length, 0);
        // `int` lengths in Java, which never exceed a chunk.
        out.write_v_int(dict_length as i32)?;
        out.write_v_int(block_length as i32)?;

        self.compressed.reset()?;
        // The dictionary first, compressed against nothing.
        self.buffer[..dict_length].copy_from_slice(&bytes[..dict_length]);
        self.do_compress(0, dict_length, out)?;

        // Then every sub block, compressed against the dictionary.
        let mut start = dict_length;
        while start < len {
            let l = std::cmp::min(block_length, len - start);
            self.buffer[dict_length..dict_length + l].copy_from_slice(&bytes[start..start + l]);
            self.do_compress(dict_length, l, out)?;
            start += block_length;
        }

        // Only the lengths have been written so far; the data follows.
        self.compressed.copy_to(out)
    }
}

/// Reads back what [`Lz4WithPresetDictCompressor`] wrote, decompressing only
/// the sub blocks that intersect the requested interval.
///
/// Equivalent to
/// `LZ4WithPresetDictCompressionMode.LZ4WithPresetDictDecompressor`.
#[derive(Debug, Default)]
pub(crate) struct Lz4WithPresetDictDecompressor {
    compressed_lengths: Vec<i32>,
    buffer: Vec<u8>,
}

impl Lz4WithPresetDictDecompressor {
    /// Equivalent to `new LZ4WithPresetDictDecompressor()`.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Reads the per-block compressed lengths and returns how many blocks the
    /// chunk holds.
    ///
    /// Equivalent to `LZ4WithPresetDictDecompressor.readCompressedLengths`
    /// (`LZ4WithPresetDictCompressionMode.java:73-86`).
    fn read_compressed_lengths<I: DataInput + ?Sized>(
        &mut self,
        input: &mut I,
        original_length: i32,
        dict_length: i32,
        block_length: i32,
    ) -> Result<usize> {
        input.read_v_int()?; // compressed length of the dictionary, unused
                             // `originalLength / blockLength`: the JVM's `ArithmeticException`
                             // for a zero block length.
        if block_length == 0 {
            return Err(LuceneError::from(LuceneErrorKind::Arithmetic(
                "/ by zero".to_string(),
            )));
        }
        let mut total_length = dict_length;
        let mut count = 0;
        // `ArrayUtil.growNoCopy(compressedLengths, originalLength / blockLength
        // + 1)`, which over-allocates as `ArrayUtil.oversize` does.
        let capacity = original_length.wrapping_div(block_length).wrapping_add(1);
        assert_positive_size(capacity)?;
        if (self.compressed_lengths.len() as i64) < i64::from(capacity) {
            self.compressed_lengths = vec![0; ArrayUtil::oversize_int(capacity, 4)?];
        }
        while total_length < original_length {
            // `compressedLengths[i++] = in.readVInt()`: the length is read
            // before the store is checked.
            let compressed_length = input.read_v_int()?;
            let length = self.compressed_lengths.len();
            *self
                .compressed_lengths
                .get_mut(count)
                .ok_or_else(|| array_index_out_of_bounds(count as i64, length))? =
                compressed_length;
            count += 1;
            total_length = total_length.wrapping_add(block_length);
        }
        Ok(count)
    }
}

impl Decompressor for Lz4WithPresetDictDecompressor {
    /// Equivalent to `LZ4WithPresetDictDecompressor.clone()`, which is
    /// `new LZ4WithPresetDictDecompressor()` — a fresh instance with empty
    /// scratch buffers, not a copy of this one's.
    fn clone_decompressor(&self) -> Box<dyn Decompressor> {
        Box::new(Self::new())
    }

    fn decompress(
        &mut self,
        input: &mut dyn DataInput,
        original_length: i32,
        offset: i32,
        length: i32,
        bytes: &mut BytesRef,
    ) -> Result<()> {
        self.decompress_from(input, original_length, offset, length, bytes)
    }
}

impl Lz4WithPresetDictDecompressor {
    /// [`Decompressor::decompress`] from an `IndexInput`, the
    /// `fieldsStream` of a stored-fields reader of [`BEST_SPEED_MODE`].
    ///
    /// **Internal deviation from Lucene 10.6.1, no observable difference.**
    /// Java decodes with `fieldsStream.readByte()`/`readShort()`/`readBytes()`
    /// calls the JIT inlines; through `&mut dyn DataInput` each is a dynamic
    /// call, which made `Warm` LZ4-dispatch-bound (rmp #676). When `input` is
    /// memory-mapped, the chunk is decoded from a [`MappedDataInput`] over
    /// its bytes, statically dispatched: the same bytes, at the same
    /// positions, with Java's position accounting, falling back to `input`
    /// itself for the first read the bytes cannot serve, so `input` consumes
    /// exactly what Java's `LZ4.decompress` consumes, valid or corrupt, and
    /// raises what Java raises.
    ///
    /// [`BEST_SPEED_MODE`]: crate::codecs::lucene90::stored_fields::BEST_SPEED_MODE
    pub(crate) fn decompress_index_input(
        &mut self,
        input: &mut dyn IndexInput,
        original_length: i32,
        offset: i32,
        length: i32,
        bytes: &mut BytesRef,
    ) -> Result<()> {
        let Some((segment, base)) = MappedDataInput::segment_of(input) else {
            return self.decompress_from(input, original_length, offset, length, bytes);
        };
        let mut mapped = MappedDataInput::new(segment.bytes(), base, input);
        let outcome = self.decompress_from(&mut mapped, original_length, offset, length, bytes);
        let finished = mapped.finish();
        outcome.and(finished)
    }

    /// `LZ4WithPresetDictDecompressor.decompress`, over any input.
    fn decompress_from<I: Lz4Window + ?Sized>(
        &mut self,
        input: &mut I,
        original_length: i32,
        offset: i32,
        length: i32,
        bytes: &mut BytesRef,
    ) -> Result<()> {
        assert_within(original_length, offset, length)?;
        if length == 0 {
            bytes.length = 0;
            return Ok(());
        }

        let dict_length = input.read_v_int()?;
        let block_length = input.read_v_int()?;

        let num_blocks =
            self.read_compressed_lengths(input, original_length, dict_length, block_length)?;

        grow_no_copy(&mut self.buffer, dict_length.wrapping_add(block_length))?;

        // The dictionary is needed by every block, so it is always read.
        if Lz4::decompress_with(
            input,
            lz4_length(dict_length),
            &mut self.buffer,
            0,
            I::lz4_window,
        )? as i64
            != i64::from(dict_length)
        {
            // `LZ4WithPresetDictCompressionMode.java:105-107`: a negative
            // length is caught here too.
            return Err(LuceneError::corrupt_index(
                "Illegal dict length",
                input.to_java_string(),
            ));
        }

        let end = offset.wrapping_add(length);
        let mut bytes_length: i32 = 0;
        let mut offset_in_block = dict_length;
        let mut offset_in_bytes_ref = offset;
        if offset >= dict_length {
            offset_in_bytes_ref = offset_in_bytes_ref.wrapping_sub(dict_length);
            // Skip the blocks that end before the interval starts.
            let mut bytes_to_skip: i32 = 0;
            for &compressed_length in &self.compressed_lengths[..num_blocks] {
                if offset_in_block.wrapping_add(block_length) >= offset {
                    break;
                }
                bytes_to_skip = bytes_to_skip.wrapping_add(compressed_length);
                offset_in_block = offset_in_block.wrapping_add(block_length);
                offset_in_bytes_ref = offset_in_bytes_ref.wrapping_sub(block_length);
            }
            input.skip_bytes(i64::from(bytes_to_skip))?;
        } else {
            // The dictionary itself holds bytes the caller asked for.
            grow_no_copy(&mut bytes.bytes, dict_length)?;
            java_byte_arraycopy(&self.buffer, 0, &mut bytes.bytes, 0, dict_length)?;
            bytes_length = dict_length;
        }

        if offset_in_block < end {
            grow(
                &mut bytes.bytes,
                bytes_length.wrapping_add(end).wrapping_sub(offset_in_block),
            )?;
        }
        while offset_in_block < end {
            let to_decompress = std::cmp::min(block_length, end.wrapping_sub(offset_in_block));
            Lz4::decompress_with(
                input,
                lz4_length(to_decompress),
                &mut self.buffer,
                // Not negative: the dictionary has been decoded to this length.
                dict_length as usize,
                I::lz4_window,
            )?;
            java_byte_arraycopy(
                &self.buffer,
                dict_length,
                &mut bytes.bytes,
                bytes_length,
                to_decompress,
            )?;
            bytes_length = bytes_length.wrapping_add(to_decompress);
            offset_in_block = offset_in_block.wrapping_add(block_length);
        }

        set_slice(bytes, offset_in_bytes_ref, length);
        assert_valid(bytes)
    }
}

/// A [`DataInput`] over the memory-mapped bytes of an [`IndexInput`] from its
/// file pointer, used by
/// [`Lz4WithPresetDictDecompressor::decompress_index_input`].
///
/// Every read takes the bytes at the logical position, which starts at the
/// input's file pointer and advances exactly as the input's would. The first
/// read (or skip) the bytes cannot serve — past their end, a `None` array, an
/// out-of-range destination — seeks the input to the logical position and is
/// delegated to it, as is every read after it, so the input raises its own
/// error at Java's position. [`finish`](Self::finish) leaves the input at the
/// logical position. The arena is checked open when the bytes are taken
/// (`segmentSliceOrNull`); the mapping itself is reference-counted, so a read
/// can never touch unmapped memory.
/// `LZ4.decompress(input, len, dest, 0)` over an [`IndexInput`]: the
/// memory-mapped bytes from the input's file pointer are read directly through
/// a [`MappedDataInput`] when the input lends them, otherwise every read goes
/// through the input. The decompressed bytes, the returned offset, the input's
/// final file pointer and every error are those of
/// [`Lz4::decompress`] over the input itself.
pub(crate) fn lz4_decompress_index_input(
    input: &mut dyn IndexInput,
    len: usize,
    dest: &mut [u8],
) -> Result<usize> {
    let Some((segment, base)) = MappedDataInput::segment_of(input) else {
        return Lz4::decompress(input, len, dest, 0);
    };
    let mut mapped = MappedDataInput::new(segment.bytes(), base, input);
    let outcome = Lz4::decompress_with(
        &mut mapped,
        len,
        dest,
        0,
        <MappedDataInput<'_> as Lz4Window>::lz4_window,
    );
    let finished = mapped.finish();
    outcome.and_then(|end| finished.map(|()| end))
}

/// An input [`Lz4::decompress_with`] can ask for its unread bytes, so that
/// short literal runs are copied in one fixed 16-byte move.
trait Lz4Window: DataInput {
    /// The bytes from the input's position on, or `None` when it cannot lend
    /// them (then every read goes through the input, as in Java).
    fn lz4_window(&self) -> Option<&[u8]> {
        None
    }
}

impl Lz4Window for dyn DataInput + '_ {}

impl Lz4Window for dyn IndexInput + '_ {}

impl Lz4Window for MappedDataInput<'_> {
    fn lz4_window(&self) -> Option<&[u8]> {
        if self.delegated {
            None
        } else {
            self.bytes.get(self.pos..)
        }
    }
}

pub(crate) struct MappedDataInput<'a> {
    bytes: &'a [u8],
    pos: usize,
    /// The input's file pointer at `bytes[0]`.
    base: i64,
    input: &'a mut dyn IndexInput,
    /// Whether reads now go to `input`, which is then at the logical position.
    delegated: bool,
}

impl<'a> MappedDataInput<'a> {
    /// The mapped bytes of `input` from its file pointer to its end, with that
    /// file pointer; `None` when `input` is not memory-mapped in one segment
    /// over that range, or refuses the request.
    pub(crate) fn segment_of(input: &dyn IndexInput) -> Option<(crate::store::MemorySegment, i64)> {
        let base = input.file_pointer().ok()?;
        let segment = input
            .as_memory_segment_access_input()?
            .segment_slice_or_null(base, input.length().checked_sub(base)?)
            .ok()??;
        Some((segment, base))
    }

    pub(crate) fn new(bytes: &'a [u8], base: i64, input: &'a mut dyn IndexInput) -> Self {
        Self {
            bytes,
            pos: 0,
            base,
            input,
            delegated: false,
        }
    }

    /// The `n` bytes at the logical position, advancing past them, or `None`
    /// when reads go (or must now go) to `input`.
    #[inline]
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.delegated {
            return None;
        }
        let bytes: &'a [u8] = self.bytes;
        let window = bytes.get(self.pos..self.pos.checked_add(n)?)?;
        self.pos += n;
        Some(window)
    }

    /// Hands every further read to `input`, positioned where this one is.
    #[cold]
    fn delegate(&mut self) -> Result<&mut dyn IndexInput> {
        if !self.delegated {
            self.input.seek(self.base + self.pos as i64)?;
            self.delegated = true;
        }
        Ok(&mut *self.input)
    }

    /// `getFilePointer()` of the input: the logical position.
    #[inline]
    pub(crate) fn file_pointer(&self) -> Result<i64> {
        if self.delegated {
            self.input.file_pointer()
        } else {
            Ok(self.base + self.pos as i64)
        }
    }

    /// Leaves `input` at the logical position.
    pub(crate) fn finish(self) -> Result<()> {
        if self.delegated {
            Ok(())
        } else {
            self.input.seek(self.base + self.pos as i64)
        }
    }

    /// `GroupVIntUtil.readGroupVInts(in, dst, limit)`
    /// (`GroupVIntUtil.java:43-51`) over this input, statically dispatched.
    ///
    /// Each group takes Lucene's branch-less path of `readGroupVInt`
    /// (`GroupVIntUtil.java:75-90`, [`GroupVIntUtil::read_group_vint_absolute`])
    /// when at least four whole ints follow the flag byte, as Java does for an
    /// input that is a `RandomAccessInput` and an `IndexInput`: the mapped
    /// bytes reach the input's end, so `bytes.len() - pos` is Java's
    /// `iin.length() - pos`. Otherwise the group goes through Java's
    /// fall-through path, and the tail through `readVInt`.
    ///
    /// [`GroupVIntUtil::read_group_vint_absolute`]: crate::util::GroupVIntUtil::read_group_vint_absolute
    #[inline]
    pub(crate) fn read_group_vints(&mut self, dst: &mut [i32], limit: usize) -> Result<()> {
        let mut i = 0;
        while i + 4 <= limit {
            if !self.delegated {
                let bytes: &'a [u8] = self.bytes;
                if let Some(&flag) = bytes.get(self.pos) {
                    let pos = self.pos + 1;
                    if bytes.len() - pos >= 4 * 4 {
                        self.pos = crate::util::GroupVIntUtil::read_group_vint_absolute(
                            bytes, pos, flag, dst, i,
                        );
                        i += 4;
                        continue;
                    }
                }
            }
            crate::util::GroupVIntUtil::read_group_vint_input(self, dst, i)?;
            i += 4;
        }
        while i < limit {
            dst[i] = self.read_v_int()?;
            i += 1;
        }
        Ok(())
    }

    /// `DataInput.readVInt()` (`DataInput.java:127-135`) through
    /// [`read_byte`](DataInput::read_byte), for the cases the inline fast path
    /// of [`read_v_int`](DataInput::read_v_int) leaves: fewer than five
    /// mapped bytes left, reads delegated to the input, or a malformed varint
    /// longer than five bytes.
    /// `DataInput.readVLong()` (`DataInput.java:180-199`) through
    /// [`read_byte`](DataInput::read_byte), for the cases the inline fast path
    /// of [`read_v_long`](DataInput::read_v_long) leaves.
    #[cold]
    #[inline(never)]
    fn read_v_long_slow(&mut self) -> Result<i64> {
        let mut b = self.read_byte()? as i64;
        let mut i = b & 0x7F;
        let mut shift = 0u32;
        while (b & 0x80) != 0 {
            b = self.read_byte()? as i64;
            shift += 7;
            i |= (b & 0x7F_i64).wrapping_shl(shift);
        }
        Ok(i)
    }

    #[cold]
    #[inline(never)]
    fn read_v_int_slow(&mut self) -> Result<i32> {
        let mut b = self.read_byte()? as i32;
        let mut i = b & 0x7F;
        let mut shift = 0u32;
        while (b & 0x80) != 0 {
            b = self.read_byte()? as i32;
            shift += 7;
            i |= (b & 0x7F).wrapping_shl(shift);
        }
        Ok(i)
    }
}

impl DataInput for MappedDataInput<'_> {
    fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
        self.input.to_java_string()
    }

    #[inline]
    fn read_byte(&mut self) -> Result<u8> {
        // PERF: one bounds check for the byte LZ4 reads per token and per
        // length byte, without `take`'s range arithmetic.
        if !self.delegated {
            if let Some(&b) = self.bytes.get(self.pos) {
                self.pos += 1;
                return Ok(b);
            }
        }
        self.delegate()?.read_byte()
    }

    #[inline]
    fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
        if let Some(b) = b {
            if let Some(dst) = offset
                .checked_add(len)
                .and_then(|end| b.get_mut(offset..end))
            {
                if let Some(window) = self.take(len) {
                    dst.copy_from_slice(window);
                    return Ok(());
                }
            }
            return self.delegate()?.read_bytes(Some(b), offset, len);
        }
        self.delegate()?.read_bytes(None, offset, len)
    }

    fn read_bytes_out_of_range(&mut self, b: &mut [u8], offset: i32, len: i32) -> Result<()> {
        self.delegate()?.read_bytes_out_of_range(b, offset, len)
    }

    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
        if let Ok(n) = usize::try_from(num_bytes) {
            if self.take(n).is_some() {
                return Ok(());
            }
        }
        self.delegate()?.skip_bytes(num_bytes)
    }

    /// `DataInput.readVInt()` (`DataInput.java:127-135`).
    ///
    /// PERF (rmp #691, F22-5-5/F22-5-11): a varint of at most five bytes is
    /// decoded from the mapped bytes in place, so the stored-fields chunk
    /// header and the postings tails read it without a call; the same bytes
    /// give the same value, and every other case goes through the byte loop.
    #[inline(always)]
    fn read_v_int(&mut self) -> Result<i32> {
        if !self.delegated {
            if let Some(&[b0, b1, b2, b3, b4]) = self
                .bytes
                .get(self.pos..)
                .and_then(|rest| rest.first_chunk::<5>())
            {
                let mut i = (b0 & 0x7F) as i32;
                let mut n = 1;
                if b0 & 0x80 != 0 {
                    i |= ((b1 & 0x7F) as i32) << 7;
                    n = 2;
                    if b1 & 0x80 != 0 {
                        i |= ((b2 & 0x7F) as i32) << 14;
                        n = 3;
                        if b2 & 0x80 != 0 {
                            i |= ((b3 & 0x7F) as i32) << 21;
                            n = 4;
                            if b3 & 0x80 != 0 {
                                if b4 & 0x80 != 0 {
                                    return self.read_v_int_slow();
                                }
                                // `(b & 0x7F) << 28`: Java's `int` shift
                                // drops the bits past 32.
                                i |= ((b4 & 0x7F) as i32).wrapping_shl(28);
                                n = 5;
                            }
                        }
                    }
                }
                self.pos += n;
                return Ok(i);
            }
        }
        self.read_v_int_slow()
    }

    /// `DataInput.readVLong()` (`DataInput.java:180-199`).
    ///
    /// PERF (rmp #691, F22-5-5): a varint of at most nine bytes is decoded
    /// from the mapped bytes in place (the postings skip entries); the same
    /// bytes give the same value, and every other case goes through the byte
    /// loop.
    #[inline(always)]
    fn read_v_long(&mut self) -> Result<i64> {
        if !self.delegated {
            if let Some(rest) = self.bytes.get(self.pos..) {
                let mut i = 0i64;
                let mut shift = 0u32;
                for (k, &b) in rest.iter().take(9).enumerate() {
                    i |= ((b & 0x7F) as i64).wrapping_shl(shift);
                    if b & 0x80 == 0 {
                        self.pos += k + 1;
                        return Ok(i);
                    }
                    shift += 7;
                }
            }
        }
        self.read_v_long_slow()
    }

    #[inline]
    fn read_short(&mut self) -> Result<i16> {
        // PERF: the match offset LZ4 reads per sequence, as one fixed-size
        // load.
        if !self.delegated {
            if let Some(&pair) = self
                .bytes
                .get(self.pos..)
                .and_then(|rest| rest.first_chunk::<2>())
            {
                self.pos += 2;
                return Ok(i16::from_le_bytes(pair));
            }
        }
        self.delegate()?.read_short()
    }

    #[inline]
    fn read_int(&mut self) -> Result<i32> {
        match self
            .take(4)
            .and_then(|window| <[u8; 4]>::try_from(window).ok())
        {
            Some(window) => Ok(i32::from_le_bytes(window)),
            None => self.delegate()?.read_int(),
        }
    }

    #[inline]
    fn read_long(&mut self) -> Result<i64> {
        match self
            .take(8)
            .and_then(|window| <[u8; 8]>::try_from(window).ok())
        {
            Some(window) => Ok(i64::from_le_bytes(window)),
            None => self.delegate()?.read_long(),
        }
    }
}

// -----------------------------------------------------------------------------
// Deflate
// -----------------------------------------------------------------------------

/// Compression level of the deflate preset-dictionary mode.
///
/// Lucene fixes level 6 — `DeflateWithPresetDictCompressionMode.java:55`, whose
/// comment reads "6 is the default, higher than that is just a waste of cpu" —
/// and that is exactly what this port uses when it is built against the C zlib
/// (`--features zlib-c`), where it is also what byte identity requires.
///
/// The default backend, `zlib-rs`, is a port of **zlib-ng**, whose level to
/// strategy table is not zlib's, and at level 6 it compresses redundant text
/// roughly twice as badly — which is precisely the input this mode exists for.
/// Measured on this machine, total bytes for one chunk framed exactly as this
/// mode frames it (`best of five`, release build):
///
/// | corpus | C zlib L6 | zlib-rs L6 | zlib-rs L7 |
/// | --- | --- | --- | --- |
/// | 620 016 B of repeated prose | 2 421 B @ 320 MB/s | 4 661 B @ 2 205 MB/s | 2 419 B @ 645 MB/s |
/// | 620 008 B of mixed text | 24 358 B @ 112 MB/s | 24 739 B @ 156 MB/s | 24 398 B @ 85 MB/s |
///
/// Level 7 is therefore the level at which `zlib-rs` reaches the ratio Lucene
/// gets from zlib at level 6 — within 0.2% on both corpora, and at twice the
/// throughput on the redundant one. Levels 8 and 9 buy nothing: on the mixed
/// corpus they are *worse* than 7 (24 414 B and 24 427 B) for two to six times
/// the CPU. The level is a property of the encoder, never of the format: a
/// reader never learns which level produced a stream, so the two backends
/// remain mutually readable.
#[cfg(not(feature = "zlib-c"))]
const DEFLATE_PRESET_DICT_LEVEL: u32 = 7;

/// Compression level of the deflate preset-dictionary mode: Lucene's own, used
/// when this crate is built against the C zlib. See the `zlib-rs` variant of
/// this constant for why the default backend differs.
#[cfg(feature = "zlib-c")]
const DEFLATE_PRESET_DICT_LEVEL: u32 = 6;

/// The dictionary of the deflate preset-dictionary mode is about this many
/// times smaller than a sub block.
///
/// Equivalent to `DeflateWithPresetDictCompressionMode.DICT_SIZE_FACTOR`. Note
/// that it differs from the LZ4 mode's factor of 2.
const DEFLATE_DICT_SIZE_FACTOR: usize = 6;

/// Deflates `input` in full and leaves the compressed bytes in `scratch`.
///
/// Equivalent to the `setInput` / `finish` / `deflate` loop Lucene runs in
/// `CompressionMode.DeflateCompressor.compress` and in
/// `DeflateWithPresetDictCompressionMode.DeflateWithPresetDictCompressor.doCompress`.
/// The caller must have reset `compressor` — and set its dictionary, when the
/// block needs one — beforehand.
fn deflate_to(compressor: &mut Compress, input: &[u8], scratch: &mut Vec<u8>) -> Result<()> {
    scratch.clear();
    scratch.reserve(64.max(input.len() / 2 + 16));
    loop {
        if scratch.len() == scratch.capacity() {
            // `compress_vec` only writes into spare capacity, so it must exist.
            scratch.reserve(scratch.capacity().max(64));
        }
        let consumed = compressor.total_in() as usize;
        let produced = compressor.total_out();
        let status = compressor
            .compress_vec(&input[consumed..], scratch, FlushCompress::Finish)
            .map_err(|error| {
                LuceneError::unchecked("java.lang.InternalError", error.to_string())
            })?;
        if status == Status::StreamEnd {
            return Ok(());
        }
        if compressor.total_in() as usize == consumed && compressor.total_out() == produced {
            return Err(LuceneError::unchecked(
                "java.lang.InternalError",
                "deflate made no progress and did not finish",
            ));
        }
    }
}

/// Writes one deflate-compressed block as Lucene frames it: a `vInt` length
/// followed by exactly that many bytes.
///
/// A zero-length block is written as a bare `vInt(0)` with no payload, matching
/// `doCompress`'s early return.
fn write_deflate_block(
    compressor: &mut Compress,
    input: &[u8],
    scratch: &mut Vec<u8>,
    out: &mut dyn DataOutput,
) -> Result<()> {
    if input.is_empty() {
        return out.write_v_int(0);
    }
    deflate_to(compressor, input, scratch)?;
    // `out.writeVInt(compressedLength)`, an `int` in Java.
    out.write_v_int(scratch.len() as i32)?;
    out.write_bytes(scratch, 0, scratch.len())
}

/// Reads the `compressedLength` bytes of one deflate block into `compressed`,
/// followed by the extra zero "dummy byte" Lucene appends "for compliance"
/// with the raw inflater contract (`CompressionMode.java:214-220`,
/// `DeflateWithPresetDictCompressionMode.java:84-89`). Returns the padded
/// length handed to `Inflater.setInput`.
fn read_compressed_block(
    input: &mut dyn DataInput,
    compressed: &mut Vec<u8>,
    compressed_length: i32,
) -> Result<usize> {
    let padded_length = compressed_length.wrapping_add(1);
    grow_no_copy(compressed, padded_length)?;
    read_bytes_java(input, compressed, 0, compressed_length)?;
    // `compressed[compressedLength] = 0`.
    let length = compressed.len();
    *usize::try_from(compressed_length)
        .ok()
        .and_then(|index| compressed.get_mut(index))
        .ok_or_else(|| array_index_out_of_bounds(i64::from(compressed_length), length))? = 0;
    Ok(padded_length as usize)
}

/// One `Inflater.inflate(b, off, len)` call over the whole padded input,
/// followed by the `finished()` check every Lucene deflate decompressor makes.
/// Returns the number of bytes inflated into `out` (`len` is `out.len()`).
///
/// The JDK's `Inflater.inflate` runs a single zlib `inflate` pass, which
/// consumes input and fills `out` until the stream ends or either runs out;
/// a single `Decompress::decompress` call is that pass. A zlib data error is
/// Java's `DataFormatException(strm->msg)`, which the callers wrap as `new
/// IOException(e)` (message `e.toString()`).
///
/// # Errors
///
/// The `IOException` above, and `CorruptIndexException("Invalid decoder
/// state: needsInput=" + needsInput() + ", needsDict=" + needsDictionary(),
/// in)` when the stream did not finish (`CompressionMode.java:231-237`,
/// `DeflateWithPresetDictCompressionMode.java:96-102`). `needsInput()` is
/// whether the whole input was consumed; `needsDictionary()` is `false`,
/// since a raw (`nowrap`) inflater never asks for one.
fn java_inflate(
    decompressor: &mut Decompress,
    compressed: &[u8],
    out: &mut [u8],
    input: &dyn DataInput,
) -> Result<usize> {
    let in_before = decompressor.total_in();
    let out_before = decompressor.total_out();
    let status = decompressor
        .decompress(compressed, out, FlushDecompress::Sync)
        .map_err(|error| {
            let message = match error.message() {
                Some(msg) => format!("java.util.zip.DataFormatException: {msg}"),
                None => "java.util.zip.DataFormatException".to_string(),
            };
            LuceneError::from(LuceneErrorKind::Io(std::io::Error::other(message)))
        })?;
    let produced = (decompressor.total_out() - out_before) as usize;
    if status != Status::StreamEnd {
        let needs_input = (decompressor.total_in() - in_before) as usize == compressed.len();
        return Err(LuceneError::corrupt_index(
            format!("Invalid decoder state: needsInput={needs_input}, needsDict=false"),
            input.to_java_string(),
        ));
    }
    Ok(produced)
}

/// Deflates a whole chunk in one raw-deflate stream.
///
/// Equivalent to `CompressionMode.DeflateCompressor`. Lucene builds its
/// `Deflater` with `new Deflater(level, true)` — the `true` means **no zlib
/// wrapper** — so the bytes are a bare RFC 1951 stream, not RFC 1950.
///
/// This one keeps Lucene's level 6 on every backend: no format in Lucene 10.5.0
/// selects [`HIGH_COMPRESSION`] — only `FAST`, from
/// `Lucene90TermVectorsFormat.java:170` — so it writes no index file this port
/// produces, and the faithful constant is the useful one.
#[derive(Debug)]
struct DeflateCompressor {
    compressor: Compress,
    scratch: Vec<u8>,
}

impl DeflateCompressor {
    fn new(level: u32) -> Self {
        Self {
            compressor: Compress::new(Compression::new(level), false),
            scratch: Vec::new(),
        }
    }
}

impl Compressor for DeflateCompressor {
    fn compress(
        &mut self,
        input: &mut ByteBuffersDataInput,
        out: &mut dyn DataOutput,
    ) -> Result<()> {
        // `CompressionMode.java:268-271`.
        let len = input.length();
        let mut bytes = vec![0u8; len];
        input.read_bytes(Some(&mut bytes), 0, len)?;
        self.compressor.reset();
        write_deflate_block(&mut self.compressor, &bytes, &mut self.scratch, out)
    }
}

/// Inflates what [`DeflateCompressor`] wrote.
///
/// Equivalent to `CompressionMode.DeflateDecompressor`, which uses
/// `new Inflater(true)` — raw inflate.
#[derive(Debug)]
struct DeflateDecompressor {
    decompressor: Decompress,
    compressed: Vec<u8>,
}

impl DeflateDecompressor {
    fn new() -> Self {
        Self {
            decompressor: Decompress::new(false),
            compressed: Vec::new(),
        }
    }
}

impl Decompressor for DeflateDecompressor {
    /// Equivalent to `DeflateDecompressor.clone()`, which is
    /// `new DeflateDecompressor()`.
    fn clone_decompressor(&self) -> Box<dyn Decompressor> {
        Box::new(Self::new())
    }

    fn decompress(
        &mut self,
        input: &mut dyn DataInput,
        original_length: i32,
        offset: i32,
        length: i32,
        bytes: &mut BytesRef,
    ) -> Result<()> {
        assert_within(original_length, offset, length)?;
        if length == 0 {
            bytes.length = 0;
            return Ok(());
        }
        // `CompressionMode.java:211-243`.
        let compressed_length = input.read_v_int()?;
        let padded_length = read_compressed_block(input, &mut self.compressed, compressed_length)?;
        // A fresh `new Inflater(true)` per call.
        self.decompressor.reset(false);
        bytes.offset = 0;
        bytes.length = 0;
        grow_no_copy(&mut bytes.bytes, original_length)?;
        // `Inflater.inflate(b, 0, originalLength)` checks its range: only a
        // negative length can fail it.
        let capacity = bytes.bytes.len();
        let out = usize::try_from(original_length)
            .ok()
            .and_then(|length| bytes.bytes.get_mut(..length))
            .ok_or_else(|| {
                LuceneError::unchecked(
                    "java.lang.ArrayIndexOutOfBoundsException",
                    format!("Range [0, 0 + {original_length}) out of bounds for length {capacity}"),
                )
            })?;
        bytes.length = java_inflate(
            &mut self.decompressor,
            &self.compressed[..padded_length],
            out,
            input,
        )?;
        if bytes.length as i64 != i64::from(original_length) {
            return Err(LuceneError::corrupt_index(
                format!("Lengths mismatch: {} != {original_length}", bytes.length),
                input.to_java_string(),
            ));
        }
        set_slice(bytes, offset, length);
        Ok(())
    }
}

// -----------------------------------------------------------------------------
// Deflate with a preset dictionary
// -----------------------------------------------------------------------------

/// Compresses a chunk as a dictionary plus [`NUM_SUB_BLOCKS`] sub blocks, each
/// raw-deflated against that dictionary.
///
/// Equivalent to
/// `DeflateWithPresetDictCompressionMode.DeflateWithPresetDictCompressor`.
///
/// Unlike the LZ4 preset-dictionary mode, every block is written as
/// `vInt length` immediately followed by its own bytes; there is no separate
/// length section up front.
#[derive(Debug)]
struct DeflateWithPresetDictCompressor {
    compressor: Compress,
    scratch: Vec<u8>,
    buffer: Vec<u8>,
}

impl DeflateWithPresetDictCompressor {
    fn new(level: u32) -> Self {
        Self {
            compressor: Compress::new(Compression::new(level), false),
            scratch: Vec::new(),
            buffer: Vec::new(),
        }
    }
}

impl Compressor for DeflateWithPresetDictCompressor {
    fn compress(
        &mut self,
        input: &mut ByteBuffersDataInput,
        out: &mut dyn DataOutput,
    ) -> Result<()> {
        // `len = buffersInput.length() - buffersInput.position()`; the bytes
        // are read up front instead of block by block, which consumes the
        // same bytes in the same order.
        let len = input.length() - input.position();
        let mut bytes = vec![0u8; len];
        input.read_bytes(Some(&mut bytes), 0, len)?;
        let dict_length = len / (NUM_SUB_BLOCKS * DEFLATE_DICT_SIZE_FACTOR);
        let block_length = (len - dict_length).div_ceil(NUM_SUB_BLOCKS);
        // `int` lengths in Java, which never exceed a chunk.
        out.write_v_int(dict_length as i32)?;
        out.write_v_int(block_length as i32)?;

        self.buffer.clear();
        self.buffer.resize(dict_length + block_length, 0);

        // The dictionary first, compressed against nothing.
        self.compressor.reset();
        self.buffer[..dict_length].copy_from_slice(&bytes[..dict_length]);
        write_deflate_block(
            &mut self.compressor,
            &self.buffer[..dict_length],
            &mut self.scratch,
            out,
        )?;

        // Then every sub block, each against the same dictionary.
        let mut start = dict_length;
        while start < len {
            self.compressor.reset();
            self.compressor
                .set_dictionary(&self.buffer[..dict_length])
                // `Deflater.setDictionary` throws `IllegalArgumentException`.
                .map_err(|_| LuceneError::illegal_argument(String::new()))?;
            let l = std::cmp::min(block_length, len - start);
            self.buffer[dict_length..dict_length + l].copy_from_slice(&bytes[start..start + l]);
            write_deflate_block(
                &mut self.compressor,
                &self.buffer[dict_length..dict_length + l],
                &mut self.scratch,
                out,
            )?;
            start += block_length;
        }
        Ok(())
    }
}

/// Reads back what [`DeflateWithPresetDictCompressor`] wrote, inflating only
/// the sub blocks that intersect the requested interval.
///
/// Equivalent to
/// `DeflateWithPresetDictCompressionMode.DeflateWithPresetDictDecompressor`.
#[derive(Debug)]
struct DeflateWithPresetDictDecompressor {
    decompressor: Decompress,
    compressed: Vec<u8>,
}

impl DeflateWithPresetDictDecompressor {
    fn new() -> Self {
        Self {
            decompressor: Decompress::new(false),
            compressed: Vec::new(),
        }
    }
}

impl Decompressor for DeflateWithPresetDictDecompressor {
    /// Equivalent to `DeflateWithPresetDictDecompressor.clone()`, which is
    /// `new DeflateWithPresetDictDecompressor()`.
    fn clone_decompressor(&self) -> Box<dyn Decompressor> {
        Box::new(Self::new())
    }

    fn decompress(
        &mut self,
        input: &mut dyn DataInput,
        original_length: i32,
        offset: i32,
        length: i32,
        bytes: &mut BytesRef,
    ) -> Result<()> {
        assert_within(original_length, offset, length)?;
        if length == 0 {
            bytes.length = 0;
            return Ok(());
        }

        let dict_length = input.read_v_int()?;
        let block_length = input.read_v_int()?;

        // `DeflateWithPresetDictCompressionMode.java:116-150`: the
        // dictionary first, then every block that intersects the interval,
        // each inflated after the bytes already in `bytes`.
        grow_no_copy(&mut bytes.bytes, dict_length)?;
        bytes.offset = 0;
        bytes.length = 0;
        // A fresh `new Inflater(true)` per call.
        self.decompressor.reset(false);
        self.do_decompress(input, bytes)?;
        if i64::from(dict_length) != bytes.length as i64 {
            return Err(LuceneError::corrupt_index(
                "Unexpected dict length",
                input.to_java_string(),
            ));
        }

        let end = offset.wrapping_add(length);
        let mut offset_in_block = dict_length;
        let mut offset_in_bytes_ref = offset;
        // Skip the blocks that end before the interval starts.
        while offset_in_block.wrapping_add(block_length) < offset {
            let compressed_length = input.read_v_int()?;
            input.skip_bytes(i64::from(compressed_length))?;
            offset_in_block = offset_in_block.wrapping_add(block_length);
            offset_in_bytes_ref = offset_in_bytes_ref.wrapping_sub(block_length);
        }

        // Read the blocks that intersect the interval.
        while offset_in_block < end {
            grow(
                &mut bytes.bytes,
                (bytes.length as i32).wrapping_add(block_length),
            )?;
            self.decompressor.reset(false);
            self.decompressor
                // Not negative: the dictionary has been inflated to this
                // length.
                .set_dictionary(&bytes.bytes[..dict_length as usize])
                // `Inflater.setDictionary` throws `IllegalArgumentException`.
                .map_err(|_| LuceneError::illegal_argument(String::new()))?;
            self.do_decompress(input, bytes)?;
            offset_in_block = offset_in_block.wrapping_add(block_length);
        }

        set_slice(bytes, offset_in_bytes_ref, length);
        assert_valid(bytes)
    }
}

impl DeflateWithPresetDictDecompressor {
    /// `DeflateWithPresetDictDecompressor.doDecompress`
    /// (`DeflateWithPresetDictCompressionMode.java:76-103`): an empty block
    /// adds nothing; any other inflates into the free tail of `bytes.bytes`
    /// and advances `bytes.length`.
    fn do_decompress(&mut self, input: &mut dyn DataInput, bytes: &mut BytesRef) -> Result<()> {
        let compressed_length = input.read_v_int()?;
        if compressed_length == 0 {
            return Ok(());
        }
        let padded_length = read_compressed_block(input, &mut self.compressed, compressed_length)?;
        let start = bytes.length;
        bytes.length += java_inflate(
            &mut self.decompressor,
            &self.compressed[..padded_length],
            &mut bytes.bytes[start..],
            input,
        )?;
        Ok(())
    }
}

// -----------------------------------------------------------------------------
// MatchingReaders
// -----------------------------------------------------------------------------

/// Computes which source segments have identical field name-to-number mappings,
/// allowing stored fields and term vectors to be bulk-merged.
///
/// Equivalent to `org.apache.lucene.codecs.compressing.MatchingReaders`.
#[derive(Debug, Clone)]
pub struct MatchingReaders {
    /// Per-reader flag: `true` if the reader's field mapping matches the merged
    /// field infos.
    pub matching_readers: Vec<bool>,
    /// Number of matching readers.
    pub count: i32,
}

impl MatchingReaders {
    /// Computes matching readers from a merge state.
    pub fn new(merge_state: &MergeState) -> Self {
        let num_readers = merge_state.max_docs.len();
        let mut matching_readers = vec![false; num_readers];
        let mut matched_count: i32 = 0;

        'next_reader: for (i, matched) in matching_readers.iter_mut().enumerate() {
            let field_infos = &merge_state.field_infos[i];
            for fi in field_infos.iter() {
                let other = merge_state
                    .merge_field_infos
                    .field_info_by_number(fi.number);
                if other.map(|o| o.name != fi.name).unwrap_or(true) {
                    continue 'next_reader;
                }
            }
            *matched = true;
            matched_count += 1;
        }

        // `MatchingReaders.java:67-72`.
        if merge_state.info_stream.is_enabled("SM") {
            merge_state.info_stream.message(
                "SM",
                &format!("merge store matchedCount={matched_count} vs {num_readers}"),
            );
            if matched_count as usize != num_readers {
                merge_state.info_stream.message(
                    "SM",
                    &format!("{} non-bulk merges", num_readers - matched_count as usize),
                );
            }
        }

        Self {
            matching_readers,
            count: matched_count,
        }
    }
}

// -----------------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codecs::stub::{FieldInfo, FieldInfos};
    use crate::codecs::MergeState;
    use crate::store::ByteArrayDataInput;
    use crate::store::VecDataOutput;

    fn round_trip(mode: &dyn CompressionMode, data: &[u8], offset: usize, length: usize) {
        let mut compressor = mode.new_compressor();
        let mut output = VecDataOutput::new();
        let mut bbo = ByteBuffersDataOutput::with_expected_size(data.len());
        bbo.write_bytes(data, 0, data.len()).unwrap();
        compressor
            .compress(&mut bbo.to_data_input().unwrap(), &mut output)
            .unwrap();
        compressor.close().unwrap();

        let compressed = output.into_inner();
        let mut input = ByteArrayDataInput::new(&compressed);
        let mut decompressor = mode.new_decompressor();
        let mut bytes = BytesRef::default();
        decompressor
            .decompress(
                &mut input,
                data.len() as i32,
                offset as i32,
                length as i32,
                &mut bytes,
            )
            .unwrap();

        assert_eq!(bytes.length, length);
        assert_eq!(bytes.slice(), &data[offset..offset + length]);
    }

    #[test]
    fn lz4_fast_round_trips_random_data() {
        let data: Vec<u8> = (0..1024).map(|i| (i % 251) as u8).collect();
        round_trip(&**FAST, &data, 0, data.len());
        round_trip(&**FAST, &data, 100, 200);
    }

    #[test]
    fn lz4_fast_decompresses_slice() {
        let data = b"the quick brown fox jumps over the lazy dog";
        round_trip(&**FAST, data, 4, 15);
    }

    #[test]
    fn fast_decompression_round_trips() {
        let data = vec![0u8; 512];
        round_trip(&**FAST_DECOMPRESSION, &data, 0, data.len());

        let mut varied = vec![0u8; 256];
        for (i, b) in varied.iter_mut().enumerate() {
            *b = (i * 7) as u8;
        }
        round_trip(&**FAST_DECOMPRESSION, &varied, 0, varied.len());
    }

    #[test]
    fn deflate_high_compression_round_trips() {
        let data: Vec<u8> = (0..2048).map(|i| (i % 127) as u8).collect();
        round_trip(&**HIGH_COMPRESSION, &data, 0, data.len());
        round_trip(&**HIGH_COMPRESSION, &data, 500, 1000);
    }

    #[test]
    fn deflate_empty_payload() {
        let data: Vec<u8> = vec![];
        round_trip(&**HIGH_COMPRESSION, &data, 0, 0);
    }

    #[test]
    fn lz4_with_preset_dict_round_trips_and_decompresses_slices() {
        // Long enough to be split into ten sub blocks plus a dictionary, so the
        // block-skipping path in the decompressor is exercised.
        let data: Vec<u8> = (0..40_000).map(|i| ((i * 31) % 251) as u8).collect();
        round_trip(&LZ4WithPresetDictCompressionMode, &data, 0, data.len());
        // A slice entirely inside the dictionary.
        round_trip(&LZ4WithPresetDictCompressionMode, &data, 0, 100);
        // A slice that starts in the dictionary and runs into the blocks.
        round_trip(&LZ4WithPresetDictCompressionMode, &data, 500, 5_000);
        // A slice deep inside the blocks, so leading blocks must be skipped.
        round_trip(&LZ4WithPresetDictCompressionMode, &data, 30_000, 5_000);
        // The tail.
        round_trip(
            &LZ4WithPresetDictCompressionMode,
            &data,
            data.len() - 10,
            10,
        );
    }

    #[test]
    fn lz4_with_preset_dict_handles_short_and_repetitive_payloads() {
        // Short enough that the dictionary is empty.
        round_trip(&LZ4WithPresetDictCompressionMode, b"abc", 0, 3);
        round_trip(&LZ4WithPresetDictCompressionMode, b"", 0, 0);
        let repetitive = vec![7u8; 5_000];
        round_trip(
            &LZ4WithPresetDictCompressionMode,
            &repetitive,
            0,
            repetitive.len(),
        );
        round_trip(&LZ4WithPresetDictCompressionMode, &repetitive, 1_000, 2_000);
    }

    #[test]
    fn lz4_with_preset_dict_is_a_different_format_from_plain_lz4() {
        // The two modes must never be confused: `Lucene90StoredFieldsFormat`
        // uses the preset-dict one for BEST_SPEED, and a segment written with
        // one cannot be read with the other.
        let data: Vec<u8> = (0..4_000).map(|i| (i % 97) as u8).collect();
        let compress = |mode: &dyn CompressionMode| {
            let mut compressor = mode.new_compressor();
            let mut output = VecDataOutput::new();
            let mut buffered = ByteBuffersDataOutput::with_expected_size(data.len());
            buffered.write_bytes(&data, 0, data.len()).unwrap();
            compressor
                .compress(&mut buffered.to_data_input().unwrap(), &mut output)
                .unwrap();
            output.into_inner()
        };
        assert_ne!(
            compress(&**FAST),
            compress(&LZ4WithPresetDictCompressionMode)
        );
    }

    #[test]
    fn deflate_with_preset_dict_round_trips_and_decompresses_slices() {
        let data: Vec<u8> = (0..60_000).map(|i| ((i * 17) % 233) as u8).collect();
        round_trip(&DeflateWithPresetDictCompressionMode, &data, 0, data.len());
        // Inside the dictionary only.
        round_trip(&DeflateWithPresetDictCompressionMode, &data, 0, 50);
        // Across the dictionary and into the blocks.
        round_trip(&DeflateWithPresetDictCompressionMode, &data, 100, 8_000);
        // Deep inside, so leading blocks must be skipped without inflating.
        round_trip(&DeflateWithPresetDictCompressionMode, &data, 45_000, 8_000);
        // The tail.
        round_trip(
            &DeflateWithPresetDictCompressionMode,
            &data,
            data.len() - 10,
            10,
        );
    }

    #[test]
    fn deflate_with_preset_dict_handles_short_and_repetitive_payloads() {
        round_trip(&DeflateWithPresetDictCompressionMode, b"abc", 0, 3);
        round_trip(&DeflateWithPresetDictCompressionMode, b"", 0, 0);
        let repetitive = vec![3u8; 9_000];
        round_trip(
            &DeflateWithPresetDictCompressionMode,
            &repetitive,
            0,
            repetitive.len(),
        );
        round_trip(
            &DeflateWithPresetDictCompressionMode,
            &repetitive,
            2_000,
            3_000,
        );
    }

    #[test]
    fn deflate_writes_raw_streams_not_zlib_wrapped_ones() {
        // Lucene builds its `Deflater` with `new Deflater(level, true)`, which
        // means **no zlib wrapper**: the payload must not start with the RFC
        // 1950 header bytes `78 9c`.
        let data: Vec<u8> = (0..4_000).map(|i| (i % 251) as u8).collect();
        for mode in [&**HIGH_COMPRESSION, &DeflateWithPresetDictCompressionMode] {
            let mut compressor = mode.new_compressor();
            let mut output = VecDataOutput::new();
            let mut buffered = ByteBuffersDataOutput::with_expected_size(data.len());
            buffered.write_bytes(&data, 0, data.len()).unwrap();
            compressor
                .compress(&mut buffered.to_data_input().unwrap(), &mut output)
                .unwrap();
            let bytes = output.into_inner();
            assert!(
                !bytes.windows(2).any(|window| window == [0x78, 0x9c]),
                "{} must not emit a zlib header",
                mode.to_string()
            );
        }
    }

    #[test]
    fn the_two_deflate_modes_are_different_formats() {
        let data: Vec<u8> = (0..9_000).map(|i| (i % 97) as u8).collect();
        let compress = |mode: &dyn CompressionMode| {
            let mut compressor = mode.new_compressor();
            let mut output = VecDataOutput::new();
            let mut buffered = ByteBuffersDataOutput::with_expected_size(data.len());
            buffered.write_bytes(&data, 0, data.len()).unwrap();
            compressor
                .compress(&mut buffered.to_data_input().unwrap(), &mut output)
                .unwrap();
            output.into_inner()
        };
        assert_ne!(
            compress(&**HIGH_COMPRESSION),
            compress(&DeflateWithPresetDictCompressionMode)
        );
    }

    /// `CompressionMode` is open, as Java's abstract class is
    /// (`CompressionMode.java:37,118,121`): a user mode supplies its own
    /// compressor and decompressor, and a format built with it uses them.
    #[test]
    fn a_user_compression_mode_round_trips() {
        /// Stores every byte inverted, framed as `NO_COMPRESSION` frames it.
        #[derive(Debug)]
        struct Inverting;

        #[derive(Debug, Clone, Copy)]
        struct InvertingCompressor;

        impl Compressor for InvertingCompressor {
            fn compress(
                &mut self,
                input: &mut ByteBuffersDataInput,
                out: &mut dyn DataOutput,
            ) -> Result<()> {
                let len = input.length();
                let mut bytes = vec![0u8; len];
                input.read_bytes(Some(&mut bytes), 0, len)?;
                let bytes: Vec<u8> = bytes.iter().map(|b| !b).collect();
                out.write_bytes(&bytes, 0, bytes.len())
            }
        }

        #[derive(Debug, Clone, Copy)]
        struct InvertingDecompressor;

        impl Decompressor for InvertingDecompressor {
            fn decompress(
                &mut self,
                input: &mut dyn DataInput,
                _original_length: i32,
                offset: i32,
                length: i32,
                bytes: &mut BytesRef,
            ) -> Result<()> {
                input.skip_bytes(i64::from(offset))?;
                let mut raw = vec![0u8; length as usize];
                input.read_bytes(Some(&mut raw), 0, length as usize)?;
                *bytes = BytesRef::new(raw.iter().map(|b| !b).collect());
                Ok(())
            }

            fn clone_decompressor(&self) -> Box<dyn Decompressor> {
                Box::new(*self)
            }
        }

        impl CompressionMode for Inverting {
            fn new_compressor(&self) -> Box<dyn Compressor> {
                Box::new(InvertingCompressor)
            }

            fn new_decompressor(&self) -> Box<dyn Decompressor> {
                Box::new(InvertingDecompressor)
            }
        }

        let data: Vec<u8> = (0..1_000).map(|i| (i % 251) as u8).collect();
        round_trip(&Inverting, &data, 0, data.len());
        round_trip(&Inverting, &data, 100, 300);

        let mode: Arc<dyn CompressionMode> = Arc::new(Inverting);
        assert!(same_mode(&mode, &Arc::clone(&mode)));
        assert!(!same_mode(&mode, &FAST));
        assert!(same_mode(&FAST, &FAST));

        // A mode that declares no `toString()` inherits `Object.toString()`:
        // its class name, `@`, and its identity in hexadecimal.
        let rendered = mode.to_string();
        let identity = format!("{:x}", Arc::as_ptr(&mode).cast::<()>() as usize);
        assert_eq!(
            rendered,
            format!("{}@{identity}", std::any::type_name::<Inverting>())
        );
    }

    #[test]
    fn compression_mode_names_match_the_java_to_string() {
        assert_eq!(FAST.to_string(), "FAST");
        assert_eq!(HIGH_COMPRESSION.to_string(), "HIGH_COMPRESSION");
        assert_eq!(FAST_DECOMPRESSION.to_string(), "FAST_DECOMPRESSION");
        assert_eq!(
            &LZ4WithPresetDictCompressionMode.to_string(),
            "BEST_SPEED",
            "LZ4WithPresetDictCompressionMode.toString() returns BEST_SPEED"
        );
        assert_eq!(
            &DeflateWithPresetDictCompressionMode.to_string(),
            "BEST_COMPRESSION",
            "DeflateWithPresetDictCompressionMode.toString() returns BEST_COMPRESSION"
        );
    }

    #[test]
    fn matching_readers_detects_identical_mappings() {
        let fi1 = FieldInfo::new("a", 0);
        let fi2 = FieldInfo::new("b", 1);
        let field_infos_a = FieldInfos::new(vec![fi1.clone(), fi2.clone()]).unwrap();
        let field_infos_b = FieldInfos::new(vec![fi1.clone(), fi2.clone()]).unwrap();
        let merged = FieldInfos::new(vec![fi1, fi2]).unwrap();

        let mut merge_state = MergeState::from_fields_producers(vec![], vec![0, 0]);
        merge_state.field_infos = vec![field_infos_a, field_infos_b];
        merge_state.merge_field_infos = merged;

        let matching = MatchingReaders::new(&merge_state);
        assert_eq!(matching.count, 2);
        assert!(matching.matching_readers.iter().all(|b| *b));
    }

    #[test]
    fn matching_readers_detects_divergent_name() {
        let fi_b0 = FieldInfo::new("x", 0);
        let merged = FieldInfos::new(vec![FieldInfo::new("a", 0)]).unwrap();

        let mut merge_state = MergeState::from_fields_producers(vec![], vec![0]);
        merge_state.field_infos = vec![FieldInfos::new(vec![fi_b0]).unwrap()];
        merge_state.merge_field_infos = merged;

        let matching = MatchingReaders::new(&merge_state);
        assert_eq!(matching.count, 0);
        assert!(!matching.matching_readers[0]);
    }

    /// An info stream that keeps every message of the components it enables.
    struct RecordingInfoStream {
        component: &'static str,
        messages: std::sync::Mutex<Vec<String>>,
    }

    impl crate::util::InfoStream for RecordingInfoStream {
        fn java_class_name(&self) -> &'static str {
            "org.apache.lucene.tests.util.RecordingInfoStream"
        }

        fn message(&self, component: &str, message: &str) {
            assert_eq!(component, self.component, "only enabled components log");
            self.messages.lock().unwrap().push(message.to_string());
        }

        fn is_enabled(&self, component: &str) -> bool {
            component == self.component
        }

        fn close(&self) {}
    }

    /// `MatchingReaders` reports how many readers can be bulk-merged on the
    /// `SM` component, and how many cannot when that is not all of them, with
    /// Java's exact text (`MatchingReaders.java:67-72`).
    #[test]
    fn matching_readers_reports_the_matched_count_on_the_info_stream() {
        let fields = || FieldInfos::new(vec![FieldInfo::new("a", 0), FieldInfo::new("b", 1)]);
        let renumbered = FieldInfos::new(vec![FieldInfo::new("b", 0)]).unwrap();

        let run = |field_infos: Vec<FieldInfos>| {
            let stream = std::sync::Arc::new(RecordingInfoStream {
                component: "SM",
                messages: std::sync::Mutex::new(Vec::new()),
            });
            let max_docs = vec![0; field_infos.len()];
            let mut merge_state = MergeState::from_fields_producers(vec![], max_docs);
            merge_state.field_infos = field_infos;
            merge_state.merge_field_infos = fields().unwrap();
            merge_state.info_stream = stream.clone();
            MatchingReaders::new(&merge_state);
            let messages = stream.messages.lock().unwrap().clone();
            messages
        };

        assert_eq!(
            run(vec![fields().unwrap(), fields().unwrap()]),
            vec!["merge store matchedCount=2 vs 2".to_string()],
            "every reader matches, so there is nothing more to say"
        );
        assert_eq!(
            run(vec![fields().unwrap(), renumbered.clone(), renumbered]),
            vec![
                "merge store matchedCount=1 vs 3".to_string(),
                "2 non-bulk merges".to_string()
            ]
        );
    }
}

#[cfg(test)]
mod census_gap_tests {
    use super::*;
    use crate::store::{DataOutput, MockIndexInput, MockIndexOutput};

    /// G-109: the LZ4 decompressor refuses a block that decompresses past
    /// `originalLength` with `"Corrupted: lengths mismatch: <decompressed> >
    /// <original>"` (`CompressionMode.java:135-138`). One LZ4 sequence of ten
    /// literals decompresses to ten bytes.
    #[test]
    fn gap_g109_lz4_lengths_mismatch_message() {
        let mut block = vec![0xA0u8];
        block.extend_from_slice(b"abcdefghij");
        let mut input = MockIndexInput::new(block, "block");
        let mut bytes = BytesRef::new(Vec::new());
        let error = FAST
            .new_decompressor()
            .decompress(&mut input, 5, 0, 5, &mut bytes)
            .unwrap_err();
        assert_eq!(
            error.original_message(),
            Some("Corrupted: lengths mismatch: 10 > 5")
        );
    }

    /// G-109: a deflate block that ends before the stream does is
    /// `CorruptIndexException("Invalid decoder state: needsInput=true,
    /// needsDict=false")` (`CompressionMode.java:229-237`).
    #[test]
    fn gap_g109_deflate_invalid_decoder_state_message() {
        let text = b"hello hello hello hello hello world world world".repeat(4);
        let mut compressor = flate2::Compress::new(flate2::Compression::new(6), false);
        let mut compressed = vec![0u8; 1024];
        compressor
            .compress(&text, &mut compressed, flate2::FlushCompress::Finish)
            .unwrap();
        compressed.truncate(compressor.total_out() as usize / 2);
        let mut out = MockIndexOutput::new("block", "block");
        out.write_v_int(compressed.len() as i32).unwrap();
        out.write_bytes(&compressed, 0, compressed.len()).unwrap();
        let mut input = MockIndexInput::new(out.into_inner(), "block");
        let mut bytes = BytesRef::new(Vec::new());
        let error = HIGH_COMPRESSION
            .new_decompressor()
            .decompress(
                &mut input,
                text.len() as i32,
                0,
                text.len() as i32,
                &mut bytes,
            )
            .unwrap_err();
        assert_eq!(
            error.original_message(),
            Some("Invalid decoder state: needsInput=true, needsDict=false")
        );
    }

    /// The outcome of a decompression, comparable across the two paths: the
    /// bytes exposed on success, the Java class and message on failure, a
    /// panic as such, and in every case where the input stopped.
    fn lz4_outcome(
        run: impl FnOnce(&mut dyn IndexInput, &mut BytesRef) -> Result<()>,
        input: &mut dyn IndexInput,
    ) -> String {
        let mut bytes = BytesRef::default();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(&mut *input, &mut bytes)
        }));
        let fp = input.file_pointer().unwrap();
        match result {
            Ok(Ok(())) => format!("ok {:?} fp={fp}", bytes.slice()),
            Ok(Err(e)) => format!("err {}: {e} fp={fp}", e.java_simple_name()),
            Err(_) => format!("panic fp={fp}"),
        }
    }

    /// rmp #676, item 3: decoding a `BEST_SPEED` chunk from the mapped bytes
    /// of `fieldsStream` ([`Lz4WithPresetDictDecompressor::decompress_index_input`])
    /// consumes exactly the bytes, and ends exactly where, the plain path
    /// through `&mut dyn DataInput` (Java's `LZ4.decompress` on
    /// `fieldsStream`) does, with the same result or error — on valid chunks
    /// and on truncated, bit-flipped and mis-framed ones, with and without
    /// bytes after the chunk.
    #[test]
    fn lz4_preset_dict_mapped_path_consumes_what_the_input_path_consumes() {
        use crate::store::mmap::MMapDirectory;
        use crate::store::Directory as _;
        use crate::store::{ByteArrayDataInput, VecDataOutput};

        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().canonicalize().unwrap();
        let dir = MMapDirectory::open(path.clone()).unwrap();

        let mode = LZ4WithPresetDictCompressionMode::new();
        let compress = |data: &[u8]| {
            let mut compressor = mode.new_compressor();
            let mut output = VecDataOutput::new();
            let mut bbo = ByteBuffersDataOutput::with_expected_size(data.len());
            bbo.write_bytes(data, 0, data.len()).unwrap();
            compressor
                .compress(&mut bbo.to_data_input().unwrap(), &mut output)
                .unwrap();
            output.into_inner()
        };
        // Repetitive text (long matches, overlaps), a short record, and bytes
        // with little redundancy (long literal runs).
        let text: Vec<u8> = (0..30_000u32)
            .flat_map(|i| format!("doc {} title {} body ", i % 97, i % 13).into_bytes())
            .take(70_000)
            .collect();
        let noise: Vec<u8> = (0..9_000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        let datasets: Vec<Vec<u8>> = vec![text, b"short stored field".to_vec(), noise];

        let mut cases = 0;
        let mut differing_streams = 0;
        for data in &datasets {
            let stream = compress(data);
            let n = data.len();
            let windows = [(0, n), (n / 3, n / 3), (n - 1, 1)];
            // The LZ4 payload starts after the framing vints; corrupt it only
            // there, so no corrupt length asks for a huge buffer (the same on
            // both paths, but not worth the memory).
            let mut header = ByteArrayDataInput::new(&stream);
            let dict_length = header.read_v_int().unwrap() as usize;
            let block_length = header.read_v_int().unwrap() as usize;
            header.read_v_int().unwrap();
            let mut total = dict_length;
            while total < n {
                header.read_v_int().unwrap();
                total += block_length;
            }
            let payload = header.position();

            let mut variants: Vec<Vec<u8>> = vec![stream.clone()];
            for cut in [payload, payload + 1, stream.len() / 2, stream.len() - 1] {
                variants.push(stream[..cut.min(stream.len())].to_vec());
            }
            let step = ((stream.len() - payload) / 40).max(1);
            for pos in (payload..stream.len()).step_by(step) {
                for mask in [0x01u8, 0x80, 0xFF] {
                    let mut v = stream.clone();
                    v[pos] ^= mask;
                    variants.push(v);
                }
            }
            for variant in &variants {
                if variant != &stream {
                    differing_streams += 1;
                }
                for suffix in [&b""[..], &[0x1Fu8, 0x00, 0x00, 0x00, 0x00, 0x00][..]] {
                    let mut file = vec![0xA5u8; 3];
                    file.extend_from_slice(variant);
                    file.extend_from_slice(suffix);
                    std::fs::write(path.join("c.fdt"), &file).unwrap();
                    for &(offset, length) in &windows {
                        let open = || {
                            let mut input = dir
                                .open_input("c.fdt", &*crate::store::DEFAULT_IO_CONTEXT)
                                .unwrap();
                            input.seek(3).unwrap();
                            input
                        };
                        let mut plain = open();
                        let expected = lz4_outcome(
                            |input, bytes| {
                                Lz4WithPresetDictDecompressor::new().decompress(
                                    input as &mut dyn DataInput,
                                    n as i32,
                                    offset as i32,
                                    length as i32,
                                    bytes,
                                )
                            },
                            plain.as_mut(),
                        );
                        let mut mapped = open();
                        // Positive control: the mapped path is the one taken.
                        assert!(MappedDataInput::segment_of(mapped.as_ref()).is_some());
                        let actual = lz4_outcome(
                            |input, bytes| {
                                Lz4WithPresetDictDecompressor::new().decompress_index_input(
                                    input,
                                    n as i32,
                                    offset as i32,
                                    length as i32,
                                    bytes,
                                )
                            },
                            mapped.as_mut(),
                        );
                        assert_eq!(actual, expected, "variant of {} bytes", variant.len());
                        cases += 1;
                    }
                }
            }
        }
        assert!(differing_streams > 300, "{differing_streams}");
        assert!(cases > 2_000, "{cases}");
    }

    /// The mapped input hands a read it cannot serve to the input, at the
    /// logical position: a read past the end fails with the input's own
    /// `EOFException`, and every byte before it is the file's.
    #[test]
    fn mapped_data_input_delegates_at_the_logical_position() {
        use crate::store::mmap::MMapDirectory;
        use crate::store::Directory as _;

        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().canonicalize().unwrap();
        std::fs::write(path.join("m.bin"), [1u8, 2, 3, 4, 5, 6, 7]).unwrap();
        let dir = MMapDirectory::open(path).unwrap();
        let open = || {
            let mut input = dir
                .open_input("m.bin", &*crate::store::DEFAULT_IO_CONTEXT)
                .unwrap();
            input.seek(1).unwrap();
            input
        };
        let mut reference = open();
        let mut input = open();
        let (segment, base) = MappedDataInput::segment_of(input.as_ref()).unwrap();
        assert_eq!(base, 1);
        let mut mapped = MappedDataInput::new(segment.bytes(), base, input.as_mut());
        assert_eq!(mapped.read_byte().unwrap(), reference.read_byte().unwrap());
        assert_eq!(
            mapped.read_short().unwrap(),
            reference.read_short().unwrap()
        );
        mapped.skip_bytes(1).unwrap();
        reference.skip_bytes(1).unwrap();
        assert!(!mapped.delegated);
        // Two bytes left, four asked for: the input's own error.
        let expected = reference.read_int().unwrap_err();
        let actual = mapped.read_int().unwrap_err();
        assert!(mapped.delegated);
        assert_eq!(actual.to_string(), expected.to_string());
        assert_eq!(actual.java_simple_name(), expected.java_simple_name());
        mapped.finish().unwrap();
        assert_eq!(
            input.file_pointer().unwrap(),
            reference.file_pointer().unwrap()
        );
    }
}

/// rmp #691 (F22-5-5, F22-5-11): the inline varint fast paths and the
/// group-varint reader of [`MappedDataInput`] read exactly what the input
/// itself reads, to the same values, errors and final position.
#[cfg(test)]
mod mapped_data_input_tests {
    use super::MappedDataInput;
    use crate::error::Result;
    use crate::store::{DataInput, DataOutput, IndexInput, MockIndexInput, VecDataOutput};
    use crate::util::GroupVIntUtil;

    /// What a read sequence produced, and where the input stopped.
    fn outcome<T: std::fmt::Debug>(values: Result<Vec<T>>, fp: i64) -> String {
        match values {
            Ok(v) => format!("ok {v:?} fp={fp}"),
            Err(e) => format!("err {}: {e} fp={fp}", e.java_simple_name()),
        }
    }

    /// Runs `read` over the input itself and over a [`MappedDataInput`] whose
    /// bytes stop after `mapped_len` bytes (the rest delegated to the input),
    /// from `start`, and asserts the same outcome.
    fn assert_same<T: std::fmt::Debug>(
        data: &[u8],
        start: usize,
        mapped_len: usize,
        read: impl Fn(&mut dyn DataInput) -> Result<Vec<T>>,
        read_mapped: impl Fn(&mut MappedDataInput<'_>) -> Result<Vec<T>>,
    ) {
        let mut plain = MockIndexInput::new(data.to_vec(), "plain");
        plain.seek(start as i64).unwrap();
        let values = read(&mut plain);
        let expected = outcome(values, plain.file_pointer().unwrap());

        let mut input = MockIndexInput::new(data.to_vec(), "plain");
        input.seek(start as i64).unwrap();
        let bytes = &data[start..(start + mapped_len).min(data.len())];
        let mut mapped = MappedDataInput::new(bytes, start as i64, &mut input);
        let values = read_mapped(&mut mapped);
        let finished = mapped.finish();
        let values = values.and_then(|v| finished.map(|()| v));
        let actual = outcome(values, input.file_pointer().unwrap());
        assert_eq!(actual, expected, "start {start} mapped_len {mapped_len}");
    }

    fn v_ints() -> Vec<i32> {
        vec![
            0,
            1,
            0x7F,
            0x80,
            0x3FFF,
            0x4000,
            0x1F_FFFF,
            0x20_0000,
            0x0FFF_FFFF,
            0x1000_0000,
            i32::MAX,
            -1,
            i32::MIN,
            42,
        ]
    }

    #[test]
    fn read_v_int_and_v_long_match_the_input_at_every_cut() {
        let mut out = VecDataOutput::new();
        for v in v_ints() {
            out.write_v_int(v).unwrap();
        }
        let longs = [0i64, 1, 0x80, 1 << 35, i64::MAX, 1 << 56, 0x7F];
        for v in longs {
            out.write_v_long(v).unwrap();
        }
        // A malformed varint: six bytes with the continuation bit (Java's
        // unbounded loop), then a malformed ten-byte long.
        out.write_bytes(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01], 0, 6)
            .unwrap();
        out.write_bytes(&[0x81; 9], 0, 9).unwrap();
        out.write_byte(0x02).unwrap();
        let data = out.into_inner();
        let n_ints = v_ints().len();
        let read_all = |i: &mut dyn DataInput| -> Result<Vec<i64>> {
            let mut v = Vec::new();
            for _ in 0..n_ints {
                v.push(i64::from(i.read_v_int()?));
            }
            for _ in 0..longs.len() {
                v.push(i.read_v_long()?);
            }
            v.push(i64::from(i.read_v_int()?));
            v.push(i.read_v_long()?);
            Ok(v)
        };
        let read_all_mapped = |i: &mut MappedDataInput<'_>| -> Result<Vec<i64>> {
            let mut v = Vec::new();
            for _ in 0..n_ints {
                v.push(i64::from(i.read_v_int()?));
            }
            for _ in 0..longs.len() {
                v.push(i.read_v_long()?);
            }
            v.push(i64::from(i.read_v_int()?));
            v.push(i.read_v_long()?);
            Ok(v)
        };
        for mapped_len in 0..=data.len() {
            assert_same(&data, 0, mapped_len, read_all, read_all_mapped);
        }
        // Truncated streams: the input raises its own end-of-file error at
        // the same position on both paths.
        for cut in [1, 3, 7, data.len() - 1] {
            for mapped_len in [0, cut / 2, cut] {
                assert_same(&data[..cut], 0, mapped_len, read_all, read_all_mapped);
            }
        }
    }

    #[test]
    fn read_group_vints_matches_lucene_fall_through_path() {
        // Every byte width in every group slot.
        let values: Vec<i32> = (0..23)
            .map(|i: i32| match i % 4 {
                0 => i,
                1 => 0x100 + i,
                2 => 0x1_0000 + i,
                _ => 0x100_0000 + i,
            })
            .chain([-1, i32::MIN, i32::MAX])
            .collect();
        for limit in 0..=values.len() {
            let mut out = VecDataOutput::new();
            out.write_group_vints(&values, limit).unwrap();
            let body = out.into_inner();
            // With and without 16 trailing bytes: groups near the end take the
            // fall-through path, the others the branch-less one.
            for trailing in [0usize, 16] {
                let mut data = body.clone();
                data.extend(std::iter::repeat_n(0xA5u8, trailing));
                let read = |i: &mut dyn DataInput| -> Result<Vec<i32>> {
                    let mut dst = vec![0i32; limit];
                    GroupVIntUtil::read_group_vints_input(i, &mut dst, limit)?;
                    Ok(dst)
                };
                let read_mapped = |i: &mut MappedDataInput<'_>| -> Result<Vec<i32>> {
                    let mut dst = vec![0i32; limit];
                    i.read_group_vints(&mut dst, limit)?;
                    Ok(dst)
                };
                for mapped_len in [0, body.len() / 2, body.len(), data.len()] {
                    assert_same(&data, 0, mapped_len, read, read_mapped);
                }
                // Truncated: end-of-file at the same position.
                if !body.is_empty() {
                    let cut = &body[..body.len() - 1];
                    assert_same(cut, 0, cut.len(), read, read_mapped);
                }
            }
            let mut decoded = vec![0i32; limit];
            let mut input = MockIndexInput::new(body.clone(), "groups");
            let mut mapped = MappedDataInput::new(&body, 0, &mut input);
            mapped.read_group_vints(&mut decoded, limit).unwrap();
            assert_eq!(decoded, values[..limit]);
        }
    }

    /// `GroupVIntUtil.readGroupVInt`'s branch-less path
    /// (`GroupVIntUtil.java:75-90`) decodes each width to its value and ends
    /// after the group.
    #[test]
    fn branch_less_group_decodes_each_width() {
        let values = [0xAB, 0xBEEF, 0xC0FFEE, -2];
        let mut out = VecDataOutput::new();
        out.write_group_vints(&values, 4).unwrap();
        let mut bytes = out.into_inner();
        let len = bytes.len();
        bytes.extend([0u8; 16]);
        let mut dst = [0i32; 4];
        let end = GroupVIntUtil::read_group_vint_absolute(&bytes, 1, bytes[0], &mut dst, 0);
        assert_eq!(dst, values);
        assert_eq!(end, len);
    }
}
