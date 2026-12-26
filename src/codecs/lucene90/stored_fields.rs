//! Lucene 9.0 stored-fields format implementation.
//!
//! Ports `Lucene90StoredFieldsFormat` and the underlying
//! `Lucene90CompressingStoredFieldsReader` / `Lucene90CompressingStoredFieldsWriter`
//! classes from Apache Lucene Core 10.6.1.
//!
//! The format writes three files per segment:
//!
//! * `.fdt` – compressed chunks of serialized documents.
//! * `.fdx` – two `DirectMonotonic` arrays mapping chunk start doc IDs and file
//!   pointers.
//! * `.fdm` – metadata for the monotonic arrays plus chunk/dirty counters.
//!
//! Two compression modes are supported, matching Lucene's `Mode`:
//!
//! * `Mode::BestSpeed` – LZ4 over a preset dictionary
//!   ([`BEST_SPEED_MODE`]), 80 KiB target chunks, 1024
//!   documents per chunk. This is what `Lucene104Codec` selects, and its bytes
//!   are verified against Lucene 10.6.1 in
//!   `tests/portability/stored_fields.rs`.
//! * `Mode::BestCompression` – raw deflate over a preset dictionary
//!   ([`BEST_COMPRESSION_MODE`]), 480 KiB target chunks,
//!   4096 documents per chunk. Reachable through `Lucene104Codec::with_mode`.
//!
//! # What "compatible" means per mode
//!
//! `BEST_SPEED` compresses with `org.apache.lucene.util.compress.LZ4`, an
//! encoder Lucene specifies itself and this crate ports directly, so the files
//! are **byte-identical** to Lucene's. `tests/portability/stored_fields.rs`
//! asserts exactly that.
//!
//! `BEST_COMPRESSION` delegates to `java.util.zip.Deflater`, that is, to
//! whichever zlib the JVM happens to be linked against. Deflate output is
//! implementation-defined within RFC 1951 — two zlib builds, or zlib and
//! zlib-ng, legitimately emit different bytes for the same input — so byte
//! equality is not a property Lucene itself guarantees across JVMs.
//!
//! On the default `zlib-rs` backend this port therefore does not claim it. What
//! *is* guaranteed, and what the portability tests prove in both directions, is
//! that Lucene 10.6.1 reads every byte this port writes and this port reads
//! every byte Lucene writes; a ratio guard keeps the compression itself within
//! 10% of Lucene's. Building with `--features zlib-c` links the same C zlib
//! family the JVM uses and *does* give byte identity, which the same tests then
//! assert.
//!
//! Where the two differ is narrow and measured. Comparing a `zlib-rs`
//! `BEST_COMPRESSION` `.fdt` with Lucene's for the same content and segment id,
//! everything structural is identical: the chunk header, the `numStoredFields`
//! and `lengths` arrays, `dictLength`, `blockLength` and the count of one
//! dictionary plus ten sub blocks. What differs is the deflate payloads **and
//! the per-block `vInt` length prefixes that describe their sizes**, since
//! those prefixes record how long each payload turned out to be.

use std::cmp;
use std::fmt;
use std::sync::atomic::AtomicI32;
use std::sync::{Arc, LazyLock, Mutex};

use crate::codecs::codec_util::{
    check_footer, check_footer_after, check_footer_with_thrown, check_header, check_index_header,
    checksum_entire_file, index_header_length, retrieve_checksum, write_footer, write_header,
    write_index_header,
};
use crate::codecs::compressing::{
    self, CompressionMode, Compressor, Decompressor, MatchingReaders,
};
use crate::codecs::stored_fields::{
    merge_visitor_remapper, MergeVisitor, StoredFieldsFormat, StoredFieldsReader,
    StoredFieldsWriter,
};
use crate::codecs::stub::{
    FieldInfo, FieldInfos, SegmentInfo, StoredFieldVisitor, StoredFieldVisitorStatus,
};
use crate::error::{to_int_exact, LuceneError, LuceneErrorKind, Result};
use crate::index::{
    segment_file_name, DocIDMerger, DocIDMergerSub, DocMap, MergeState, StoredFieldDataInput,
};
use crate::store::{
    ByteArrayDataInput, ByteBuffersDataOutput, DataInput, DataOutput, Directory, IOContext,
    IndexInput, IndexOutput,
};
use crate::util::java_collections::java_float_hash_code;
use crate::util::packed::{
    shared_random_access_input, DirectMonotonicMeta, DirectMonotonicReader, DirectMonotonicWriter,
};
use crate::util::ArrayUtil;
use crate::util::BitUtil;
use crate::util::BytesRef;
use crate::util::IOUtils;
use crate::util::{java_byte_arraycopy, Accountable};

// -----------------------------------------------------------------------------
// Format constants
// -----------------------------------------------------------------------------

/// `Lucene90CompressingStoredFieldsWriter.FIELDS_EXTENSION`: the extension of
/// the stored fields file.
pub const FIELDS_EXTENSION: &str = "fdt";
const INDEX_EXTENSION: &str = "fdx";
const META_EXTENSION: &str = "fdm";

/// The literal of [`INDEX_CODEC_NAME`], shared with [`INDEX_META_CODEC_NAME`].
macro_rules! index_codec_name {
    () => {
        "Lucene90FieldsIndex"
    };
}
const INDEX_CODEC_NAME: &str = index_codec_name!();
/// `INDEX_CODEC_NAME + "Meta"`, a constant expression that javac folds into
/// one literal (`Lucene90CompressingStoredFieldsReader.java:176`).
// PERF: a constant, as in Java, instead of a string formatted per open.
const INDEX_META_CODEC_NAME: &str = concat!(index_codec_name!(), "Meta");

const TYPE_STRING: i32 = 0x00;
const TYPE_BYTE_ARR: i32 = 0x01;
const TYPE_NUMERIC_INT: i32 = 0x02;
const TYPE_NUMERIC_FLOAT: i32 = 0x03;
const TYPE_NUMERIC_LONG: i32 = 0x04;
const TYPE_NUMERIC_DOUBLE: i32 = 0x05;

// bits required to store the largest type constant
const TYPE_BITS: i32 = 3;
const TYPE_MASK: i32 = (1 << TYPE_BITS) - 1;

// version written into the data file
const DATA_VERSION_START: i32 = 1;
const DATA_VERSION_CURRENT: i32 = DATA_VERSION_START;

// version written into the meta and index files
const INDEX_VERSION_START: i32 = 0;
const INDEX_VERSION_CURRENT: i32 = INDEX_VERSION_START;
/// Oldest version the `.fdm` metadata header may carry.
///
/// Equivalent to `Lucene90CompressingStoredFieldsWriter.META_VERSION_START`.
/// The metadata header is *written* with [`DATA_VERSION_CURRENT`], not with
/// [`INDEX_VERSION_CURRENT`]: it belongs to the stored-fields data, and only
/// the `.fdx` file carries the fields-index version.
const META_VERSION_START: i32 = 0;

// timestamp compression multipliers
const SECOND_MS: i64 = 1000;
const HOUR_MS: i64 = 60 * 60 * SECOND_MS;
const DAY_MS: i64 = 24 * HOUR_MS;
const SECOND_ENCODING: i32 = 0x40;
const HOUR_ENCODING: i32 = 0x80;
const DAY_ENCODING: i32 = 0xC0;

const NEGATIVE_ZERO_FLOAT_BITS: u32 = 0x80000000;
const NEGATIVE_ZERO_DOUBLE_BITS: u64 = 0x8000000000000000;

const STORED_FIELDS_INTS_BLOCK_SIZE: usize = 128;

// -----------------------------------------------------------------------------
// StoredFieldsInts
// -----------------------------------------------------------------------------

/// Port of `org.apache.lucene.codecs.lucene90.compressing.StoredFieldsInts`.
///
/// Packed integer encoding for the per-chunk `numStoredFields` and
/// `lengths` arrays.
///
/// Package-private in Java; public here because Rust has no package
/// visibility and `TestStoredFieldsInt` calls it.
pub struct StoredFieldsInts;

impl StoredFieldsInts {
    /// Writes `count` non-negative integers from `values[start..]`.
    ///
    /// Equivalent to the package-private static
    /// `StoredFieldsInts.writeInts(int[], int, int, DataOutput)`.
    pub fn write_ints(
        values: &[i32],
        start: usize,
        count: usize,
        out: &mut dyn DataOutput,
    ) -> Result<()> {
        if count == 0 {
            return Ok(());
        }

        let mut all_equal = true;
        for i in 1..count {
            if values[start + i] != values[start] {
                all_equal = false;
                break;
            }
        }

        if all_equal {
            out.write_byte(0)?;
            out.write_v_int(values[start])?;
            return Ok(());
        }

        let mut max: u32 = 0;
        for i in 0..count {
            max |= values[start + i] as u32;
        }

        if max <= 0xff {
            out.write_byte(8)?;
            Self::write_ints8(out, count, values, start)?;
        } else if max <= 0xffff {
            out.write_byte(16)?;
            Self::write_ints16(out, count, values, start)?;
        } else {
            out.write_byte(32)?;
            Self::write_ints32(out, count, values, start)?;
        }
        Ok(())
    }

    fn write_ints8(
        out: &mut dyn DataOutput,
        count: usize,
        values: &[i32],
        offset: usize,
    ) -> Result<()> {
        let mut k = 0usize;
        while k + STORED_FIELDS_INTS_BLOCK_SIZE - 1 < count {
            let step = offset + k;
            for i in 0..16 {
                let l: u64 = ((values[step + i] as u64) << 56)
                    | ((values[step + 16 + i] as u64) << 48)
                    | ((values[step + 32 + i] as u64) << 40)
                    | ((values[step + 48 + i] as u64) << 32)
                    | ((values[step + 64 + i] as u64) << 24)
                    | ((values[step + 80 + i] as u64) << 16)
                    | ((values[step + 96 + i] as u64) << 8)
                    | (values[step + 112 + i] as u64);
                Self::write_le_long(out, l)?;
            }
            k += STORED_FIELDS_INTS_BLOCK_SIZE;
        }
        for k in k..count {
            out.write_byte(values[offset + k] as u8)?;
        }
        Ok(())
    }

    fn write_ints16(
        out: &mut dyn DataOutput,
        count: usize,
        values: &[i32],
        offset: usize,
    ) -> Result<()> {
        let mut k = 0usize;
        while k + STORED_FIELDS_INTS_BLOCK_SIZE - 1 < count {
            let step = offset + k;
            for i in 0..32 {
                let l: u64 = ((values[step + i] as u64) << 48)
                    | ((values[step + 32 + i] as u64) << 32)
                    | ((values[step + 64 + i] as u64) << 16)
                    | (values[step + 96 + i] as u64);
                Self::write_le_long(out, l)?;
            }
            k += STORED_FIELDS_INTS_BLOCK_SIZE;
        }
        for k in k..count {
            Self::write_le_short(out, values[offset + k] as u16)?;
        }
        Ok(())
    }

    fn write_ints32(
        out: &mut dyn DataOutput,
        count: usize,
        values: &[i32],
        offset: usize,
    ) -> Result<()> {
        let mut k = 0usize;
        while k + STORED_FIELDS_INTS_BLOCK_SIZE - 1 < count {
            let step = offset + k;
            for i in 0..64 {
                let l: u64 = ((values[step + i] as u64) << 32) | (values[step + 64 + i] as u64);
                Self::write_le_long(out, l)?;
            }
            k += STORED_FIELDS_INTS_BLOCK_SIZE;
        }
        for k in k..count {
            Self::write_le_int(out, values[offset + k] as u32)?;
        }
        Ok(())
    }

    // Java's `DataOutput.writeShort/writeInt/writeLong` and the matching
    // `DataInput` readers are **little-endian**, and every fixed-width value of
    // this format goes through them. The helpers below exist only to spell that
    // out at each call site; they are the plain little-endian primitives.

    fn write_le_short(out: &mut dyn DataOutput, s: u16) -> Result<()> {
        out.write_short(s as i16)
    }

    fn write_le_int(out: &mut dyn DataOutput, i: u32) -> Result<()> {
        out.write_int(i as i32)
    }

    fn write_le_long(out: &mut dyn DataOutput, l: u64) -> Result<()> {
        out.write_long(l as i64)
    }

    /// Reads `count` integers into `values[offset..]`. Each value is
    /// guaranteed to fit in an unsigned 32-bit range.
    ///
    /// Equivalent to the package-private static
    /// `StoredFieldsInts.readInts(IndexInput, int, long[], int)`.
    pub fn read_ints(
        input: &mut dyn DataInput,
        count: usize,
        values: &mut [i64],
        offset: usize,
    ) -> Result<()> {
        if count == 0 {
            return Ok(());
        }
        // a Java `byte`, which the message prints with its sign
        let bpv = input.read_byte()? as i8;
        match bpv {
            0 => {
                let v = input.read_v_int()? as i64;
                values[offset..offset + count].fill(v);
            }
            8 => Self::read_ints8(input, count, values, offset)?,
            16 => Self::read_ints16(input, count, values, offset)?,
            32 => Self::read_ints32(input, count, values, offset)?,
            _ => {
                // `StoredFieldsInts.java:134`: an `IOException`.
                return Err(LuceneError::from(std::io::Error::other(format!(
                    "Unsupported number of bits per value: {bpv}"
                ))));
            }
        }
        Ok(())
    }

    fn read_ints8(
        input: &mut dyn DataInput,
        count: usize,
        values: &mut [i64],
        offset: usize,
    ) -> Result<()> {
        let mut k = 0usize;
        while k + STORED_FIELDS_INTS_BLOCK_SIZE - 1 < count {
            let step = offset + k;
            for i in 0..16 {
                let l = Self::read_le_long(input)?;
                values[step + i] = ((l >> 56) & 0xFF) as i64;
                values[step + 16 + i] = ((l >> 48) & 0xFF) as i64;
                values[step + 32 + i] = ((l >> 40) & 0xFF) as i64;
                values[step + 48 + i] = ((l >> 32) & 0xFF) as i64;
                values[step + 64 + i] = ((l >> 24) & 0xFF) as i64;
                values[step + 80 + i] = ((l >> 16) & 0xFF) as i64;
                values[step + 96 + i] = ((l >> 8) & 0xFF) as i64;
                values[step + 112 + i] = (l & 0xFF) as i64;
            }
            k += STORED_FIELDS_INTS_BLOCK_SIZE;
        }
        for k in k..count {
            values[offset + k] = input.read_byte()? as i64;
        }
        Ok(())
    }

    fn read_ints16(
        input: &mut dyn DataInput,
        count: usize,
        values: &mut [i64],
        offset: usize,
    ) -> Result<()> {
        let mut k = 0usize;
        while k + STORED_FIELDS_INTS_BLOCK_SIZE - 1 < count {
            let step = offset + k;
            for i in 0..32 {
                let l = Self::read_le_long(input)?;
                values[step + i] = ((l >> 48) & 0xFFFF) as i64;
                values[step + 32 + i] = ((l >> 32) & 0xFFFF) as i64;
                values[step + 64 + i] = ((l >> 16) & 0xFFFF) as i64;
                values[step + 96 + i] = (l & 0xFFFF) as i64;
            }
            k += STORED_FIELDS_INTS_BLOCK_SIZE;
        }
        for k in k..count {
            values[offset + k] = Self::read_le_short(input)? as i64;
        }
        Ok(())
    }

    fn read_ints32(
        input: &mut dyn DataInput,
        count: usize,
        values: &mut [i64],
        offset: usize,
    ) -> Result<()> {
        let mut k = 0usize;
        while k + STORED_FIELDS_INTS_BLOCK_SIZE - 1 < count {
            let step = offset + k;
            for i in 0..64 {
                let l = Self::read_le_long(input)?;
                values[step + i] = ((l >> 32) & 0xFFFFFFFF) as i64;
                values[step + 64 + i] = (l & 0xFFFFFFFF) as i64;
            }
            k += STORED_FIELDS_INTS_BLOCK_SIZE;
        }
        for k in k..count {
            // `StoredFieldsInts.java:193`: `readInt()`, sign-extended, unlike
            // the values of the blocks above
            values[offset + k] = i64::from(input.read_int()?);
        }
        Ok(())
    }

    fn read_le_short(input: &mut dyn DataInput) -> Result<u16> {
        Ok(input.read_short()? as u16)
    }

    fn read_le_int(input: &mut dyn DataInput) -> Result<u32> {
        Ok(input.read_int()? as u32)
    }

    fn read_le_long(input: &mut dyn DataInput) -> Result<u64> {
        Ok(input.read_long()? as u64)
    }
}

// -----------------------------------------------------------------------------
// FieldsIndex
// -----------------------------------------------------------------------------

/// Port of `org.apache.lucene.codecs.lucene90.compressing.FieldsIndex`.
///
/// Doc-id to block-offset mapping used by the stored-fields reader.
pub(crate) trait FieldsIndex: Send + Sync {
    /// Returns the block that contains `doc_id`.
    ///
    /// Equivalent to `FieldsIndex.getBlockID(int)`.
    fn get_block_id(&self, doc_id: i32) -> Result<i64>;

    /// Returns the file pointer where the given block starts.
    ///
    /// Equivalent to `FieldsIndex.getBlockStartPointer(long)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::CorruptIndex`] when the index holds no such
    /// block, where Java's monotonic reader throws an unchecked
    /// `ArrayIndexOutOfBoundsException`.
    fn get_block_start_pointer(&self, block_id: i64) -> Result<i64>;

    /// Returns the byte length of the given block.
    ///
    /// Equivalent to `FieldsIndex.getBlockLength(long)`.
    ///
    /// # Errors
    ///
    /// As [`get_block_start_pointer`](Self::get_block_start_pointer).
    fn get_block_length(&self, block_id: i64) -> Result<i64>;

    /// Returns the file pointer where the block containing `doc_id` starts.
    ///
    /// Equivalent to `FieldsIndex.getStartPointer(int)` (`FieldsIndex.java:34-36`).
    fn get_start_pointer(&self, doc_id: i32) -> Result<i64> {
        let block_id = self.get_block_id(doc_id)?;
        self.get_block_start_pointer(block_id)
    }

    /// Validates the integrity of the index.
    fn check_integrity(&self) -> Result<()>;

    /// Creates an independent copy.
    fn clone_index(&self) -> Result<Box<dyn FieldsIndex>>;

    /// Closes any open resources.
    fn close(&mut self) -> Result<()>;
}

// -----------------------------------------------------------------------------
// FieldsIndexReader
// -----------------------------------------------------------------------------

/// Port of `org.apache.lucene.codecs.lucene90.compressing.FieldsIndexReader`.
///
/// Reader side of the block index: the documents and start pointers of the
/// chunks are read by two `DirectMonotonicReader`s over slices of the
/// `.fdx`/`.tvx` file, built once in the constructor and once per clone, as
/// Java builds them (`FieldsIndexReader.java:85-90, 106-111`); a lookup reads
/// the monotonic blocks it needs and nothing is decoded ahead of it.
pub(crate) struct FieldsIndexReader {
    max_doc: i32,
    block_shift: i32,
    num_chunks: i32,
    /// Java's `docsMeta`, shared by reference with every clone and with the
    /// readers built over it (`FieldsIndexReader.java:93-98, 145-152`).
    docs_meta: Arc<DirectMonotonicMeta>,
    /// Java's `startPointersMeta`, shared as [`docs_meta`](Self::docs_meta).
    start_pointers_meta: Arc<DirectMonotonicMeta>,
    /// The `.fdx` file, which Java keeps open and slices.
    index_input: Box<dyn IndexInput>,
    docs_start_pointer: i64,
    docs_end_pointer: i64,
    start_pointers_start_pointer: i64,
    start_pointers_end_pointer: i64,
    /// Java's `docs`.
    docs: DirectMonotonicReader,
    /// Java's `startPointers`.
    start_pointers: DirectMonotonicReader,
    max_pointer: i64,
}

impl FieldsIndexReader {
    /// Equivalent to `FieldsIndexReader(Directory, String, String, String,
    /// String, byte[], IndexInput, IOContext)` (`FieldsIndexReader.java:49-91`).
    ///
    /// When the index header or the footer cannot be read, the `.fdx` input is
    /// closed before the error is returned, as Java's `finally` closes it; a
    /// failure of that close replaces the original error, as an exception
    /// thrown from a `finally` block does.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        directory: &dyn Directory,
        segment: &str,
        suffix: &str,
        extension: &str,
        codec_name: &str,
        id: [u8; 16],
        meta_in: &mut dyn DataInput,
        io_context: &dyn IOContext,
    ) -> Result<Self> {
        let max_doc = meta_in.read_int()?;
        let block_shift = meta_in.read_int()?;
        let num_chunks = meta_in.read_int()?;
        let docs_start_pointer = meta_in.read_long()?;
        let docs_meta = Arc::new(DirectMonotonicMeta::load(
            meta_in,
            i64::from(num_chunks),
            block_shift,
        )?);
        let docs_end_pointer = meta_in.read_long()?;
        let start_pointers_start_pointer = docs_end_pointer;
        let start_pointers_meta = Arc::new(DirectMonotonicMeta::load(
            meta_in,
            i64::from(num_chunks),
            block_shift,
        )?);
        let start_pointers_end_pointer = meta_in.read_long()?;
        let max_pointer = meta_in.read_long()?;

        let index_file = segment_file_name(segment, suffix, extension);
        let mut index_input = directory.open_input(
            &index_file,
            /* withHints, `FieldsIndexReader.java:72` */
            io_context
                .with_hints(&[crate::store::FileTypeHint::Index.shared()])
                .as_ref(),
        )?;

        // PERF: sized once, as Java's `codecName + "Idx"` is; `format!` grew it.
        let header_name = [codec_name, "Idx"].concat();
        let checked = IOUtils::try_block(|| {
            check_index_header(
                index_input.as_mut(),
                &header_name,
                INDEX_VERSION_START,
                INDEX_VERSION_CURRENT,
                &id,
                suffix,
            )?;
            retrieve_checksum(index_input.as_mut())
        });
        if let Err(error) = checked {
            // `finally { if (success == false) indexInput.close(); }`
            // (`FieldsIndexReader.java:73-83`).
            index_input.close()?;
            return Err(error.rethrow());
        }

        let (docs, start_pointers) = Self::monotonic_readers(
            index_input.as_ref(),
            &docs_meta,
            &start_pointers_meta,
            [
                docs_start_pointer,
                docs_end_pointer,
                start_pointers_start_pointer,
                start_pointers_end_pointer,
            ],
        )?;
        Ok(Self {
            max_doc,
            block_shift,
            num_chunks,
            docs_meta,
            start_pointers_meta,
            index_input,
            docs_start_pointer,
            docs_end_pointer,
            start_pointers_start_pointer,
            start_pointers_end_pointer,
            docs,
            start_pointers,
            max_pointer,
        })
    }

    /// Builds Java's `docs` and `startPointers` over their slices of
    /// `index_input` (`FieldsIndexReader.java:84-90, 105-111`):
    ///
    /// ```java
    /// docsSlice = indexInput.randomAccessSlice(docsStartPointer, docsEndPointer - docsStartPointer);
    /// startPointersSlice = indexInput.randomAccessSlice(
    ///     startPointersStartPointer, startPointersEndPointer - startPointersStartPointer);
    /// docs = DirectMonotonicReader.getInstance(docsMeta, docsSlice);
    /// startPointers = DirectMonotonicReader.getInstance(startPointersMeta, startPointersSlice);
    /// ```
    ///
    /// The lengths are Java's `long` differences, which wrap; a negative one is
    /// refused by `randomAccessSlice` with an `IllegalArgumentException`.
    fn monotonic_readers(
        index_input: &dyn IndexInput,
        docs_meta: &Arc<DirectMonotonicMeta>,
        start_pointers_meta: &Arc<DirectMonotonicMeta>,
        [docs_start, docs_end, start_pointers_start, start_pointers_end]: [i64; 4],
    ) -> Result<(DirectMonotonicReader, DirectMonotonicReader)> {
        let docs_slice =
            index_input.random_access_slice(docs_start, docs_end.wrapping_sub(docs_start))?;
        let start_pointers_slice = index_input.random_access_slice(
            start_pointers_start,
            start_pointers_end.wrapping_sub(start_pointers_start),
        )?;
        let docs = DirectMonotonicReader::with_random_access(
            Arc::clone(docs_meta),
            shared_random_access_input(docs_slice),
        )?;
        let start_pointers = DirectMonotonicReader::with_random_access(
            Arc::clone(start_pointers_meta),
            shared_random_access_input(start_pointers_slice),
        )?;
        Ok((docs, start_pointers))
    }
}

impl fmt::Debug for FieldsIndexReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FieldsIndexReader")
            .field("max_doc", &self.max_doc)
            .field("block_shift", &self.block_shift)
            .field("num_chunks", &self.num_chunks)
            .field("max_pointer", &self.max_pointer)
            .finish_non_exhaustive()
    }
}

impl FieldsIndexReader {
    /// Equivalent to `FieldsIndexReader.getMaxPointer()`.
    pub(crate) fn max_pointer(&self) -> i64 {
        self.max_pointer
    }
}

impl FieldsIndex for FieldsIndexReader {
    /// Equivalent to `FieldsIndexReader.getBlockID(int)`
    /// (`FieldsIndexReader.java:119-126`): `Objects.checkIndex(docID, maxDoc)`,
    /// then `docs.binarySearch(0, numChunks, docID)`, an exact match or
    /// `-2 - (-1 - insertionPoint)`, the block before the insertion point. An
    /// index without chunks answers `-1`, as Java's does.
    ///
    /// # Errors
    ///
    /// Returns the `java.lang.IndexOutOfBoundsException` of
    /// `Objects.checkIndex(docID, maxDoc)` (`FieldsIndexReader.java:121`), with
    /// the JDK's message `Index <docID> out of bounds for length <maxDoc>`, for
    /// a document outside the segment; and the errors of reading the index.
    fn get_block_id(&self, doc_id: i32) -> Result<i64> {
        if doc_id < 0 || doc_id >= self.max_doc {
            return Err(LuceneError::unchecked(
                "java.lang.IndexOutOfBoundsException",
                format!("Index {doc_id} out of bounds for length {}", self.max_doc),
            ));
        }
        let mut block_index =
            self.docs
                .binary_search(0, i64::from(self.num_chunks), i64::from(doc_id))?;
        if block_index < 0 {
            block_index = -2 - block_index;
        }
        Ok(block_index)
    }

    /// Equivalent to `FieldsIndexReader.getBlockStartPointer(long)`
    /// (`FieldsIndexReader.java:129-131`), `startPointers.get(blockIndex)`.
    /// Java throws an unchecked `ArrayIndexOutOfBoundsException` for a block
    /// the index does not hold; [`DirectMonotonicReader::get_checked`] answers
    /// it with a corrupt-index error.
    fn get_block_start_pointer(&self, block_id: i64) -> Result<i64> {
        self.start_pointers.get_checked(block_id)
    }

    /// Equivalent to `FieldsIndexReader.getBlockLength(long)`
    /// (`FieldsIndexReader.java:134-142`).
    fn get_block_length(&self, block_id: i64) -> Result<i64> {
        let end_pointer = if block_id == i64::from(self.num_chunks) - 1 {
            self.max_pointer
        } else {
            self.start_pointers.get_checked(block_id + 1)?
        };
        Ok(end_pointer - self.get_block_start_pointer(block_id)?)
    }

    fn check_integrity(&self) -> Result<()> {
        let mut input = self.index_input.clone_input()?;
        input.seek(0)?;
        checksum_entire_file(input.as_mut())?;
        Ok(())
    }

    /// Equivalent to `FieldsIndexReader.clone()` (`FieldsIndexReader.java:145-152`),
    /// the private copy constructor over a clone of `indexInput`, which builds
    /// its own `docs` and `startPointers` (`FieldsIndexReader.java:93-112`).
    fn clone_index(&self) -> Result<Box<dyn FieldsIndex>> {
        let index_input = self.index_input.clone_input()?;
        let (docs, start_pointers) = Self::monotonic_readers(
            index_input.as_ref(),
            &self.docs_meta,
            &self.start_pointers_meta,
            [
                self.docs_start_pointer,
                self.docs_end_pointer,
                self.start_pointers_start_pointer,
                self.start_pointers_end_pointer,
            ],
        )?;
        Ok(Box::new(Self {
            max_doc: self.max_doc,
            block_shift: self.block_shift,
            num_chunks: self.num_chunks,
            docs_meta: Arc::clone(&self.docs_meta),
            start_pointers_meta: Arc::clone(&self.start_pointers_meta),
            index_input,
            docs_start_pointer: self.docs_start_pointer,
            docs_end_pointer: self.docs_end_pointer,
            start_pointers_start_pointer: self.start_pointers_start_pointer,
            start_pointers_end_pointer: self.start_pointers_end_pointer,
            docs,
            start_pointers,
            max_pointer: self.max_pointer,
        }))
    }

    /// Equivalent to `FieldsIndexReader.close()` (`FieldsIndexReader.java:114-117`),
    /// `indexInput.close()`.
    fn close(&mut self) -> Result<()> {
        self.index_input.close()
    }
}

/// Rewrites the metadata file `meta_file` so that its fields index declares no
/// chunks, and recomputes the footer checksum: the hostile `.fdm`/`.tvm` that
/// reaches `FieldsIndexReader.getBlockID(int)` with `numChunks == 0` for a
/// non-empty segment, which Lucene opens.
///
/// `vints_before` is how many variable-length ints the format writes between
/// the index header and the fields-index metadata: one (`chunkSize`) for stored
/// fields, two (`packedIntsVersion`, `chunkSize`) for term vectors. Each
/// monotonic array must fit one 21-byte block of `DirectMonotonicWriter`
/// metadata (`min`, `avgInc`, `offset`, `bitsRequired`), which is removed.
#[cfg(test)]
pub(crate) fn declare_no_fields_index_chunks(
    dir: &dyn Directory,
    meta_file: &str,
    vints_before: usize,
) {
    const MONOTONIC_BLOCK_META: usize = 8 + 4 + 8 + 1;
    let ctx = &*crate::store::DEFAULT_IO_CONTEXT;
    let len = dir.file_length(meta_file).unwrap() as usize;
    let mut bytes = vec![0u8; len];
    dir.open_input(meta_file, ctx)
        .unwrap()
        .read_bytes(Some(&mut bytes), 0, len)
        .unwrap();
    // Index header: magic, codec name, version, segment id, suffix.
    let mut at = 4;
    at += 1 + bytes[at] as usize;
    at += 4 + 16;
    at += 1 + bytes[at] as usize;
    for _ in 0..vints_before {
        while bytes[at] & 0x80 != 0 {
            at += 1;
        }
        at += 1;
    }
    let int_at = |at: usize| i32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let (max_doc, block_shift, num_values) = (int_at(at), int_at(at + 4), int_at(at + 8));
    assert!(max_doc > 0 && num_values > 0 && num_values <= 1 << block_shift);
    let num_values_at = at + 8;
    let docs_meta_at = num_values_at + 4 + 8;
    bytes.drain(docs_meta_at..docs_meta_at + MONOTONIC_BLOCK_META);
    let start_pointers_meta_at = docs_meta_at + 8;
    bytes.drain(start_pointers_meta_at..start_pointers_meta_at + MONOTONIC_BLOCK_META);
    bytes[num_values_at..num_values_at + 4].copy_from_slice(&0i32.to_le_bytes());
    let body = bytes.len() - 8;
    let checksum = u64::from(crc32fast::hash(&bytes[..body]));
    bytes[body..].copy_from_slice(&checksum.to_be_bytes());
    dir.delete_file(meta_file).unwrap();
    let mut out = dir.create_output(meta_file, ctx).unwrap();
    out.write_bytes(&bytes, 0, bytes.len()).unwrap();
    out.close().unwrap();
}

// -----------------------------------------------------------------------------
// FieldsIndexWriter
// -----------------------------------------------------------------------------

/// Port of `org.apache.lucene.codecs.lucene90.compressing.FieldsIndexWriter`.
///
/// Writer side of the block index. As in Lucene, the per-chunk document
/// counts and start-pointer deltas are streamed to two temporary outputs
/// (`FieldsIndexWriter.java:83-87`) and only turned into the index file — two
/// monotonic arrays — by [`finish`](Self::finish), which then deletes the
/// temporary files. A writer that is closed without finishing, such as the one
/// of an aborted flush, deletes them and leaves no index file behind.
pub(crate) struct FieldsIndexWriter {
    dir: Arc<dyn Directory>,
    name: String,
    suffix: String,
    extension: String,
    codec_name: String,
    id: [u8; 16],
    block_shift: i32,
    io_context: Box<dyn IOContext>,
    /// `docsOut`, `null` once its file is deleted.
    docs_out: Option<Box<dyn IndexOutput>>,
    /// `filePointersOut`, `null` until created and once its file is deleted.
    file_pointers_out: Option<Box<dyn IndexOutput>>,
    total_docs: i32,
    total_chunks: i32,
    previous_fp: i64,
}

impl fmt::Debug for FieldsIndexWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FieldsIndexWriter")
            .field("name", &self.name)
            .field("block_shift", &self.block_shift)
            .field("total_chunks", &self.total_chunks)
            .field("total_docs", &self.total_docs)
            .finish_non_exhaustive()
    }
}

impl FieldsIndexWriter {
    /// Opens the two temporary outputs and writes their headers.
    ///
    /// Equivalent to the `FieldsIndexWriter` constructor
    /// (`FieldsIndexWriter.java:65-93`): when a header or the second output
    /// fails, the outputs opened so far are closed and deleted.
    ///
    /// # Errors
    ///
    /// Propagates what creating or writing a temporary output raised.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        dir: &Arc<dyn Directory>,
        name: &str,
        suffix: &str,
        extension: &str,
        codec_name: &str,
        id: [u8; 16],
        block_shift: i32,
        io_context: &dyn IOContext,
    ) -> Result<Self> {
        let docs_out =
            dir.create_temp_output(name, &format!("{codec_name}-doc_ids"), io_context)?;
        let mut writer = Self {
            dir: Arc::clone(dir),
            name: name.to_string(),
            suffix: suffix.to_string(),
            extension: extension.to_string(),
            codec_name: codec_name.to_string(),
            id,
            block_shift,
            io_context: io_context.with_hints(io_context.hints()),
            docs_out: Some(docs_out),
            file_pointers_out: None,
            total_docs: 0,
            total_chunks: 0,
            previous_fp: 0,
        };
        let opened = IOUtils::try_block(|| -> Result<()> {
            let docs_out = writer
                .docs_out
                .as_mut()
                .expect("INVARIANT: docs_out was just opened");
            write_header(
                docs_out.as_mut(),
                &format!("{codec_name}Docs"),
                INDEX_VERSION_CURRENT,
            )?;
            let file_pointers_out =
                writer
                    .file_pointers_out
                    .insert(writer.dir.create_temp_output(
                        name,
                        &format!("{codec_name}file_pointers"),
                        io_context,
                    )?);
            write_header(
                file_pointers_out.as_mut(),
                &format!("{codec_name}FilePointers"),
                INDEX_VERSION_CURRENT,
            )
        });
        if let Err(error) = opened {
            // `finally { if (success == false) close(); }`
            // (`FieldsIndexWriter.java:91-95`): what `close` throws replaces
            // the failure.
            writer.close()?;
            return Err(error.rethrow());
        }
        Ok(writer)
    }

    /// Records one chunk.
    ///
    /// Equivalent to `FieldsIndexWriter.writeIndex(int, long)`.
    ///
    /// # Errors
    ///
    /// Propagates what writing to a temporary output raised.
    pub(crate) fn write_index(&mut self, num_docs: i32, start_pointer: i64) -> Result<()> {
        debug_assert!(start_pointer >= self.previous_fp);
        Self::open_output(&mut self.docs_out)?.write_v_int(num_docs)?;
        Self::open_output(&mut self.file_pointers_out)?
            .write_v_long(start_pointer - self.previous_fp)?;
        self.previous_fp = start_pointer;
        self.total_docs += num_docs;
        self.total_chunks += 1;
        Ok(())
    }

    /// The output, or the `NullPointerException` of a call on `null`.
    fn open_output(
        output: &mut Option<Box<dyn IndexOutput>>,
    ) -> Result<&mut (dyn IndexOutput + 'static)> {
        output.as_deref_mut().ok_or_else(LuceneError::null_pointer)
    }

    /// Writes the index file from the two temporary outputs, then deletes
    /// them.
    ///
    /// Equivalent to `FieldsIndexWriter.finish(int, long, IndexOutput)`
    /// (`FieldsIndexWriter.java:106-180`).
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`] when `num_docs` is not the number
    /// of documents indexed, [`LuceneErrorKind::CorruptIndex`] when a temporary
    /// file does not read back as written, and propagates I/O failures.
    pub(crate) fn finish(
        &mut self,
        num_docs: i32,
        max_pointer: i64,
        meta_out: &mut dyn IndexOutput,
    ) -> Result<()> {
        if num_docs != self.total_docs {
            return Err(LuceneError::illegal_state(format!(
                "Expected {num_docs} docs, but got {}",
                self.total_docs
            )));
        }
        // `CodecUtil.writeFooter(docsOut); CodecUtil.writeFooter(filePointersOut);
        // IOUtils.close(docsOut, filePointersOut);`
        write_footer(Self::open_output(&mut self.docs_out)?)?;
        write_footer(Self::open_output(&mut self.file_pointers_out)?)?;
        IOUtils::close(
            [&mut self.docs_out, &mut self.file_pointers_out]
                .map(|o| o.as_mut().map(|o| move || o.close())),
        )?;

        let data_file = segment_file_name(&self.name, &self.suffix, &self.extension);
        let mut data_out = self
            .dir
            .create_output(&data_file, self.io_context.as_ref())?;
        // `try (IndexOutput dataOut = ...)`: closed whatever the body does.
        IOUtils::try_with_resource(
            data_out.as_mut(),
            |data_out| self.write_data(data_out, num_docs, max_pointer, meta_out),
            |data_out| data_out.close(),
        )
    }

    /// The body of `finish`'s `try (IndexOutput dataOut = ...)`.
    fn write_data(
        &mut self,
        data_out: &mut dyn IndexOutput,
        num_docs: i32,
        max_pointer: i64,
        meta_out: &mut dyn IndexOutput,
    ) -> Result<()> {
        let codec_name = self.codec_name.clone();
        write_index_header(
            data_out,
            &format!("{codec_name}Idx"),
            INDEX_VERSION_CURRENT,
            &self.id,
            &self.suffix,
        )?;

        let num_values = i64::from(self.total_chunks) + 1;
        meta_out.write_int(num_docs)?;
        meta_out.write_int(self.block_shift)?;
        meta_out.write_int(self.total_chunks + 1)?;
        meta_out.write_long(data_out.file_pointer())?;

        let docs_name = Self::open_output(&mut self.docs_out)?.name().to_string();
        {
            let mut docs_in = self.dir.open_checksum_input(&docs_name)?;
            IOUtils::try_with_resource(
                &mut docs_in,
                |docs_in| {
                    check_header(
                        docs_in.as_mut(),
                        &format!("{codec_name}Docs"),
                        INDEX_VERSION_CURRENT,
                        INDEX_VERSION_CURRENT,
                    )?;
                    let read = IOUtils::try_block(|| -> Result<()> {
                        let mut docs = DirectMonotonicWriter::new(
                            meta_out,
                            data_out,
                            num_values,
                            self.block_shift,
                        )?;
                        let mut doc = 0i64;
                        docs.add(doc)?;
                        for _ in 0..self.total_chunks {
                            doc += i64::from(docs_in.read_v_int()?);
                            docs.add(doc)?;
                        }
                        docs.finish()?;
                        if doc != i64::from(self.total_docs) {
                            // `FieldsIndexWriter.java:136-138`.
                            return Err(LuceneError::corrupt_index(
                                "Docs don't add up",
                                docs_in.to_java_string(),
                            ));
                        }
                        Ok(())
                    });
                    // `CodecUtil.checkFooter(docsIn, priorE)`, inside the
                    // try-with-resources over `docsIn`, which closes it on every exit.
                    check_footer_after(docs_in.as_mut(), read)
                },
                |docs_in| docs_in.close(),
            )?;
        }
        self.dir.delete_file(&docs_name)?;
        self.docs_out = None;

        meta_out.write_long(data_out.file_pointer())?;
        let file_pointers_name = Self::open_output(&mut self.file_pointers_out)?
            .name()
            .to_string();
        {
            let mut file_pointers_in = self.dir.open_checksum_input(&file_pointers_name)?;
            IOUtils::try_with_resource(
                &mut file_pointers_in,
                |file_pointers_in| {
                    check_header(
                        file_pointers_in.as_mut(),
                        &format!("{codec_name}FilePointers"),
                        INDEX_VERSION_CURRENT,
                        INDEX_VERSION_CURRENT,
                    )?;
                    let read = IOUtils::try_block(|| -> Result<()> {
                        let mut file_pointers = DirectMonotonicWriter::new(
                            meta_out,
                            data_out,
                            num_values,
                            self.block_shift,
                        )?;
                        let mut fp = 0i64;
                        for _ in 0..self.total_chunks {
                            fp += file_pointers_in.read_v_long()?;
                            file_pointers.add(fp)?;
                        }
                        if max_pointer < fp {
                            // `FieldsIndexWriter.java:161-163`.
                            return Err(LuceneError::corrupt_index(
                                "File pointers don't add up",
                                file_pointers_in.to_java_string(),
                            ));
                        }
                        file_pointers.add(max_pointer)?;
                        file_pointers.finish()?;
                        Ok(())
                    });
                    // `CodecUtil.checkFooter(filePointersIn, priorE)`, inside the
                    // try-with-resources over `filePointersIn`.
                    check_footer_after(file_pointers_in.as_mut(), read)
                },
                |file_pointers_in| file_pointers_in.close(),
            )?;
        }
        self.dir.delete_file(&file_pointers_name)?;
        self.file_pointers_out = None;

        meta_out.write_long(data_out.file_pointer())?;
        meta_out.write_long(max_pointer)?;

        write_footer(data_out)
    }

    /// Closes the temporary outputs and deletes the temporary files still
    /// there. After a [`finish`](Self::finish) that failed, that closes the
    /// outputs a second time, as in Lucene.
    ///
    /// Equivalent to `FieldsIndexWriter.close()` (`FieldsIndexWriter.java:183-201`):
    /// after a successful `finish` there is nothing left, so closing twice
    /// is a no-op. Both outputs are closed and both files deleted even when
    /// one step fails; as in a Java `finally`, a failure to delete replaces a
    /// failure to close.
    pub(crate) fn close(&mut self) -> Result<()> {
        IOUtils::try_finally(
            self,
            // `IOUtils.close(docsOut, filePointersOut)` in the `try` block.
            |writer| {
                IOUtils::close(
                    [&mut writer.docs_out, &mut writer.file_pointers_out]
                        .map(|o| o.as_mut().map(|o| move || o.close())),
                )
            },
            // `IOUtils.deleteFiles(dir, fileNames)` tries every file and
            // throws the first failure.
            |writer| {
                let outputs = [writer.docs_out.take(), writer.file_pointers_out.take()];
                let names = outputs.iter().map(|o| o.as_ref().map(|o| o.name()));
                IOUtils::delete_files_in(writer.dir.as_ref(), names)
            },
        )
    }
}

// -----------------------------------------------------------------------------
// Lucene90CompressingStoredFieldsWriter
// -----------------------------------------------------------------------------

// bulk merge is scary: its caused corruption bugs in the past.
// we try to be extra safe with this impl, but add an escape hatch to
// have a workaround for undiscovered bugs.

/// The setting that disables bulk merges when it is anything but `true`. Java
/// reads it as a system property; the environment variable of the same name is
/// read here, as for every other Lucene setting.
///
/// Equivalent to `Lucene90CompressingStoredFieldsWriter.BULK_MERGE_ENABLED_SYSPROP`.
const BULK_MERGE_ENABLED_SYSPROP: &str = "org.apache.lucene.codecs.lucene90.compressing.\
     Lucene90CompressingStoredFieldsWriter.enableBulkMerge";

/// Whether whole chunks may be copied by a merge, read once at first use.
///
/// Equivalent to `Lucene90CompressingStoredFieldsWriter.BULK_MERGE_ENABLED`:
/// `Boolean.parseBoolean` of the setting, `true` when it is absent.
static BULK_MERGE_ENABLED: LazyLock<bool> = LazyLock::new(|| {
    std::env::var_os(BULK_MERGE_ENABLED_SYSPROP)
        .is_none_or(|value| value.eq_ignore_ascii_case("true"))
});

/// How one source segment's stored fields are copied into the merged one.
///
/// Equivalent to the private enum
/// `org.apache.lucene.codecs.lucene90.compressing.Lucene90CompressingStoredFieldsWriter.MergeStrategy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MergeStrategy {
    /// Copy chunk by chunk in a compressed format.
    Bulk,

    /// Copy document by document in a decompressed format.
    Doc,

    /// Copy field by field of decompressed documents.
    Visitor,
}

/// One source segment of a stored-fields merge, together with the strategy
/// chosen for it.
///
/// Equivalent to the private class
/// `org.apache.lucene.codecs.lucene90.compressing.Lucene90CompressingStoredFieldsWriter.CompressingStoredFieldsMergeSub`.
struct CompressingStoredFieldsMergeSub {
    doc_map: DocMap,
    /// The constant `doc_map` adds, when that is all it does.
    doc_base: Option<i32>,
    reader_index: usize,
    max_doc: i32,
    merge_strategy: MergeStrategy,
    doc_id: i32,
    mapped_doc_id: i32,
}

impl DocIDMergerSub for CompressingStoredFieldsMergeSub {
    fn next_doc(&mut self) -> Result<i32> {
        self.doc_id += 1;
        if self.doc_id == self.max_doc {
            Ok(crate::search::NO_MORE_DOCS)
        } else {
            Ok(self.doc_id)
        }
    }

    fn doc_map(&self) -> &DocMap {
        &self.doc_map
    }

    #[inline]
    fn doc_base(&self) -> Option<i32> {
        self.doc_base
    }

    fn mapped_doc_id(&self) -> i32 {
        self.mapped_doc_id
    }

    fn set_mapped_doc_id(&mut self, doc_id: i32) {
        self.mapped_doc_id = doc_id;
    }
}

/// What one step of `DocIDMerger` tells the merge loop.
///
/// Java holds the `CompressingStoredFieldsMergeSub` that `DocIDMerger.next()`
/// returns and compares consecutive steps with `==`, that is by object
/// identity, to find the run of documents that one segment contributes in a
/// row (`Lucene90CompressingStoredFieldsWriter.java:628-637`). A `&mut`
/// reference cannot be held across the next call here, so the loop keeps the
/// sub's position in the merger — which is exactly its identity — together
/// with the fields it reads.
#[derive(Debug, Clone, Copy)]
struct StoredFieldsMergeStep {
    /// Position of the sub inside the merger; stands in for Java's identity
    /// comparison of the sub itself.
    sub_index: usize,
    reader_index: usize,
    doc_id: i32,
    merge_strategy: MergeStrategy,
    mapped_doc_id: i32,
}

/// Advances the merger one document and reports what it landed on, or `None`
/// once every source segment is exhausted.
///
/// Equivalent to `DocIDMerger.next()` as `Lucene90CompressingStoredFieldsWriter#merge`
/// uses it (`Lucene90CompressingStoredFieldsWriter.java:624`, `629`, `639`,
/// `646`).
fn next_stored_fields_step(
    merger: &mut DocIDMerger<CompressingStoredFieldsMergeSub>,
) -> Result<Option<StoredFieldsMergeStep>> {
    if merger.next_sub()?.is_none() {
        return Ok(None);
    }
    let sub_index = merger
        .current_index()
        .expect("INVARIANT: the sub DocIDMerger just returned is one of its subs");
    let sub = merger.sub(sub_index);
    Ok(Some(StoredFieldsMergeStep {
        sub_index,
        reader_index: sub.reader_index,
        doc_id: sub.doc_id,
        merge_strategy: sub.merge_strategy,
        mapped_doc_id: sub.mapped_doc_id,
    }))
}

/// Compresses blocks of stored documents.
pub struct Lucene90CompressingStoredFieldsWriter {
    index_writer: FieldsIndexWriter,
    meta_stream: Box<dyn IndexOutput>,
    fields_stream: Box<dyn IndexOutput>,
    compressor: Box<dyn Compressor>,
    compression_mode: Arc<dyn CompressionMode>,
    chunk_size: usize,
    max_docs_per_chunk: usize,
    buffered_docs: ByteBuffersDataOutput,
    num_stored_fields: Vec<i32>,
    end_offsets: Vec<i32>,
    doc_base: i32,
    num_buffered_docs: usize,
    num_stored_fields_in_doc: i32,
    num_chunks: i64,
    num_dirty_chunks: i64,
    num_dirty_docs: i64,
}

impl Lucene90CompressingStoredFieldsWriter {
    // Lucene: mirrors the nine-parameter `Lucene90CompressingStoredFieldsWriter` constructor.
    #[allow(clippy::too_many_arguments)]
    fn new(
        directory: &Arc<dyn Directory>,
        segment_info: &SegmentInfo,
        segment_suffix: &str,
        context: &dyn IOContext,
        format_name: &str,
        compression_mode: Arc<dyn CompressionMode>,
        chunk_size: usize,
        max_docs_per_chunk: usize,
        block_shift: i32,
    ) -> Result<Self> {
        let segment = segment_info.name.clone();
        let id = segment_info.id();

        // `boolean success = false; try { ... } finally { if (!success)
        // IOUtils.closeWhileHandlingException(metaStream, fieldsStream,
        // indexWriter); }` (`Lucene90CompressingStoredFieldsWriter.java:129-165`):
        // whatever fails, everything opened so far is closed, and the index
        // writer's close deletes its temporary files.
        let mut meta_stream: Option<Box<dyn IndexOutput>> = None;
        let mut fields_stream: Option<Box<dyn IndexOutput>> = None;
        let mut index_writer: Option<FieldsIndexWriter> = None;
        let opened = IOUtils::try_block(|| -> Result<()> {
            let meta_file = segment_file_name(&segment, segment_suffix, META_EXTENSION);
            let meta = meta_stream.insert(directory.create_output(&meta_file, context)?);
            write_index_header(
                meta.as_mut(),
                &format!("{INDEX_CODEC_NAME}Meta"),
                DATA_VERSION_CURRENT,
                &id,
                segment_suffix,
            )?;
            debug_assert!(
                i64::from(index_header_length(
                    &format!("{INDEX_CODEC_NAME}Meta"),
                    segment_suffix
                )) == meta.file_pointer()
            );

            let fields_file = segment_file_name(&segment, segment_suffix, FIELDS_EXTENSION);
            let fields = fields_stream.insert(
                directory.create_output(
                    &fields_file,
                    context
                        .union(&[
                            crate::store::DataAccessHint::Sequential.shared(),
                            crate::store::NoReuseHint.shared(),
                        ])
                        .as_ref(),
                )?,
            );
            write_index_header(
                fields.as_mut(),
                format_name,
                DATA_VERSION_CURRENT,
                &id,
                segment_suffix,
            )?;
            debug_assert!(
                i64::from(index_header_length(format_name, segment_suffix))
                    == fields.file_pointer()
            );

            index_writer = Some(FieldsIndexWriter::new(
                directory,
                &segment,
                segment_suffix,
                INDEX_EXTENSION,
                INDEX_CODEC_NAME,
                id,
                block_shift,
                context,
            )?);

            meta.write_v_int(chunk_size as i32)?;
            Ok(())
        });
        if let Err(error) = opened {
            IOUtils::close_while_handling_exception([
                meta_stream.and_then(|mut out| IOUtils::closeable(move || out.close())),
                fields_stream.and_then(|mut out| IOUtils::closeable(move || out.close())),
                index_writer.and_then(|mut writer| IOUtils::closeable(move || writer.close())),
            ])?;
            return Err(error.rethrow());
        }
        let (Some(meta_stream), Some(fields_stream), Some(index_writer)) =
            (meta_stream, fields_stream, index_writer)
        else {
            unreachable!("INVARIANT: a successful open set all three resources");
        };

        Ok(Self {
            index_writer,
            meta_stream,
            fields_stream,
            compressor: compression_mode.new_compressor(),
            compression_mode,
            chunk_size,
            max_docs_per_chunk,
            buffered_docs: ByteBuffersDataOutput::new_resettable_instance(),
            num_stored_fields: vec![0; 16],
            end_offsets: vec![0; 16],
            doc_base: 0,
            num_buffered_docs: 0,
            num_stored_fields_in_doc: 0,
            num_chunks: 0,
            num_dirty_chunks: 0,
            num_dirty_docs: 0,
        })
    }

    fn write_field_header(&mut self, info: &FieldInfo, type_bits: i32) -> Result<()> {
        let info_and_bits = ((info.number as u64) << (TYPE_BITS as u32)) | (type_bits as u64);
        self.buffered_docs.write_v_long(info_and_bits as i64)
    }

    fn save_ints(values: &[i32], length: usize, out: &mut dyn DataOutput) -> Result<()> {
        if length == 1 {
            out.write_v_int(values[0])
        } else {
            StoredFieldsInts::write_ints(values, 0, length, out)
        }
    }

    fn trigger_flush(&self) -> bool {
        self.buffered_docs.size() >= self.chunk_size
            || self.num_buffered_docs >= self.max_docs_per_chunk
    }

    fn write_header(
        &mut self,
        doc_base: i32,
        num_buffered_docs: usize,
        sliced: bool,
        dirty_chunk: bool,
    ) -> Result<()> {
        let sliced_bit = if sliced { 1 } else { 0 };
        let dirty_bit = if dirty_chunk { 2 } else { 0 };
        self.fields_stream.write_v_int(doc_base)?;
        self.fields_stream
            .write_v_int(((num_buffered_docs as i32) << 2) | dirty_bit | sliced_bit)
    }

    /// Compresses and writes the buffered documents as one chunk.
    ///
    /// Equivalent to `Lucene90CompressingStoredFieldsWriter.flush(boolean)`.
    /// `force` is the caller's statement that the chunk is *not* full — the
    /// end of a segment, or a bulk merge about to copy whole chunks — so it
    /// must be exactly the opposite of [`trigger_flush`](Self::trigger_flush),
    /// which is what Java asserts (`Lucene90CompressingStoredFieldsWriter.java:238`).
    fn flush(&mut self, force: bool) -> Result<()> {
        debug_assert!(self.trigger_flush() != force);
        self.num_chunks += 1;
        if force {
            self.num_dirty_chunks += 1;
            self.num_dirty_docs += self.num_buffered_docs as i64;
        }
        let start_pointer = self.fields_stream.file_pointer();
        self.index_writer
            .write_index(self.num_buffered_docs as i32, start_pointer)?;

        // Transform end offsets into lengths in place.
        for i in (1..self.num_buffered_docs).rev() {
            self.end_offsets[i] -= self.end_offsets[i - 1];
            debug_assert!(self.end_offsets[i] >= 0);
        }

        let sliced = self.buffered_docs.size() >= 2 * self.chunk_size;
        self.write_header(self.doc_base, self.num_buffered_docs, sliced, force)?;
        Self::save_ints(
            &self.num_stored_fields,
            self.num_buffered_docs,
            self.fields_stream.as_mut(),
        )?;
        Self::save_ints(
            &self.end_offsets,
            self.num_buffered_docs,
            self.fields_stream.as_mut(),
        )?;

        // `ByteBuffersDataInput bytebuffers = bufferedDocs.toDataInput()`
        // (`Lucene90CompressingStoredFieldsWriter.java:255-267`).
        let mut bytebuffers = self.buffered_docs.to_data_input()?;
        if sliced {
            // big chunk, slice it, using ByteBuffersDataInput ignore memory copy
            let capacity = bytebuffers.length();
            let chunk_size = self.chunk_size;
            for compressed in (0..capacity).step_by(chunk_size) {
                let l = cmp::min(chunk_size, capacity - compressed);
                let mut bbdi = bytebuffers.slice(compressed, l)?;
                self.compressor
                    .compress(&mut bbdi, self.fields_stream.as_mut())?;
            }
        } else {
            self.compressor
                .compress(&mut bytebuffers, self.fields_stream.as_mut())?;
        }

        self.doc_base += self.num_buffered_docs as i32;
        self.num_buffered_docs = 0;
        self.buffered_docs.reset()?;
        Ok(())
    }

    /// Returns whether `candidate` should be recompressed rather than
    /// bulk-merged.
    ///
    /// The last chunk written for a segment is typically incomplete, so without
    /// recompressing, in some worst-case situations (frequent reopens with tiny
    /// flushes) the compression ratio degrades over time. A segment counts as
    /// dirty only when it has enough dirty documents to fill a whole block
    /// *and* more than one per cent of its blocks are dirty.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene90.compressing.Lucene90CompressingStoredFieldsWriter#tooDirty`.
    fn too_dirty(&self, candidate: &Lucene90CompressingStoredFieldsReader) -> bool {
        candidate.num_dirty_docs() > self.max_docs_per_chunk as i64
            && candidate.num_dirty_chunks() * 100 > candidate.num_chunks()
    }

    /// Decides how one source segment's stored fields should be merged.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene90.compressing.Lucene90CompressingStoredFieldsWriter#getMergeStrategy`.
    fn get_merge_strategy(
        &self,
        merge_state: &MergeState,
        matching_readers: &MatchingReaders,
        reader_index: usize,
    ) -> MergeStrategy {
        let candidate = merge_state.stored_fields_readers[reader_index]
            .as_ref()
            .and_then(|reader| reader.as_any())
            .and_then(|any| any.downcast_ref::<Lucene90CompressingStoredFieldsReader>());
        let Some(reader) = candidate else {
            return MergeStrategy::Visitor;
        };
        if !matching_readers.matching_readers[reader_index]
            || reader.version() != DATA_VERSION_CURRENT
        {
            return MergeStrategy::Visitor;
        }
        if *BULK_MERGE_ENABLED
            && compressing::same_mode(reader.compression_mode(), &self.compression_mode)
            && i64::from(reader.chunk_size()) == self.chunk_size as i64
            // it's not worth fine-graining this if there are deletions.
            && merge_state.live_docs[reader_index].is_none()
            && !self.too_dirty(reader)
        {
            MergeStrategy::Bulk
        } else {
            MergeStrategy::Doc
        }
    }

    /// Copies one document from `reader` in its decompressed form, re-encoding
    /// it into this writer's own chunk buffer.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::CorruptIndex`] when the source chunk is
    /// inconsistent, and propagates any I/O error.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene90.compressing.Lucene90CompressingStoredFieldsWriter#copyOneDoc`.
    fn copy_one_doc(
        &mut self,
        reader: &Lucene90CompressingStoredFieldsReader,
        doc_id: i32,
    ) -> Result<()> {
        debug_assert_eq!(reader.version(), DATA_VERSION_CURRENT);
        let doc = reader.serialized_document(doc_id)?;
        self.start_document()?;
        let length = i64::from(doc.length);
        match doc.input {
            DocumentInput::Chunk { bytes, position } => self
                .buffered_docs
                .copy_bytes(&mut array_input(&bytes.bytes, position), length)?,
            DocumentInput::Window { bytes, position } => self
                .buffered_docs
                .copy_bytes(&mut array_input(&bytes, position), length)?,
            DocumentInput::Sliced(mut input) => {
                self.buffered_docs.copy_bytes(&mut input, length)?;
            }
        }
        self.num_stored_fields_in_doc = doc.num_stored_fields;
        self.finish_document()?;
        Ok(())
    }

    /// Copies documents `[from_doc_id, to_doc_id)` of one source segment,
    /// moving whole compressed chunks byte for byte wherever a chunk boundary
    /// allows it and falling back to
    /// [`copy_one_doc`](Self::copy_one_doc) for the documents at either end
    /// that do not line up with one.
    ///
    /// Only the chunk header is rewritten, to rebase the document numbers onto
    /// the merged segment; the compressed payload is copied verbatim, which is
    /// what makes a bulk merge cheap.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::CorruptIndex`] when a chunk header disagrees with
    /// the stored-fields index, and propagates any I/O error.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene90.compressing.Lucene90CompressingStoredFieldsWriter#copyChunks`.
    fn copy_chunks(
        &mut self,
        merge_state: &MergeState,
        sub: &CompressingStoredFieldsMergeSub,
        from_doc_id: i32,
        to_doc_id: i32,
    ) -> Result<()> {
        let reader = merge_state.stored_fields_readers[sub.reader_index]
            .as_ref()
            .and_then(|reader| reader.as_any())
            .and_then(|any| any.downcast_ref::<Lucene90CompressingStoredFieldsReader>())
            // `(Lucene90CompressingStoredFieldsReader) readers[readerIndex]`: only a segment
            // `canPerformBulkMerge` accepted reaches here, and that check
            // already required this class.
            .expect("INVARIANT: a bulk-merged segment has a Lucene90CompressingStoredFieldsReader");
        debug_assert_eq!(reader.version(), DATA_VERSION_CURRENT);
        debug_assert_eq!(i64::from(reader.chunk_size()), self.chunk_size as i64);
        debug_assert!(compressing::same_mode(
            reader.compression_mode(),
            &self.compression_mode
        ));
        debug_assert!(!self.too_dirty(reader));
        debug_assert!(merge_state.live_docs[sub.reader_index].is_none());

        let mut doc_id = from_doc_id;

        // copy docs that belong to the previous chunk
        while doc_id < to_doc_id && reader.is_loaded(doc_id)? {
            self.copy_one_doc(reader, doc_id)?;
            doc_id += 1;
        }
        if doc_id >= to_doc_id {
            return Ok(());
        }
        // copy chunks
        let mut from_pointer = reader.index_reader().get_start_pointer(doc_id)?;
        let to_pointer = if to_doc_id == sub.max_doc {
            reader.max_pointer()
        } else {
            reader.index_reader().get_start_pointer(to_doc_id)?
        };
        if from_pointer < to_pointer {
            if self.num_buffered_docs > 0 {
                self.flush(true)?;
            }
            let mut raw_docs = reader.fields_stream()?;
            raw_docs.seek(from_pointer)?;
            loop {
                let base = raw_docs.read_v_int()?;
                let code = raw_docs.read_v_int()?;
                let buffered_docs = ((code as u32) >> 2) as i32;
                if base != doc_id {
                    // `Lucene90CompressingStoredFieldsWriter.java:562-564`.
                    return Err(LuceneError::corrupt_index(
                        format!("invalid state: base={base}, docID={doc_id}"),
                        raw_docs.to_java_string(),
                    ));
                }
                // write a new index entry and new header for this chunk.
                self.index_writer
                    .write_index(buffered_docs, self.fields_stream.file_pointer())?;
                self.fields_stream.write_v_int(self.doc_base)?; // rebase
                self.fields_stream.write_v_int(code)?;
                doc_id += buffered_docs;
                self.doc_base += buffered_docs;
                if doc_id > to_doc_id {
                    // `Lucene90CompressingStoredFieldsWriter.java:572-579`.
                    return Err(LuceneError::corrupt_index(
                        format!(
                            "invalid state: base={base}, count={buffered_docs}, toDocID={to_doc_id}"
                        ),
                        raw_docs.to_java_string(),
                    ));
                }
                // copy bytes until the next chunk boundary (or end of chunk data).
                // using the stored fields index for this isn't the most efficient, but fast
                // enough and is a source of redundancy for detecting bad things.
                let end_chunk_pointer = if doc_id == sub.max_doc {
                    reader.max_pointer()
                } else {
                    reader.index_reader().get_start_pointer(doc_id)?
                };
                let to_copy = end_chunk_pointer - raw_docs.file_pointer()?;
                self.fields_stream.copy_bytes(raw_docs.as_mut(), to_copy)?;
                self.num_chunks += 1;
                let dirty_chunk = (code & 2) != 0;
                if dirty_chunk {
                    debug_assert!((buffered_docs as usize) < self.max_docs_per_chunk);
                    self.num_dirty_chunks += 1;
                    self.num_dirty_docs += i64::from(buffered_docs);
                }
                from_pointer = end_chunk_pointer;
                if from_pointer >= to_pointer {
                    break;
                }
            }
        }

        // copy leftover docs that don't form a complete chunk
        debug_assert!(!reader.is_loaded(doc_id)?);
        while doc_id < to_doc_id {
            self.copy_one_doc(reader, doc_id)?;
            doc_id += 1;
        }
        Ok(())
    }

    /// `Lucene90CompressingStoredFieldsWriter.writeZFloat`; package-private in Java, `pub` for the
    /// core tests.
    pub fn write_z_float(out: &mut dyn DataOutput, value: f32) -> Result<()> {
        let int_val = value as i32;
        // `Float.floatToIntBits`: every NaN is written as the canonical one.
        let float_bits = java_float_hash_code(value) as u32;

        if value == int_val as f32
            && (-1..=0x7D).contains(&int_val)
            && float_bits != NEGATIVE_ZERO_FLOAT_BITS
        {
            out.write_byte((0x80 | (1 + int_val)) as u8)
        } else if (float_bits >> 31) == 0 {
            out.write_byte((float_bits >> 24) as u8)?;
            StoredFieldsInts::write_le_short(out, (float_bits >> 8) as u16)?;
            out.write_byte(float_bits as u8)
        } else {
            out.write_byte(0xFF)?;
            StoredFieldsInts::write_le_int(out, float_bits)
        }
    }

    /// `Lucene90CompressingStoredFieldsWriter.writeZDouble`; package-private in Java, `pub` for the
    /// core tests.
    pub fn write_z_double(out: &mut dyn DataOutput, value: f64) -> Result<()> {
        let int_val = value as i32;
        // `Double.doubleToLongBits`: every NaN is written as the canonical one.
        let double_bits = if value.is_nan() {
            0x7ff8_0000_0000_0000
        } else {
            value.to_bits()
        };

        if value == int_val as f64
            && (-1..=0x7C).contains(&int_val)
            && double_bits != NEGATIVE_ZERO_DOUBLE_BITS
        {
            out.write_byte((0x80 | (int_val + 1)) as u8)
        } else if value == (value as f32) as f64 {
            out.write_byte(0xFE)?;
            StoredFieldsInts::write_le_int(out, (value as f32).to_bits())
        } else if (double_bits >> 63) == 0 {
            out.write_byte((double_bits >> 56) as u8)?;
            StoredFieldsInts::write_le_int(out, (double_bits >> 24) as u32)?;
            StoredFieldsInts::write_le_short(out, (double_bits >> 8) as u16)?;
            out.write_byte(double_bits as u8)
        } else {
            out.write_byte(0xFF)?;
            StoredFieldsInts::write_le_long(out, double_bits)
        }
    }

    /// `Lucene90CompressingStoredFieldsWriter.writeTLong`; package-private in Java, `pub` for the
    /// core tests.
    pub fn write_t_long(out: &mut dyn DataOutput, mut value: i64) -> Result<()> {
        let header: u8;
        if value % SECOND_MS != 0 {
            header = 0;
        } else if value % DAY_MS == 0 {
            header = DAY_ENCODING as u8;
            value /= DAY_MS;
        } else if value % HOUR_MS == 0 {
            header = HOUR_ENCODING as u8;
            value /= HOUR_MS;
        } else {
            header = SECOND_ENCODING as u8;
            value /= SECOND_MS;
        }

        let zigzag = BitUtil::zig_zag_encode_long(value);
        let mut header = header | (zigzag & 0x1F) as u8;
        // Java shifts with `>>>`: the zig-zag encoding of a value of magnitude
        // 2^62 or more has its top bit set, and an arithmetic shift would keep
        // that bit, yielding a negative `upperBits` that no `vLong` can carry.
        let upper = ((zigzag as u64) >> 5) as i64;
        if upper != 0 {
            header |= 0x20;
        }
        out.write_byte(header)?;
        if upper != 0 {
            out.write_v_long(upper)
        } else {
            Ok(())
        }
    }
}

impl fmt::Debug for Lucene90CompressingStoredFieldsWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lucene90CompressingStoredFieldsWriter")
            .field("compression_mode", &self.compression_mode.to_string())
            .field("chunk_size", &self.chunk_size)
            .field("max_docs_per_chunk", &self.max_docs_per_chunk)
            .field("doc_base", &self.doc_base)
            .field("num_buffered_docs", &self.num_buffered_docs)
            .finish_non_exhaustive()
    }
}

impl Accountable for Lucene90CompressingStoredFieldsWriter {
    /// Bytes buffered for the documents of the chunk being built.
    ///
    /// Equivalent to `Lucene90CompressingStoredFieldsWriter.ramBytesUsed()`
    /// (`Lucene90CompressingStoredFieldsWriter.java:732-736`): the *allocated*
    /// blocks of `bufferedDocs` with their references, plus the length of the
    /// two per-document `int` arrays.
    fn ram_bytes_used(&self) -> i64 {
        Accountable::ram_bytes_used(&self.buffered_docs)
            + (self.num_stored_fields.len() as i64) * 4
            + (self.end_offsets.len() as i64) * 4
    }
}

impl StoredFieldsWriter for Lucene90CompressingStoredFieldsWriter {
    fn start_document(&mut self) -> Result<()> {
        Ok(())
    }

    fn finish_document(&mut self) -> Result<()> {
        if self.num_buffered_docs == self.num_stored_fields.len() {
            // `ArrayUtil.oversize(numBufferedDocs + 1, 4)` and `growExact`
            // (`Lucene90CompressingStoredFieldsWriter.java:188-192`).
            let new_len = ArrayUtil::oversize(self.num_buffered_docs + 1, 4);
            self.num_stored_fields.resize(new_len, 0);
            self.end_offsets.resize(new_len, 0);
        }
        self.num_stored_fields[self.num_buffered_docs] = self.num_stored_fields_in_doc;
        self.num_stored_fields_in_doc = 0;
        // `endOffsets[numBufferedDocs] = Math.toIntExact(bufferedDocs.size())`
        // (`Lucene90CompressingStoredFieldsWriter.java:195`).
        self.end_offsets[self.num_buffered_docs] = to_int_exact(self.buffered_docs.size() as i64)?;
        self.num_buffered_docs += 1;
        if self.trigger_flush() {
            self.flush(false)
        } else {
            Ok(())
        }
    }

    fn write_field_i32(&mut self, info: &FieldInfo, value: i32) -> Result<()> {
        self.num_stored_fields_in_doc += 1;
        self.write_field_header(info, TYPE_NUMERIC_INT)?;
        self.buffered_docs.write_z_int(value)
    }

    fn write_field_i64(&mut self, info: &FieldInfo, value: i64) -> Result<()> {
        self.num_stored_fields_in_doc += 1;
        self.write_field_header(info, TYPE_NUMERIC_LONG)?;
        Self::write_t_long(&mut self.buffered_docs, value)
    }

    fn write_field_f32(&mut self, info: &FieldInfo, value: f32) -> Result<()> {
        self.num_stored_fields_in_doc += 1;
        self.write_field_header(info, TYPE_NUMERIC_FLOAT)?;
        Self::write_z_float(&mut self.buffered_docs, value)
    }

    fn write_field_f64(&mut self, info: &FieldInfo, value: f64) -> Result<()> {
        self.num_stored_fields_in_doc += 1;
        self.write_field_header(info, TYPE_NUMERIC_DOUBLE)?;
        Self::write_z_double(&mut self.buffered_docs, value)
    }

    fn write_field_bytes(&mut self, info: &FieldInfo, value: &[u8]) -> Result<()> {
        self.num_stored_fields_in_doc += 1;
        self.write_field_header(info, TYPE_BYTE_ARR)?;
        self.buffered_docs.write_v_int(value.len() as i32)?;
        self.buffered_docs.write_bytes(value, 0, value.len())
    }

    fn write_field_data_input(
        &mut self,
        info: &FieldInfo,
        value: &mut StoredFieldDataInput<'_>,
    ) -> Result<()> {
        let length = value.length();
        self.num_stored_fields_in_doc += 1;
        self.write_field_header(info, TYPE_BYTE_ARR)?;
        self.buffered_docs.write_v_int(length)?;
        // `copyBytes` in Lucene: the bytes go from the input straight into the
        // chunk buffer, never through an intermediate array.
        self.buffered_docs
            .copy_bytes(value.data_input(), i64::from(length))
    }

    fn write_field_string(&mut self, info: &FieldInfo, value: &str) -> Result<()> {
        self.num_stored_fields_in_doc += 1;
        self.write_field_header(info, TYPE_STRING)?;
        self.buffered_docs.write_string(value)
    }

    fn finish(&mut self, num_docs: i32) -> Result<()> {
        if self.num_buffered_docs > 0 {
            self.flush(true)?;
        } else {
            debug_assert!(self.buffered_docs.size() == 0);
        }
        if self.doc_base != num_docs {
            // `Lucene90CompressingStoredFieldsWriter.java:483-485`: a
            // `RuntimeException`.
            return Err(LuceneError::unchecked(
                "java.lang.RuntimeException",
                format!(
                    "Wrote {} docs, finish called with numDocs={num_docs}",
                    self.doc_base
                ),
            ));
        }
        let max_pointer = self.fields_stream.file_pointer();
        self.index_writer
            .finish(num_docs, max_pointer, self.meta_stream.as_mut())?;
        self.meta_stream.write_v_long(self.num_chunks)?;
        self.meta_stream.write_v_long(self.num_dirty_chunks)?;
        self.meta_stream.write_v_long(self.num_dirty_docs)?;
        write_footer(self.meta_stream.as_mut())?;
        write_footer(self.fields_stream.as_mut())?;
        debug_assert!(self.buffered_docs.size() == 0);
        Ok(())
    }

    /// Copies every document's stored fields from the segments being merged,
    /// picking for each source segment the cheapest route that is safe for it.
    ///
    /// `get_merge_strategy` makes that choice once
    /// per segment:
    ///
    /// * `MergeStrategy::Bulk` copies whole compressed chunks byte for byte
    ///   through `copy_chunks`, so the documents are never
    ///   decompressed. A run of consecutive documents from the same segment is
    ///   gathered first, because a chunk can only be copied as a whole.
    /// * `MergeStrategy::Doc` copies one document at a time in its serialized
    ///   form through `copy_one_doc`, decompressing but
    ///   not re-encoding it.
    /// * `MergeStrategy::Visitor` decodes every field and writes it again,
    ///   which is what the trait's own [`StoredFieldsWriter::merge`] does for
    ///   every segment.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`] when a segment of the merge has no
    /// stored-fields reader, or when a strategy that needs this format's own
    /// reader is handed another one, and propagates every I/O and corruption
    /// error raised while reading the source segments.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene90.compressing.Lucene90CompressingStoredFieldsWriter#merge`
    /// (`Lucene90CompressingStoredFieldsWriter.java:605-656`).
    fn merge(&mut self, merge_state: &MergeState) -> Result<i32> {
        let num_readers = merge_state.stored_fields_readers.len();
        let matching_readers = MatchingReaders::new(merge_state);
        // Java builds a `MergeVisitor` per segment that needs one and keeps it
        // in a parallel array; the visitor's whole state is the remapping its
        // constructor computes, so that is what is kept here. The visitor
        // itself borrows the writer and cannot outlive one document.
        let mut remappers: Vec<Option<FieldInfos>> = Vec::with_capacity(num_readers);
        let mut subs: Vec<CompressingStoredFieldsMergeSub> = Vec::with_capacity(num_readers);
        for i in 0..num_readers {
            merge_state.check_aborted()?;
            let Some(reader) = merge_state.stored_fields_readers[i].as_ref() else {
                // `reader.checkIntegrity()` dereferences the missing reader
                // (`Lucene90CompressingStoredFieldsWriter.java:612-614`).
                return Err(LuceneError::null_pointer_with_message(
                    "Cannot invoke \"org.apache.lucene.codecs.StoredFieldsReader.checkIntegrity()\" \
                     because \"reader\" is null",
                ));
            };
            reader.check_integrity()?;
            let merge_strategy = self.get_merge_strategy(merge_state, &matching_readers, i);
            remappers.push(if merge_strategy == MergeStrategy::Visitor {
                merge_visitor_remapper(merge_state, i)
            } else {
                None
            });
            subs.push(CompressingStoredFieldsMergeSub {
                doc_map: Arc::clone(&merge_state.doc_maps[i]),
                doc_base: merge_state.doc_base(i),
                reader_index: i,
                max_doc: merge_state.max_docs[i],
                merge_strategy,
                doc_id: -1,
                mapped_doc_id: -1,
            });
        }

        let mut doc_count = 0i32;
        let mut merger = DocIDMerger::new(subs, merge_state.needs_index_sort)?;
        let mut step = next_stored_fields_step(&mut merger)?;
        while let Some(current) = step {
            debug_assert_eq!(current.mapped_doc_id, doc_count);
            match current.merge_strategy {
                MergeStrategy::Bulk => {
                    // Gather the run of documents this segment contributes in a
                    // row: chunks can only be copied whole.
                    let from_doc_id = current.doc_id;
                    let mut to_doc_id = from_doc_id;
                    loop {
                        step = next_stored_fields_step(&mut merger)?;
                        match step {
                            Some(next) if next.sub_index == current.sub_index => {
                                to_doc_id += 1;
                                debug_assert_eq!(next.doc_id, to_doc_id);
                            }
                            _ => break,
                        }
                    }
                    to_doc_id += 1; // exclusive bound
                    self.copy_chunks(
                        merge_state,
                        merger.sub(current.sub_index),
                        from_doc_id,
                        to_doc_id,
                    )?;
                    doc_count += to_doc_id - from_doc_id;
                }
                MergeStrategy::Doc => {
                    let reader = merge_state.stored_fields_readers[current.reader_index]
                        .as_ref()
                        .and_then(|reader| reader.as_any())
                        .and_then(|any| any.downcast_ref::<Lucene90CompressingStoredFieldsReader>())
                        // `(Lucene90CompressingStoredFieldsReader)
                        // storedFieldsReaders[readerIndex]`: the strategy is
                        // only chosen for a reader of this class.
                        .expect(
                            "INVARIANT: a document-by-document merge reads a \
                             Lucene90CompressingStoredFieldsReader",
                        );
                    self.copy_one_doc(reader, current.doc_id)?;
                    doc_count += 1;
                    step = next_stored_fields_step(&mut merger)?;
                }
                MergeStrategy::Visitor => {
                    // Every reader was dereferenced when the subs were built
                    // (`reader.checkIntegrity()`), so none is missing here.
                    let reader = merge_state.stored_fields_readers[current.reader_index]
                        .as_ref()
                        .expect("INVARIANT: every merged segment has a stored-fields reader");
                    self.start_document()?;
                    let mut visitor = MergeVisitor {
                        writer: self,
                        remapper: remappers[current.reader_index].as_ref(),
                    };
                    reader.document(current.doc_id, &mut visitor)?;
                    self.finish_document()?;
                    doc_count += 1;
                    step = next_stored_fields_step(&mut merger)?;
                }
            }
        }
        self.finish(doc_count)?;
        Ok(doc_count)
    }

    /// Releases every resource of the writer.
    ///
    /// Equivalent to `Lucene90CompressingStoredFieldsWriter.close()`, which is
    /// `IOUtils.close(metaStream, fieldsStream, indexWriter, compressor)`:
    /// **all four** are closed even when one of them fails, and the first
    /// failure is what propagates. Short-circuiting on the first error would
    /// leak the remaining handles, which on Windows blocks the very files an
    /// aborted flush is about to delete. Rust has no suppressed-exception
    /// chain, so the later failures are dropped rather than attached.
    fn close(&mut self) -> Result<()> {
        IOUtils::close([
            IOUtils::closeable(|| self.meta_stream.close()),
            IOUtils::closeable(|| self.fields_stream.close()),
            IOUtils::closeable(|| self.index_writer.close()),
            IOUtils::closeable(|| self.compressor.close()),
        ])
    }
}

// -----------------------------------------------------------------------------
// Lucene90CompressingStoredFieldsReader
// -----------------------------------------------------------------------------

/// The `decompressor` of a [`Lucene90CompressingStoredFieldsReader`], which
/// reads each chunk from the reader's `fieldsStream`.
///
/// **Internal deviation from Lucene 10.6.1, no observable difference.** Java
/// holds `compressionMode.newDecompressor()` and calls it virtually. For
/// [`BEST_SPEED_MODE`] (the same singleton test `compressing::same_mode`
/// applies), this port holds the concrete LZ4-with-preset-dictionary
/// decompressor that mode creates, so that it can decode from the mapped
/// bytes of `fieldsStream` with static dispatch
/// ([`Lz4WithPresetDictDecompressor::decompress_index_input`], rmp #676);
/// every other mode goes through its own [`Decompressor`] unchanged.
#[derive(Debug)]
enum ChunkDecompressor {
    /// `BEST_SPEED_MODE.newDecompressor()`.
    BestSpeed(compressing::Lz4WithPresetDictDecompressor),
    /// `compressionMode.newDecompressor()` of any other mode.
    Other(Box<dyn Decompressor>),
}

impl ChunkDecompressor {
    /// `compressionMode.newDecompressor()`.
    fn new(compression_mode: &Arc<dyn CompressionMode>) -> Self {
        if compressing::same_mode(compression_mode, &BEST_SPEED_MODE) {
            Self::BestSpeed(compressing::Lz4WithPresetDictDecompressor::new())
        } else {
            Self::Other(compression_mode.new_decompressor())
        }
    }

    /// `decompressor.decompress(fieldsStream, originalLength, offset, length,
    /// bytes)`.
    fn decompress(
        &mut self,
        fields_stream: &mut dyn IndexInput,
        original_length: i32,
        offset: i32,
        length: i32,
        bytes: &mut BytesRef,
    ) -> Result<()> {
        match self {
            Self::BestSpeed(decompressor) => decompressor.decompress_index_input(
                fields_stream,
                original_length,
                offset,
                length,
                bytes,
            ),
            Self::Other(decompressor) => {
                decompressor.decompress(fields_stream, original_length, offset, length, bytes)
            }
        }
    }
}

/// Decompresses and visits stored fields for a segment.
pub struct Lucene90CompressingStoredFieldsReader {
    version: i32,
    field_infos: FieldInfos,
    index_reader: Box<dyn FieldsIndex>,
    max_pointer: i64,
    chunk_size: i32,
    compression_mode: Arc<dyn CompressionMode>,
    decompressor: Mutex<ChunkDecompressor>,
    num_docs: i32,
    num_chunks: i64,
    num_dirty_chunks: i64,
    num_dirty_docs: i64,
    /// The `.fdt` file, kept open exactly as Lucene keeps `fieldsStream`: the
    /// document reads seek and read this one input, as Java's
    /// `serializedDocument` does (`Lucene90CompressingStoredFieldsReader.java:
    /// 673-680`), so that the pages [`prefetch`](StoredFieldsReader::prefetch)
    /// asked it for are the pages read. Behind a [`Mutex`] because the reader
    /// is shared where Java clones it per thread, and behind an [`Arc`] because
    /// the reader's [`OriginalStream`] reads it too.
    fields_stream: Arc<Mutex<Box<dyn IndexInput>>>,
    /// Java's `original`, the reader this one was cloned from, reduced to the
    /// part its copies use.
    original: Arc<OriginalStream>,
    /// Java's `original == this`.
    is_original: bool,
    merging: bool,
    state: Mutex<BlockState>,
    /// The last [`PREFETCH_CACHE_SIZE`] blocks
    /// [`prefetch`](StoredFieldsReader::prefetch) asked the `.fdt` input for,
    /// overwritten round-robin; `-1` marks a free slot.
    ///
    /// Equivalent to Lucene's `long[] prefetchedBlockIDCache`
    /// (`Lucene90CompressingStoredFieldsReader.java:102`). `prefetch` takes
    /// `&self`, so the array sits behind a lock.
    prefetched_block_id_cache: Mutex<[i64; PREFETCH_CACHE_SIZE]>,
    /// How many blocks have been prefetched, which picks the next slot.
    ///
    /// Equivalent to Lucene's `int prefetchedBlockIDCacheIndex`
    /// (`Lucene90CompressingStoredFieldsReader.java:103`); it wraps as Java's
    /// `int` does.
    prefetched_block_id_cache_index: AtomicI32,
    /// Whether [`close`](StoredFieldsReader::close) has already run.
    ///
    /// Equivalent to Lucene's `private volatile boolean closed`; closing takes
    /// `&mut self` here. The copies of the original read its flag in
    /// [`LazyMergeStream::closed`].
    closed: bool,
}

/// The state of an original reader that its merge instances, and those of its
/// clones, share: what opening the `.fdt` file again needs, and the input that
/// merges read.
///
/// Divergence: Java's copies hold the original reader itself
/// (`Lucene90CompressingStoredFieldsReader.original`) and call its
/// `mergeInstanceFieldsStream()`. A Rust reader is owned by one caller and
/// cannot hand out references to itself, so the fields that method uses live
/// in this shared object.
struct OriginalStream {
    /// `directory`, to open the data file again for merge instances.
    directory: Arc<dyn Directory>,
    /// `fieldsStreamFN`.
    fields_stream_fn: String,
    /// `dataContext`, the context the data file was opened with.
    data_context: Box<dyn IOContext>,
    /// The original's `fieldsStream`.
    fields_stream: Arc<Mutex<Box<dyn IndexInput>>>,
    /// What Java's `synchronized (original)` guards. Taken before the lock of
    /// `fields_stream`, never after.
    lazy: Mutex<LazyMergeStream>,
}

/// The part of [`OriginalStream`] that opening and closing change.
struct LazyMergeStream {
    /// `mergeInstanceFieldsStream`: `None` until the first merge instance.
    stream: Option<MergeStream>,
    /// The original's `closed`.
    closed: bool,
}

/// The input `mergeInstanceFieldsStream` refers to.
enum MergeStream {
    /// `fieldsStream` itself.
    Open,
    /// The data file, opened a second time for sequential reads.
    Reopened(Box<dyn IndexInput>),
}

impl OriginalStream {
    /// Clones the input for merge instances, opening the data file again if
    /// needed.
    ///
    /// Equivalent to `mergeInstanceFieldsStream().clone()`. An open that fails
    /// leaves no input behind, so the next merge instance tries again.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::AlreadyClosed`] once the original reader is
    /// closed, and the error of opening or cloning an input.
    fn clone_merge_stream(&self) -> Result<Box<dyn IndexInput>> {
        let mut lazy = self
            .lazy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if lazy.closed {
            return Err(fields_reader_is_closed());
        }
        let stream = match &mut lazy.stream {
            Some(stream) => stream,
            none => none.insert(self.open_merge_stream()?),
        };
        match stream {
            MergeStream::Open => self.lock_fields_stream().clone_input(),
            MergeStream::Reopened(input) => input.clone_input(),
        }
    }

    /// The input that serves the context merge instances read with: the open
    /// one when that is as good, else a new one.
    fn open_merge_stream(&self) -> Result<MergeStream> {
        // `mergeInstanceContext()`.
        let context = crate::store::merge_io_context_without_info()
            .with_hints(&crate::store::sequential_hints(self.data_context.as_ref()));
        if self.lock_fields_stream().is_efficient_for(context.as_ref()) {
            return Ok(MergeStream::Open);
        }
        match self
            .directory
            .open_input(&self.fields_stream_fn, context.as_ref())
        {
            Ok(input) => Ok(MergeStream::Reopened(input)),
            // an open reader outlives its files, so read through the input it
            // already holds
            Err(e) if crate::store::is_missing_file(&e) => Ok(MergeStream::Open),
            Err(e) => Err(e),
        }
    }

    fn lock_fields_stream(&self) -> std::sync::MutexGuard<'_, Box<dyn IndexInput>> {
        self.fields_stream
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The `AlreadyClosedException` of
/// `Lucene90CompressingStoredFieldsReader.ensureOpen()`.
fn fields_reader_is_closed() -> LuceneError {
    LuceneError::already_closed("this FieldsReader is closed".to_string())
}

/// Number of block ids the reader remembers having prefetched.
///
/// Equivalent to `Lucene90CompressingStoredFieldsReader.PREFETCH_CACHE_SIZE`.
const PREFETCH_CACHE_SIZE: usize = 1 << 4;

/// Mask that turns the running prefetch counter into a cache slot.
///
/// Equivalent to `Lucene90CompressingStoredFieldsReader.PREFETCH_CACHE_MASK`.
const PREFETCH_CACHE_MASK: i32 = PREFETCH_CACHE_SIZE as i32 - 1;

#[derive(Debug)]
struct BlockState {
    doc_base: i32,
    chunk_docs: i32,
    sliced: bool,
    offsets: Vec<i64>,
    num_stored_fields: Vec<i64>,
    start_pointer: i64,
    /// One decompressed slice of a sliced block; only a merge instance uses
    /// it.
    spare: BytesRef,
    /// The decompressed block; only a merge instance fills it. Shared with the
    /// document inputs that read it, as Java's inputs share the array.
    bytes: Arc<BytesRef>,
}

impl BlockState {
    fn new() -> Self {
        Self {
            doc_base: 0,
            chunk_docs: 0,
            sliced: false,
            offsets: Vec::new(),
            num_stored_fields: Vec::new(),
            start_pointer: 0,
            spare: BytesRef::default(),
            bytes: Arc::new(BytesRef::default()),
        }
    }

    fn contains(&self, doc_id: i32) -> bool {
        // `contains` runs on a header that has been read but not yet
        // validated, so a corrupt `docBase`/`chunkDocs` pair reaches it. Java's
        // `int` arithmetic wraps here (`Reader.java:442-444`) and the
        // validation that follows rejects the block. No corrupt header has been
        // found that actually overflows the sum — the short circuit means
        // `docBase <= docID`, which keeps it small — so this is defensive
        // rather than a fix for a reproduced abort; it costs nothing and makes
        // the arithmetic match Java's exactly instead of relying on that
        // argument staying true.
        doc_id >= self.doc_base && doc_id < self.doc_base.wrapping_add(self.chunk_docs)
    }

    /// Loads the block that contains `doc_id`.
    ///
    /// Equivalent to `Lucene90CompressingStoredFieldsReader.BlockState.reset`,
    /// whose `finally` sets `chunkDocs = 0` whenever `doReset` failed: a block
    /// whose header was read but whose body turned out to be corrupt must not
    /// stay cached, or the next read of a document in that block would be
    /// served from half-decoded state instead of raising the same corruption
    /// error again.
    fn reset(
        &mut self,
        doc_id: i32,
        fields_stream: &mut dyn IndexInput,
        num_docs: i32,
        chunk_size: i32,
        decompressor: &mut ChunkDecompressor,
        merging: bool,
    ) -> Result<()> {
        let outcome = self.do_reset(
            doc_id,
            fields_stream,
            num_docs,
            chunk_size,
            decompressor,
            merging,
        );
        if outcome.is_err() {
            // Condemn the block: `contains` now answers `false` for every doc,
            // so the header is decoded again on the next attempt.
            self.chunk_docs = 0;
        }
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    fn do_reset(
        &mut self,
        doc_id: i32,
        fields_stream: &mut dyn IndexInput,
        num_docs: i32,
        chunk_size: i32,
        decompressor: &mut ChunkDecompressor,
        merging: bool,
    ) -> Result<()> {
        self.doc_base = fields_stream.read_v_int()?;
        let token = fields_stream.read_v_int()?;
        // `token >>> 2` (`Lucene90CompressingStoredFieldsReader.java:492`).
        self.chunk_docs = ((token as u32) >> 2) as i32;
        // `Lucene90CompressingStoredFieldsReader.java:493-504`; Java's `int`
        // sum wraps.
        if !self.contains(doc_id) || self.doc_base.wrapping_add(self.chunk_docs) > num_docs {
            return Err(LuceneError::corrupt_index(
                format!(
                    "Corrupted: docID={doc_id}, docBase={}, chunkDocs={}, numDocs={num_docs}",
                    self.doc_base, self.chunk_docs
                ),
                fields_stream.to_java_string(),
            ));
        }

        self.sliced = (token & 1) != 0;

        self.offsets.resize(self.chunk_docs as usize + 1, 0);
        self.num_stored_fields.resize(self.chunk_docs as usize, 0);

        if self.chunk_docs == 1 {
            self.num_stored_fields[0] = fields_stream.read_v_int()? as i64;
            self.offsets[1] = fields_stream.read_v_int()? as i64;
        } else {
            StoredFieldsInts::read_ints(
                fields_stream,
                self.chunk_docs as usize,
                &mut self.num_stored_fields,
                0,
            )?;
            StoredFieldsInts::read_ints(
                fields_stream,
                self.chunk_docs as usize,
                &mut self.offsets,
                1,
            )?;
            for i in 0..self.chunk_docs as usize {
                self.offsets[i + 1] += self.offsets[i];
            }
            for i in 0..self.chunk_docs as usize {
                let len = self.offsets[i + 1] - self.offsets[i];
                let stored = self.num_stored_fields[i];
                if (len == 0) != (stored == 0) {
                    // `Lucene90CompressingStoredFieldsReader.java:525-529`.
                    return Err(LuceneError::corrupt_index(
                        format!("length={len}, numStoredFields={stored}"),
                        fields_stream.to_java_string(),
                    ));
                }
            }
        }

        self.start_pointer = fields_stream.file_pointer()?;

        if merging {
            // `Lucene90CompressingStoredFieldsReader.java:512-530`, with Java's
            // `int` total: a corrupt chunk can make it negative.
            let total_length = to_int_exact(self.offsets[self.chunk_docs as usize])?;
            // decompress eagerly, into the array of the previous block unless a
            // document input still reads it
            if Arc::get_mut(&mut self.bytes).is_none() {
                self.bytes = Arc::new(BytesRef::default());
            }
            let bytes = Arc::get_mut(&mut self.bytes).expect("INVARIANT: this block is unshared");
            if self.sliced {
                bytes.offset = 0;
                bytes.length = 0;
                let spare = &mut self.spare;
                let mut decompressed = 0i32;
                while decompressed < total_length {
                    // Each slice frames its own uncompressed length.
                    let to_decompress =
                        cmp::min(total_length.wrapping_sub(decompressed), chunk_size);
                    decompressor.decompress(
                        fields_stream,
                        to_decompress,
                        0,
                        to_decompress,
                        spare,
                    )?;
                    let length = bytes.length as i32;
                    let new_length = length.wrapping_add(spare.length as i32);
                    compressing::grow(&mut bytes.bytes, new_length)?;
                    java_byte_arraycopy(
                        &spare.bytes,
                        spare.offset as i32,
                        &mut bytes.bytes,
                        length,
                        spare.length as i32,
                    )?;
                    bytes.length = new_length as isize as usize;
                    decompressed = decompressed.wrapping_add(to_decompress);
                }
            } else {
                decompressor.decompress(fields_stream, total_length, 0, total_length, bytes)?;
            }
            if bytes.length as i32 != total_length {
                return Err(LuceneError::corrupt_index(
                    format!(
                        "Corrupted: expected chunk size = {total_length}, got {}",
                        bytes.length as i32
                    ),
                    fields_stream.to_java_string(),
                ));
            }
        }

        Ok(())
    }

    /// Returns the serialized representation of `doc_id`, which has to be
    /// contained in the current block.
    ///
    /// Equivalent to `Lucene90CompressingStoredFieldsReader.BlockState.document(int)`
    /// (`Lucene90CompressingStoredFieldsReader.java:538-627`). `chunk` is
    /// what a read of the compressed block takes, `None` for a merge instance,
    /// which already holds it decompressed.
    ///
    /// # Errors
    ///
    /// `IllegalArgumentException` for a document of another block,
    /// `ArithmeticException` for an offset past an `int`, and the errors of the
    /// input and of the decompressor.
    fn document<'r>(
        &self,
        doc_id: i32,
        chunk: Option<CompressedChunk<'r, '_>>,
    ) -> Result<SerializedDocument<'r>> {
        if !self.contains(doc_id) {
            // `new IllegalArgumentException()`, no message.
            return Err(LuceneError::illegal_argument(String::new()));
        }
        let index = (doc_id - self.doc_base) as usize;
        let offset = to_int_exact(self.offsets[index])?;
        let length = to_int_exact(self.offsets[index + 1])?.wrapping_sub(offset);
        let total_length = to_int_exact(self.offsets[self.chunk_docs as usize])?;
        let num_stored_fields = to_int_exact(self.num_stored_fields[index])?;

        let input = if length == 0 {
            // empty
            DocumentInput::Window {
                bytes: Vec::new(),
                position: 0,
            }
        } else if let Some(CompressedChunk {
            reader,
            fields_stream,
            decompressor,
        }) = chunk
        {
            fields_stream.seek(self.start_pointer)?;
            let mut bytes = BytesRef::default();
            if self.sliced {
                let chunk_size = reader.chunk_size;
                decompressor.decompress(
                    fields_stream,
                    chunk_size,
                    offset,
                    cmp::min(length, chunk_size.wrapping_sub(offset)),
                    &mut bytes,
                )?;
                DocumentInput::Sliced(SlicedDocumentInput {
                    reader,
                    offset: bytes.offset as i32,
                    remaining: bytes.length as i32,
                    decompressed: bytes.length as i32,
                    length,
                    bytes,
                    pointer: fields_stream.file_pointer()?,
                })
            } else {
                decompressor.decompress(fields_stream, total_length, offset, length, &mut bytes)?;
                debug_assert_eq!(bytes.length as i32, length);
                DocumentInput::Window {
                    position: bytes.offset as i32,
                    bytes: bytes.bytes,
                }
            }
        } else {
            // already decompressed
            DocumentInput::Chunk {
                position: (self.bytes.offset as i32).wrapping_add(offset),
                bytes: Arc::clone(&self.bytes),
            }
        };

        Ok(SerializedDocument {
            input,
            length,
            num_stored_fields,
        })
    }
}

/// The fields of the enclosing reader that `BlockState.document` reads a
/// compressed block through, its two inputs already locked.
struct CompressedChunk<'r, 'a> {
    reader: &'r Lucene90CompressingStoredFieldsReader,
    /// `fieldsStream`.
    fields_stream: &'a mut dyn IndexInput,
    /// `decompressor`.
    decompressor: &'a mut ChunkDecompressor,
}

/// A serialized document: its input has to be decoded to get an actual
/// document.
///
/// Equivalent to `Lucene90CompressingStoredFieldsReader.SerializedDocument`.
struct SerializedDocument<'r> {
    /// The serialized data.
    input: DocumentInput<'r>,
    /// The number of bytes on which the document is encoded.
    length: i32,
    /// The number of stored fields.
    num_stored_fields: i32,
}

/// The `DataInput` of a [`SerializedDocument`]. The two arrays are read through
/// [`array_input`], which borrows them.
enum DocumentInput<'r> {
    /// `new ByteArrayDataInput(bytes.bytes, bytes.offset, length)` over the
    /// array the document was decompressed into.
    Window {
        /// The decompressor's array.
        bytes: Vec<u8>,
        /// Where the document starts in it.
        position: i32,
    },
    /// The same over the block a merge instance keeps decompressed.
    Chunk {
        /// The decompressed block.
        bytes: Arc<BytesRef>,
        /// Where the document starts in it.
        position: i32,
    },
    /// The document of a sliced block.
    Sliced(SlicedDocumentInput<'r>),
}

/// `new ByteArrayDataInput(bytes, position, length)`, whose reads are checked
/// against the array and never against `length`.
fn array_input(bytes: &[u8], position: i32) -> ByteArrayDataInput<'_> {
    let mut input = ByteArrayDataInput::new(bytes);
    // A negative `int` in two's complement, as `ByteArrayDataInput` holds it.
    input.set_position(position as isize as usize);
    input
}

/// The input over a document of a sliced block: it inflates one slice at a
/// time, as the reads reach it, so that a visitor which stops early leaves the
/// rest of the block compressed and no more than one slice is ever in memory.
///
/// Equivalent to the anonymous `DataInput` of
/// `Lucene90CompressingStoredFieldsReader.BlockState.document(int)`
/// (`Lucene90CompressingStoredFieldsReader.java:567-616`). Java reads its next
/// slice from wherever `fieldsStream` stands; this input remembers that
/// position, because other threads may read through the shared reader between
/// two slices.
struct SlicedDocumentInput<'r> {
    reader: &'r Lucene90CompressingStoredFieldsReader,
    /// The current slice; `offset` and `remaining` stand for the
    /// `bytes.offset` and `bytes.length` Java advances.
    bytes: BytesRef,
    offset: i32,
    remaining: i32,
    /// How many bytes of the document have been inflated.
    decompressed: i32,
    /// How many bytes the document has.
    length: i32,
    /// Where the next slice starts in the `.fdt` file.
    pointer: i64,
}

impl SlicedDocumentInput<'_> {
    /// Inflates the next slice.
    ///
    /// # Errors
    ///
    /// `EOFException` past the end of the document, and the errors of the
    /// input and of the decompressor.
    fn fill_buffer(&mut self) -> Result<()> {
        if cfg!(debug_assertions) && self.decompressed > self.length {
            return Err(LuceneError::from(LuceneErrorKind::AssertionError(
                String::new(),
            )));
        }
        if self.decompressed == self.length {
            return Err(crate::store::eof_exception());
        }
        let to_decompress = cmp::min(
            self.length.wrapping_sub(self.decompressed),
            self.reader.chunk_size,
        );
        let mut fields_stream = self
            .reader
            .fields_stream
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        fields_stream.seek(self.pointer)?;
        self.reader
            .decompressor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .decompress(
                fields_stream.as_mut(),
                to_decompress,
                0,
                to_decompress,
                &mut self.bytes,
            )?;
        self.pointer = fields_stream.file_pointer()?;
        self.offset = self.bytes.offset as i32;
        self.remaining = self.bytes.length as i32;
        self.decompressed = self.decompressed.wrapping_add(to_decompress);
        Ok(())
    }

    /// `readBytes(b, offset, len)` with Java's `int`s.
    fn read_bytes_int(&mut self, b: &mut [u8], mut offset: i32, mut len: i32) -> Result<()> {
        while len > self.remaining {
            java_byte_arraycopy(&self.bytes.bytes, self.offset, b, offset, self.remaining)?;
            len = len.wrapping_sub(self.remaining);
            offset = offset.wrapping_add(self.remaining);
            self.fill_buffer()?;
        }
        java_byte_arraycopy(&self.bytes.bytes, self.offset, b, offset, len)?;
        self.offset = self.offset.wrapping_add(len);
        self.remaining = self.remaining.wrapping_sub(len);
        Ok(())
    }
}

impl DataInput for SlicedDocumentInput<'_> {
    /// The anonymous class overrides no `toString()`, so `Object`'s applies.
    fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Owned(crate::index::index_reader::java_object_to_string(
            "org.apache.lucene.codecs.lucene90.compressing.\
             Lucene90CompressingStoredFieldsReader$BlockState$1",
            self,
        ))
    }

    fn read_byte(&mut self) -> Result<u8> {
        if self.remaining == 0 {
            self.fill_buffer()?;
        }
        self.remaining = self.remaining.wrapping_sub(1);
        let index = self.offset;
        self.offset = index.wrapping_add(1);
        usize::try_from(index)
            .ok()
            .and_then(|index| self.bytes.bytes.get(index).copied())
            .ok_or_else(|| {
                crate::store::array_index_out_of_bounds(i64::from(index), self.bytes.bytes.len())
            })
    }

    fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
        self.read_bytes_int(crate::store::require_array(b)?, offset as i32, len as i32)
    }

    fn read_bytes_out_of_range(&mut self, b: &mut [u8], offset: i32, len: i32) -> Result<()> {
        self.read_bytes_int(b, offset, len)
    }

    fn skip_bytes(&mut self, mut num_bytes: i64) -> Result<()> {
        if num_bytes < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "numBytes must be >= 0, got {num_bytes}"
            )));
        }
        while num_bytes > i64::from(self.remaining) {
            num_bytes -= i64::from(self.remaining);
            self.fill_buffer()?;
        }
        self.offset = self.offset.wrapping_add(num_bytes as i32);
        self.remaining = self.remaining.wrapping_sub(num_bytes as i32);
        Ok(())
    }
}

impl Lucene90CompressingStoredFieldsReader {
    fn new(
        directory: &Arc<dyn Directory>,
        segment_info: &SegmentInfo,
        segment_suffix: &str,
        field_infos: &FieldInfos,
        io_context: &dyn IOContext,
        format_name: &str,
        compression_mode: Arc<dyn CompressionMode>,
    ) -> Result<Self> {
        let segment = segment_info.name.clone();
        let id = segment_info.id();
        let num_docs = segment_info.max_doc()?;
        let data_context = io_context.with_hints(&[
            crate::store::FileTypeHint::Data.shared(),
            crate::store::DataAccessHint::Random.shared(),
            crate::store::NoReuseHint.shared(),
        ]);
        let fields_file = segment_file_name(&segment, segment_suffix, FIELDS_EXTENSION);

        // `fieldsStream`, the fields index and `metaIn`, held as soon as each
        // is opened; when the `try` block fails,
        // `IOUtils.closeWhileHandlingException(this, metaIn)` closes them
        // (`Lucene90CompressingStoredFieldsReader.java:151-259`).
        let mut fields_stream: Option<Box<dyn IndexInput>> = None;
        let mut index_reader: Option<FieldsIndexReader> = None;
        let mut meta_in: Option<Box<crate::store::BufferedChecksumIndexInput>> = None;
        let opened = IOUtils::try_block(|| -> Result<_> {
            let fields_stream =
                fields_stream.insert(directory.open_input(&fields_file, data_context.as_ref())?);
            let version = check_index_header(
                fields_stream.as_mut(),
                format_name,
                DATA_VERSION_START,
                DATA_VERSION_CURRENT,
                &id,
                segment_suffix,
            )?;
            debug_assert!(
                i64::from(index_header_length(format_name, segment_suffix))
                    == fields_stream.file_pointer()?
            );
            retrieve_checksum(fields_stream.as_mut())?;

            let meta_file = segment_file_name(&segment, segment_suffix, META_EXTENSION);
            let meta_in = meta_in.insert(directory.open_checksum_input(&meta_file)?);
            check_index_header(
                meta_in.as_mut(),
                INDEX_META_CODEC_NAME,
                META_VERSION_START,
                version,
                &id,
                segment_suffix,
            )?;

            let chunk_size = meta_in.read_v_int()?;

            let index_reader = index_reader.insert(FieldsIndexReader::new(
                directory.as_ref(),
                &segment,
                segment_suffix,
                INDEX_EXTENSION,
                INDEX_CODEC_NAME,
                id,
                meta_in.as_mut(),
                io_context,
            )?);
            let max_pointer = index_reader.max_pointer;

            let num_chunks = meta_in.read_v_long()?;
            let num_dirty_chunks = meta_in.read_v_long()?;
            let num_dirty_docs = meta_in.read_v_long()?;

            // `Lucene90CompressingStoredFieldsReader.java:219-241`.
            if num_chunks < num_dirty_chunks {
                return Err(LuceneError::corrupt_index(
                    format!(
                        "Cannot have more dirty chunks than chunks: numChunks={num_chunks}, \
                         numDirtyChunks={num_dirty_chunks}"
                    ),
                    meta_in.to_java_string(),
                ));
            }
            if (num_dirty_chunks == 0) != (num_dirty_docs == 0) {
                return Err(LuceneError::corrupt_index(
                    format!(
                        "Cannot have dirty chunks without dirty docs or vice-versa: \
                         numDirtyChunks={num_dirty_chunks}, numDirtyDocs={num_dirty_docs}"
                    ),
                    meta_in.to_java_string(),
                ));
            }
            if num_dirty_docs < num_dirty_chunks {
                return Err(LuceneError::corrupt_index(
                    format!(
                        "Cannot have more dirty chunks than documents within dirty chunks: \
                         numDirtyChunks={num_dirty_chunks}, numDirtyDocs={num_dirty_docs}"
                    ),
                    meta_in.to_java_string(),
                ));
            }

            check_footer(meta_in.as_mut())?;
            meta_in.close()?;

            // PERF: share the one `FieldInfos`, as Java stores the reference
            // (`Lucene90CompressingStoredFieldsReader.java:153`, and `:118` for
            // the clone constructor).
            let cloned_field_infos = field_infos.clone();
            Ok((
                version,
                chunk_size,
                max_pointer,
                num_chunks,
                num_dirty_chunks,
                num_dirty_docs,
                cloned_field_infos,
            ))
        });
        let (
            version,
            chunk_size,
            max_pointer,
            num_chunks,
            num_dirty_chunks,
            num_dirty_docs,
            cloned_field_infos,
        ) = match opened {
            Ok(read) => read,
            Err(error) => {
                // `catch (Throwable t) { if (metaIn != null) {
                // CodecUtil.checkFooter(metaIn, t); ... } else { throw t; } }`
                // (`Lucene90CompressingStoredFieldsReader.java:248-254`), before the `finally` closes everything.
                let error = match meta_in.as_mut() {
                    Some(meta_in) => check_footer_with_thrown(meta_in.as_mut(), error),
                    None => error,
                };
                // `this.close()` is `IOUtils.close(indexReader, fieldsStream)`.
                IOUtils::close_while_handling_exception([
                    IOUtils::closeable(|| {
                        IOUtils::close([
                            index_reader
                                .as_mut()
                                .and_then(|r| IOUtils::closeable(move || r.close())),
                            fields_stream
                                .as_mut()
                                .and_then(|i| IOUtils::closeable(move || i.close())),
                        ])
                    }),
                    meta_in
                        .as_mut()
                        .and_then(|i| IOUtils::closeable(move || i.close())),
                ])?;
                return Err(error.rethrow());
            }
        };
        let expect = "INVARIANT: the constructor opened the fields stream and index";
        let fields_stream = Arc::new(Mutex::new(fields_stream.expect(expect)));

        Ok(Self {
            version,
            field_infos: cloned_field_infos,
            index_reader: Box::new(index_reader.expect(expect)),
            max_pointer,
            chunk_size,
            decompressor: Mutex::new(ChunkDecompressor::new(&compression_mode)),
            compression_mode,
            num_docs,
            num_chunks,
            num_dirty_chunks,
            num_dirty_docs,
            original: Arc::new(OriginalStream {
                directory: Arc::clone(directory),
                fields_stream_fn: fields_file,
                data_context,
                fields_stream: Arc::clone(&fields_stream),
                lazy: Mutex::new(LazyMergeStream {
                    stream: None,
                    closed: false,
                }),
            }),
            is_original: true,
            fields_stream,
            merging: false,
            state: Mutex::new(BlockState::new()),
            prefetched_block_id_cache: Mutex::new([-1; PREFETCH_CACHE_SIZE]),
            prefetched_block_id_cache_index: AtomicI32::new(0),
            closed: false,
        })
    }
}

impl fmt::Debug for Lucene90CompressingStoredFieldsReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lucene90CompressingStoredFieldsReader")
            .field("version", &self.version)
            .field("compression_mode", &self.compression_mode.to_string())
            .field("chunk_size", &self.chunk_size)
            .field("num_docs", &self.num_docs)
            .field("num_chunks", &self.num_chunks)
            .field("merging", &self.merging)
            .finish_non_exhaustive()
    }
}

impl StoredFieldsReader for Lucene90CompressingStoredFieldsReader {
    fn document(&self, doc_id: i32, visitor: &mut dyn StoredFieldVisitor) -> Result<()> {
        let doc = self.serialized_document(doc_id)?;
        let num_stored_fields = doc.num_stored_fields;
        match doc.input {
            DocumentInput::Window { bytes, position } => self.visit_fields(
                doc_id,
                &mut array_input(&bytes, position),
                num_stored_fields,
                visitor,
            ),
            DocumentInput::Chunk { bytes, position } => self.visit_fields(
                doc_id,
                &mut array_input(&bytes.bytes, position),
                num_stored_fields,
                visitor,
            ),
            DocumentInput::Sliced(mut input) => {
                self.visit_fields(doc_id, &mut input, num_stored_fields, visitor)
            }
        }
    }

    fn check_integrity(&self) -> Result<()> {
        self.index_reader.check_integrity()?;
        let mut input = self
            .fields_stream
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone_input()?;
        input.seek(0)?;
        checksum_entire_file(input.as_mut())?;
        Ok(())
    }

    /// Java guards this with `ensureOpen()`, which throws the unchecked
    /// `AlreadyClosedException` (`Lucene90CompressingStoredFieldsReader.java`,
    /// `clone()`).
    fn clone_reader(&self) -> Result<Box<dyn StoredFieldsReader>> {
        self.ensure_open()?;
        Ok(Box::new(self.copy(false, self.fields_stream()?)?))
    }

    /// Returns a merging copy that reads the `.fdt` file sequentially, through
    /// the original reader's merge input.
    ///
    /// Equivalent to `Lucene90CompressingStoredFieldsReader.getMergeInstance()`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::AlreadyClosed`] when this reader or its
    /// original is closed, and the error of opening the file again.
    fn get_merge_instance(&self) -> Result<Box<dyn StoredFieldsReader>> {
        self.ensure_open()?;
        Ok(Box::new(
            self.copy(true, self.original.clone_merge_stream()?)?,
        ))
    }

    /// Closes the fields index, the `.fdt` stream and, for the original
    /// reader, the merge input when that is a second stream.
    ///
    /// Equivalent to `Lucene90CompressingStoredFieldsReader.close()`: the reader
    /// is marked closed first, so it closes its inputs once even when closing
    /// one fails; every input is closed whatever the others do, and the first
    /// failure is the one reported.
    fn close(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        let mut merge = None;
        if self.is_original {
            let mut lazy = self
                .original
                .lazy
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            lazy.closed = true;
            if let Some(MergeStream::Reopened(input)) = lazy.stream.take() {
                merge = Some(input);
            }
        }
        IOUtils::close([
            IOUtils::closeable(|| self.index_reader.close()),
            IOUtils::closeable(|| {
                self.fields_stream
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .close()
            }),
            merge
                .as_mut()
                .and_then(|input| IOUtils::closeable(move || input.close())),
        ])
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    /// Asks the `.fdt` input to load the block that holds `doc_id`, unless it
    /// was one of the last sixteen blocks prefetched.
    ///
    /// Equivalent to `Lucene90CompressingStoredFieldsReader.prefetch(int)`
    /// (`Lucene90CompressingStoredFieldsReader.java:657-671`).
    fn prefetch(&self, doc_id: i32) -> Result<()> {
        let block_id = self.index_reader.get_block_id(doc_id)?;

        let mut prefetched_block_id_cache = self
            .prefetched_block_id_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for &prefetched_block_id in prefetched_block_id_cache.iter() {
            if prefetched_block_id == block_id {
                return Ok(());
            }
        }

        let block_start_pointer = self.index_reader.get_block_start_pointer(block_id)?;
        let block_length = self.index_reader.get_block_length(block_id)?;
        self.fields_stream
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prefetch(block_start_pointer, block_length)?;

        let index = self
            .prefetched_block_id_cache_index
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        prefetched_block_id_cache[(index & PREFETCH_CACHE_MASK) as usize] = block_id;
        Ok(())
    }
}

impl Lucene90CompressingStoredFieldsReader {
    /// Returns the number of documents this reader covers, which is the
    /// segment's `maxDoc`.
    ///
    /// Equivalent to the package-private `Lucene90CompressingStoredFieldsReader#getNumDocs`
    /// (`Lucene90CompressingStoredFieldsReader.java:823-825`).
    pub fn get_num_docs(&self) -> i32 {
        self.num_docs
    }

    /// The loop of `Lucene90CompressingStoredFieldsReader.document(int,
    /// StoredFieldVisitor)` over the fields of one serialized document, compiled
    /// once per kind of input.
    fn visit_fields<I: DataInput>(
        &self,
        doc_id: i32,
        input: &mut I,
        num_stored_fields: i32,
        visitor: &mut dyn StoredFieldVisitor,
    ) -> Result<()> {
        // Java hands `fieldsStream` to the exceptions, which render it. PERF:
        // rendered here, and its lock taken, only when an error is raised.
        let source = || {
            self.fields_stream
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .to_java_string()
                .into_owned()
        };

        for field_idx in 0..num_stored_fields {
            let info_and_bits = input.read_v_long()? as u64;
            let field_number = (info_and_bits >> (TYPE_BITS as u32)) as i32;

            // The shared handle onto the field's one `FieldInfo` object, which
            // Java hands every callback as a reference the visitor may keep.
            let field_info = self
                .field_infos
                .field_info_checked_shared(field_number)?
                .ok_or_else(|| {
                    LuceneError::corrupt_index(
                        format!("Unknown field number: {field_number}, docID={doc_id}"),
                        source(),
                    )
                })?;

            let bits = (info_and_bits & TYPE_MASK as u64) as i32;
            debug_assert!(bits <= TYPE_NUMERIC_DOUBLE, "bits={bits:x}");

            match visitor.needs_field(field_info)? {
                StoredFieldVisitorStatus::Yes => {
                    Self::read_field(input, visitor, field_info, bits, &source)?;
                }
                StoredFieldVisitorStatus::No => {
                    if field_idx == num_stored_fields - 1 {
                        return Ok(());
                    }
                    Self::skip_field(input, bits, &source)?;
                }
                StoredFieldVisitorStatus::Stop => return Ok(()),
            }
        }
        Ok(())
    }

    /// Copies this reader over `fields_stream`, with block state of its own.
    ///
    /// Equivalent to the private constructor
    /// `Lucene90CompressingStoredFieldsReader(Lucene90CompressingStoredFieldsReader,
    /// boolean, IndexInput)`, "used by clone".
    fn copy(&self, merging: bool, fields_stream: Box<dyn IndexInput>) -> Result<Self> {
        Ok(Self {
            version: self.version,
            field_infos: self.field_infos.clone(),
            index_reader: self.index_reader.clone_index()?,
            max_pointer: self.max_pointer,
            chunk_size: self.chunk_size,
            compression_mode: Arc::clone(&self.compression_mode),
            decompressor: Mutex::new(ChunkDecompressor::new(&self.compression_mode)),
            num_docs: self.num_docs,
            num_chunks: self.num_chunks,
            num_dirty_chunks: self.num_dirty_chunks,
            num_dirty_docs: self.num_dirty_docs,
            fields_stream: Arc::new(Mutex::new(fields_stream)),
            original: Arc::clone(&self.original),
            is_original: false,
            merging,
            state: Mutex::new(BlockState::new()),
            prefetched_block_id_cache: Mutex::new([-1; PREFETCH_CACHE_SIZE]),
            prefetched_block_id_cache_index: AtomicI32::new(0),
            closed: false,
        })
    }

    /// Fails when this reader has already been closed.
    ///
    /// Equivalent to the private
    /// `Lucene90CompressingStoredFieldsReader.ensureOpen()`, including its
    /// message.
    fn ensure_open(&self) -> Result<()> {
        if self.closed {
            return Err(fields_reader_is_closed());
        }
        Ok(())
    }

    /// Returns the format version this segment was written with.
    ///
    /// Equivalent to `Lucene90CompressingStoredFieldsReader.getVersion`.
    fn version(&self) -> i32 {
        self.version
    }

    /// Returns the uncompressed size of one chunk, in bytes.
    ///
    /// Equivalent to `Lucene90CompressingStoredFieldsReader.getChunkSize`.
    fn chunk_size(&self) -> i32 {
        self.chunk_size
    }

    /// Returns the compression mode the chunks were written with.
    ///
    /// Equivalent to `Lucene90CompressingStoredFieldsReader.getCompressionMode`.
    fn compression_mode(&self) -> &Arc<dyn CompressionMode> {
        &self.compression_mode
    }

    /// Returns the number of chunks in this segment.
    ///
    /// Equivalent to `Lucene90CompressingStoredFieldsReader.getNumChunks`;
    /// package-private in Java, `pub` for the core tests.
    pub fn num_chunks(&self) -> i64 {
        debug_assert!(self.num_chunks >= 0);
        self.num_chunks
    }

    /// Returns the number of chunks that were flushed before they were full.
    ///
    /// Equivalent to `Lucene90CompressingStoredFieldsReader.getNumDirtyChunks`;
    /// package-private in Java, `pub` for the core tests.
    pub fn num_dirty_chunks(&self) -> i64 {
        debug_assert!(self.num_dirty_chunks >= 0);
        self.num_dirty_chunks
    }

    /// Returns the number of documents held by those incomplete chunks.
    ///
    /// Equivalent to `Lucene90CompressingStoredFieldsReader.getNumDirtyDocs`;
    /// package-private in Java, `pub` for the core tests.
    pub fn num_dirty_docs(&self) -> i64 {
        debug_assert!(self.num_dirty_docs >= 0);
        self.num_dirty_docs
    }

    /// Returns the offset just past the last chunk of the `.fdt` file.
    ///
    /// Equivalent to `Lucene90CompressingStoredFieldsReader.getMaxPointer`.
    fn max_pointer(&self) -> i64 {
        self.max_pointer
    }

    /// Returns the stored-fields index, which maps a document to the start of
    /// the chunk that holds it.
    ///
    /// Equivalent to `Lucene90CompressingStoredFieldsReader.getIndexReader`.
    fn index_reader(&self) -> &dyn FieldsIndex {
        self.index_reader.as_ref()
    }

    /// Opens a cursor over the `.fdt` file, positioned at its start.
    ///
    /// Divergence: Lucene hands out its own `fieldsStream` and lets the caller
    /// seek it (`Lucene90CompressingStoredFieldsReader.java:728-730`), which is
    /// safe there because only a merge instance is ever driven this way. A
    /// `&self` method cannot hand out a seekable cursor here, so an independent
    /// clone of the same file is returned; a clone starts at offset zero and
    /// the caller seeks it exactly as Java does.
    ///
    /// # Errors
    ///
    /// Propagates the I/O error raised while cloning the input.
    fn fields_stream(&self) -> Result<Box<dyn IndexInput>> {
        self.fields_stream
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone_input()
    }

    /// Returns whether the chunk that holds `doc_id` is the one already
    /// decoded, so that reading the document costs no decompression.
    ///
    /// Equivalent to `Lucene90CompressingStoredFieldsReader.isLoaded`
    /// (`Lucene90CompressingStoredFieldsReader.java:683-692`). Only the bulk
    /// merge asks, and only of the merge instance of a reader on the current
    /// format version: the answer is about the block a *merge* instance keeps
    /// decoded, which a search instance does not keep in the same way.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`] with Java's message when this is
    /// not a merge instance, or when the reader is not on the current version.
    fn is_loaded(&self, doc_id: i32) -> Result<bool> {
        if !self.merging {
            return Err(LuceneError::illegal_state(
                "isLoaded should only ever get called on a merge instance".to_string(),
            ));
        }
        if self.version != DATA_VERSION_CURRENT {
            return Err(LuceneError::illegal_state(
                "isLoaded should only ever get called when the reader is on the current version"
                    .to_string(),
            ));
        }
        Ok(self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(doc_id))
    }

    /// Returns one document as it sits inside its decompressed chunk: the raw
    /// bytes of its stored fields, their total length, and how many there are.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::CorruptIndex`] when the chunk header or the
    /// document offsets are inconsistent, and propagates any I/O error.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene90.compressing.Lucene90CompressingStoredFieldsReader#serializedDocument`.
    fn serialized_document(&self, doc_id: i32) -> Result<SerializedDocument<'_>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut fields_stream = self
            .fields_stream
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.contains(doc_id) {
            let start_pointer = self.index_reader.get_start_pointer(doc_id)?;
            fields_stream.seek(start_pointer)?;
            state.reset(
                doc_id,
                fields_stream.as_mut(),
                self.num_docs,
                self.chunk_size,
                &mut self
                    .decompressor
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                self.merging,
            )?;
        }
        debug_assert!(state.contains(doc_id));

        if self.merging {
            return state.document(doc_id, None);
        }
        let mut decompressor = self
            .decompressor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.document(
            doc_id,
            Some(CompressedChunk {
                reader: self,
                fields_stream: fields_stream.as_mut(),
                decompressor: &mut decompressor,
            }),
        )
    }

    /// Hands the stored value at `input`, of the type `bits` flags, to
    /// `visitor`.
    ///
    /// Equivalent to
    /// `Lucene90CompressingStoredFieldsReader.readField(DataInput, StoredFieldVisitor, FieldInfo, int, DataInput)`,
    /// package-private in Java for its test. Java's last argument is the input
    /// the exception names; here `source` renders it, and runs only when the
    /// error is raised.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::CorruptIndex`] for an unknown type flag, and
    /// propagates the errors of the input and of the visitor.
    fn read_field(
        input: &mut dyn DataInput,
        visitor: &mut dyn StoredFieldVisitor,
        info: &Arc<FieldInfo>,
        bits: i32,
        source: &dyn Fn() -> String,
    ) -> Result<()> {
        match bits & TYPE_MASK {
            TYPE_BYTE_ARR => {
                // Java hands the visitor a `StoredFieldDataInput` over the live
                // document cursor so that a visitor which only forwards the
                // bytes (`SortingStoredFieldsConsumer.CopyVisitor`) never
                // materialises them. The default visitor callback still copies
                // into a fresh buffer, so a plain visitor sees the same bytes.
                let length = input.read_v_int()?;
                let mut value = StoredFieldDataInput::new(input, length);
                visitor.binary_field_data_input(info, &mut value)
            }
            TYPE_STRING => {
                // `visitor.stringField(info, in.readString())`: the visitor
                // receives the one decoded string.
                visitor.string_field(info, input.read_string()?)
            }
            TYPE_NUMERIC_INT => visitor.int_field(info, input.read_z_int()?),
            TYPE_NUMERIC_FLOAT => visitor.float_field(info, Self::read_z_float(input)?),
            TYPE_NUMERIC_LONG => visitor.long_field(info, Self::read_t_long(input)?),
            TYPE_NUMERIC_DOUBLE => visitor.double_field(info, Self::read_z_double(input)?),
            // `throw new CorruptIndexException("Unknown type flag: " +
            // Integer.toHexString(bits), source)`.
            _ => Err(LuceneError::corrupt_index(
                format!("Unknown type flag: {bits:x}"),
                source(),
            )),
        }
    }

    /// Skips the stored value at `input`, of the type `bits` flags.
    ///
    /// Equivalent to
    /// `Lucene90CompressingStoredFieldsReader.skipField(DataInput, int, DataInput)`;
    /// see [`read_field`](Self::read_field) for `source`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::CorruptIndex`] for an unknown type flag, and
    /// propagates the errors of the input.
    fn skip_field(input: &mut dyn DataInput, bits: i32, source: &dyn Fn() -> String) -> Result<()> {
        match bits & TYPE_MASK {
            TYPE_BYTE_ARR | TYPE_STRING => {
                let length = input.read_v_int()? as i64;
                input.skip_bytes(length)
            }
            TYPE_NUMERIC_INT => {
                input.read_z_int()?;
                Ok(())
            }
            TYPE_NUMERIC_FLOAT => {
                Self::read_z_float(input)?;
                Ok(())
            }
            TYPE_NUMERIC_LONG => {
                Self::read_t_long(input)?;
                Ok(())
            }
            TYPE_NUMERIC_DOUBLE => {
                Self::read_z_double(input)?;
                Ok(())
            }
            // `throw new CorruptIndexException("Unknown type flag: " +
            // Integer.toHexString(bits), source)`.
            _ => Err(LuceneError::corrupt_index(
                format!("Unknown type flag: {bits:x}"),
                source(),
            )),
        }
    }

    /// `Lucene90CompressingStoredFieldsReader.readZFloat`; package-private in Java, `pub` for the
    /// core tests.
    pub fn read_z_float(input: &mut dyn DataInput) -> Result<f32> {
        let b = input.read_byte()? as u32;
        if b == 0xFF {
            Ok(f32::from_bits(StoredFieldsInts::read_le_int(input)?))
        } else if (b & 0x80) != 0 {
            // Small integer in [-1..125]. Java computes `(b & 0x7f) - 1` in a
            // signed `int`; doing it in `u32` underflows for the encoding of
            // -1, whose header byte is exactly 0x80.
            Ok(((b & 0x7F) as i32 - 1) as f32)
        } else {
            let bits = (b << 24)
                | ((StoredFieldsInts::read_le_short(input)? as u32) << 8)
                | (input.read_byte()? as u32);
            Ok(f32::from_bits(bits))
        }
    }

    /// `Lucene90CompressingStoredFieldsReader.readZDouble`; package-private in Java, `pub` for the
    /// core tests.
    pub fn read_z_double(input: &mut dyn DataInput) -> Result<f64> {
        let b = input.read_byte()? as u64;
        if b == 0xFF {
            Ok(f64::from_bits(StoredFieldsInts::read_le_long(input)?))
        } else if b == 0xFE {
            let float_bits = StoredFieldsInts::read_le_int(input)?;
            Ok(f64::from(f32::from_bits(float_bits)))
        } else if (b & 0x80) != 0 {
            // Small integer in [-1..124]; see `read_z_float` for why this must
            // be signed arithmetic.
            Ok(((b & 0x7F) as i32 - 1) as f64)
        } else {
            let bits = (b << 56)
                | ((StoredFieldsInts::read_le_int(input)? as u64) << 24)
                | ((StoredFieldsInts::read_le_short(input)? as u64) << 8)
                | (input.read_byte()? as u64);
            Ok(f64::from_bits(bits))
        }
    }

    /// `Lucene90CompressingStoredFieldsReader.readTLong`; package-private in Java, `pub` for the
    /// core tests.
    pub fn read_t_long(input: &mut dyn DataInput) -> Result<i64> {
        let header = input.read_byte()? as i64;
        let mut bits = header & 0x1F;
        if (header & 0x20) != 0 {
            bits |= input.read_v_long()? << 5;
        }
        let mut l = BitUtil::zig_zag_decode_long(bits);
        // A corrupt stream can encode a magnitude that overflows the scaling
        // step. Java multiplies in a `long` and wraps silently
        // (`Reader.java:373-382`), returning a nonsensical timestamp rather
        // than failing, so this port wraps too: a decoder must not abort the
        // process on bytes it did not write, and inventing an error here would
        // reject values Lucene accepts.
        match header as i32 & DAY_ENCODING {
            SECOND_ENCODING => l = l.wrapping_mul(SECOND_MS),
            HOUR_ENCODING => l = l.wrapping_mul(HOUR_MS),
            DAY_ENCODING => l = l.wrapping_mul(DAY_MS),
            0 => {}
            _ => {
                // `throw new AssertionError()`
                // (`Lucene90CompressingStoredFieldsReader.java:414-415`).
                return Err(LuceneError::from(LuceneErrorKind::AssertionError(
                    String::new(),
                )));
            }
        }
        Ok(l)
    }
}

// -----------------------------------------------------------------------------
// Lucene90CompressingStoredFieldsFormat
// -----------------------------------------------------------------------------

/// Concrete stored-fields format that writes compressed chunks.
#[derive(Debug, Clone)]
pub struct Lucene90CompressingStoredFieldsFormat {
    format_name: &'static str,
    segment_suffix: String,
    compression_mode: Arc<dyn CompressionMode>,
    chunk_size: usize,
    max_docs_per_chunk: usize,
    block_shift: i32,
}

impl Lucene90CompressingStoredFieldsFormat {
    /// `new Lucene90CompressingStoredFieldsFormat(formatName, compressionMode,
    /// chunkSize, maxDocsPerChunk, blockShift)`: the format with an empty
    /// segment suffix.
    ///
    /// # Errors
    ///
    /// As [`with_segment_suffix`](Self::with_segment_suffix).
    pub fn new(
        format_name: &'static str,
        compression_mode: Arc<dyn CompressionMode>,
        chunk_size: usize,
        max_docs_per_chunk: usize,
        block_shift: i32,
    ) -> Result<Self> {
        Self::with_segment_suffix(
            format_name,
            "",
            compression_mode,
            chunk_size,
            max_docs_per_chunk,
            block_shift,
        )
    }

    /// `new Lucene90CompressingStoredFieldsFormat(formatName, segmentSuffix,
    /// compressionMode, chunkSize, maxDocsPerChunk, blockShift)`
    /// (`Lucene90CompressingStoredFieldsFormat.java:99-128`).
    ///
    /// # Errors
    ///
    /// `IllegalArgumentException` when `chunk_size` or `max_docs_per_chunk`
    /// is below 1, or `block_shift` outside
    /// `[DirectMonotonicWriter.MIN_BLOCK_SHIFT, MAX_BLOCK_SHIFT]`, with
    /// Java's messages.
    pub fn with_segment_suffix(
        format_name: &'static str,
        segment_suffix: &str,
        compression_mode: Arc<dyn CompressionMode>,
        chunk_size: usize,
        max_docs_per_chunk: usize,
        block_shift: i32,
    ) -> Result<Self> {
        if chunk_size < 1 {
            return Err(LuceneError::illegal_argument(
                "chunkSize must be >= 1".to_string(),
            ));
        }
        if max_docs_per_chunk < 1 {
            return Err(LuceneError::illegal_argument(
                "maxDocsPerChunk must be >= 1".to_string(),
            ));
        }
        if !(DirectMonotonicWriter::MIN_BLOCK_SHIFT..=DirectMonotonicWriter::MAX_BLOCK_SHIFT)
            .contains(&block_shift)
        {
            return Err(LuceneError::illegal_argument(format!(
                "blockSize must be in {}-{}, got {block_shift}",
                DirectMonotonicWriter::MIN_BLOCK_SHIFT,
                DirectMonotonicWriter::MAX_BLOCK_SHIFT
            )));
        }
        Ok(Self {
            format_name,
            segment_suffix: segment_suffix.to_string(),
            compression_mode,
            chunk_size,
            max_docs_per_chunk,
            block_shift,
        })
    }
}

impl StoredFieldsFormat for Lucene90CompressingStoredFieldsFormat {
    fn name(&self) -> &str {
        self.format_name
    }

    fn fields_reader(
        &self,
        directory: &Arc<dyn Directory>,
        segment_info: &SegmentInfo,
        field_infos: &FieldInfos,
        context: &dyn IOContext,
    ) -> Result<Box<dyn StoredFieldsReader>> {
        Ok(Box::new(Lucene90CompressingStoredFieldsReader::new(
            directory,
            segment_info,
            &self.segment_suffix,
            field_infos,
            context,
            self.format_name,
            Arc::clone(&self.compression_mode),
        )?))
    }

    fn fields_writer(
        &self,
        directory: &std::sync::Arc<dyn Directory>,
        segment_info: &SegmentInfo,
        context: &dyn IOContext,
    ) -> Result<Box<dyn StoredFieldsWriter>> {
        Ok(Box::new(Lucene90CompressingStoredFieldsWriter::new(
            directory,
            segment_info,
            &self.segment_suffix,
            context,
            self.format_name,
            Arc::clone(&self.compression_mode),
            self.chunk_size,
            self.max_docs_per_chunk,
            self.block_shift,
        )?))
    }
}

// -----------------------------------------------------------------------------
// Lucene90StoredFieldsFormat
// -----------------------------------------------------------------------------

/// Compression mode for [`Mode::BestCompression`].
///
/// Equivalent to `Lucene90StoredFieldsFormat.BEST_COMPRESSION_MODE`
/// (`Lucene90StoredFieldsFormat.java:178-179`), a
/// [`DeflateWithPresetDictCompressionMode`](crate::codecs::lucene90::DeflateWithPresetDictCompressionMode).
pub static BEST_COMPRESSION_MODE: std::sync::LazyLock<Arc<dyn CompressionMode>> =
    std::sync::LazyLock::new(|| Arc::new(compressing::DeflateWithPresetDictCompressionMode::new()));

/// Compression mode for [`Mode::BestSpeed`].
///
/// Equivalent to `Lucene90StoredFieldsFormat.BEST_SPEED_MODE`
/// (`Lucene90StoredFieldsFormat.java:185`), an
/// [`LZ4WithPresetDictCompressionMode`](crate::codecs::lucene90::LZ4WithPresetDictCompressionMode).
pub static BEST_SPEED_MODE: std::sync::LazyLock<Arc<dyn CompressionMode>> =
    std::sync::LazyLock::new(|| Arc::new(compressing::LZ4WithPresetDictCompressionMode::new()));

/// Stored-fields mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// LZ4-based compression tuned for speed.
    #[default]
    BestSpeed,
    /// Deflate-based compression tuned for ratio.
    BestCompression,
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Mode::BestSpeed => write!(f, "BEST_SPEED"),
            Mode::BestCompression => write!(f, "BEST_COMPRESSION"),
        }
    }
}

/// Lucene 9.0 stored-fields format.
#[derive(Debug, Clone, Copy)]
pub struct Lucene90StoredFieldsFormat {
    mode: Mode,
}

impl Default for Lucene90StoredFieldsFormat {
    fn default() -> Self {
        Self::new()
    }
}

impl Lucene90StoredFieldsFormat {
    /// Codec attribute key used to persist the chosen mode.
    pub const MODE_KEY: &str = "Lucene90StoredFieldsFormat.mode";

    /// Creates the format with the default mode (`BestSpeed`).
    pub fn new() -> Self {
        Self {
            mode: Mode::BestSpeed,
        }
    }

    /// Creates the format with the given mode.
    ///
    /// Equivalent to `Lucene90StoredFieldsFormat(Mode)`
    /// (`Lucene90StoredFieldsFormat.java:124-126`): `None` is Java's `null`,
    /// on which `Objects.requireNonNull(mode)` throws `NullPointerException`.
    ///
    /// # Errors
    ///
    /// `NullPointerException` (an unchecked error) when `mode` is `None`.
    pub fn with_mode(mode: Option<Mode>) -> Result<Self> {
        let Some(mode) = mode else {
            return Err(LuceneError::from(LuceneErrorKind::Unchecked {
                class: "java.lang.NullPointerException",
                message: None,
                cause: None,
            }));
        };
        Ok(Self { mode })
    }

    /// Returns the compressing format that implements `mode`.
    ///
    /// Equivalent to the package-private `Lucene90StoredFieldsFormat#impl`
    /// (`Lucene90StoredFieldsFormat.java:157-172`); `impl` is a Rust keyword,
    /// hence the name. Java's `default` branch throws `AssertionError`; the
    /// `match` over [`Mode`] is exhaustive, so it has no counterpart. The
    /// result does not depend on `self`, exactly as in Java, where the method
    /// reads no field.
    pub fn impl_for_mode(&self, mode: Mode) -> Lucene90CompressingStoredFieldsFormat {
        match mode {
            Mode::BestSpeed => Lucene90CompressingStoredFieldsFormat {
                format_name: "Lucene90StoredFieldsFastData",
                segment_suffix: String::new(),
                // `Lucene90StoredFieldsFormat.BEST_SPEED_MODE` is
                // `LZ4WithPresetDictCompressionMode`, not plain LZ4: the chunk
                // is split into ten sub blocks sharing one dictionary.
                compression_mode: Arc::clone(&BEST_SPEED_MODE),
                chunk_size: 10 * 8 * 1024,
                max_docs_per_chunk: 1024,
                block_shift: 10,
            },
            Mode::BestCompression => Lucene90CompressingStoredFieldsFormat {
                format_name: "Lucene90StoredFieldsHighData",
                segment_suffix: String::new(),
                // `Lucene90StoredFieldsFormat.BEST_COMPRESSION_MODE` is
                // `DeflateWithPresetDictCompressionMode`, not plain deflate.
                compression_mode: Arc::clone(&BEST_COMPRESSION_MODE),
                chunk_size: 10 * 48 * 1024,
                max_docs_per_chunk: 4096,
                block_shift: 10,
            },
        }
    }
}

impl StoredFieldsFormat for Lucene90StoredFieldsFormat {
    fn name(&self) -> &str {
        "Lucene90StoredFieldsFormat"
    }

    fn fields_reader(
        &self,
        directory: &Arc<dyn Directory>,
        segment_info: &SegmentInfo,
        field_infos: &FieldInfos,
        context: &dyn IOContext,
    ) -> Result<Box<dyn StoredFieldsReader>> {
        let mode = match segment_info.get_attribute(Self::MODE_KEY) {
            Some(v) => match v.as_str() {
                "BEST_SPEED" => Mode::BestSpeed,
                "BEST_COMPRESSION" => Mode::BestCompression,
                _ => {
                    // `Mode.valueOf(value)` (`Lucene90StoredFieldsFormat.java:135`):
                    // `Enum.valueOf`'s `IllegalArgumentException`.
                    return Err(LuceneError::illegal_argument(format!(
                        "No enum constant \
                         org.apache.lucene.codecs.lucene90.Lucene90StoredFieldsFormat.Mode.{v}"
                    )));
                }
            },
            None => {
                return Err(LuceneError::illegal_state(format!(
                    "missing value for {} for segment: {}",
                    Self::MODE_KEY,
                    segment_info.name
                )))
            }
        };
        self.impl_for_mode(mode)
            .fields_reader(directory, segment_info, field_infos, context)
    }

    fn fields_writer(
        &self,
        directory: &std::sync::Arc<dyn Directory>,
        segment_info: &SegmentInfo,
        context: &dyn IOContext,
    ) -> Result<Box<dyn StoredFieldsWriter>> {
        let mode_name = format!("{}", self.mode);
        let previous = segment_info.put_attribute(Self::MODE_KEY.to_string(), mode_name);
        if let Some(prev) = previous {
            if prev != format!("{}", self.mode) {
                return Err(LuceneError::illegal_state(format!(
                    // `Lucene90StoredFieldsFormat.java:143-151`: no space before `old=`.
                    "found existing value for {} for segment: {}old={prev}, new={}",
                    Self::MODE_KEY,
                    segment_info.name,
                    self.mode
                )));
            }
        }
        self.impl_for_mode(self.mode)
            .fields_writer(directory, segment_info, context)
    }
}

// -----------------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::FieldInfo as RealFieldInfo;

    use crate::store::ByteBuffersDirectory;
    use crate::store::DEFAULT_IO_CONTEXT;
    use crate::util::string_helper::ID_LENGTH;
    use crate::util::Bits;
    use crate::util::Version;
    use std::collections::HashMap;
    use std::sync::Arc;

    /// A sliced chunk whose total length decodes negative is reported, by a
    /// merge instance, with Java's `CorruptIndexException("Corrupted: expected
    /// chunk size = …")` (`Lucene90CompressingStoredFieldsReader.java:538-558`)
    /// rather than a panic: no slice is decompressed, and `0 != -5`. Measured
    /// against `lucene-core-10.5.0.jar` (`oracle/fix/StoredChunk.java`): one
    /// document storing 200 000 `x` is a sliced single-document chunk (head
    /// bytes `0 5 1 196 154 12` after the 54-byte header); overwriting its
    /// length `VInt` in place with the five bytes of -5 makes
    /// `getMergeInstance().document(0, …)` throw `Corrupted: expected chunk
    /// size = -5, got 0 (resource=…)`.
    #[test]
    fn a_negative_chunk_total_is_a_corrupt_index_as_in_lucene() {
        use crate::codecs::{register_codec, Lucene104Codec};
        use crate::document::{Document, DocumentStoredFieldVisitor, StoredField};
        use crate::index::index_writer::IndexWriter;
        use crate::index::index_writer_config::IndexWriterConfig;
        use crate::store::{Directory, READONCE_IO_CONTEXT};

        let _ = register_codec("Lucene104", Lucene104Codec::new());
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let config = IndexWriterConfig::new();
        config.set_use_compound_file(false).unwrap();
        let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
        let mut doc = Document::new();
        doc.add(StoredField::new_string("f", "x".repeat(200_000)).unwrap());
        writer.add_document(&doc).unwrap();
        writer.close().unwrap();

        let fdt = dir
            .list_all()
            .unwrap()
            .into_iter()
            .find(|name| name.ends_with(".fdt"))
            .unwrap();
        let mut bytes = {
            let mut input = dir.open_input(&fdt, &*READONCE_IO_CONTEXT).unwrap();
            let mut bytes = vec![0u8; input.length() as usize];
            let length = bytes.len();
            input.read_bytes(Some(&mut bytes), 0, length).unwrap();
            bytes
        };
        let p = crate::codecs::codec_util::index_header_length("Lucene90StoredFieldsFastData", "")
            as usize;
        assert_eq!(&bytes[p..p + 6], &[0, 5, 1, 196, 154, 12]);
        bytes[p + 3..p + 8].copy_from_slice(&[0xFB, 0xFF, 0xFF, 0xFF, 0x0F]);
        dir.delete_file(&fdt).unwrap();
        let mut output = dir.create_output(&fdt, &*DEFAULT_IO_CONTEXT).unwrap();
        output.write_bytes(&bytes, 0, bytes.len()).unwrap();
        output.close().unwrap();

        let reader = crate::index::directory_reader::open(Arc::clone(&dir)).unwrap();
        let leaves = Arc::clone(&reader).leaves().unwrap();
        let leaf = leaves[0].leaf_reader();
        let segment = leaf.as_segment_reader().unwrap();
        let merge = segment
            .get_fields_reader()
            .unwrap()
            .unwrap()
            .get_merge_instance()
            .unwrap();
        let mut visitor = DocumentStoredFieldVisitor::new();
        match merge.document(0, &mut visitor) {
            Err(ref __lerr) if let LuceneErrorKind::CorruptIndex { message, .. } = &__lerr.kind => {
                assert!(
                    message.starts_with("Corrupted: expected chunk size = -5, got 0 (resource="),
                    "{message}"
                )
            }
            other => panic!("expected the chunk-size CorruptIndexException, got {other:?}"),
        }
        drop(leaves);
        drop(reader);
    }

    #[derive(Debug, Default)]
    struct CollectingVisitor {
        fields: Vec<(String, StoredValue)>,
    }

    #[derive(Debug, Clone, PartialEq)]
    enum StoredValue {
        Int(i32),
        Long(i64),
        Float(f32),
        Double(f64),
        Bytes(Vec<u8>),
        String(String),
    }

    impl StoredFieldVisitor for CollectingVisitor {
        fn binary_field(&mut self, info: &Arc<FieldInfo>, value: &[u8]) -> Result<()> {
            self.fields
                .push((info.name.clone(), StoredValue::Bytes(value.to_vec())));
            Ok(())
        }

        fn string_field(&mut self, info: &Arc<FieldInfo>, value: String) -> Result<()> {
            self.fields
                .push((info.name.clone(), StoredValue::String(value)));
            Ok(())
        }

        fn int_field(&mut self, info: &Arc<FieldInfo>, value: i32) -> Result<()> {
            self.fields
                .push((info.name.clone(), StoredValue::Int(value)));
            Ok(())
        }

        fn long_field(&mut self, info: &Arc<FieldInfo>, value: i64) -> Result<()> {
            self.fields
                .push((info.name.clone(), StoredValue::Long(value)));
            Ok(())
        }

        fn float_field(&mut self, info: &Arc<FieldInfo>, value: f32) -> Result<()> {
            self.fields
                .push((info.name.clone(), StoredValue::Float(value)));
            Ok(())
        }

        fn double_field(&mut self, info: &Arc<FieldInfo>, value: f64) -> Result<()> {
            self.fields
                .push((info.name.clone(), StoredValue::Double(value)));
            Ok(())
        }

        fn needs_field(&mut self, _info: &FieldInfo) -> Result<StoredFieldVisitorStatus> {
            Ok(StoredFieldVisitorStatus::Yes)
        }
    }

    /// The type flags no writer produces, 6 and 7, are a
    /// `CorruptIndexException("Unknown type flag: ...")` naming the file, for a
    /// field that is read and for one that is skipped
    /// (`Lucene90CompressingStoredFieldsReader.readField` and `skipField` of
    /// Lucene 10.6.1).
    #[test]
    fn unknown_type_flags_are_a_corrupt_index() {
        let info = Arc::new(RealFieldInfo::new("f", 0));
        let source = || "test.fdt".to_string();
        for bits in [6, 7] {
            let bytes = [1u8, 2, 3];
            let mut visitor = crate::document::DocumentStoredFieldVisitor::new();
            let read = Lucene90CompressingStoredFieldsReader::read_field(
                &mut crate::store::ByteArrayDataInput::new(&bytes),
                &mut visitor,
                &info,
                bits,
                &source,
            )
            .unwrap_err();
            let skipped = Lucene90CompressingStoredFieldsReader::skip_field(
                &mut crate::store::ByteArrayDataInput::new(&bytes),
                bits,
                &source,
            )
            .unwrap_err();
            for error in [read, skipped] {
                assert!(
                    matches!(error.kind, LuceneErrorKind::CorruptIndex { .. }),
                    "{error:?}"
                );
                let text = error.to_string();
                assert!(
                    text.contains(&format!("Unknown type flag: {bits}"))
                        && text.contains("test.fdt"),
                    "{text}"
                );
            }
        }
    }

    fn make_field_infos() -> FieldInfos {
        let mut id_field = RealFieldInfo::new("id", 0);
        id_field.index_options = crate::index::IndexOptions::DOCS;
        let mut text_field = RealFieldInfo::new("text", 1);
        text_field.index_options = crate::index::IndexOptions::DOCS_AND_FREQS;
        let mut value_field = RealFieldInfo::new("value", 2);
        value_field.index_options = crate::index::IndexOptions::DOCS;
        FieldInfos::new(vec![id_field, text_field, value_field]).unwrap()
    }

    fn make_segment_info(dir: Arc<dyn Directory>, name: &str, max_doc: i32) -> SegmentInfo {
        SegmentInfo::new(
            dir,
            Version::LUCENE_10_5_0,
            Some(Version::LUCENE_10_5_0),
            name.to_string(),
            max_doc,
            false,
            false,
            Arc::new(crate::codecs::tests::DummyCodec::new("Dummy")),
            HashMap::new(),
            [0u8; ID_LENGTH],
            HashMap::new(),
            None,
        )
        .unwrap()
    }

    fn write_read_round_trip(mode: Mode) {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let field_infos = make_field_infos();
        let segment_info = make_segment_info(Arc::clone(&dir), "_0", 4);

        let format = Lucene90StoredFieldsFormat::with_mode(Some(mode)).unwrap();
        {
            let mut writer = format
                .fields_writer(&dir, &segment_info, &*DEFAULT_IO_CONTEXT)
                .unwrap();

            // Document 0: one string
            writer.start_document().unwrap();
            writer
                .write_field_string(field_infos.field_info("id").unwrap(), "doc0")
                .unwrap();
            writer.finish_document().unwrap();

            // Document 1: int, long, float, double, binary
            writer.start_document().unwrap();
            writer
                .write_field_i32(field_infos.field_info("id").unwrap(), 42)
                .unwrap();
            writer
                .write_field_i64(field_infos.field_info("value").unwrap(), 1234567890123i64)
                .unwrap();
            writer
                .write_field_f32(
                    field_infos.field_info("value").unwrap(),
                    std::f32::consts::PI,
                )
                .unwrap();
            writer
                .write_field_f64(
                    field_infos.field_info("value").unwrap(),
                    std::f64::consts::E,
                )
                .unwrap();
            writer
                .write_field_bytes(field_infos.field_info("text").unwrap(), b"binary payload")
                .unwrap();
            writer.finish_document().unwrap();

            // Document 2: empty
            writer.start_document().unwrap();
            writer.finish_document().unwrap();

            // Document 3: negative values and timestamps
            writer.start_document().unwrap();
            writer
                .write_field_i32(field_infos.field_info("value").unwrap(), -7)
                .unwrap();
            writer
                .write_field_f64(field_infos.field_info("value").unwrap(), -0.5)
                .unwrap();
            writer
                .write_field_i64(field_infos.field_info("value").unwrap(), 86400000i64)
                .unwrap();
            writer
                .write_field_string(field_infos.field_info("text").unwrap(), "hello world")
                .unwrap();
            writer.finish_document().unwrap();

            writer.finish(4).unwrap();
            writer.close().unwrap();
        }

        let reader = format
            .fields_reader(&dir, &segment_info, &field_infos, &*DEFAULT_IO_CONTEXT)
            .unwrap();

        let mut v0 = CollectingVisitor::default();
        reader.document(0, &mut v0).unwrap();
        assert_eq!(
            v0.fields,
            vec![("id".to_string(), StoredValue::String("doc0".to_string()))]
        );

        let mut v1 = CollectingVisitor::default();
        reader.document(1, &mut v1).unwrap();
        assert_eq!(
            v1.fields,
            vec![
                ("id".to_string(), StoredValue::Int(42)),
                ("value".to_string(), StoredValue::Long(1234567890123i64)),
                (
                    "value".to_string(),
                    StoredValue::Float(std::f32::consts::PI)
                ),
                (
                    "value".to_string(),
                    StoredValue::Double(std::f64::consts::E)
                ),
                (
                    "text".to_string(),
                    StoredValue::Bytes(b"binary payload".to_vec())
                ),
            ]
        );

        let mut v2 = CollectingVisitor::default();
        reader.document(2, &mut v2).unwrap();
        assert!(v2.fields.is_empty());

        let mut v3 = CollectingVisitor::default();
        reader.document(3, &mut v3).unwrap();
        assert_eq!(
            v3.fields,
            vec![
                ("value".to_string(), StoredValue::Int(-7)),
                ("value".to_string(), StoredValue::Double(-0.5)),
                ("value".to_string(), StoredValue::Long(86400000i64)),
                (
                    "text".to_string(),
                    StoredValue::String("hello world".to_string())
                ),
            ]
        );

        reader.check_integrity().unwrap();
        let _clone = reader.clone_reader();
        let _merge = reader.get_merge_instance();
    }

    #[test]
    fn round_trip_best_speed() {
        write_read_round_trip(Mode::BestSpeed);
    }

    /// `BEST_COMPRESSION` round-trips **within Rucene only**.
    ///
    /// Lucene's `BEST_COMPRESSION` uses
    /// `DeflateWithPresetDictCompressionMode`, which this port cannot reproduce
    /// while its deflate backend has no preset-dictionary support (see the
    /// module documentation). This test therefore pins self-consistency, not
    /// byte compatibility; `BEST_SPEED`, the mode every codec selects by
    /// default, is verified against Lucene in
    /// `tests/portability/stored_fields.rs`.
    #[test]
    fn round_trip_best_compression_within_rucene() {
        write_read_round_trip(Mode::BestCompression);
    }

    #[test]
    fn stored_fields_format_name() {
        let format = Lucene90StoredFieldsFormat::new();
        assert_eq!(format.name(), "Lucene90StoredFieldsFormat");

        let format = Lucene90StoredFieldsFormat::with_mode(Some(Mode::BestCompression)).unwrap();
        assert_eq!(format.name(), "Lucene90StoredFieldsFormat");
    }

    #[test]
    fn mode_default_is_best_speed() {
        assert_eq!(Mode::default(), Mode::BestSpeed);
    }

    /// Regression test for a signed-shift bug in `write_t_long`.
    ///
    /// `Lucene90CompressingStoredFieldsWriter.writeTLong` splits the zig-zag
    /// encoding of the value into a 5-bit header remainder and an `upperBits`
    /// `vLong`, using Java's **unsigned** shift `>>>`. This port used Rust's
    /// `>>` on an `i64`, which is arithmetic: for any value whose zig-zag
    /// encoding has the sign bit set — magnitude 2^62 and above — `upperBits`
    /// came out negative and `write_v_long` rejected it outright, so those
    /// longs could not be stored at all.
    #[test]
    fn stored_longs_beyond_two_to_the_sixty_two_round_trip() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let field_infos = make_field_infos();
        let value_field = field_infos.field_info("value").unwrap();

        // Every one of these has |zigZag(v)| >= 2^63, which is exactly the
        // range the arithmetic shift corrupted. 86_400_000_000_000_000 is the
        // same magnitude expressed as a whole number of days, so it also
        // exercises the DAY_ENCODING branch, where the scaling happens before
        // the shift.
        let values = [
            i64::MAX,
            i64::MIN,
            i64::MAX - 1,
            i64::MIN + 1,
            1i64 << 62,
            -(1i64 << 62),
            (1i64 << 62) + 12345,
            86_400_000 * 100_000_000_000i64,
        ];
        let segment_info = make_segment_info(Arc::clone(&dir), "_0", values.len() as i32);
        let format = Lucene90StoredFieldsFormat::new();
        {
            let mut writer = format
                .fields_writer(&dir, &segment_info, &*DEFAULT_IO_CONTEXT)
                .unwrap();
            for value in values {
                writer.start_document().unwrap();
                writer
                    .write_field_i64(value_field, value)
                    .unwrap_or_else(|error| panic!("writing {value} must succeed: {error}"));
                writer.finish_document().unwrap();
            }
            writer.finish(values.len() as i32).unwrap();
            writer.close().unwrap();
        }

        let reader = format
            .fields_reader(&dir, &segment_info, &field_infos, &*DEFAULT_IO_CONTEXT)
            .unwrap();
        for (doc_id, expected) in values.iter().enumerate() {
            let mut visitor = CollectingVisitor::default();
            reader.document(doc_id as i32, &mut visitor).unwrap();
            assert_eq!(
                visitor.fields,
                vec![("value".to_string(), StoredValue::Long(*expected))],
                "doc {doc_id}"
            );
        }
    }

    /// The codec overrides `write_field_data_input` to stream the bytes, so the
    /// result must be indistinguishable from `write_field_bytes`, which is what
    /// Lucene's `writeField(FieldInfo, StoredFieldDataInput)` guarantees: both
    /// write a `BYTE_ARR` field.
    #[test]
    fn a_streamed_binary_field_is_byte_identical_to_a_copied_one() {
        use crate::index::StoredFieldDataInput;
        use crate::store::ByteArrayDataInput;

        let payload: Vec<u8> = (0..=255u8).collect();

        let write = |streamed: bool| -> Vec<u8> {
            let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
            let field_infos = make_field_infos();
            let text_field = field_infos.field_info("text").unwrap();
            let segment_info = make_segment_info(Arc::clone(&dir), "_0", 1);
            let format = Lucene90StoredFieldsFormat::new();
            {
                let mut writer = format
                    .fields_writer(&dir, &segment_info, &*DEFAULT_IO_CONTEXT)
                    .unwrap();
                writer.start_document().unwrap();
                if streamed {
                    let mut input = ByteArrayDataInput::new(&payload);
                    let mut value = StoredFieldDataInput::new(&mut input, payload.len() as i32);
                    writer
                        .write_field_data_input(text_field, &mut value)
                        .unwrap();
                } else {
                    writer.write_field_bytes(text_field, &payload).unwrap();
                }
                writer.finish_document().unwrap();
                writer.finish(1).unwrap();
                writer.close().unwrap();
            }
            let mut input = dir
                .open_input("_0_Lucene90FieldsIndex-doc_ids.fdt", &*DEFAULT_IO_CONTEXT)
                .or_else(|_| dir.open_input("_0.fdt", &*DEFAULT_IO_CONTEXT))
                .expect("the stored-fields data file");
            let length = input.length() as usize;
            let mut bytes = vec![0u8; length];
            input.read_bytes(Some(&mut bytes), 0, length).expect("read");
            bytes
        };

        assert_eq!(
            write(true),
            write(false),
            "the streaming path must produce the same .fdt bytes as the copying path"
        );
    }

    /// A visitor that overrides the data-input callback must receive the value
    /// without the reader materialising it first, which is what
    /// `SortingStoredFieldsConsumer.CopyVisitor` relies on.
    #[test]
    fn the_reader_offers_binary_values_through_the_data_input_callback() {
        use crate::index::StoredFieldDataInput;

        #[derive(Default)]
        struct StreamingVisitor {
            streamed: Vec<Vec<u8>>,
            materialised: usize,
        }

        impl StoredFieldVisitor for StreamingVisitor {
            fn binary_field_data_input(
                &mut self,
                _info: &Arc<FieldInfo>,
                value: &mut StoredFieldDataInput<'_>,
            ) -> Result<()> {
                let length = value.length() as usize;
                let mut bytes = vec![0u8; length];
                value.data_input().read_bytes(Some(&mut bytes), 0, length)?;
                self.streamed.push(bytes);
                Ok(())
            }

            fn binary_field(&mut self, _info: &Arc<FieldInfo>, _value: &[u8]) -> Result<()> {
                self.materialised += 1;
                Ok(())
            }

            fn needs_field(&mut self, _info: &FieldInfo) -> Result<StoredFieldVisitorStatus> {
                Ok(StoredFieldVisitorStatus::Yes)
            }
        }

        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let field_infos = make_field_infos();
        let text_field = field_infos.field_info("text").unwrap();
        let segment_info = make_segment_info(Arc::clone(&dir), "_0", 1);
        let format = Lucene90StoredFieldsFormat::new();
        {
            let mut writer = format
                .fields_writer(&dir, &segment_info, &*DEFAULT_IO_CONTEXT)
                .unwrap();
            writer.start_document().unwrap();
            writer.write_field_bytes(text_field, b"first").unwrap();
            writer.write_field_bytes(text_field, b"second").unwrap();
            writer.finish_document().unwrap();
            writer.finish(1).unwrap();
            writer.close().unwrap();
        }
        let reader = format
            .fields_reader(&dir, &segment_info, &field_infos, &*DEFAULT_IO_CONTEXT)
            .unwrap();
        let mut visitor = StreamingVisitor::default();
        reader.document(0, &mut visitor).unwrap();
        assert_eq!(
            visitor.streamed,
            vec![b"first".to_vec(), b"second".to_vec()]
        );
        assert_eq!(
            visitor.materialised, 0,
            "the reader must not copy the bytes when the visitor streams them"
        );
    }

    /// Regression test for a byte-order bug in the fixed-width primitives.
    ///
    /// Lucene's `DataOutput.writeShort/writeInt/writeLong` are **little-endian**
    /// and `writeZFloat`/`writeZDouble` go through them. This port wrote them
    /// big-endian, so every stored float and double, and every
    /// `StoredFieldsInts` block of 128 or more values, had the wrong byte order
    /// on disk: readable by Rucene, unreadable by Lucene.
    ///
    /// The expected bytes below are derived from the Java algorithm, not from
    /// this port's output.
    #[test]
    fn z_float_and_z_double_use_lucenes_little_endian_byte_order() {
        fn write_float(value: f32) -> Vec<u8> {
            let mut out = crate::store::VecDataOutput::new();
            Lucene90CompressingStoredFieldsWriter::write_z_float(&mut out, value).unwrap();
            out.into_inner()
        }
        fn write_double(value: f64) -> Vec<u8> {
            let mut out = crate::store::VecDataOutput::new();
            Lucene90CompressingStoredFieldsWriter::write_z_double(&mut out, value).unwrap();
            out.into_inner()
        }

        // Float.MAX_VALUE: writeByte(bits>>24), writeShort(bits>>>8) LE,
        // writeByte(bits).
        assert_eq!(write_float(f32::MAX), vec![0x7f, 0xff, 0x7f, 0xff]);
        // A negative float: writeByte(0xFF) then writeInt(bits) LE.
        assert_eq!(write_float(-1.5), vec![0xff, 0x00, 0x00, 0xc0, 0xbf]);
        // Double.MAX_VALUE: writeByte(bits>>56), writeInt(bits>>>24) LE,
        // writeShort(bits>>>8) LE, writeByte(bits).
        assert_eq!(
            write_double(f64::MAX),
            vec![0x7f, 0xff, 0xff, 0xff, 0xef, 0xff, 0xff, 0xff]
        );
        // A negative double with no exact float form: writeByte(0xFF) then
        // writeLong(bits) LE.
        assert_eq!(
            write_double(-0.1),
            vec![0xff, 0x9a, 0x99, 0x99, 0x99, 0x99, 0x99, 0xb9, 0xbf]
        );

        // And every one of them still reads back to the value written.
        for value in [f32::MAX, f32::MIN, -1.5f32, 0.0f32, -0.0f32, 1.0f32] {
            let bytes = write_float(value);
            let mut input = ByteArrayDataInput::new(&bytes);
            let read = Lucene90CompressingStoredFieldsReader::read_z_float(&mut input).unwrap();
            assert_eq!(read.to_bits(), value.to_bits(), "float {value}");
        }
        for value in [
            f64::MAX,
            f64::MIN,
            -0.1f64,
            0.0f64,
            -0.0f64,
            1.0f64,
            -1.5f64,
        ] {
            let bytes = write_double(value);
            let mut input = ByteArrayDataInput::new(&bytes);
            let read = Lucene90CompressingStoredFieldsReader::read_z_double(&mut input).unwrap();
            assert_eq!(read.to_bits(), value.to_bits(), "double {value}");
        }
    }

    /// Regression test for the same byte-order bug in `StoredFieldsInts`.
    ///
    /// A block of 128 values is transposed into sixteen longs and written with
    /// `DataOutput.writeLong`, which is little-endian; the first byte on disk is
    /// therefore `values[112]`, not `values[0]`. Writing the long big-endian
    /// reversed every group of eight values.
    #[test]
    fn stored_fields_ints_writes_full_blocks_little_endian() {
        let values: Vec<i32> = (0..128).collect();
        let mut out = crate::store::VecDataOutput::new();
        StoredFieldsInts::write_ints(&values, 0, values.len(), &mut out).unwrap();
        let bytes = out.into_inner();

        assert_eq!(bytes[0], 8, "the maximum is 127, so eight bits per value");
        // First long: values[0]<<56 | values[16]<<48 | ... | values[112],
        // written little-endian.
        assert_eq!(
            &bytes[1..9],
            &[112u8, 96, 80, 64, 48, 32, 16, 0],
            "the first byte written must be values[112]"
        );

        let mut input = ByteArrayDataInput::new(&bytes);
        let mut read = vec![0i64; 128];
        StoredFieldsInts::read_ints(&mut input, 128, &mut read, 0).unwrap();
        let expected: Vec<i64> = (0..128).collect();
        assert_eq!(read, expected);
    }

    /// Regression test: the reader must use the directory it is handed.
    ///
    /// `Lucene90CompressingStoredFieldsFormat.fieldsReader` used to read from
    /// `segmentInfo.directory` instead of the `Directory` argument. That is
    /// wrong for a compound-file segment, whose files exist only inside the
    /// `.cfs`, and it made every Java-written index unreadable: Rucene's
    /// `SegmentInfoFormat` deliberately attaches an empty placeholder directory
    /// when it parses a `.si`, precisely because the real files are reached
    /// through the directory passed to the format.
    /// `Mode.valueOf(value)` (`Lucene90StoredFieldsFormat.java:135`) is
    /// case-sensitive and throws `Enum.valueOf`'s `IllegalArgumentException`.
    /// Measured against `lucene-core-10.5.0.jar` (a `fieldsReader` over a
    /// segment whose mode attribute is `best_speed`):
    /// `java.lang.IllegalArgumentException: No enum constant
    /// org.apache.lucene.codecs.lucene90.Lucene90StoredFieldsFormat.Mode.best_speed`.
    #[test]
    fn an_unknown_mode_is_refused_with_enum_value_of_message() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let segment_info = make_segment_info(Arc::clone(&dir), "_0", 1);
        segment_info.put_attribute(
            Lucene90StoredFieldsFormat::MODE_KEY.to_string(),
            "best_speed".to_string(),
        );
        let error = match Lucene90StoredFieldsFormat::new().fields_reader(
            &dir,
            &segment_info,
            &make_field_infos(),
            &*DEFAULT_IO_CONTEXT,
        ) {
            Ok(_) => panic!("an unknown mode must be refused"),
            Err(error) => error,
        };
        assert_eq!(error.java_simple_name(), "IllegalArgumentException");
        assert_eq!(
            error.to_string(),
            LuceneError::illegal_argument(
                "No enum constant \
                 org.apache.lucene.codecs.lucene90.Lucene90StoredFieldsFormat.Mode.best_speed"
            )
            .to_string()
        );
    }

    #[test]
    fn the_reader_uses_the_directory_it_is_given_not_the_one_on_the_segment_info() {
        let data_dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let field_infos = make_field_infos();
        let segment_info = make_segment_info(Arc::clone(&data_dir), "_0", 1);
        let format = Lucene90StoredFieldsFormat::new();
        {
            let mut writer = format
                .fields_writer(&data_dir, &segment_info, &*DEFAULT_IO_CONTEXT)
                .unwrap();
            writer.start_document().unwrap();
            writer
                .write_field_string(field_infos.field_info("id").unwrap(), "only")
                .unwrap();
            writer.finish_document().unwrap();
            writer.finish(1).unwrap();
            writer.close().unwrap();
        }

        // The segment info now points at an unrelated, empty directory, exactly
        // as it does after `SegmentInfos.readLatestCommit`.
        let elsewhere: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let detached = make_segment_info(Arc::clone(&elsewhere), "_0", 1);
        detached.put_attribute(
            Lucene90StoredFieldsFormat::MODE_KEY.to_string(),
            "BEST_SPEED".to_string(),
        );
        assert!(
            elsewhere.list_all().unwrap().is_empty(),
            "the placeholder directory must really be empty"
        );

        let reader = format
            .fields_reader(&data_dir, &detached, &field_infos, &*DEFAULT_IO_CONTEXT)
            .expect("the reader must read from the directory it is given");
        let mut visitor = CollectingVisitor::default();
        reader.document(0, &mut visitor).unwrap();
        assert_eq!(
            visitor.fields,
            vec![("id".to_string(), StoredValue::String("only".to_string()))]
        );
        reader.check_integrity().unwrap();
    }

    /// Regression test: a block whose header parsed but whose body is corrupt
    /// must not stay cached.
    ///
    /// `Lucene90CompressingStoredFieldsReader.BlockState.reset` wraps `doReset`
    /// and sets `chunkDocs = 0` on failure, so `contains` stops matching and
    /// the header is decoded again. Without that, the first read reported the
    /// corruption and every later read of the same block was served from the
    /// half-decoded state — returning an empty document instead of an error.
    #[test]
    fn a_corrupt_chunk_reports_the_same_error_on_every_read() {
        // Five documents whose stored lengths are all different, so the chunk
        // header records them one byte each and the sequence can be located
        // unambiguously in the uncompressed part of the `.fdt`.
        let values: Vec<String> = (0..5).map(|i| "x".repeat(10 + i)).collect();
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let field_infos = make_field_infos();
        let id_field = field_infos.field_info("id").unwrap();
        let segment_info = make_segment_info(Arc::clone(&dir), "_0", 5);
        let format = Lucene90StoredFieldsFormat::new();
        {
            let mut writer = format
                .fields_writer(&dir, &segment_info, &*DEFAULT_IO_CONTEXT)
                .unwrap();
            for value in &values {
                writer.start_document().unwrap();
                writer.write_field_string(id_field, value).unwrap();
                writer.finish_document().unwrap();
            }
            writer.finish(5).unwrap();
            writer.close().unwrap();
        }

        let mut bytes = {
            let mut input = dir.open_input("_0.fdt", &*DEFAULT_IO_CONTEXT).unwrap();
            let length = input.length() as usize;
            let mut buffer = vec![0u8; length];
            input.read_bytes(Some(&mut buffer), 0, length).unwrap();
            buffer
        };

        // `saveInts` writes `08` (eight bits per value) followed by one byte per
        // document; each stored value is a one-byte field header, a one-byte
        // length and the characters.
        let lengths: Vec<u8> = values.iter().map(|v| (v.len() + 2) as u8).collect();
        let mut needle = vec![8u8];
        needle.extend_from_slice(&lengths);
        let position = bytes
            .windows(needle.len())
            .position(|window| window == needle)
            .expect("the per-document lengths must appear verbatim in the chunk header");
        assert!(
            bytes[position + 1..]
                .windows(needle.len())
                .all(|window| window != needle),
            "the pattern must be unique, or the corruption would be ambiguous"
        );
        // Doc 4 now claims zero bytes while still claiming one stored field,
        // which is exactly the inconsistency `doReset` validates.
        let last = position + needle.len() - 1;
        bytes[last] = 0;

        let corrupt: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        {
            let mut output = corrupt
                .create_output("_0.fdt", &*DEFAULT_IO_CONTEXT)
                .unwrap();
            output.write_bytes(&bytes, 0, bytes.len()).unwrap();
            output.close().unwrap();
        }
        for name in ["_0.fdx", "_0.fdm"] {
            let mut input = dir.open_input(name, &*DEFAULT_IO_CONTEXT).unwrap();
            let length = input.length() as usize;
            let mut buffer = vec![0u8; length];
            input.read_bytes(Some(&mut buffer), 0, length).unwrap();
            let mut output = corrupt.create_output(name, &*DEFAULT_IO_CONTEXT).unwrap();
            output.write_bytes(&buffer, 0, buffer.len()).unwrap();
            output.close().unwrap();
        }

        let reader = format
            .fields_reader(&corrupt, &segment_info, &field_infos, &*DEFAULT_IO_CONTEXT)
            .unwrap();

        let mut messages = Vec::new();
        for attempt in 0..3 {
            let mut visitor = CollectingVisitor::default();
            match reader.document(0, &mut visitor) {
                Ok(()) => panic!(
                    "read {attempt} of a corrupt block must fail, \
                     not return {:?}",
                    visitor.fields
                ),
                Err(error) => messages.push(error.to_string()),
            }
        }
        assert_eq!(messages.len(), 3);
        assert!(
            messages.iter().all(|message| *message == messages[0]),
            "every read must report the same corruption: {messages:?}"
        );
        // `new CorruptIndexException("length=" + len + ", numStoredFields=" +
        // storedFields, fieldsStream)`
        // (`Lucene90CompressingStoredFieldsReader.java:529-531`).
        assert!(
            messages[0].contains("length=0, numStoredFields=1"),
            "unexpected error: {}",
            messages[0]
        );
    }

    /// Regression test: `close()` must release every resource, not stop at the
    /// first failure, and must include the fields index.
    ///
    /// Equivalent to `IOUtils.close(metaStream, fieldsStream, indexWriter,
    /// compressor)`. `FieldsIndexWriter` streams the index to two temporary
    /// outputs (`FieldsIndexWriter.java:83-87`); a writer closed without being
    /// finished — the abort path — closes and deletes them
    /// (`FieldsIndexWriter.java:183-201`), so no `.fdx` and no temporary file
    /// is left behind.
    #[test]
    fn closing_the_writer_releases_every_stream() {
        let dir = Arc::new(CountingDirectory::new(ByteBuffersDirectory::new()));
        let field_infos = make_field_infos();
        let segment_info = make_segment_info(Arc::clone(&dir) as Arc<dyn Directory>, "_0", 1);
        let format = Lucene90StoredFieldsFormat::new();
        let mut writer = format
            .fields_writer(
                &(Arc::clone(&dir) as Arc<dyn Directory>),
                &segment_info,
                &*DEFAULT_IO_CONTEXT,
            )
            .unwrap();
        writer.start_document().unwrap();
        writer
            .write_field_string(field_infos.field_info("id").unwrap(), "abandoned")
            .unwrap();
        writer.finish_document().unwrap();
        assert_eq!(
            dir.opened(),
            4,
            "the .fdm, the .fdt and the index's two temporary outputs are all created"
        );
        assert_eq!(dir.closed(), 0);

        // Abort: close without finishing, exactly as `StoredFieldsConsumer.abort`
        // does.
        writer.close().unwrap();
        assert_eq!(
            dir.closed(),
            4,
            "the fields index's outputs must be closed alongside the two streams"
        );
        let mut files = dir.list_all().unwrap();
        files.sort();
        assert_eq!(
            files,
            vec!["_0.fdm".to_string(), "_0.fdt".to_string()],
            "the aborted fields index must delete its temporary files and write no .fdx"
        );
    }

    /// A `Directory` that counts how many outputs it handed out and how many
    /// of them were closed.
    #[derive(Debug)]
    struct CountingDirectory {
        inner: ByteBuffersDirectory,
        opened: Arc<std::sync::atomic::AtomicUsize>,
        closed: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl CountingDirectory {
        fn new(inner: ByteBuffersDirectory) -> Self {
            Self {
                inner,
                opened: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                closed: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }
        }
        fn opened(&self) -> usize {
            self.opened.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn closed(&self) -> usize {
            self.closed.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// Wraps an `IndexOutput` and records the close.
    struct CountingOutput {
        inner: Box<dyn IndexOutput>,
        closed: Arc<std::sync::atomic::AtomicUsize>,
        already: bool,
    }

    impl crate::store::DataOutput for CountingOutput {
        fn write_byte(&mut self, b: u8) -> Result<()> {
            self.inner.write_byte(b)
        }
        fn write_bytes(&mut self, b: &[u8], offset: usize, len: usize) -> Result<()> {
            self.inner.write_bytes(b, offset, len)
        }
    }

    impl fmt::Debug for CountingOutput {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("CountingOutput").finish_non_exhaustive()
        }
    }

    impl IndexOutput for CountingOutput {
        fn resource_description(&self) -> &str {
            self.inner.resource_description()
        }

        fn close(&mut self) -> Result<()> {
            if !self.already {
                self.already = true;
                self.closed
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            self.inner.close()
        }
        fn file_pointer(&self) -> i64 {
            self.inner.file_pointer()
        }
        fn checksum(&self) -> Result<i64> {
            self.inner.checksum()
        }
        fn name(&self) -> &str {
            self.inner.name()
        }
    }

    impl Directory for CountingDirectory {
        fn list_all(&self) -> Result<Vec<String>> {
            self.inner.list_all()
        }
        fn delete_file(&self, name: &str) -> Result<()> {
            self.inner.delete_file(name)
        }
        fn file_length(&self, name: &str) -> Result<i64> {
            self.inner.file_length(name)
        }
        fn create_output(
            &self,
            name: &str,
            context: &dyn IOContext,
        ) -> Result<Box<dyn IndexOutput>> {
            self.opened
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Box::new(CountingOutput {
                inner: self.inner.create_output(name, context)?,
                closed: Arc::clone(&self.closed),
                already: false,
            }))
        }
        fn create_temp_output(
            &self,
            prefix: &str,
            suffix: &str,
            context: &dyn IOContext,
        ) -> Result<Box<dyn IndexOutput>> {
            self.opened
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Box::new(CountingOutput {
                inner: self.inner.create_temp_output(prefix, suffix, context)?,
                closed: Arc::clone(&self.closed),
                already: false,
            }))
        }
        fn sync(&self, names: &[&str]) -> Result<()> {
            self.inner.sync(names)
        }
        fn sync_metadata(&self) -> Result<()> {
            self.inner.sync_metadata()
        }
        fn rename(&self, source: &str, dest: &str) -> Result<()> {
            self.inner.rename(source, dest)
        }
        fn open_input(
            &self,
            name: &str,
            context: &dyn IOContext,
        ) -> Result<Box<dyn crate::store::IndexInput>> {
            self.inner.open_input(name, context)
        }
        fn obtain_lock(&self, name: &str) -> Result<Box<dyn crate::store::Lock>> {
            self.inner.obtain_lock(name)
        }
        fn close(&self) -> Result<()> {
            Ok(())
        }
        fn get_pending_deletions(&self) -> Result<std::collections::HashSet<String>> {
            self.inner.get_pending_deletions()
        }
    }

    /// Regression test for the single-byte small-integer form of `ZFloat` and
    /// `ZDouble`.
    ///
    /// `readZFloat`/`readZDouble` decode it as `(b & 0x7f) - 1` in a *signed*
    /// `int`. The value `-1` is written with header byte `0x80`, so `b & 0x7f`
    /// is zero and unsigned arithmetic underflows: a debug build panicked and a
    /// release build only got the right answer by wrapping around.
    #[test]
    fn the_small_integer_form_decodes_minus_one() {
        // -1 is the boundary; the rest of the range and the wide forms are
        // checked alongside it so the fix cannot narrow the encoding.
        for value in [-1.0f32, 0.0f32, 1.0f32, 125.0f32, 126.0f32, -2.0f32] {
            let mut out = crate::store::VecDataOutput::new();
            Lucene90CompressingStoredFieldsWriter::write_z_float(&mut out, value).unwrap();
            let encoded = out.into_inner();
            if (-1.0..=125.0).contains(&value) && value.fract() == 0.0 {
                assert_eq!(encoded.len(), 1, "{value} must use the one-byte form");
            }
            let mut input = ByteArrayDataInput::new(&encoded);
            let read = Lucene90CompressingStoredFieldsReader::read_z_float(&mut input).unwrap();
            assert_eq!(read.to_bits(), value.to_bits(), "float {value}");
        }
        for value in [-1.0f64, 0.0f64, 1.0f64, 124.0f64, 125.0f64, -2.0f64] {
            let mut out = crate::store::VecDataOutput::new();
            Lucene90CompressingStoredFieldsWriter::write_z_double(&mut out, value).unwrap();
            let encoded = out.into_inner();
            if (-1.0..=124.0).contains(&value) && value.fract() == 0.0 {
                assert_eq!(encoded.len(), 1, "{value} must use the one-byte form");
            }
            let mut input = ByteArrayDataInput::new(&encoded);
            let read = Lucene90CompressingStoredFieldsReader::read_z_double(&mut input).unwrap();
            assert_eq!(read.to_bits(), value.to_bits(), "double {value}");
        }
        // The one-byte encoding of -1 really is 0x80, which is what underflows.
        let mut out = crate::store::VecDataOutput::new();
        Lucene90CompressingStoredFieldsWriter::write_z_float(&mut out, -1.0).unwrap();
        assert_eq!(out.into_inner(), vec![0x80]);
    }

    /// `Lucene90CompressingStoredFieldsWriter.BULK_MERGE_ENABLED` follows its
    /// system property, `true` by default. A bulk merge copies the chunks of
    /// each segment as they are, the short last one of the first segment
    /// included; merging document by document joins it with what follows. The
    /// flag is read once per process, so each value is a child of this test.
    #[test]
    fn bulk_merges_are_switched_by_their_property() {
        use crate::codecs::{register_codec, Lucene104Codec};
        use crate::document::{Document, StoredField};
        use crate::index::index_writer::IndexWriter;
        use crate::index::index_writer_config::IndexWriterConfig;
        use crate::store::Directory;

        const CHILD: &str = "RUCENE_TEST_BULK_MERGE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let _ = register_codec("Lucene104", Lucene104Codec::new());
            let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
            let config = IndexWriterConfig::new();
            config.set_use_compound_file(false).unwrap();
            let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
            for _ in 0..2 {
                // Each large document is a chunk; the last, small one leaves a
                // dirty chunk, below the 1 % of dirty documents that would
                // switch bulk copying off.
                for i in 0..121 {
                    let length = if i < 120 { 90_000 } else { 10 };
                    let mut doc = Document::new();
                    doc.add(StoredField::new_string("f", "x".repeat(length)).unwrap());
                    writer.add_document(&doc).unwrap();
                }
                writer.commit().unwrap();
            }
            writer.force_merge(1).unwrap();
            writer.close().unwrap();
            let fdt = dir
                .list_all()
                .unwrap()
                .into_iter()
                .filter(|name| name.ends_with(".fdt"))
                .collect::<Vec<_>>();
            assert_eq!(fdt.len(), 1);
            println!("fdt {}", dir.file_length(&fdt[0]).unwrap());
            return;
        }
        let test_name = concat!(
            module_path!(),
            "::bulk_merges_are_switched_by_their_property"
        )
        .split_once("::")
        .expect("INVARIANT: module_path! starts with the crate name")
        .1;
        let length = |value: Option<&str>| -> i64 {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([test_name, "--exact", "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env_remove(BULK_MERGE_ENABLED_SYSPROP);
            if let Some(value) = value {
                child.env(BULK_MERGE_ENABLED_SYSPROP, value);
            }
            let output = child.output().unwrap();
            assert!(output.status.success(), "{value:?}: {output:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            let at = stdout.find("fdt ").expect("the length") + 4;
            stdout[at..].lines().next().unwrap().parse().unwrap()
        };
        let default = length(None);
        assert_eq!(length(Some("true")), default);
        assert_ne!(length(Some("false")), default);
    }

    /// Regression test: a chunk large enough to be *sliced* must read back.
    ///
    /// The writer slices once the buffered bytes reach twice the chunk size and
    /// compresses each slice independently, framing it with its own
    /// uncompressed length. Passing the whole chunk's length to the
    /// decompressor made a framed codec read compressed payload as framing.
    #[test]
    fn a_sliced_chunk_round_trips_in_both_modes() {
        for mode in [Mode::BestSpeed, Mode::BestCompression] {
            // BEST_SPEED chunks are 80 KiB, BEST_COMPRESSION 480 KiB; three
            // times the larger guarantees slicing in both.
            let payload: String = (0..1_500_000 / 12)
                .map(|i: usize| format!("slice{:06} ", i % 99991))
                .collect();
            let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
            let field_infos = make_field_infos();
            let id_field = field_infos.field_info("id").unwrap();
            let segment_info = make_segment_info(Arc::clone(&dir), "_0", 3);
            let format = Lucene90StoredFieldsFormat::with_mode(Some(mode)).unwrap();
            {
                let mut writer = format
                    .fields_writer(&dir, &segment_info, &*DEFAULT_IO_CONTEXT)
                    .unwrap();
                writer.start_document().unwrap();
                writer.write_field_string(id_field, "before").unwrap();
                writer.finish_document().unwrap();
                writer.start_document().unwrap();
                writer.write_field_string(id_field, &payload).unwrap();
                writer.finish_document().unwrap();
                writer.start_document().unwrap();
                writer.write_field_string(id_field, "after").unwrap();
                writer.finish_document().unwrap();
                writer.finish(3).unwrap();
                writer.close().unwrap();
            }

            for merging in [false, true] {
                let base = format
                    .fields_reader(&dir, &segment_info, &field_infos, &*DEFAULT_IO_CONTEXT)
                    .unwrap();
                let reader = if merging {
                    base.get_merge_instance().unwrap()
                } else {
                    base
                };
                for (doc_id, expected) in [(0i32, "before"), (1, payload.as_str()), (2, "after")] {
                    let mut visitor = CollectingVisitor::default();
                    reader.document(doc_id, &mut visitor).unwrap();
                    assert_eq!(
                        visitor.fields,
                        vec![("id".to_string(), StoredValue::String(expected.to_string()))],
                        "mode={mode} merging={merging} doc={doc_id}"
                    );
                }
            }
        }
    }

    /// Regression test: the `TLong` scaling step must wrap, as Java's does.
    ///
    /// `readTLong` multiplies the decoded value by 1000, 3 600 000 or
    /// 86 400 000 depending on the header
    /// (`Lucene90CompressingStoredFieldsReader.java:401-410`). Java does that in
    /// a `long` and wraps silently, returning a nonsensical timestamp; a
    /// checked multiply aborts a debug build on bytes Lucene reads without
    /// complaint. The expected values below are computed from Java's semantics,
    /// not read off this port's output.
    #[test]
    fn the_t_long_scaling_step_wraps_like_java() {
        /// Encodes the header and zig-zag payload `readTLong` expects.
        fn encode(encoding: i32, zigzag: i64) -> Vec<u8> {
            let mut out = crate::store::VecDataOutput::new();
            let upper = ((zigzag as u64) >> 5) as i64;
            let mut header = (encoding as u8) | ((zigzag & 0x1F) as u8);
            if upper != 0 {
                header |= 0x20;
            }
            out.write_byte(header).unwrap();
            if upper != 0 {
                out.write_v_long(upper).unwrap();
            }
            out.into_inner()
        }

        for (encoding, scale) in [
            (SECOND_ENCODING, SECOND_MS),
            (HOUR_ENCODING, HOUR_MS),
            (DAY_ENCODING, DAY_MS),
        ] {
            for value in [i64::MAX / 3, i64::MIN / 3, 1 << 60, -(1 << 60)] {
                let zigzag = BitUtil::zig_zag_encode_long(value);
                let input_src = encode(encoding, zigzag);
                let mut input = ByteArrayDataInput::new(&input_src);
                let read = Lucene90CompressingStoredFieldsReader::read_t_long(&mut input)
                    .expect("a corrupt magnitude is a value, not an error");
                assert_eq!(
                    read,
                    value.wrapping_mul(scale),
                    "encoding {encoding:#x}, value {value}"
                );
            }
        }

        // And the ordinary values still round-trip through the writer.
        for value in [0i64, 1, -1, 1_000, 3_600_000, 86_400_000, -86_400_000] {
            let mut out = crate::store::VecDataOutput::new();
            Lucene90CompressingStoredFieldsWriter::write_t_long(&mut out, value).unwrap();
            let input_src = out.into_inner();
            let mut input = ByteArrayDataInput::new(&input_src);
            assert_eq!(
                Lucene90CompressingStoredFieldsReader::read_t_long(&mut input).unwrap(),
                value
            );
        }
    }

    /// G-111: `doReset` refuses a chunk header whose documents run past the
    /// segment: `CorruptIndexException("Corrupted: docID=" + docID + ",
    /// docBase=" + docBase + ", chunkDocs=" + chunkDocs + ", numDocs=" +
    /// numDocs, fieldsStream)` (`Lucene90CompressingStoredFieldsReader.java:490-504`),
    /// with `chunkDocs = token >>> 2`.
    #[test]
    fn gap_g111_do_reset_rejects_a_chunk_past_num_docs() {
        use crate::store::{DataOutput, MockIndexInput, MockIndexOutput};
        let mut out = MockIndexOutput::new("fdt", "_0.fdt");
        out.write_v_int(3).unwrap(); // docBase
        out.write_v_int(4 << 2).unwrap(); // token: chunkDocs = 4
        let mut input = MockIndexInput::new(out.into_inner(), "_0.fdt");
        let mut state = BlockState::new();
        let mut decompressor = ChunkDecompressor::new(&BEST_SPEED_MODE);
        let error = state
            .do_reset(4, &mut input, 5, 1024, &mut decompressor, false)
            .unwrap_err();
        assert_eq!(
            error.original_message(),
            Some("Corrupted: docID=4, docBase=3, chunkDocs=4, numDocs=5")
        );
    }

    /// Regression test: non-monotonic chunk offsets reach the document's input
    /// as Java's `int`s, and never a slice index.
    ///
    /// The per-document offsets are a running sum of the `lengths` array, which
    /// `StoredFieldsInts` can write with 32 bits per value; a corrupt entry is
    /// then a negative number and the sum goes backwards. Java computes the
    /// length as `Math.toIntExact(offsets[index + 1]) - offset` and wraps the
    /// window in a `ByteArrayDataInput`, which checks nothing before a read.
    ///
    /// The block state is built directly rather than through a corrupted file:
    /// the reader condemns a block as soon as any earlier check fails, so a
    /// file-level corruption reaches this code only by accident.
    #[test]
    fn a_chunk_whose_offsets_go_backwards_yields_a_negative_window() {
        let mut state = BlockState::new();
        state.doc_base = 0;
        state.chunk_docs = 2;
        state.sliced = false;
        // Document 1 would span [10, 5): a negative length.
        state.offsets = vec![0, 10, 5];
        state.num_stored_fields = vec![1, 1];
        state.start_pointer = 0;
        state.bytes = Arc::new(BytesRef::new(vec![0u8; 32]));

        // Java hands out an input over the negative window; whatever the
        // visitor reads from it decides what is raised.
        let document = state
            .document(1, None)
            .unwrap_or_else(|error| panic!("the document is not read yet: {error:?}"));
        assert_eq!(document.length, -5);

        // An offset past the range an `int` can hold is Java's
        // `Math.toIntExact(offsets[index + 1])`
        // (`Lucene90CompressingStoredFieldsReader.java:573`) raising
        // `ArithmeticException("integer overflow")`, and the chunk's total
        // length, `Math.toIntExact(offsets[chunkDocs])` (`:574`), is narrowed
        // the same way even when the document itself fits.
        for offsets in [
            vec![0, i64::from(i32::MAX) + 1, 5],
            vec![0, 4, i64::from(i32::MAX) + 1],
        ] {
            let mut huge = BlockState::new();
            huge.doc_base = 0;
            huge.chunk_docs = 2;
            huge.offsets = offsets.clone();
            huge.num_stored_fields = vec![1, 1];
            huge.bytes = Arc::new(BytesRef::new(vec![0u8; 32]));
            let error = match huge.document(0, None) {
                Ok(_) => panic!("an offset past int range is refused: {offsets:?}"),
                Err(error) => error,
            };
            assert!(
                matches!(&error.kind, LuceneErrorKind::Arithmetic(m) if m == "integer overflow"),
                "{offsets:?}: {error:?}"
            );
        }

        // `Math.toIntExact(this.numStoredFields[index])` (`:575`) refuses a
        // count past an `int` the same way, where a cast would have wrapped.
        let mut many = BlockState::new();
        many.doc_base = 0;
        many.chunk_docs = 1;
        many.offsets = vec![0, 4];
        many.num_stored_fields = vec![i64::from(i32::MAX) + 1];
        many.bytes = Arc::new(BytesRef::new(vec![0u8; 32]));
        let error = match many.document(0, None) {
            Ok(_) => panic!("a stored-field count past int range is refused"),
            Err(error) => error,
        };
        assert!(
            matches!(&error.kind, LuceneErrorKind::Arithmetic(m) if m == "integer overflow"),
            "{error:?}"
        );

        // And a well-formed block still reads.
        let mut good = BlockState::new();
        good.doc_base = 0;
        good.chunk_docs = 1;
        good.offsets = vec![0, 4];
        good.num_stored_fields = vec![0];
        good.bytes = Arc::new(BytesRef::new(vec![1u8, 2, 3, 4]));
        assert!(
            good.document(0, None).is_ok(),
            "a valid block must still read"
        );
    }

    #[test]
    fn compressing_format_validates_parameters() {
        assert!(Lucene90CompressingStoredFieldsFormat::new(
            "Test",
            Arc::clone(&compressing::FAST),
            0,
            1,
            10
        )
        .is_err());
        assert!(Lucene90CompressingStoredFieldsFormat::new(
            "Test",
            Arc::clone(&compressing::FAST),
            1,
            0,
            10
        )
        .is_err());
        assert!(Lucene90CompressingStoredFieldsFormat::new(
            "Test",
            Arc::clone(&compressing::FAST),
            1,
            1,
            10
        )
        .is_ok());
    }

    // -----------------------------------------------------------------------
    // Bulk merge — Lucene90CompressingStoredFieldsWriter#merge
    // -----------------------------------------------------------------------

    /// The format the merge tests use: chunks of four documents, so that a
    /// handful of tiny documents already makes several chunks and a merge has
    /// real chunk boundaries to copy. The production formats hold 1024 or 4096
    /// documents per chunk, which would take that many documents to exercise.
    const MERGE_TEST_FORMAT_NAME: &str = "TestBulkMergeStoredFields";
    const MERGE_TEST_CHUNK_SIZE: usize = 1024;
    const MERGE_TEST_DOCS_PER_CHUNK: usize = 4;

    fn merge_test_format() -> Lucene90CompressingStoredFieldsFormat {
        Lucene90CompressingStoredFieldsFormat::new(
            MERGE_TEST_FORMAT_NAME,
            Arc::clone(&compressing::FAST),
            MERGE_TEST_CHUNK_SIZE,
            MERGE_TEST_DOCS_PER_CHUNK,
            10,
        )
        .unwrap()
    }

    /// A writer of the merge-test format with the given compression
    /// parameters, writing segment `name` into `dir`.
    fn merge_test_writer(
        dir: &Arc<dyn Directory>,
        name: &str,
        compression_mode: Arc<dyn CompressionMode>,
        chunk_size: usize,
    ) -> Lucene90CompressingStoredFieldsWriter {
        Lucene90CompressingStoredFieldsWriter::new(
            dir,
            &make_segment_info(Arc::clone(dir), name, 0),
            "",
            &*DEFAULT_IO_CONTEXT,
            MERGE_TEST_FORMAT_NAME,
            compression_mode,
            chunk_size,
            MERGE_TEST_DOCS_PER_CHUNK,
            10,
        )
        .unwrap()
    }

    /// One merge-test document: every stored field, in stored order.
    type MergeDoc = Vec<(String, StoredValue)>;

    /// The stored fields of merge-test document `n`.
    ///
    /// Every value type the format encodes appears, as do a multi-valued field
    /// and documents that lack the optional field altogether, so comparing two
    /// merged segments document by document compares every kind of stored
    /// field. The documents stay far below [`MERGE_TEST_CHUNK_SIZE`], so a
    /// chunk closes on the document count alone.
    fn merge_doc(n: i32) -> MergeDoc {
        let text = |value: StoredValue| ("text".to_string(), value);
        let mut fields = vec![("id".to_string(), StoredValue::String(format!("doc-{n}")))];
        match n.rem_euclid(6) {
            0 => {}
            1 => fields.push(text(StoredValue::Long(i64::from(n) * 1_000_000_007))),
            2 => fields.push(text(StoredValue::Float(n as f32 / 4.0))),
            3 => fields.push(text(StoredValue::Double(-f64::from(n) / 3.0))),
            4 => fields.push(text(StoredValue::Bytes(vec![
                (n & 0xff) as u8;
                (n % 17) as usize + 1
            ]))),
            _ => {
                fields.push(text(StoredValue::String(format!("first of {n}"))));
                fields.push(text(StoredValue::String(format!("second of {n}"))));
            }
        }
        fields.push(("value".to_string(), StoredValue::Int(n)));
        fields
    }

    /// The merge-test documents numbered by `numbers`, in that order.
    fn merge_docs(numbers: impl IntoIterator<Item = i32>) -> Vec<MergeDoc> {
        numbers.into_iter().map(merge_doc).collect()
    }

    /// Writes one source segment holding merge-test documents
    /// `first..first + count`, and returns its segment info.
    fn write_merge_source(
        dir: &Arc<dyn Directory>,
        name: &str,
        first: i32,
        count: i32,
    ) -> SegmentInfo {
        let field_infos = make_field_infos();
        let segment_info = make_segment_info(Arc::clone(dir), name, count);
        let mut writer = merge_test_format()
            .fields_writer(dir, &segment_info, &*DEFAULT_IO_CONTEXT)
            .unwrap();
        for n in first..first + count {
            writer.start_document().unwrap();
            for (name, value) in merge_doc(n) {
                let info = field_infos.field_info(&name).unwrap();
                match value {
                    StoredValue::Int(v) => writer.write_field_i32(info, v),
                    StoredValue::Long(v) => writer.write_field_i64(info, v),
                    StoredValue::Float(v) => writer.write_field_f32(info, v),
                    StoredValue::Double(v) => writer.write_field_f64(info, v),
                    StoredValue::Bytes(v) => writer.write_field_bytes(info, &v),
                    StoredValue::String(v) => writer.write_field_string(info, &v),
                }
                .unwrap();
            }
            writer.finish_document().unwrap();
        }
        writer.finish(count).unwrap();
        writer.close().unwrap();
        segment_info
    }

    /// Opens one source segment for merging: its merge instance, which is
    /// what `MergeState` holds for every reader (`MergeState.java:135-168`).
    fn open_merge_source(
        dir: &Arc<dyn Directory>,
        segment_info: &SegmentInfo,
    ) -> Box<dyn StoredFieldsReader> {
        merge_test_format()
            .fields_reader(dir, segment_info, &make_field_infos(), &*DEFAULT_IO_CONTEXT)
            .unwrap()
            .get_merge_instance()
            .unwrap()
    }

    /// Opens one source segment as this format's concrete reader, whose
    /// recorded metadata a test may then alter.
    fn concrete_merge_source(
        dir: &Arc<dyn Directory>,
        segment_info: &SegmentInfo,
    ) -> Lucene90CompressingStoredFieldsReader {
        Lucene90CompressingStoredFieldsReader::new(
            dir,
            segment_info,
            "",
            &make_field_infos(),
            &*DEFAULT_IO_CONTEXT,
            MERGE_TEST_FORMAT_NAME,
            Arc::clone(&compressing::FAST),
        )
        .unwrap()
    }

    /// `(numChunks, numDirtyChunks, numDirtyDocs)` of a source segment, as its
    /// own reader reports them.
    fn source_chunk_counters(
        dir: &Arc<dyn Directory>,
        segment_info: &SegmentInfo,
    ) -> (i64, i64, i64) {
        let reader = concrete_merge_source(dir, segment_info);
        (
            reader.num_chunks(),
            reader.num_dirty_chunks(),
            reader.num_dirty_docs(),
        )
    }

    /// A stored-fields reader that hides the concrete type it wraps.
    ///
    /// `get_merge_strategy` recognises this format's own reader through
    /// [`StoredFieldsReader::as_any`], whose default answer is `None`; a reader
    /// that keeps the default therefore takes the route Java takes for a
    /// foreign codec's reader, the visitor
    /// (`Lucene90CompressingStoredFieldsWriter.java:687-691`). That is what
    /// makes the merge routes comparable over the very same documents.
    #[derive(Debug)]
    struct OpaqueStoredFieldsReader(Box<dyn StoredFieldsReader>);

    impl StoredFieldsReader for OpaqueStoredFieldsReader {
        fn document(&self, doc_id: i32, visitor: &mut dyn StoredFieldVisitor) -> Result<()> {
            self.0.document(doc_id, visitor)
        }

        fn check_integrity(&self) -> Result<()> {
            self.0.check_integrity()
        }

        fn clone_reader(&self) -> Result<Box<dyn StoredFieldsReader>> {
            Ok(Box::new(Self(self.0.clone_reader()?)))
        }

        fn close(&mut self) -> Result<()> {
            self.0.close()
        }
    }

    /// Hides `reader`'s concrete type, forcing the visitor route for it.
    fn opaque(reader: Box<dyn StoredFieldsReader>) -> Box<dyn StoredFieldsReader> {
        Box::new(OpaqueStoredFieldsReader(reader))
    }

    /// The live documents of a `max_doc`-document segment whose `deleted`
    /// documents are deleted.
    fn live_docs_without(max_doc: i32, deleted: &[i32]) -> Box<dyn Bits> {
        let mut live = crate::util::FixedBitSet::new(max_doc as usize);
        for doc in 0..max_doc {
            if !deleted.contains(&doc) {
                live.set(doc as usize);
            }
        }
        Box::new(live)
    }

    /// The doc map of a `max_doc`-document segment placed at `doc_base` in the
    /// merged segment, its `deleted` documents dropped and the rest packed.
    fn doc_map_without(max_doc: i32, doc_base: i32, deleted: &[i32]) -> DocMap {
        let mut mapping = Vec::with_capacity(max_doc as usize);
        let mut next = doc_base;
        for doc in 0..max_doc {
            if deleted.contains(&doc) {
                mapping.push(-1);
            } else {
                mapping.push(next);
                next += 1;
            }
        }
        Arc::new(move |doc: i32| mapping[doc as usize])
    }

    /// The doc map that sends each `(from, to, merged)` run of a segment's
    /// documents `from..to` to `merged..`, as an index-sorted merge does when
    /// it interleaves segments.
    fn interleaving_doc_map(runs: &[(i32, i32, i32)]) -> DocMap {
        let runs = runs.to_vec();
        Arc::new(move |doc: i32| {
            runs.iter()
                .find(|&&(from, to, _)| from <= doc && doc < to)
                .map_or(-1, |&(from, _, merged)| merged + doc - from)
        })
    }

    /// Builds the merge state for the given source readers.
    fn stored_fields_merge_state_with(
        readers: Vec<Box<dyn StoredFieldsReader>>,
        doc_maps: Vec<DocMap>,
        max_docs: Vec<i32>,
        live_docs: Vec<Option<Box<dyn Bits>>>,
        needs_index_sort: bool,
    ) -> MergeState {
        let n = readers.len();
        let field_infos = make_field_infos();
        let merged_info = make_segment_info(
            Arc::new(ByteBuffersDirectory::new()),
            "_m",
            max_docs.iter().sum(),
        );
        MergeState::new(
            doc_maps,
            merged_info,
            field_infos.clone(),
            readers.into_iter().map(Some).collect(),
            (0..n).map(|_| None).collect(),
            (0..n).map(|_| None).collect(),
            (0..n).map(|_| None).collect(),
            (0..n).map(|_| field_infos.clone()).collect(),
            live_docs,
            (0..n).map(|_| None).collect(),
            (0..n).map(|_| None).collect(),
            (0..n).map(|_| None).collect(),
            max_docs,
            None,
            needs_index_sort,
            None,
        )
    }

    /// Builds the merge state of a plain, unsorted merge of segments without
    /// deletions, laid end to end.
    fn stored_fields_merge_state(
        readers: Vec<Box<dyn StoredFieldsReader>>,
        max_docs: Vec<i32>,
    ) -> MergeState {
        let mut doc_maps = Vec::with_capacity(max_docs.len());
        let mut doc_base = 0;
        for &max_doc in &max_docs {
            doc_maps.push(crate::index::identity_doc_map(max_doc, doc_base));
            doc_base += max_doc;
        }
        let live_docs = max_docs.iter().map(|_| None).collect();
        stored_fields_merge_state_with(readers, doc_maps, max_docs, live_docs, false)
    }

    /// What one merge produced.
    struct MergeOutcome {
        /// The directory holding the merged segment `_m`.
        dir: Arc<dyn Directory>,
        /// The merged segment's info.
        info: SegmentInfo,
        /// Every file of the merged segment, by name, sorted.
        files: Vec<(String, Vec<u8>)>,
        /// Every stored field of every merged document, in order.
        documents: Vec<MergeDoc>,
        /// `(numChunks, numDirtyChunks, numDirtyDocs)` as the merged segment
        /// records them in its `.fdm`.
        counters: (i64, i64, i64),
    }

    /// Runs one merge into a fresh directory and reports everything about it.
    fn run_stored_fields_merge(merge_state: &MergeState) -> MergeOutcome {
        let total_docs: i32 = merge_state
            .max_docs
            .iter()
            .zip(&merge_state.live_docs)
            .map(|(&max_doc, live)| match live {
                None => max_doc,
                Some(live) => (0..max_doc).filter(|&doc| live.get(doc as usize)).count() as i32,
            })
            .sum();
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let info = make_segment_info(Arc::clone(&dir), "_m", total_docs);
        let stored_fields = merge_test_format();
        {
            let mut writer = stored_fields
                .fields_writer(&dir, &info, &*DEFAULT_IO_CONTEXT)
                .unwrap();
            assert_eq!(
                writer.merge(merge_state).unwrap(),
                total_docs,
                "the merge must write every live document of every source segment"
            );
            writer.close().unwrap();
        }

        let reader = concrete_merge_source(&dir, &info);
        let documents = (0..total_docs)
            .map(|doc_id| {
                let mut visitor = CollectingVisitor::default();
                reader.document(doc_id, &mut visitor).unwrap();
                visitor.fields
            })
            .collect();
        let counters = (
            reader.num_chunks(),
            reader.num_dirty_chunks(),
            reader.num_dirty_docs(),
        );

        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        for name in dir.list_all().unwrap() {
            let mut input = dir.open_input(&name, &*DEFAULT_IO_CONTEXT).unwrap();
            let length = input.length() as usize;
            let mut bytes = vec![0u8; length];
            input.read_bytes(Some(&mut bytes), 0, length).unwrap();
            files.push((name, bytes));
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));

        MergeOutcome {
            dir,
            info,
            files,
            documents,
            counters,
        }
    }

    /// `getMergeStrategy` picks BULK only for this format's own reader, at the
    /// current version, written with the writer's compression mode and chunk
    /// size, whose fields the merged segment numbers exactly as the source did,
    /// which carries no deletions and is not too dirty; DOC for such a reader
    /// that fails any of the last four conditions; and VISITOR otherwise
    /// (`Lucene90CompressingStoredFieldsWriter.java:684-704`, `663-668`).
    #[test]
    fn the_stored_fields_merge_strategy_is_lucenes() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let source = write_merge_source(&dir, "_0", 0, 10);
        let out: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let writer = merge_test_writer(
            &out,
            "_w0",
            Arc::clone(&compressing::FAST),
            MERGE_TEST_CHUNK_SIZE,
        );
        let strategy_for = |writer: &Lucene90CompressingStoredFieldsWriter,
                            reader: Box<dyn StoredFieldsReader>,
                            live_docs: Option<Box<dyn Bits>>| {
            let state = stored_fields_merge_state_with(
                vec![reader],
                vec![crate::index::identity_doc_map(10, 0)],
                vec![10],
                vec![live_docs],
                false,
            );
            writer.get_merge_strategy(&state, &MatchingReaders::new(&state), 0)
        };

        assert_eq!(
            strategy_for(&writer, open_merge_source(&dir, &source), None),
            MergeStrategy::Bulk,
            "a matching, undeleted, clean segment of this very format is bulk merged"
        );

        // DOC: this format's reader, but the chunks cannot be reused as they are.
        assert_eq!(
            strategy_for(
                &writer,
                open_merge_source(&dir, &source),
                Some(live_docs_without(10, &[3]))
            ),
            MergeStrategy::Doc,
            "it's not worth fine-graining this if there are deletions"
        );
        let other_mode = merge_test_writer(
            &out,
            "_w1",
            Arc::clone(&compressing::HIGH_COMPRESSION),
            MERGE_TEST_CHUNK_SIZE,
        );
        assert_eq!(
            strategy_for(&other_mode, open_merge_source(&dir, &source), None),
            MergeStrategy::Doc,
            "chunks compressed another way cannot be copied"
        );
        let other_chunk_size = merge_test_writer(
            &out,
            "_w2",
            Arc::clone(&compressing::FAST),
            MERGE_TEST_CHUNK_SIZE * 2,
        );
        assert_eq!(
            strategy_for(&other_chunk_size, open_merge_source(&dir, &source), None),
            MergeStrategy::Doc,
            "chunks of another size cannot be copied"
        );

        // tooDirty: more dirty documents than one chunk holds AND more than one
        // per cent of the chunks dirty; each boundary on its own is not enough.
        for (dirty_docs, dirty_chunks, chunks, too_dirty) in [
            (MERGE_TEST_DOCS_PER_CHUNK as i64, 100, 100, false),
            (MERGE_TEST_DOCS_PER_CHUNK as i64 + 1, 1, 100, false),
            (MERGE_TEST_DOCS_PER_CHUNK as i64 + 1, 2, 100, true),
        ] {
            let mut reader = concrete_merge_source(&dir, &source);
            reader.num_dirty_docs = dirty_docs;
            reader.num_dirty_chunks = dirty_chunks;
            reader.num_chunks = chunks;
            assert_eq!(writer.too_dirty(&reader), too_dirty);
            assert_eq!(
                strategy_for(&writer, Box::new(reader), None),
                if too_dirty {
                    MergeStrategy::Doc
                } else {
                    MergeStrategy::Bulk
                },
                "dirty docs {dirty_docs}, dirty chunks {dirty_chunks} of {chunks}"
            );
        }

        // VISITOR: the documents have to be decoded field by field.
        assert_eq!(
            strategy_for(&writer, opaque(open_merge_source(&dir, &source)), None),
            MergeStrategy::Visitor,
            "a foreign reader has to be read field by field"
        );
        // The only format version there is today is the current one, so the
        // version check is reached by altering what the reader recorded.
        let mut old_version = concrete_merge_source(&dir, &source);
        old_version.version = DATA_VERSION_CURRENT - 1;
        assert_eq!(
            strategy_for(&writer, Box::new(old_version), None),
            MergeStrategy::Visitor,
            "a segment of another format version is re-encoded"
        );
        let mut renumbered = RealFieldInfo::new("id", 7);
        renumbered.index_options = crate::index::IndexOptions::DOCS;
        let mut state = stored_fields_merge_state(vec![open_merge_source(&dir, &source)], vec![10]);
        state.field_infos = vec![FieldInfos::new(vec![renumbered]).unwrap()];
        let matching = MatchingReaders::new(&state);
        assert!(!matching.matching_readers[0]);
        assert_eq!(
            writer.get_merge_strategy(&state, &matching, 0),
            MergeStrategy::Visitor,
            "a segment whose fields are numbered differently has to be remapped"
        );
    }

    /// A field number the segment's field infos do not know is a
    /// `CorruptIndexException("Unknown field number: N, docID=D")` naming the
    /// file (`Lucene90CompressingStoredFieldsReader.document` of Lucene
    /// 10.6.1).
    #[test]
    fn an_unknown_field_number_is_a_corrupt_index() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let source = write_merge_source(&dir, "_0", 0, 3);
        let mut reader = concrete_merge_source(&dir, &source);
        reader.field_infos = FieldInfos::new(vec![RealFieldInfo::new("other", 9)]).unwrap();
        let mut visitor = crate::document::DocumentStoredFieldVisitor::new();
        let error = reader.document(2, &mut visitor).unwrap_err();
        assert!(
            matches!(error.kind, LuceneErrorKind::CorruptIndex { .. }),
            "{error:?}"
        );
        let text = error.to_string();
        assert!(
            text.contains("Unknown field number: 0, docID=2") && text.contains("_0.fdt"),
            "{text}"
        );
    }

    /// The bulk route is the one `merge` actually takes, and it leaves a mark
    /// in the merged segment's `.fdm` that the other routes cannot leave.
    ///
    /// Copying chunks verbatim preserves the *source* chunk boundaries
    /// (`Lucene90CompressingStoredFieldsWriter.java:558-595`): two segments of
    /// ten and six documents, chunked four at a time, hold three and two
    /// chunks, the last of each a partial one the writer had to force out. A
    /// bulk merge therefore ends with five chunks, two of them dirty.
    /// Re-encoding the same sixteen documents packs them four at a time with
    /// nothing left over: four chunks, none dirty.
    ///
    /// The two merged segments differ on disk for that reason, yet must hold
    /// exactly the same documents.
    #[test]
    fn a_bulk_stored_fields_merge_copies_the_source_chunks_verbatim() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let first = write_merge_source(&dir, "_0", 0, 10);
        let second = write_merge_source(&dir, "_1", 100, 6);
        assert_eq!(
            source_chunk_counters(&dir, &first),
            (3, 1, 2),
            "ten documents chunked four at a time make three chunks, the last forced out"
        );
        assert_eq!(source_chunk_counters(&dir, &second), (2, 1, 2));

        let bulk = run_stored_fields_merge(&stored_fields_merge_state(
            vec![
                open_merge_source(&dir, &first),
                open_merge_source(&dir, &second),
            ],
            vec![10, 6],
        ));
        assert_eq!(
            bulk.counters,
            (5, 2, 4),
            "the bulk merge must carry over both source segments' chunk boundaries"
        );

        let visitor = run_stored_fields_merge(&stored_fields_merge_state(
            vec![
                opaque(open_merge_source(&dir, &first)),
                opaque(open_merge_source(&dir, &second)),
            ],
            vec![10, 6],
        ));
        assert_eq!(
            visitor.counters,
            (4, 0, 0),
            "re-encoding the documents repacks them into full chunks"
        );

        // Same information by two routes.
        let expected = merge_docs((0..10).chain(100..106));
        assert_eq!(bulk.documents, expected);
        assert_eq!(visitor.documents, expected);
    }

    /// Where the writer would have drawn the same chunk boundaries anyway, the
    /// bulk and the visitor route must produce the same index, byte for byte.
    /// This is the property Lucene's own comment says bulk merge broke in the
    /// past: "bulk merge is scary: its caused corruption bugs"
    /// (`Lucene90CompressingStoredFieldsWriter.java:496-498`).
    ///
    /// Two shapes are checked. A single source segment is copied chunk for
    /// chunk, so re-encoding it lands on the same boundaries; and two segments
    /// of exactly two full chunks each leave nothing buffered at the seam, so
    /// the copied and the re-encoded segment agree there too.
    #[test]
    fn bulk_and_visitor_stored_fields_merges_produce_the_same_index() {
        for sources in [vec![(0i32, 10i32)], vec![(0i32, 8i32), (100i32, 8i32)]] {
            let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
            let infos: Vec<SegmentInfo> = sources
                .iter()
                .enumerate()
                .map(|(i, &(first, count))| {
                    write_merge_source(&dir, &format!("_{i}"), first, count)
                })
                .collect();
            let max_docs: Vec<i32> = sources.iter().map(|&(_, count)| count).collect();
            let expected = merge_docs(
                sources
                    .iter()
                    .flat_map(|&(first, count)| first..first + count),
            );

            // The comparison only means something if the first merge really
            // copies chunks, so every source must be eligible for BULK.
            let bulk_state = stored_fields_merge_state(
                infos
                    .iter()
                    .map(|info| open_merge_source(&dir, info))
                    .collect(),
                max_docs.clone(),
            );
            let out: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
            let writer = merge_test_writer(
                &out,
                "_w",
                Arc::clone(&compressing::FAST),
                MERGE_TEST_CHUNK_SIZE,
            );
            let matching = MatchingReaders::new(&bulk_state);
            for i in 0..infos.len() {
                assert_eq!(
                    writer.get_merge_strategy(&bulk_state, &matching, i),
                    MergeStrategy::Bulk,
                    "sources {sources:?}: source {i} must be bulk merged"
                );
            }

            let bulk = run_stored_fields_merge(&bulk_state);
            let visitor = run_stored_fields_merge(&stored_fields_merge_state(
                infos
                    .iter()
                    .map(|info| opaque(open_merge_source(&dir, info)))
                    .collect(),
                max_docs.clone(),
            ));

            assert_eq!(bulk.documents, expected, "sources {sources:?}");
            assert_eq!(visitor.documents, expected, "sources {sources:?}");
            assert_eq!(
                bulk.counters, visitor.counters,
                "sources {sources:?}: both routes must draw the same chunk boundaries here"
            );
            assert_eq!(
                bulk.files.iter().map(|(name, _)| name).collect::<Vec<_>>(),
                visitor
                    .files
                    .iter()
                    .map(|(name, _)| name)
                    .collect::<Vec<_>>(),
                "sources {sources:?}: both routes must write the same files"
            );
            for ((name, bulk_bytes), (_, visitor_bytes)) in
                bulk.files.iter().zip(visitor.files.iter())
            {
                assert_eq!(
                    bulk_bytes, visitor_bytes,
                    "sources {sources:?}: {name} differs between the bulk and the visitor merge"
                );
            }
        }
    }

    /// `merge` chooses a strategy per source segment and mixes them in one
    /// merge (`Lucene90CompressingStoredFieldsWriter.java:611-653`).
    ///
    /// Four segments: a clean one (BULK), one with a deleted document (DOC),
    /// one behind a foreign reader (VISITOR), and another clean one (BULK).
    /// The first copy keeps its three chunks `[4][4][2]`; the five live
    /// documents of the second and the six of the third are re-chunked as
    /// `[4][4]` with three left over, which the last copy forces out as a dirty
    /// chunk before carrying over its own `[4][2]`
    /// (`Lucene90CompressingStoredFieldsWriter.java:553-555`): eight chunks,
    /// three of them dirty, holding 2 + 3 + 2 documents.
    #[test]
    fn a_stored_fields_merge_picks_a_strategy_per_segment() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let a = write_merge_source(&dir, "_0", 0, 10);
        let b = write_merge_source(&dir, "_1", 100, 6);
        let c = write_merge_source(&dir, "_2", 200, 6);
        let d = write_merge_source(&dir, "_3", 300, 6);
        let state = || {
            stored_fields_merge_state_with(
                vec![
                    open_merge_source(&dir, &a),
                    open_merge_source(&dir, &b),
                    opaque(open_merge_source(&dir, &c)),
                    open_merge_source(&dir, &d),
                ],
                vec![
                    crate::index::identity_doc_map(10, 0),
                    doc_map_without(6, 10, &[2]),
                    crate::index::identity_doc_map(6, 15),
                    crate::index::identity_doc_map(6, 21),
                ],
                vec![10, 6, 6, 6],
                vec![None, Some(live_docs_without(6, &[2])), None, None],
                false,
            )
        };

        let out: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let writer = merge_test_writer(
            &out,
            "_w",
            Arc::clone(&compressing::FAST),
            MERGE_TEST_CHUNK_SIZE,
        );
        let probe = state();
        let matching = MatchingReaders::new(&probe);
        assert_eq!(
            (0..4)
                .map(|i| writer.get_merge_strategy(&probe, &matching, i))
                .collect::<Vec<_>>(),
            vec![
                MergeStrategy::Bulk,
                MergeStrategy::Doc,
                MergeStrategy::Visitor,
                MergeStrategy::Bulk
            ]
        );

        let merged = run_stored_fields_merge(&state());
        assert_eq!(merged.counters, (8, 3, 7));
        assert_eq!(
            merged.documents,
            merge_docs(
                (0..10)
                    .chain([100, 101, 103, 104, 105])
                    .chain(200..206)
                    .chain(300..306)
            )
        );
    }

    /// A segment that is too dirty is recompressed instead of copied, so that
    /// a run of tiny flushes cannot degrade the compression ratio for ever
    /// (`Lucene90CompressingStoredFieldsWriter.java:658-671`).
    ///
    /// Bulk-merging three segments of two documents each carries over three
    /// dirty chunks: six dirty documents, more than one chunk holds, in every
    /// one of the chunks. Merging that segment again must take the DOC route,
    /// which repacks the six documents as `[4][2]`.
    #[test]
    fn a_too_dirty_stored_fields_segment_is_recompressed() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let sources: Vec<SegmentInfo> = (0..3)
            .map(|i| write_merge_source(&dir, &format!("_{i}"), 10 * i, 2))
            .collect();
        let expected = merge_docs([0, 1, 10, 11, 20, 21]);

        let dirty = run_stored_fields_merge(&stored_fields_merge_state(
            sources
                .iter()
                .map(|info| open_merge_source(&dir, info))
                .collect(),
            vec![2, 2, 2],
        ));
        assert_eq!(dirty.counters, (3, 3, 6), "each tiny chunk is carried over");
        assert_eq!(dirty.documents, expected);
        let out: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let writer = merge_test_writer(
            &out,
            "_w",
            Arc::clone(&compressing::FAST),
            MERGE_TEST_CHUNK_SIZE,
        );
        assert!(writer.too_dirty(&concrete_merge_source(&dirty.dir, &dirty.info)));

        let recompressed = run_stored_fields_merge(&stored_fields_merge_state(
            vec![open_merge_source(&dirty.dir, &dirty.info)],
            vec![6],
        ));
        assert_eq!(
            recompressed.counters,
            (2, 1, 2),
            "a too dirty segment must be repacked, not copied"
        );
        assert_eq!(recompressed.documents, expected);
    }

    /// An index-sorted merge interleaves the source segments, so the bulk
    /// route copies each segment in several runs, and a run may start inside
    /// the chunk the previous run of the same segment ended in. Those documents
    /// are copied one by one until the next chunk boundary, then whole chunks
    /// are copied, then the leftovers one by one
    /// (`Lucene90CompressingStoredFieldsWriter.java:541-602`); that relies on
    /// the reader remembering the chunk it last decoded.
    ///
    /// Segments A and B of ten documents each, chunked `[4][4][2]`, are merged
    /// as A0-2, B0-2, A3-8, B3-9, A9. The chunks the bulk route writes are
    /// `[A0 A1 A2 B0]`, `[B1 B2 A3]` (forced), `[A4-A7]` (copied), `[A8 B3]`
    /// (forced), `[B4-B7]` and `[B8 B9]` (both copied, the latter dirty) and
    /// `[A9]` (forced at the end): seven chunks, four dirty, eight dirty
    /// documents. Re-encoding packs the twenty documents into five full
    /// chunks.
    #[test]
    fn an_index_sorted_stored_fields_merge_copies_interleaved_runs() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let a = write_merge_source(&dir, "_0", 0, 10);
        let b = write_merge_source(&dir, "_1", 100, 10);
        let state = |wrap: fn(Box<dyn StoredFieldsReader>) -> Box<dyn StoredFieldsReader>| {
            stored_fields_merge_state_with(
                vec![
                    wrap(open_merge_source(&dir, &a)),
                    wrap(open_merge_source(&dir, &b)),
                ],
                vec![
                    interleaving_doc_map(&[(0, 3, 0), (3, 9, 6), (9, 10, 19)]),
                    interleaving_doc_map(&[(0, 3, 3), (3, 10, 12)]),
                ],
                vec![10, 10],
                vec![None, None],
                true,
            )
        };
        let expected = merge_docs(
            (0..3)
                .chain(100..103)
                .chain(3..9)
                .chain(103..110)
                .chain(9..10),
        );

        let bulk = run_stored_fields_merge(&state(|reader| reader));
        assert_eq!(bulk.documents, expected);
        assert_eq!(
            bulk.counters,
            (7, 4, 8),
            "the whole chunks between the runs' ends must be copied verbatim"
        );

        let visitor = run_stored_fields_merge(&state(opaque));
        assert_eq!(visitor.documents, expected);
        assert_eq!(visitor.counters, (5, 0, 0));
    }

    /// Visits every field of a document and keeps nothing.
    struct SkipAllVisitor;

    impl StoredFieldVisitor for SkipAllVisitor {
        fn needs_field(&mut self, _info: &FieldInfo) -> Result<StoredFieldVisitorStatus> {
            Ok(StoredFieldVisitorStatus::Yes)
        }
    }

    /// `getNumDocs` is the segment's `maxDoc` — the constructor's
    /// `numDocs = si.maxDoc()` — and a merge instance, which Java builds with
    /// the copy constructor's `this.numDocs = reader.numDocs`, reports the same
    /// (`Lucene90CompressingStoredFieldsReader.java:129,154,823-825`). The
    /// counts straddle the test format's chunk of four documents.
    #[test]
    fn get_num_docs_is_the_segment_max_doc() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let per_chunk = MERGE_TEST_DOCS_PER_CHUNK as i32;
        for (name, count) in [("_n1", 1), ("_n4", per_chunk), ("_n5", per_chunk + 1)] {
            let source = write_merge_source(&dir, name, 0, count);
            let search = concrete_merge_source(&dir, &source);
            assert_eq!(search.get_num_docs(), count, "{name}");
            let merge_box = search.get_merge_instance().unwrap();
            let merge = merge_box
                .as_any()
                .and_then(|any| any.downcast_ref::<Lucene90CompressingStoredFieldsReader>())
                .expect("the merge instance is this format's reader");
            assert_eq!(merge.get_num_docs(), count, "{name} merge instance");
        }
    }

    /// `isLoaded` only answers a merge instance of a reader on the current
    /// format version, and then answers for exactly the block that instance
    /// last decoded.
    ///
    /// Java throws `IllegalStateException` with two distinct messages for the
    /// two guards (`Lucene90CompressingStoredFieldsReader.java:683-692`).
    #[test]
    fn is_loaded_answers_only_a_merge_instance_on_the_current_version() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let source = write_merge_source(&dir, "_a", 0, 10);

        let search = concrete_merge_source(&dir, &source);
        let merge_box = search.get_merge_instance().unwrap();
        let merge = merge_box
            .as_any()
            .and_then(|any| any.downcast_ref::<Lucene90CompressingStoredFieldsReader>())
            .expect("the merge instance is this format's reader");
        assert!(
            !merge.is_loaded(0).unwrap(),
            "nothing is decoded before the first read"
        );
        merge.document(1, &mut SkipAllVisitor).unwrap();
        for doc in 0..MERGE_TEST_DOCS_PER_CHUNK as i32 {
            assert!(merge.is_loaded(doc).unwrap(), "doc {doc} is in block 0");
        }
        assert!(
            !merge.is_loaded(MERGE_TEST_DOCS_PER_CHUNK as i32).unwrap(),
            "the next block has not been decoded"
        );

        match search.is_loaded(0) {
            Err(ref __lerr) if let LuceneErrorKind::IllegalState { message, .. } = &__lerr.kind => {
                assert_eq!(
                    message,
                    "isLoaded should only ever get called on a merge instance"
                )
            }
            other => panic!("a search instance must refuse, got {other:?}"),
        }

        let mut old_version = concrete_merge_source(&dir, &source);
        old_version.merging = true;
        old_version.version = DATA_VERSION_CURRENT - 1;
        match old_version.is_loaded(0) {
            Err(ref __lerr) if let LuceneErrorKind::IllegalState { message, .. } = &__lerr.kind => {
                assert_eq!(
                message,
                "isLoaded should only ever get called when the reader is on the current version"
            )
            }
            other => panic!("a reader on another version must refuse, got {other:?}"),
        }
    }

    /// An input that records every `prefetch` request and otherwise reads
    /// through to the input it wraps.
    struct PrefetchRecordingInput {
        inner: Box<dyn IndexInput>,
        requests: Arc<Mutex<Vec<(i64, i64)>>>,
    }

    impl fmt::Debug for PrefetchRecordingInput {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("PrefetchRecordingInput")
                .finish_non_exhaustive()
        }
    }

    impl DataInput for PrefetchRecordingInput {
        /// `IndexInput.toString()` returns the resource description.
        fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
            std::borrow::Cow::Borrowed(crate::store::IndexInput::resource_description(self))
        }

        fn read_byte(&mut self) -> Result<u8> {
            self.inner.read_byte()
        }

        fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
            self.inner.read_bytes(b, offset, len)
        }

        fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
            self.inner.skip_bytes(num_bytes)
        }
    }

    impl IndexInput for PrefetchRecordingInput {
        fn close(&mut self) -> Result<()> {
            self.inner.close()
        }

        fn file_pointer(&self) -> Result<i64> {
            self.inner.file_pointer()
        }

        fn length(&self) -> i64 {
            self.inner.length()
        }

        fn seek(&mut self, pos: i64) -> Result<()> {
            self.inner.seek(pos)
        }

        fn slice(
            &self,
            slice_description: &str,
            offset: i64,
            length: i64,
        ) -> Result<Box<dyn IndexInput>> {
            self.inner.slice(slice_description, offset, length)
        }

        fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
            self.inner.clone_input()
        }

        fn resource_description(&self) -> &str {
            self.inner.resource_description()
        }

        fn prefetch(&self, offset: i64, length: i64) -> Result<()> {
            self.requests.lock().unwrap().push((offset, length));
            self.inner.prefetch(offset, length)
        }
    }

    /// A `.fdm` whose fields index declares no chunks for a non-empty segment
    /// opens, `prefetch` answers from the cache, and reading the document
    /// throws `ArrayIndexOutOfBoundsException`, as Lucene 10.6.1 does.
    ///
    /// `getBlockID` answers `-1` (`FieldsIndexReader.java:119-127`), which the
    /// `-1`-filled prefetch cache already holds
    /// (`Lucene90CompressingStoredFieldsReader.java:134, 657-671`), and
    /// `document(0)` throws `ArrayIndexOutOfBoundsException` from
    /// `getBlockStartPointer(-1)` (`FieldsIndexReader.java:130-132`; measured
    /// with `StoredProbe` on the same patched index: "open ok", "prefetch ok",
    /// "document threw").
    #[test]
    fn a_fields_index_without_chunks_throws_as_lucene_does() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let source = write_merge_source(&dir, "_h", 0, 3);
        // Positive control: the intact index serves the same calls.
        {
            let reader = concrete_merge_source(&dir, &source);
            assert_eq!(reader.index_reader().get_block_id(0).unwrap(), 0);
            reader.prefetch(0).unwrap();
            reader.serialized_document(0).unwrap();
        }

        super::declare_no_fields_index_chunks(dir.as_ref(), "_h.fdm", 1);
        let reader = concrete_merge_source(&dir, &source);
        let index = reader.index_reader();
        assert_eq!(index.get_block_id(0).unwrap(), -1);
        let is_aioobe = |result: &Result<i64>| {
            matches!(result, Err(ref __lerr) if matches!(&__lerr.kind, LuceneErrorKind::Unchecked {
                class: "java.lang.ArrayIndexOutOfBoundsException",
                ..
            }))
        };
        let start = index.get_block_start_pointer(-1);
        assert!(is_aioobe(&start), "{start:?}");
        let length = index.get_block_length(-1);
        assert!(is_aioobe(&length), "{length:?}");
        reader.prefetch(0).unwrap();
        let document = reader.serialized_document(0).map(|_| 0i64);
        assert!(is_aioobe(&document), "{document:?}");
    }

    /// rmp #295: `FieldsIndexReader` builds its two `DirectMonotonicReader`s,
    /// `docs` and `startPointers`, once in its constructor and once in its
    /// copy constructor (`FieldsIndexReader.java:89-90, 110-111`), and every
    /// lookup reads through them; `getBlockID` answers a document outside the
    /// segment with `Objects.checkIndex(docID, maxDoc)`'s message
    /// (`FieldsIndexReader.java:121`) and finds a chunk with
    /// `docs.binarySearch(0, numChunks, docID)` (`:122`). Eleven documents,
    /// four per chunk: chunks start at 0, 4 and 8.
    #[test]
    fn fields_index_builds_its_readers_once_and_checks_the_doc_as_java() {
        use crate::util::packed::monotonic_reader_constructions;
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let source = write_merge_source(&dir, "_l", 0, 11);

        let before_open = monotonic_reader_constructions();
        let reader = concrete_merge_source(&dir, &source);
        assert_eq!(
            monotonic_reader_constructions() - before_open,
            2,
            "the constructor builds `docs` and `startPointers`"
        );
        let index = reader.index_reader();

        let before = monotonic_reader_constructions();
        let blocks: Vec<i64> = (0..11)
            .map(|doc| index.get_block_id(doc).unwrap())
            .collect();
        assert_eq!(blocks, vec![0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2]);
        assert!(
            index.get_block_start_pointer(1).unwrap() > index.get_block_start_pointer(0).unwrap()
        );
        for block in 0..3 {
            index.get_block_length(block).unwrap();
            index.get_start_pointer(block as i32 * 4).unwrap();
        }
        assert_eq!(
            monotonic_reader_constructions() - before,
            0,
            "no lookup builds a reader"
        );

        let before_clone = monotonic_reader_constructions();
        let clone = index.clone_index().unwrap();
        assert_eq!(
            monotonic_reader_constructions() - before_clone,
            2,
            "the copy constructor builds its own `docs` and `startPointers`"
        );
        let cloned_blocks: Vec<i64> = (0..11)
            .map(|doc| clone.get_block_id(doc).unwrap())
            .collect();
        assert_eq!(cloned_blocks, blocks);

        for doc in [11, -1] {
            match index.get_block_id(doc) {
                Err(ref __lerr)
                    if let LuceneErrorKind::Unchecked {
                        class: "java.lang.IndexOutOfBoundsException",
                        message: Some(message),
                        ..
                    } = &__lerr.kind =>
                {
                    assert_eq!(*message, format!("Index {doc} out of bounds for length 11"));
                }
                other => panic!("expected Java's IndexOutOfBoundsException, got {other:?}"),
            }
        }
    }

    /// `prefetch` asks the `.fdt` input for the whole block that holds the
    /// document — from `getBlockStartPointer` for `getBlockLength` bytes — and
    /// asks only once while that block is among the last sixteen prefetched.
    ///
    /// Equivalent to `Lucene90CompressingStoredFieldsReader.prefetch(int)`
    /// (`Lucene90CompressingStoredFieldsReader.java:657-671`) over
    /// `FieldsIndexReader.getBlockLength(long)`
    /// (`FieldsIndexReader.java:135-143`), whose last block ends at the
    /// reader's `maxPointer`. Eighteen blocks overflow the sixteen-slot cache,
    /// so the round-robin overwrite is pinned too.
    #[test]
    fn prefetch_asks_for_the_whole_block_once_while_it_is_cached() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let per_block = MERGE_TEST_DOCS_PER_CHUNK as i32;
        // Seventeen full blocks and a last partial one.
        let source = write_merge_source(&dir, "_p", 0, 17 * per_block + 1);
        let reader = concrete_merge_source(&dir, &source);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let inner = reader.fields_stream.lock().unwrap().clone_input().unwrap();
        *reader.fields_stream.lock().unwrap() = Box::new(PrefetchRecordingInput {
            inner,
            requests: Arc::clone(&requests),
        });

        let index = reader.index_reader();
        let block = |b: i64| {
            let start = index.get_block_start_pointer(b).unwrap();
            let end = if b == 17 {
                reader.max_pointer()
            } else {
                index.get_block_start_pointer(b + 1).unwrap()
            };
            assert_eq!(index.get_block_length(b).unwrap(), end - start);
            (start, end - start)
        };

        reader.prefetch(0).unwrap();
        reader.prefetch(per_block - 1).unwrap(); // same block: cached
        reader.prefetch(17 * per_block).unwrap(); // the last, partial block
        for b in 1..=16 {
            reader.prefetch(b * per_block + 1).unwrap();
        }
        // Eighteen distinct blocks went through sixteen slots, filled in
        // order: blocks 15 and 16 overwrote blocks 0 and 17 in slots 0 and 1.
        // Block 0 is therefore asked for again, and takes slot 2 from block 1;
        // block 2, in slot 3, is still cached; block 1 is asked for again.
        reader.prefetch(2).unwrap();
        reader.prefetch(2 * per_block + 1).unwrap();
        reader.prefetch(per_block + 2).unwrap();

        let mut expected = vec![block(0), block(17)];
        expected.extend((1..=16).map(block));
        expected.push(block(0));
        expected.push(block(1));
        assert_eq!(*requests.lock().unwrap(), expected);
    }

    /// A forced flush is the statement that the chunk is *not* full, so Java
    /// asserts `triggerFlush() != force`
    /// (`Lucene90CompressingStoredFieldsWriter.java:238`): forcing a chunk that
    /// has already reached its size limit is a bug in the caller.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "self.trigger_flush() != force")]
    fn forcing_the_flush_of_a_full_chunk_trips_the_assertion() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let mut writer = merge_test_writer(
            &dir,
            "_f",
            Arc::clone(&compressing::FAST),
            MERGE_TEST_CHUNK_SIZE,
        );
        let field_infos = make_field_infos();
        let info = field_infos.field_info("text").unwrap();
        writer.start_document().unwrap();
        writer
            .write_field_bytes(info, &vec![7u8; MERGE_TEST_CHUNK_SIZE])
            .unwrap();
        assert!(writer.trigger_flush(), "the chunk is full");
        let _ = writer.flush(true);
    }

    /// The other half of the same assertion: an unforced flush of a chunk that
    /// is not full.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "self.trigger_flush() != force")]
    fn an_unforced_flush_of_a_partial_chunk_trips_the_assertion() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let mut writer = merge_test_writer(
            &dir,
            "_g",
            Arc::clone(&compressing::FAST),
            MERGE_TEST_CHUNK_SIZE,
        );
        let field_infos = make_field_infos();
        writer.start_document().unwrap();
        writer
            .write_field_i32(field_infos.field_info("value").unwrap(), 1)
            .unwrap();
        writer.finish_document().unwrap();
        assert!(!writer.trigger_flush(), "one small document fills nothing");
        let _ = writer.flush(false);
    }
}

impl fmt::Display for Lucene90CompressingStoredFieldsFormat {
    /// Port of `Lucene90CompressingStoredFieldsFormat.toString()`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Lucene90CompressingStoredFieldsFormat(compressionMode={}, chunkSize={}, maxDocsPerChunk={}, blockShift={})",
            self.compression_mode.to_string(), self.chunk_size, self.max_docs_per_chunk, self.block_shift
        )
    }
}

impl fmt::Display for Lucene90CompressingStoredFieldsReader {
    /// Port of `Lucene90CompressingStoredFieldsReader.toString()`, which uses
    /// `chunksize` in lower case and no space after the comma, unlike the
    /// format's own string.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Lucene90CompressingStoredFieldsReader(mode={},chunksize={})",
            self.compression_mode.to_string(),
            self.chunk_size
        )
    }
}

/// The `IOUtils` close family at the stored-fields reader's call site (#308).
#[cfg(test)]
mod close_family_tests {
    use super::Lucene90StoredFieldsFormat;
    use crate::codecs::stored_fields::StoredFieldsFormat;
    use crate::codecs::tests::{rewrite_file, test_segment_info, tracking_directory};
    use crate::index::FieldInfos;

    /// A constructor that fails runs `IOUtils.closeWhileHandlingException(this,
    /// metaIn)` (`Lucene90CompressingStoredFieldsReader.java:255-259`),
    /// closing `.fdt` and `.fdm`.
    #[test]
    fn a_failed_reader_constructor_closes_what_it_opened() {
        let (dir, _tracking, log) = tracking_directory();
        let info = test_segment_info("_0", 0);
        let fis = FieldInfos::default();
        let format = Lucene90StoredFieldsFormat::new();
        let ctx = &*crate::store::DEFAULT_IO_CONTEXT;
        let mut writer = format.fields_writer(&dir, &info, ctx).unwrap();
        writer.finish(0).unwrap();
        writer.close().unwrap();
        let before = log.closed().len();
        log.fail_open("_0.fdx");
        format.fields_reader(&dir, &info, &fis, ctx).unwrap_err();
        assert_eq!(log.closed()[before..], ["_0.fdt", "_0.fdm"]);
    }

    /// rmp #295/#308: closing the reader runs `IOUtils.close(indexReader,
    /// fieldsStream, merge)` (`Lucene90CompressingStoredFieldsReader.java:286`), and the fields
    /// index's `close()` is `indexInput.close()` (`FieldsIndexReader.java:114-117`).
    /// Oracle `scratchpad/fixF/oracle/CloseOracle.java`: `[_0.fdx, _0.fdt]`.
    #[test]
    fn closing_the_reader_closes_the_index_then_the_data_file() {
        let (dir, _tracking, log) = tracking_directory();
        let info = test_segment_info("_0", 0);
        let fis = FieldInfos::default();
        let format = Lucene90StoredFieldsFormat::new();
        let ctx = &*crate::store::DEFAULT_IO_CONTEXT;
        let mut writer = format.fields_writer(&dir, &info, ctx).unwrap();
        writer.finish(0).unwrap();
        writer.close().unwrap();
        let mut reader = format.fields_reader(&dir, &info, &fis, ctx).unwrap();
        let before = log.closed().len();
        reader.close().unwrap();
        assert_eq!(log.closed()[before..], ["_0.fdx", "_0.fdt"]);
    }

    /// A corrupt `.fdx` header: `FieldsIndexReader`'s own `finally` closes the
    /// index input (`FieldsIndexReader.java:73-83`), then the reader's
    /// constructor closes the data and metadata files
    /// (`Lucene90CompressingStoredFieldsReader.java:255-259`). Oracle
    /// `scratchpad/fixF/oracle/CloseOracle.java`: `CorruptIndexException`,
    /// `[_0.fdx, _0.fdt, _0.fdm]`.
    #[test]
    fn a_corrupt_index_header_closes_the_index_then_what_the_reader_opened() {
        let (dir, tracking, log) = tracking_directory();
        let info = test_segment_info("_0", 0);
        let fis = FieldInfos::default();
        let format = Lucene90StoredFieldsFormat::new();
        let ctx = &*crate::store::DEFAULT_IO_CONTEXT;
        let mut writer = format.fields_writer(&dir, &info, ctx).unwrap();
        writer.finish(0).unwrap();
        writer.close().unwrap();
        // The first byte of the codec name, after the four-byte magic and the
        // name's length.
        rewrite_file(&tracking, "_0.fdx", |bytes| bytes[5] ^= 1);
        let before = log.closed().len();
        let error = format.fields_reader(&dir, &info, &fis, ctx).unwrap_err();
        assert!(
            matches!(
                &error.kind,
                crate::error::LuceneErrorKind::CorruptIndex { .. }
            ),
            "{error:?}"
        );
        assert_eq!(log.closed()[before..], ["_0.fdx", "_0.fdt", "_0.fdm"]);
    }
}
