//! Packed-integer encodings ported from `org.apache.lucene.util.packed`.
//!
//! Provides direct, monotonic and block-packed read/write utilities that match
//! the byte-level encodings used by Apache Lucene Core 10.5.0.

#![deny(unsafe_code)]
#![allow(missing_docs)]

use std::{
    cell::Cell,
    cmp,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use crate::error::{LuceneError, LuceneErrorKind, Result};
use crate::store::{
    ByteBuffersDataInput, ByteBuffersIndexInput, DataInput, DataOutput, IndexOutput, MemorySegment,
    RandomAccessInput,
};
use crate::util::{BitUtil, LongValues};

pub mod block_packed;
pub mod bulk_operation;
pub mod direct_packed_reader;
pub mod growable_writer;
pub mod packed64;
pub mod packed_data_io;
pub mod packed_long_values;
pub mod packed_writer;
pub mod paged_mutable;
pub mod reader;

pub use block_packed::{
    AbstractBlockPackedWriter, AbstractBlockPackedWriterOps, MonotonicBlockPackedReader,
    MonotonicBlockPackedWriter,
};
pub use bulk_operation::{
    bulk_operation_of, BulkOperation, BulkOperationPacked, BulkOperationPacked1,
    BulkOperationPacked10, BulkOperationPacked11, BulkOperationPacked12, BulkOperationPacked13,
    BulkOperationPacked14, BulkOperationPacked15, BulkOperationPacked16, BulkOperationPacked17,
    BulkOperationPacked18, BulkOperationPacked19, BulkOperationPacked2, BulkOperationPacked20,
    BulkOperationPacked21, BulkOperationPacked22, BulkOperationPacked23, BulkOperationPacked24,
    BulkOperationPacked3, BulkOperationPacked4, BulkOperationPacked5, BulkOperationPacked6,
    BulkOperationPacked7, BulkOperationPacked8, BulkOperationPacked9,
    BulkOperationPackedSingleBlock, PackedIntsBlockCounts, PackedIntsDecoder, PackedIntsEncoder,
    SharedBulkOperation,
};
pub use direct_packed_reader::{DirectPacked64SingleBlockReader, DirectPackedReader};
pub use growable_writer::GrowableWriter;
pub use packed64::{Packed64, Packed64SingleBlock};
pub use packed_data_io::{PackedDataInput, PackedDataOutput};
pub use packed_long_values::{
    DeltaPackedLongValues, DeltaPackedLongValuesBuilder, MonotonicLongValues,
    MonotonicLongValuesBuilder, OwnedPackedLongValuesIterator, PackedLongValues,
    PackedLongValuesAccess, PackedLongValuesBuilder, PackedLongValuesBuilderOps,
    PackedLongValuesBuilderState, PackedLongValuesIterator,
};
pub use packed_writer::{PackedReaderIterator, PackedWriter};
pub use paged_mutable::{
    AbstractPagedMutable, AbstractPagedMutableOps, PagedGrowableWriter, PagedMutable,
};
pub use reader::{
    NullReader, PackedIntsMutable, PackedIntsReader, PackedIntsReaderIterator, PackedIntsWriter,
};

// -----------------------------------------------------------------------------
// PackedInts helpers
// -----------------------------------------------------------------------------

/// Port of `org.apache.lucene.util.packed.PackedInts`.
pub struct PackedInts;

impl PackedInts {
    pub const DEFAULT_BUFFER_SIZE: usize = 1024;
    pub const VERSION_START: i32 = 2;
    pub const VERSION_MONOTONIC_WITHOUT_ZIGZAG: i32 = 2;
    pub const VERSION_CURRENT: i32 = 2;

    /// At most 700% memory overhead: always select a direct implementation.
    ///
    /// Equivalent to `PackedInts.FASTEST`.
    pub const FASTEST: f32 = 7f32;
    /// At most 50% memory overhead: always select a reasonably fast
    /// implementation.
    ///
    /// Equivalent to `PackedInts.FAST`.
    pub const FAST: f32 = 0.5f32;
    /// At most 25% memory overhead.
    ///
    /// Equivalent to `PackedInts.DEFAULT`.
    pub const DEFAULT: f32 = 0.25f32;
    /// No memory overhead at all, at the cost of speed.
    ///
    /// Equivalent to `PackedInts.COMPACT`.
    pub const COMPACT: f32 = 0f32;
    /// The codec name a packed-integer stream carries in its header.
    ///
    /// Equivalent to `PackedInts.CODEC_NAME`.
    pub const CODEC_NAME: &'static str = "PackedInts";

    /// Returns the format and width that restore the fastest reader whose
    /// overhead stays under `acceptable_overhead_ratio`.
    ///
    /// Equivalent to `PackedInts.fastestFormatAndBits(int, int, float)`. A
    /// `value_count` of `-1` means the count is not known in advance.
    ///
    /// The ratio matters for random-access readers; a stream that will only be
    /// read sequentially should ask for [`PackedInts::COMPACT`].
    pub fn fastest_format_and_bits(
        value_count: i32,
        bits_per_value: i32,
        acceptable_overhead_ratio: f32,
    ) -> FormatAndBits {
        // Lucene rewrites a `valueCount` of -1 to `Integer.MAX_VALUE` here and
        // then never reads it again; the count plays no part in the choice.
        let _ = value_count;

        let acceptable_overhead_ratio = acceptable_overhead_ratio.max(Self::COMPACT);
        let acceptable_overhead_ratio = acceptable_overhead_ratio.min(Self::FASTEST);
        // in bits
        let acceptable_overhead_per_value = acceptable_overhead_ratio * bits_per_value as f32;

        let max_bits_per_value = bits_per_value + acceptable_overhead_per_value as i32;

        // rounded number of bits per value are usually the fastest
        let actual_bits_per_value = if bits_per_value <= 8 && max_bits_per_value >= 8 {
            8
        } else if bits_per_value <= 16 && max_bits_per_value >= 16 {
            16
        } else if bits_per_value <= 32 && max_bits_per_value >= 32 {
            32
        } else if bits_per_value <= 64 && max_bits_per_value >= 64 {
            64
        } else {
            bits_per_value
        };

        FormatAndBits {
            format: Format::Packed,
            bits_per_value: actual_bits_per_value,
        }
    }

    /// Equivalent to `PackedInts.checkVersion(int)`
    /// (`PackedInts.java:57-65`), which throws `IllegalArgumentException`.
    pub fn check_version(version: i32) -> Result<()> {
        if version < Self::VERSION_START {
            return Err(LuceneError::illegal_argument(format!(
                "Version is too old, should be at least {} (got {version})",
                Self::VERSION_START
            )));
        } else if version > Self::VERSION_CURRENT {
            return Err(LuceneError::illegal_argument(format!(
                "Version is too new, should be at most {} (got {version})",
                Self::VERSION_CURRENT
            )));
        }
        Ok(())
    }

    pub fn bits_required(max_value: i64) -> Result<i32> {
        if max_value < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "maxValue must be non-negative (got: {max_value})"
            )));
        }
        Ok(Self::unsigned_bits_required(max_value))
    }

    pub fn bits_required_i32(max_value: i32) -> Result<i32> {
        if max_value < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "maxValue must be non-negative (got: {max_value})"
            )));
        }
        Ok(Self::unsigned_bits_required_i32(max_value))
    }

    pub fn unsigned_bits_required(bits: i64) -> i32 {
        cmp::max(1, 64 - (bits as u64).leading_zeros() as i32)
    }

    pub fn unsigned_bits_required_i32(bits: i32) -> i32 {
        cmp::max(1, 32 - (bits as u32).leading_zeros() as i32)
    }

    pub fn max_value(bits_per_value: i32) -> i64 {
        if bits_per_value == 64 {
            i64::MAX
        } else {
            ((1u64 << bits_per_value) - 1) as i64
        }
    }

    pub fn check_block_size(
        block_size: usize,
        min_block_size: usize,
        max_block_size: usize,
    ) -> Result<i32> {
        if block_size < min_block_size || block_size > max_block_size {
            return Err(LuceneError::illegal_argument(format!(
                "blockSize must be >= {min_block_size} and <= {max_block_size}, got {block_size}"
            )));
        }
        if (block_size & (block_size - 1)) != 0 {
            return Err(LuceneError::illegal_argument(format!(
                "blockSize must be a power of two, got {block_size}"
            )));
        }
        Ok(block_size.trailing_zeros() as i32)
    }

    pub fn num_blocks(size: i64, block_size: usize) -> Result<usize> {
        // `size / blockSize` with a zero block size: Java's
        // `ArithmeticException`.
        if block_size == 0 {
            return Err(LuceneError::from(LuceneErrorKind::Arithmetic(
                "/ by zero".to_string(),
            )));
        }
        // `PackedInts.numBlocks(long, int)` (`PackedInts.java:903-909`): the
        // block count is truncated to an `int`, and the product check catches
        // a size that does not fit.
        let block_size = block_size as i64;
        let num_blocks =
            ((size / block_size) as i32).wrapping_add(if size % block_size == 0 { 0 } else { 1 });
        if (num_blocks as i64) * block_size < size {
            return Err(LuceneError::illegal_argument(
                "size is too large for this block size",
            ));
        }
        // A negative count (from a negative size) reaches the callers'
        // `new X[numBlocks]`: the JVM's `NegativeArraySizeException`.
        usize::try_from(num_blocks).map_err(|_| {
            LuceneError::unchecked(
                "java.lang.NegativeArraySizeException",
                num_blocks.to_string(),
            )
        })
    }
}

/// The layouts a packed-integer stream can use.
///
/// Equivalent to the nested enum
/// `org.apache.lucene.util.packed.PackedInts.Format`.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Format {
    /// Compact format: all bits are written contiguously.
    ///
    /// Equivalent to `PackedInts.Format.PACKED`, whose id is `0`.
    Packed,
    /// A format that may insert padding bits so that a value never straddles
    /// two blocks.
    ///
    /// Equivalent to `PackedInts.Format.PACKED_SINGLE_BLOCK`, whose id is `1`.
    /// Lucene deprecates it in favour of [`Format::Packed`]: it does not
    /// support every width, so it must never be selected directly.
    PackedSingleBlock,
}

impl Format {
    /// Returns the format with the given id.
    ///
    /// Equivalent to `PackedInts.Format.byId(int)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when no format has that id.
    pub fn by_id(id: i32) -> Result<Self> {
        match id {
            0 => Ok(Format::Packed),
            1 => Ok(Format::PackedSingleBlock),
            _ => Err(LuceneError::illegal_argument(format!(
                "Unknown format id: {id}"
            ))),
        }
    }

    /// Returns the id this format is stored under.
    ///
    /// Equivalent to `PackedInts.Format.getId()`.
    pub fn id(&self) -> i32 {
        match self {
            Format::Packed => 0,
            Format::PackedSingleBlock => 1,
        }
    }

    /// Returns how many bytes are needed to store `value_count` values of
    /// `bits_per_value` bits.
    ///
    /// Equivalent to `PackedInts.Format.byteCount(int, int, int)`.
    ///
    /// # Errors
    ///
    /// Returns what [`Format::long_count`] raises for
    /// [`Format::PackedSingleBlock`]. The width is only asserted, as in
    /// Lucene's base `byteCount`.
    pub fn byte_count(&self, version: i32, value_count: i32, bits_per_value: i32) -> Result<i64> {
        match self {
            // `(long) Math.ceil((double) valueCount * bitsPerValue / 8)`
            // (`PackedInts.java:72-75`).
            Format::Packed => {
                Ok((f64::from(value_count) * f64::from(bits_per_value) / 8.0).ceil() as i64)
            }
            Format::PackedSingleBlock => {
                debug_assert!((0..=64).contains(&bits_per_value), "{bits_per_value}");
                // assume long-aligned
                Ok(8 * i64::from(self.long_count(version, value_count, bits_per_value)?))
            }
        }
    }

    /// Returns how many 64-bit blocks are needed to store `value_count` values
    /// of `bits_per_value` bits.
    ///
    /// Equivalent to `PackedInts.Format.longCount(int, int, int)`.
    ///
    /// # Errors
    ///
    /// For [`Format::PackedSingleBlock`], Java's `ArithmeticException` (`/ by
    /// zero`) when `bits_per_value` is zero, from `64 / bitsPerValue`.
    pub fn long_count(&self, version: i32, value_count: i32, bits_per_value: i32) -> Result<i32> {
        match self {
            Format::Packed => {
                debug_assert!((0..=64).contains(&bits_per_value), "{bits_per_value}");
                let byte_count = self.byte_count(version, value_count, bits_per_value)?;
                debug_assert!(byte_count < 8 * i64::from(i32::MAX));
                // `(int) ((byteCount + 7) >>> 3)` (`PackedInts.java:148-153`).
                Ok(((byte_count.wrapping_add(7) as u64) >> 3) as i32)
            }
            Format::PackedSingleBlock => {
                // `(int) Math.ceil((double) valueCount / valuesPerBlock)` with
                // `valuesPerBlock = 64 / bitsPerValue` (`PackedInts.java:81-85`).
                if bits_per_value == 0 {
                    return Err(LuceneError::from(LuceneErrorKind::Arithmetic(
                        "/ by zero".to_string(),
                    )));
                }
                let values_per_block = 64i32.wrapping_div(bits_per_value);
                Ok((f64::from(value_count) / f64::from(values_per_block)).ceil() as i32)
            }
        }
    }

    /// Returns whether this format supports `bits_per_value`.
    ///
    /// Equivalent to `PackedInts.Format.isSupported(int)`.
    pub fn is_supported(&self, bits_per_value: i32) -> bool {
        match self {
            Format::Packed => (1..=64).contains(&bits_per_value),
            Format::PackedSingleBlock => Packed64SingleBlock::is_supported(bits_per_value),
        }
    }

    /// Returns the padding this format spends per value, in bits.
    ///
    /// Equivalent to `PackedInts.Format.overheadPerValue(int)`.
    pub fn overhead_per_value(&self, bits_per_value: i32) -> f32 {
        debug_assert!(self.is_supported(bits_per_value));
        match self {
            Format::Packed => 0f32,
            Format::PackedSingleBlock => {
                let values_per_block = 64 / bits_per_value;
                let overhead = 64 % bits_per_value;
                overhead as f32 / values_per_block as f32
            }
        }
    }

    /// Returns the padding per value divided by the width.
    ///
    /// Equivalent to `PackedInts.Format.overheadRatio(int)`.
    pub fn overhead_ratio(&self, bits_per_value: i32) -> f32 {
        debug_assert!(self.is_supported(bits_per_value));
        self.overhead_per_value(bits_per_value) / bits_per_value as f32
    }
}

/// A format paired with a number of bits per value.
///
/// Equivalent to the record `PackedInts.FormatAndBits`.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct FormatAndBits {
    /// The layout to use.
    pub format: Format,
    /// The number of bits each value occupies.
    pub bits_per_value: i32,
}

// -----------------------------------------------------------------------------
// DirectWriter / DirectReader
// -----------------------------------------------------------------------------

/// Port of `org.apache.lucene.util.packed.DirectWriter`.
pub struct DirectWriter<'a> {
    output: &'a mut dyn DataOutput,
    num_values: i64,
    bits_per_value: i32,
    count: i64,
    finished: bool,
    off: usize,
    next_values: Vec<i64>,
    next_blocks: Vec<u8>,
}

const SUPPORTED_BITS_PER_VALUE: &[i32] = &[1, 2, 4, 8, 12, 16, 20, 24, 28, 32, 40, 48, 56, 64];

impl<'a> DirectWriter<'a> {
    /// Returns a writer that encodes `num_values` values of `bits_per_value`
    /// bits each into `output`.
    ///
    /// Equivalent to `DirectWriter.getInstance(DataOutput, long, int)`, which
    /// checks the width and then calls the package-private constructor. Java
    /// splits the two because the constructor is not public; Rust exposes the
    /// single `new`, which performs both steps.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when `num_values` is negative
    /// or `bits_per_value` is not one of the supported widths.
    pub fn new(
        output: &'a mut dyn DataOutput,
        num_values: i64,
        bits_per_value: i32,
    ) -> Result<Self> {
        Self::check_bits_per_value(bits_per_value)?;

        let memory_budget_in_bits = 8 * PackedInts::DEFAULT_BUFFER_SIZE;
        let mut buffer_size = memory_budget_in_bits / (64 + bits_per_value as usize);
        debug_assert!(buffer_size > 0);
        // Round to the next multiple of 64
        buffer_size = buffer_size.div_ceil(64) * 64;

        let next_values = vec![0i64; buffer_size];
        let next_blocks = vec![0u8; buffer_size * (bits_per_value as usize) / 8 + 7];

        Ok(Self {
            output,
            num_values,
            bits_per_value,
            count: 0,
            finished: false,
            off: 0,
            next_values,
            next_blocks,
        })
    }

    fn check_bits_per_value(bits_per_value: i32) -> Result<()> {
        if SUPPORTED_BITS_PER_VALUE
            .binary_search(&bits_per_value)
            .is_err()
        {
            return Err(LuceneError::illegal_argument(format!(
                "Unsupported bitsPerValue {bits_per_value}. Did you use bitsRequired?"
            )));
        }
        Ok(())
    }

    fn round_bits(bits_required: i32) -> i32 {
        match SUPPORTED_BITS_PER_VALUE.binary_search(&bits_required) {
            Ok(_) => bits_required,
            Err(idx) => {
                if idx >= SUPPORTED_BITS_PER_VALUE.len() {
                    64
                } else {
                    SUPPORTED_BITS_PER_VALUE[idx]
                }
            }
        }
    }

    /// Equivalent to `DirectWriter.bitsRequired(long)`
    /// (`DirectWriter.java:218-220`): `roundBits(PackedInts.bitsRequired(maxValue))`.
    ///
    /// # Errors
    ///
    /// Returns `PackedInts.bitsRequired`'s `IllegalArgumentException`
    /// (`maxValue must be non-negative (got: <n>)`) for a negative value.
    pub fn bits_required(max_value: i64) -> Result<i32> {
        Ok(Self::round_bits(PackedInts::bits_required(max_value)?))
    }

    pub fn unsigned_bits_required(max_value: i64) -> i32 {
        Self::round_bits(PackedInts::unsigned_bits_required(max_value))
    }

    pub fn bytes_required(num_values: i64, bits_per_value: i32) -> Result<i64> {
        Self::check_bits_per_value(bits_per_value)?;
        // `(numValues * bitsPerValue + Byte.SIZE - 1) / 8` in `long`
        // arithmetic (`DirectWriter.java:254-258`).
        let bytes = num_values
            .wrapping_mul(i64::from(bits_per_value))
            .wrapping_add(7)
            / 8;
        Ok(bytes.wrapping_add(Self::padding_bytes_needed(bits_per_value) as i64))
    }

    fn padding_bytes_needed(bits_per_value: i32) -> usize {
        let padding_bits = if bits_per_value > 32 {
            64 - bits_per_value
        } else if bits_per_value > 16 {
            32 - bits_per_value
        } else if bits_per_value > 8 {
            16 - bits_per_value
        } else {
            0
        };
        debug_assert!(padding_bits >= 0);
        let padding_bytes = (padding_bits + 7) / 8;
        debug_assert!(padding_bytes <= 3);
        padding_bytes as usize
    }

    pub fn add(&mut self, value: i64) -> Result<()> {
        debug_assert!(
            self.bits_per_value == 64
                || (value >= 0 && value <= PackedInts::max_value(self.bits_per_value)),
            "{}",
            self.bits_per_value
        );
        debug_assert!(!self.finished);
        if self.count >= self.num_values {
            return Err(LuceneError::from(LuceneErrorKind::Io(
                crate::store::java_nio_file::JavaIoException::new(
                    crate::store::java_nio_file::EOF_EXCEPTION,
                    Some("Writing past end of stream".to_string()),
                )
                .into_io_error(),
            )));
        }

        self.next_values[self.off] = value;
        self.off += 1;
        if self.off == self.next_values.len() {
            self.flush()?;
        }
        self.count += 1;
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if self.off == 0 {
            return Ok(());
        }

        self.next_values[self.off..].fill(0);
        self.encode()?;

        let block_count = (self.off * (self.bits_per_value as usize)).div_ceil(8);
        self.output.write_bytes(&self.next_blocks, 0, block_count)?;
        self.off = 0;
        Ok(())
    }

    fn encode(&mut self) -> Result<()> {
        let bpv = self.bits_per_value as usize;
        let up_to = self.off;

        if (bpv & 7) == 0 {
            let bytes_per_value = bpv / 8;
            for i in 0..up_to {
                let v = self.next_values[i];
                let o = i * bytes_per_value;
                match bpv {
                    8 => self.next_blocks[o] = v as u8,
                    16 => BitUtil::write_le_short(&mut self.next_blocks, o, v as i16),
                    24 | 32 => BitUtil::write_le_int(&mut self.next_blocks, o, v as i32),
                    _ => BitUtil::write_le_long(&mut self.next_blocks, o, v),
                }
            }
        } else if bpv < 8 {
            let values_per_long = 64 / bpv;
            let mut i = 0;
            while i < up_to {
                let mut v: u64 = 0;
                for j in 0..values_per_long {
                    v |= (self.next_values[i + j] as u64) << (bpv * j);
                }
                BitUtil::write_le_long(&mut self.next_blocks, (i / values_per_long) * 8, v as i64);
                i += values_per_long;
            }
        } else {
            // 12, 20 or 28 bits: write two values at a time.
            let num_bytes_for_2_values = bpv * 2 / 8;
            let mut i = 0;
            let mut o = 0;
            while i < up_to {
                let l1 = self.next_values[i];
                let l2 = self.next_values[i + 1];
                let merged = l1 | (l2 << bpv);
                if bpv <= 16 {
                    BitUtil::write_le_int(&mut self.next_blocks, o, merged as i32);
                } else {
                    BitUtil::write_le_long(&mut self.next_blocks, o, merged);
                }
                i += 2;
                o += num_bytes_for_2_values;
            }
        }

        Ok(())
    }

    pub fn finish(&mut self) -> Result<()> {
        // `DirectWriter.java:146-149`.
        if self.count != self.num_values {
            return Err(LuceneError::illegal_state(format!(
                "Wrong number of values added, expected: {}, got: {}",
                self.num_values, self.count
            )));
        }
        debug_assert!(!self.finished);

        self.flush()?;

        for _ in 0..Self::padding_bytes_needed(self.bits_per_value) {
            self.output.write_byte(0)?;
        }
        self.finished = true;
        Ok(())
    }
}

/// A [`RandomAccessInput`] shared by every reader built over one slice.
///
/// Java's `DirectReader` and `DirectMonotonicReader` hold the
/// `RandomAccessInput` they are given and share it between the block readers
/// of one monotonic reader (`DirectMonotonicReader.getInstance`). A Rust
/// `RandomAccessInput` reads through `&mut self`, so the shared slice needs an
/// owner that hands out exclusive access; it is a `Mutex` so that a reader
/// built over it is `Send + Sync`, which the stored-fields `FieldsIndex` that
/// keeps two monotonic readers for its whole life requires
/// (`FieldsIndexReader.java:46, 88-93`). The lock is only ever held for one
/// positional read or one buffer fill, never across a call that takes it
/// again.
pub type SharedRandomAccessInput = Arc<Mutex<Box<dyn RandomAccessInput>>>;

/// Wraps `input` so that several readers can share it.
///
/// See [`SharedRandomAccessInput`].
pub fn shared_random_access_input(input: Box<dyn RandomAccessInput>) -> SharedRandomAccessInput {
    Arc::new(Mutex::new(input))
}

/// Locks a [`SharedRandomAccessInput`] for one positional read.
///
/// A panic while the input was locked leaves nothing half-done that a later
/// read could observe — a positional read keeps no state but the input's own
/// buffer, which every read repositions — so a poisoned lock is entered
/// anyway rather than turned into a second panic.
pub fn lock_random_access_input(
    input: &SharedRandomAccessInput,
) -> MutexGuard<'_, Box<dyn RandomAccessInput>> {
    input.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct DirectReader {
    input: SharedRandomAccessInput,
    bits_per_value: i32,
    offset: i64,
    /// The bytes of `input` in memory, when the caller has them
    /// ([`with_segment`](Self::with_segment)).
    segment: Option<MemorySegment>,
}

impl DirectReader {
    /// Log2 of the number of values a merge instance buffers at a time.
    ///
    /// Equivalent to `DirectReader.MERGE_BUFFER_SHIFT`.
    pub(crate) const MERGE_BUFFER_SHIFT: i32 = 7;
    /// Number of values a merge instance buffers at a time.
    ///
    /// Equivalent to the private `DirectReader.MERGE_BUFFER_SIZE`.
    const MERGE_BUFFER_SIZE: usize = 1 << Self::MERGE_BUFFER_SHIFT;
    /// Mask that turns an index into an offset inside the merge buffer.
    ///
    /// Equivalent to the private `DirectReader.MERGE_BUFFER_MASK`.
    const MERGE_BUFFER_MASK: i64 = Self::MERGE_BUFFER_SIZE as i64 - 1;

    pub fn new(bytes: Vec<u8>, bits_per_value: i32) -> Result<Self> {
        DirectWriter::check_bits_per_value(bits_per_value)?;
        let data_input = ByteBuffersDataInput::new(vec![bytes])?;
        let index_input = ByteBuffersIndexInput::new(data_input, "direct-reader");
        let input = shared_random_access_input(Box::new(index_input));
        Ok(Self {
            input,
            bits_per_value,
            offset: 0,
            segment: None,
        })
    }

    /// Reads the values from `segment`, the bytes of this reader's input when
    /// it is memory-mapped in one segment, and from the input otherwise.
    ///
    /// PERF (rmp #768): Java reads the mapped slice without any lock. The input
    /// is shared behind a `Mutex` here, whose two atomic operations and the
    /// dynamic read cost more than decoding the value. The bytes are read-only,
    /// so that they need neither.
    pub(crate) fn with_segment(mut self, segment: Option<MemorySegment>) -> Self {
        self.segment = segment;
        self
    }

    /// Builds a reader over a live input instead of a copy of its bytes.
    ///
    /// Equivalent to `DirectReader.getInstance(RandomAccessInput slice, int
    /// bitsPerValue, long offset)`. `slice` is shared because one monotonic
    /// reader owns several block readers over the same region, exactly as
    /// `DirectMonotonicReader.getInstance` does in Java.
    pub fn with_random_access(
        input: SharedRandomAccessInput,
        bits_per_value: i32,
        offset: i64,
    ) -> Result<Self> {
        Self::with_input(input, bits_per_value, offset)
    }

    /// Returns a reader specialised for merges, typically faster at sequential
    /// access and slower at random access.
    ///
    /// Equivalent to `DirectReader.getMergeInstance(RandomAccessInput, int,
    /// long, long)`. Java's three-argument overload is the same call with a
    /// `base_offset` of `0`; Rust has no overloading, so the offset is always
    /// passed explicitly.
    ///
    /// Like Java, the width is not validated here: an unsupported one is only
    /// rejected when the last partial buffer falls back to a plain
    /// [`DirectReader`].
    pub fn get_merge_instance(
        slice: SharedRandomAccessInput,
        bits_per_value: i32,
        base_offset: i64,
        num_values: i64,
    ) -> DirectReaderMergeInstance {
        DirectReaderMergeInstance {
            slice,
            bits_per_value,
            base_offset,
            num_values,
            state: Mutex::new(MergeBuffer {
                buffer: vec![0i64; Self::MERGE_BUFFER_SIZE],
                block_index: -1,
            }),
        }
    }

    fn with_input(
        input: SharedRandomAccessInput,
        bits_per_value: i32,
        offset: i64,
    ) -> Result<Self> {
        DirectWriter::check_bits_per_value(bits_per_value)?;
        Ok(Self {
            input,
            bits_per_value,
            offset,
            segment: None,
        })
    }

    /// Returns the value at `index`, reporting a read past the end of the
    /// encoded block instead of panicking.
    ///
    /// [`LongValues::get`] cannot fail, so it turns an I/O error into a panic —
    /// which is right for a caller that has already validated the block, and
    /// wrong for one decoding a length that came off disk. Java has the same
    /// split: `DirectReader`'s accessors wrap the `IOException` in an
    /// `UncheckedIOException`, which a caller reading untrusted bytes must not
    /// let escape.
    ///
    /// # Errors
    ///
    /// Returns the I/O error raised when `index` addresses bytes the block does
    /// not hold.
    #[inline]
    pub fn get_checked(&self, index: i64) -> Result<i64> {
        self.get_inner(index)
    }

    /// Writes the values of `[start, start + values.len())` to `values`, read
    /// in order, up to the first that cannot be read.
    ///
    /// PERF: as [`get_checked`](Self::get_checked) once per value, with the
    /// segment's liveness, its bytes and the width resolved once per batch.
    /// Java builds one `LongValues` class per width for the same purpose
    /// (`DirectReader.java:189-463`).
    ///
    /// # Errors
    ///
    /// As [`get_checked`](Self::get_checked), for the first such value.
    pub(crate) fn fill_checked(&self, start: i64, values: &mut [i64]) -> Result<()> {
        // Per width: the bytes of the smallest group of values that starts and
        // ends on a byte, and its values.
        macro_rules! fill {
            ($($width:literal: $bytes:literal / $values:literal,)*) => {
                match self.bits_per_value {
                    $($width => self.fill_width::<$width, $bytes, $values>(start, values),)*
                    // `check_bits_per_value` admits no other width.
                    _ => unreachable!(),
                }
            };
        }
        fill!(
            1: 1 / 8,
            2: 1 / 4,
            4: 1 / 2,
            8: 1 / 1,
            12: 3 / 2,
            16: 2 / 1,
            20: 5 / 2,
            24: 3 / 1,
            28: 7 / 2,
            32: 4 / 1,
            40: 5 / 1,
            48: 6 / 1,
            56: 7 / 1,
            64: 8 / 1,
        )
    }

    /// [`fill_checked`](Self::fill_checked) for values of `WIDTH` bits, of which
    /// `VALUES` fill `BYTES` bytes.
    fn fill_width<const WIDTH: i32, const BYTES: usize, const VALUES: usize>(
        &self,
        start: i64,
        values: &mut [i64],
    ) -> Result<()> {
        let mut read = 0;
        if let Some(segment) = self.segment.as_ref().filter(|s| s.is_alive()) {
            let bytes = segment.bytes();
            // The groups start at the multiples of `VALUES`, a power of two.
            let head = (start.wrapping_neg() as usize & (VALUES - 1)).min(values.len());
            read = self.fill_each::<WIDTH>(bytes, start, &mut values[..head]);
            if read == head {
                let aligned = start.wrapping_add(head as i64);
                read +=
                    self.fill_groups::<WIDTH, BYTES, VALUES>(bytes, aligned, &mut values[head..]);
                let rest = start.wrapping_add(read as i64);
                read += self.fill_each::<WIDTH>(bytes, rest, &mut values[read..]);
            }
        }
        // A read past the end of the segment: the input reports it.
        for (i, value) in values.iter_mut().enumerate().skip(read) {
            *value = self.get_from_input(start.wrapping_add(i as i64))?;
        }
        Ok(())
    }

    /// Decodes `values` from `bytes` one by one, up to the first that passes the
    /// end; returns how many were read.
    #[inline(always)]
    fn fill_each<const WIDTH: i32>(&self, bytes: &[u8], start: i64, values: &mut [i64]) -> usize {
        let mut bytes = SegmentBytes(bytes);
        for (i, value) in values.iter_mut().enumerate() {
            let index = start.wrapping_add(i as i64);
            match Self::decode(&mut bytes, WIDTH, self.offset, index) {
                Ok(decoded) => *value = decoded,
                Err(_) => return i,
            }
        }
        values.len()
    }

    /// Decodes the whole groups at the front of `values`, whose first value is
    /// the first of a group; returns how many values were read, which is none
    /// when `bytes` does not hold all of them.
    ///
    /// PERF: the range is checked once for all the groups, not per value, so
    /// that the loop is made of loads, shifts and masks.
    #[inline(always)]
    fn fill_groups<const WIDTH: i32, const BYTES: usize, const VALUES: usize>(
        &self,
        bytes: &[u8],
        start: i64,
        values: &mut [i64],
    ) -> usize {
        /// The bytes the read of a value may take past its own: 40 bits are
        /// read as 64.
        const READ_AHEAD: usize = 3;
        debug_assert_eq!(WIDTH as usize * VALUES, BYTES * 8);
        let groups = values.as_chunks_mut::<VALUES>().0;
        let run = usize::try_from(start).ok().and_then(|start| {
            let from = (start / VALUES)
                .checked_mul(BYTES)?
                .checked_add(usize::try_from(self.offset).ok()?)?;
            let run = bytes.get(from..)?;
            let length = groups.len() * BYTES;
            run.get(..length + READ_AHEAD)?;
            Some(run[..length].as_chunks::<BYTES>().0)
        });
        let Some(run) = run else {
            return 0;
        };
        let mask = u64::MAX >> (64 - WIDTH);
        for (group, bytes) in groups.iter_mut().zip(run) {
            let mut word = [0; 8];
            word[..BYTES].copy_from_slice(bytes);
            let word = u64::from_le_bytes(word);
            for (i, value) in group.iter_mut().enumerate() {
                *value = ((word >> (i as i32 * WIDTH)) & mask) as i64;
            }
        }
        groups.len() * VALUES
    }

    /// The value at `index` when it can be read with one eight-byte load from
    /// the segment.
    ///
    /// PERF: the value starts at bit `index * bits_per_value`, whose offset in
    /// its byte is at most 7 for the widths below 8, 4 for the widths of an
    /// odd number of half-bytes and 0 for the others, so that eight bytes
    /// always hold it: the same bits [`decode`](Self::decode) extracts with a
    /// read per width. `None` defers to it: a value whose eight bytes pass the
    /// end of the segment, or an index no document has.
    #[inline(always)]
    fn read_word(&self, index: i64) -> Option<i64> {
        let segment = self.segment.as_ref().filter(|s| s.is_alive())?;
        let bits_per_value = self.bits_per_value as u32;
        let bit = u64::from(u32::try_from(index).ok()?) * u64::from(bits_per_value);
        let word = segment.get_i64_le(self.offset.checked_add((bit >> 3) as i64)?)? as u64;
        Some(((word >> (bit & 7)) & (u64::MAX >> (64 - bits_per_value))) as i64)
    }

    #[inline(always)]
    fn get_inner(&self, index: i64) -> Result<i64> {
        match self.read_word(index) {
            Some(value) => Ok(value),
            None => self.get_by_width(index),
        }
    }

    /// [`get_inner`](Self::get_inner) with the read Java makes for the width.
    #[inline(never)]
    fn get_by_width(&self, index: i64) -> Result<i64> {
        if let Some(segment) = self.segment.as_ref().filter(|s| s.is_alive()) {
            let mut bytes = SegmentReads(segment);
            if let Ok(value) = Self::decode(&mut bytes, self.bits_per_value, self.offset, index) {
                return Ok(value);
            }
            // A read past the end: the input below reports it.
        }
        self.get_from_input(index)
    }

    /// [`get_inner`](Self::get_inner) through the shared input.
    fn get_from_input(&self, index: i64) -> Result<i64> {
        let mut input_ref = lock_random_access_input(&self.input);
        Self::decode(input_ref.as_mut(), self.bits_per_value, self.offset, index)
    }

    /// Decodes the `bits_per_value`-wide value at `index` of the block that
    /// starts at `offset` in `input`.
    ///
    /// The body of `DirectReader`'s per-width `LongValues.get(long)`
    /// implementations (`DirectReader.java:189-463`), shared by
    /// [`DirectReader`] and [`SharedDirectMonotonicReader`].
    #[inline]
    fn decode<R: PositionalRead + ?Sized>(
        input_ref: &mut R,
        bits_per_value: i32,
        offset: i64,
        index: i64,
    ) -> Result<i64> {
        // Java's `long` arithmetic, which wraps, with its unsigned `>>>` where
        // `DirectReader.java:202-457` uses one: an index decoded from a corrupt
        // file must reach the read, and fail there, rather than abort here.
        let unsigned_shr = |value: i64, shift: u32| ((value as u64) >> shift) as i64;
        let pos = offset.wrapping_add(match bits_per_value {
            1 => unsigned_shr(index, 3),
            2 => unsigned_shr(index, 2),
            4 => unsigned_shr(index, 1),
            8 => index,
            12 => unsigned_shr(index.wrapping_mul(12), 3),
            16 => index << 1,
            20 => unsigned_shr(index.wrapping_mul(20), 3),
            24 => index.wrapping_mul(3),
            28 => unsigned_shr(index.wrapping_mul(28), 3),
            32 => index << 2,
            40 => index.wrapping_mul(5),
            48 => index.wrapping_mul(6),
            56 => index.wrapping_mul(7),
            64 => index << 3,
            _ => unreachable!(),
        });

        let value = match bits_per_value {
            1 => {
                let b = input_ref.read_byte_at(pos)? as i64;
                (b >> (index & 7)) & 0x1
            }
            2 => {
                let b = input_ref.read_byte_at(pos)? as i64;
                (b >> ((index & 3) << 1)) & 0x3
            }
            4 => {
                let b = input_ref.read_byte_at(pos)? as i64;
                (b >> ((index & 1) << 2)) & 0xF
            }
            8 => (input_ref.read_byte_at(pos)? as i64) & 0xFF,
            12 => {
                let shift = (index & 1) << 2;
                let s = input_ref.read_short_at(pos)? as i64 & 0xFFFF;
                (s >> shift) & 0xFFF
            }
            16 => (input_ref.read_short_at(pos)? as i64) & 0xFFFF,
            20 => {
                let shift = (index & 1) << 2;
                let s = (input_ref.read_int_at(pos)? as u32) as i64;
                (s >> shift) & 0xFFFFF
            }
            24 => (input_ref.read_int_at(pos)? as u32 as i64) & 0xFFFFFF,
            28 => {
                let shift = (index & 1) << 2;
                let s = (input_ref.read_int_at(pos)? as u32) as i64;
                (s >> shift) & 0xFFFFFFF
            }
            32 => (input_ref.read_int_at(pos)? as u32) as i64,
            40 => (input_ref.read_long_at(pos)? as u64 & 0xFFFFFFFFFF) as i64,
            48 => (input_ref.read_long_at(pos)? as u64 & 0xFFFFFFFFFFFF) as i64,
            56 => (input_ref.read_long_at(pos)? as u64 & 0xFFFFFFFFFFFFFF) as i64,
            64 => input_ref.read_long_at(pos)?,
            _ => unreachable!(),
        };
        Ok(value)
    }
}

impl LongValues for DirectReader {
    fn get(&self, index: i64) -> i64 {
        self.get_inner(index)
            .expect("INVARIANT: index is within the encoded range")
    }
}

/// A [`LongValues`] over a `DirectWriter` block that buffers 128 values at a
/// time.
///
/// Equivalent to the anonymous `LongValues` returned by
/// `DirectReader.getMergeInstance(RandomAccessInput, int, long, long)`. Java
/// can declare it inline; Rust needs a named type, so the anonymous class
/// becomes this struct and its `buffer`/`blockIndex` fields become the interior
/// mutability that `LongValues.get` — which takes `&self` — requires. They sit
/// behind one `Mutex` so that a [`DirectMonotonicReader`] holding a merge
/// instance stays `Send + Sync`.
pub struct DirectReaderMergeInstance {
    slice: SharedRandomAccessInput,
    bits_per_value: i32,
    base_offset: i64,
    num_values: i64,
    state: Mutex<MergeBuffer>,
}

/// Java's `buffer` and `blockIndex` fields of the anonymous merge instance.
struct MergeBuffer {
    buffer: Vec<i64>,
    block_index: i64,
}

impl DirectReaderMergeInstance {
    /// Returns the value at `index`, reporting a read past the end of the
    /// encoded block instead of panicking.
    ///
    /// Equivalent to the `get(long)` of the anonymous `LongValues` of
    /// `DirectReader.getMergeInstance`, whose `IOException` Java wraps in an
    /// `UncheckedIOException`.
    ///
    /// # Errors
    ///
    /// Returns the I/O error raised when `index` addresses bytes the slice does
    /// not hold.
    pub fn get_checked(&self, index: i64) -> Result<i64> {
        debug_assert!(index < self.num_values);
        let block_index = ((index as u64) >> DirectReader::MERGE_BUFFER_SHIFT) as i64;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.block_index != block_index {
            self.fill_buffer(
                &mut state.buffer,
                block_index << DirectReader::MERGE_BUFFER_SHIFT,
            )?;
            state.block_index = block_index;
        }
        Ok(state.buffer[(index & DirectReader::MERGE_BUFFER_MASK) as usize])
    }

    /// Fills the buffer with the 128 values that start at `index`.
    ///
    /// Equivalent to the private `fillBuffer(long)` of the anonymous
    /// `LongValues` of `DirectReader.getMergeInstance`.
    fn fill_buffer(&self, buffer: &mut [i64], index: i64) -> Result<()> {
        // Every offset below is Java's `long` arithmetic, which wraps: the
        // index, the value count and the base offset can all come off disk.
        let bits_per_value = self.bits_per_value;
        // NOTE: we're not allowed to read more than 3 bytes past the last value
        if index
            >= self
                .num_values
                .wrapping_sub(DirectReader::MERGE_BUFFER_SIZE as i64)
        {
            // 128 values left or less
            let slow_instance =
                DirectReader::with_input(self.slice.clone(), bits_per_value, self.base_offset)?;
            // `Math.toIntExact(numValues - index)`; at most 128 whenever the
            // branch is taken, or negative, which reads nothing.
            let num_values_last_block =
                crate::error::to_int_exact(self.num_values.wrapping_sub(index))?;
            for i in 0..num_values_last_block {
                buffer[i as usize] = slow_instance.get_checked(index.wrapping_add(i64::from(i)))?;
            }
        } else if (bits_per_value & 0x07) == 0 {
            // bitsPerValue is a multiple of 8: 8, 16, 24, 32, 40, 48, 56, 64
            let bytes_per_value = i64::from(bits_per_value / 8);
            let mask: i64 = if bits_per_value == 64 {
                !0
            } else {
                java_long_mask(bits_per_value)
            };
            let mut offset = self
                .base_offset
                .wrapping_add(index.wrapping_mul(i64::from(bits_per_value)) / 8);
            let mut slice = lock_random_access_input(&self.slice);
            for slot in buffer.iter_mut().take(DirectReader::MERGE_BUFFER_SIZE) {
                *slot = if bits_per_value > 32 {
                    slice.read_long_at(offset)? & mask
                } else if bits_per_value > 16 {
                    i64::from(slice.read_int_at(offset)?) & mask
                } else if bits_per_value > 8 {
                    i64::from(slice.read_short_at(offset)? as u16)
                } else {
                    i64::from(slice.read_byte_at(offset)?)
                };
                offset = offset.wrapping_add(bytes_per_value);
            }
        } else if bits_per_value < 8 {
            // bitsPerValue is 1, 2 or 4
            let values_per_long = 64 / bits_per_value;
            let mask: i64 = java_long_mask(bits_per_value);
            let mut offset = self
                .base_offset
                .wrapping_add(index.wrapping_mul(i64::from(bits_per_value)) / 8);
            let mut slice = lock_random_access_input(&self.slice);
            let mut i = 0usize;
            for _ in 0..2i32.wrapping_mul(bits_per_value) {
                let bits = slice.read_long_at(offset)?;
                for j in 0..values_per_long {
                    // `bits >>> (j * bitsPerValue)`: Java masks the distance.
                    buffer[i] = ((bits as u64).wrapping_shr(j.wrapping_mul(bits_per_value) as u32)
                        as i64)
                        & mask;
                    i += 1;
                }
                offset = offset.wrapping_add(8);
            }
        } else {
            // bitsPerValue is 12, 20 or 28
            // Read values 2 by 2
            let num_bytes_for_2_values = i64::from(bits_per_value.wrapping_mul(2) / 8);
            let mask: i64 = java_long_mask(bits_per_value);
            let mut offset = self
                .base_offset
                .wrapping_add(index.wrapping_mul(i64::from(bits_per_value)) / 8);
            let mut slice = lock_random_access_input(&self.slice);
            let mut i = 0usize;
            while i < DirectReader::MERGE_BUFFER_SIZE {
                let l: i64 = if num_bytes_for_2_values > 4 {
                    slice.read_long_at(offset)?
                } else {
                    i64::from(slice.read_int_at(offset)?)
                };
                buffer[i] = l & mask;
                // `l >>> bitsPerValue`: Java masks the distance.
                buffer[i + 1] = ((l as u64).wrapping_shr(bits_per_value as u32) as i64) & mask;
                offset = offset.wrapping_add(num_bytes_for_2_values);
                i += 2;
            }
        }
        Ok(())
    }
}

/// Java's `(1L << bitsPerValue) - 1`: the shift distance is taken modulo 64
/// and the subtraction wraps, so a width read from a corrupt file yields a mask
/// rather than an abort. A merge instance does not validate its width
/// (`DirectReader.getMergeInstance`), so every width reaches this.
fn java_long_mask(bits_per_value: i32) -> i64 {
    1i64.wrapping_shl(bits_per_value as u32).wrapping_sub(1)
}

impl LongValues for DirectReaderMergeInstance {
    fn get(&self, index: i64) -> i64 {
        self.get_checked(index)
            .expect("INVARIANT: index is within the encoded range")
    }
}

// -----------------------------------------------------------------------------
// DirectMonotonicWriter / DirectMonotonicReader
// -----------------------------------------------------------------------------

/// Port of `org.apache.lucene.util.packed.DirectMonotonicWriter`.
pub struct DirectMonotonicWriter<'a> {
    meta: &'a mut dyn IndexOutput,
    data: &'a mut dyn IndexOutput,
    num_values: i64,
    base_data_pointer: i64,
    buffer: Vec<i64>,
    buffer_size: usize,
    count: i64,
    finished: bool,
    previous: i64,
}

impl<'a> DirectMonotonicWriter<'a> {
    pub const MIN_BLOCK_SHIFT: i32 = 2;
    pub const MAX_BLOCK_SHIFT: i32 = 22;

    /// Returns a writer suitable for encoding `num_values` into monotonic
    /// blocks of 2<sup>`block_shift`</sup> values, writing metadata to `meta`
    /// and data to `data`.
    ///
    /// Equivalent to `DirectMonotonicWriter.getInstance(IndexOutput,
    /// IndexOutput, long, int)`, which only calls the package-private
    /// constructor. Java splits the two because the constructor is not public;
    /// Rust exposes the single `new`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when `block_shift` is outside
    /// [`Self::MIN_BLOCK_SHIFT`]..=[`Self::MAX_BLOCK_SHIFT`], when `num_values`
    /// is negative, or when the resulting block count cannot be held.
    pub fn new(
        meta: &'a mut dyn IndexOutput,
        data: &'a mut dyn IndexOutput,
        num_values: i64,
        block_shift: i32,
    ) -> Result<Self> {
        // `DirectMonotonicWriter.java:46-68`.
        if !(Self::MIN_BLOCK_SHIFT..=Self::MAX_BLOCK_SHIFT).contains(&block_shift) {
            return Err(LuceneError::illegal_argument(format!(
                "blockShift must be in [{}-{}], got {block_shift}",
                Self::MIN_BLOCK_SHIFT,
                Self::MAX_BLOCK_SHIFT
            )));
        }
        if num_values < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "numValues can't be negative, got {num_values}"
            )));
        }
        let num_blocks = if num_values == 0 {
            0
        } else {
            (((num_values - 1) as u64) >> block_shift) as i64 + 1
        };
        if num_blocks > crate::util::ArrayUtil::MAX_ARRAY_LENGTH as i64 {
            return Err(LuceneError::illegal_argument(format!(
                "blockShift is too low for the provided number of values: blockShift={block_shift}, numValues={num_values}, MAX_ARRAY_LENGTH={}",
                crate::util::ArrayUtil::MAX_ARRAY_LENGTH
            )));
        }

        let block_size = 1usize << block_shift;
        let buffer_len = (num_values as usize).min(block_size);
        let base_data_pointer = data.file_pointer();

        Ok(Self {
            meta,
            data,
            num_values,
            base_data_pointer,
            buffer: vec![0i64; buffer_len],
            buffer_size: 0,
            count: 0,
            finished: false,
            previous: i64::MIN,
        })
    }

    pub fn add(&mut self, v: i64) -> Result<()> {
        if v < self.previous {
            return Err(LuceneError::illegal_argument(format!(
                "Values do not come in order: {}, {v}",
                self.previous
            )));
        }
        if self.buffer_size == self.buffer.len() {
            self.flush()?;
        }
        self.buffer[self.buffer_size] = v;
        self.buffer_size += 1;
        self.previous = v;
        self.count += 1;
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        debug_assert!(self.buffer_size != 0);

        // Java's `long` arithmetic wraps throughout (`DirectMonotonicWriter.java:77-97`,
        // "working fine with negative values too (in case of overflow)").
        let avg_inc = (self.buffer[self.buffer_size - 1].wrapping_sub(self.buffer[0])) as f64
            / cmp::max(1, self.buffer_size - 1) as f64;
        let avg_inc = avg_inc as f32;

        let mut min = i64::MAX;
        for i in 0..self.buffer_size {
            let expected = (avg_inc * i as f32) as i64;
            self.buffer[i] = self.buffer[i].wrapping_sub(expected);
            min = cmp::min(min, self.buffer[i]);
        }

        let mut max_delta: i64 = 0;
        for i in 0..self.buffer_size {
            self.buffer[i] = self.buffer[i].wrapping_sub(min);
            max_delta |= self.buffer[i];
        }

        self.meta.write_long(min)?;
        self.meta.write_int(avg_inc.to_bits() as i32)?;
        self.meta
            .write_long(self.data.file_pointer() - self.base_data_pointer)?;

        if max_delta == 0 {
            self.meta.write_byte(0)?;
        } else {
            let bits_required = DirectWriter::unsigned_bits_required(max_delta);
            let mut writer = DirectWriter::new(self.data, self.buffer_size as i64, bits_required)?;
            for &value in &self.buffer[..self.buffer_size] {
                writer.add(value)?;
            }
            writer.finish()?;
            self.meta.write_byte(bits_required as u8)?;
        }

        self.buffer_size = 0;
        Ok(())
    }

    pub fn finish(&mut self) -> Result<()> {
        // `DirectMonotonicWriter.java:138-144`: the count first, then the
        // second call.
        if self.count != self.num_values {
            return Err(LuceneError::illegal_state(format!(
                "Wrong number of values added, expected: {}, got: {}",
                self.num_values, self.count
            )));
        }
        if self.finished {
            return Err(LuceneError::illegal_state(
                "#finish has been called already".to_string(),
            ));
        }
        if self.buffer_size > 0 {
            self.flush()?;
        }
        self.finished = true;
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct DirectMonotonicMeta {
    pub block_shift: i32,
    pub num_blocks: usize,
    pub mins: Vec<i64>,
    pub avgs: Vec<f32>,
    pub offsets: Vec<i64>,
    pub bpvs: Vec<i8>,
}

impl DirectMonotonicMeta {
    /// Loads the metadata a [`DirectMonotonicReader`] needs to read its data.
    ///
    /// Equivalent to `DirectMonotonicReader.loadMeta(IndexInput, long, int)`,
    /// including its `SINGLE_ZERO_BLOCK` short-circuit when every block is
    /// zero.
    ///
    /// # Errors
    ///
    /// Returns the JVM's `NegativeArraySizeException` when the block count
    /// truncated to an `int` is negative, and the I/O error raised when the
    /// metadata stream ends early.
    pub fn load(input: &mut dyn DataInput, num_values: i64, block_shift: i32) -> Result<Self> {
        // `Meta(long, int)` (`DirectMonotonicReader.java:47-58`): `long`
        // shifts whose distance is masked to six bits, a signed comparison,
        // the count truncated to an `int`, then `new long[numBlocks]`.
        let mut num_blocks = ((num_values as u64).wrapping_shr(block_shift as u32)) as i64;
        if num_blocks.wrapping_shl(block_shift as u32) < num_values {
            num_blocks = num_blocks.wrapping_add(1);
        }
        let num_blocks = num_blocks as i32;
        if num_blocks < 0 {
            return Err(LuceneError::unchecked(
                "java.lang.NegativeArraySizeException",
                num_blocks.to_string(),
            ));
        }
        let num_blocks = num_blocks as usize;

        // `new long[numBlocks]` and its siblings (`DirectMonotonicReader.java:55-58`):
        // each array is sized once. `num_values` comes off disk, so
        // `num_blocks` does too, and Java answers an absurd value with a
        // catchable `OutOfMemoryError`. The reservations are therefore only
        // attempted: one the allocator refuses leaves its vector empty, the
        // reads below grow it, and a corrupt count still ends on the input's
        // end, 21 bytes of metadata per block, as it did before anything was
        // reserved.
        // PERF: one allocation per array, as Java's; growing by `push` from
        // empty reallocated every array past four blocks.
        let mut mins: Vec<i64> = Vec::new();
        let mut avgs: Vec<f32> = Vec::new();
        let mut offsets: Vec<i64> = Vec::new();
        let mut bpvs: Vec<i8> = Vec::new();
        let _ = mins.try_reserve_exact(num_blocks);
        let _ = avgs.try_reserve_exact(num_blocks);
        let _ = offsets.try_reserve_exact(num_blocks);
        let _ = bpvs.try_reserve_exact(num_blocks);

        let mut all_values_zero = true;
        for _ in 0..num_blocks {
            let min = input.read_long()?;
            mins.push(min);
            let avg_int = input.read_int()?;
            avgs.push(f32::from_bits(avg_int as u32));
            offsets.push(input.read_long()?);
            let bpv = input.read_byte()? as i8;
            bpvs.push(bpv);
            all_values_zero = all_values_zero && min == 0 && avg_int == 0 && bpv == 0;
        }

        // Save heap in case all values are zero.
        if all_values_zero {
            // `Meta.SINGLE_ZERO_BLOCK` (`DirectMonotonicReader.java:39,82`).
            // PERF: Java discards the arrays it just filled for a shared
            // constant; this port returns the constant's value, built in the
            // vectors it already holds rather than in four new ones.
            if num_blocks == 0 {
                return Ok(Self::single_zero_block());
            }
            mins.truncate(1);
            avgs.truncate(1);
            offsets.truncate(1);
            bpvs.truncate(1);
            mins.shrink_to_fit();
            avgs.shrink_to_fit();
            offsets.shrink_to_fit();
            bpvs.shrink_to_fit();
            // Every `min`, `avg` and `bpv` read was zero; `offset` need not be.
            offsets[0] = 0;
            return Ok(Self {
                block_shift: 63,
                num_blocks: 1,
                mins,
                avgs,
                offsets,
                bpvs,
            });
        }

        Ok(Self {
            block_shift,
            num_blocks,
            mins,
            avgs,
            offsets,
            bpvs,
        })
    }

    /// The metadata of a field whose every value is zero.
    ///
    /// Equivalent to the private `DirectMonotonicReader.Meta.SINGLE_ZERO_BLOCK`,
    /// which uses a shift of 63 so that there is one block whatever the number
    /// of values, and which `loadMeta` returns in place of a metadata block per
    /// value's worth of zeroes.
    pub fn single_zero_block() -> Self {
        Self {
            block_shift: 63,
            num_blocks: 1,
            mins: vec![0],
            avgs: vec![0.0],
            offsets: vec![0],
            bpvs: vec![0],
        }
    }
}

/// One block's values inside a [`DirectMonotonicReader`].
///
/// Equivalent to an element of the `LongValues[] readers` built by
/// `DirectMonotonicReader.getInstance(Meta, RandomAccessInput, boolean)`, which
/// is `LongValues.ZEROES`, a `DirectReader` instance, or a `DirectReader` merge
/// instance. Java picks between them through the `LongValues` supertype; Rust
/// names the three cases so that the fallible accessors stay reachable.
enum MonotonicBlockReader {
    /// Equivalent to `LongValues.ZEROES`.
    Zeroes,
    /// Equivalent to `DirectReader.getInstance(RandomAccessInput, int, long)`.
    Direct(DirectReader),
    /// Equivalent to `DirectReader.getMergeInstance(RandomAccessInput, int,
    /// long, long)`.
    Merge(DirectReaderMergeInstance),
}

impl MonotonicBlockReader {
    /// Returns the delta stored at `index` in this block.
    ///
    /// Equivalent to `LongValues.get(long)` on the element that
    /// `DirectMonotonicReader.get(long)` selects.
    fn get_checked(&self, index: i64) -> Result<i64> {
        match self {
            Self::Zeroes => Ok(0),
            Self::Direct(reader) => reader.get_checked(index),
            Self::Merge(reader) => reader.get_checked(index),
        }
    }
}

/// Positional little-endian reads over an in-memory byte slice.
///
/// It lets [`DirectReader::decode`] read a block held in a shared buffer the
/// way it reads one through a file's `RandomAccessInput`; the reads and their
/// end-of-input errors are those of `ByteBuffersDataInput`.
struct SliceRandomAccess<'a>(&'a [u8]);

impl SliceRandomAccess<'_> {
    fn window(&self, pos: i64, len: usize) -> Result<&[u8]> {
        // A single-block `ByteBuffersDataInput` (`blockBits == 32`): a
        // negative position is the `ArrayIndexOutOfBoundsException` of the
        // block index `pos >> 32`, and a read past the end the
        // `IndexOutOfBoundsException` (no message) of the block's getter.
        let start = usize::try_from(pos)
            .map_err(|_| crate::store::array_index_out_of_bounds(pos >> 32, 1))?;
        self.0
            .get(start..start.saturating_add(len))
            .filter(|window| window.len() == len)
            .ok_or_else(crate::store::index_out_of_bounds_no_message)
    }
}

/// The four positional reads [`DirectReader::decode`] needs, which both a
/// file's [`RandomAccessInput`] and an in-memory slice answer.
trait PositionalRead {
    fn read_byte_at(&mut self, pos: i64) -> Result<u8>;
    fn read_short_at(&mut self, pos: i64) -> Result<i16>;
    fn read_int_at(&mut self, pos: i64) -> Result<i32>;
    fn read_long_at(&mut self, pos: i64) -> Result<i64>;
}

impl PositionalRead for dyn RandomAccessInput + '_ {
    fn read_byte_at(&mut self, pos: i64) -> Result<u8> {
        RandomAccessInput::read_byte_at(self, pos)
    }

    fn read_short_at(&mut self, pos: i64) -> Result<i16> {
        RandomAccessInput::read_short_at(self, pos)
    }

    fn read_int_at(&mut self, pos: i64) -> Result<i32> {
        RandomAccessInput::read_int_at(self, pos)
    }

    fn read_long_at(&mut self, pos: i64) -> Result<i64> {
        RandomAccessInput::read_long_at(self, pos)
    }
}

/// The reads of [`DirectReader::with_segment`]. The error of a read outside the
/// segment is only a signal to read through the input instead.
struct SegmentReads<'a>(&'a MemorySegment);

impl PositionalRead for SegmentReads<'_> {
    #[inline]
    fn read_byte_at(&mut self, pos: i64) -> Result<u8> {
        self.0
            .get_u8(pos)
            .ok_or_else(crate::store::index_out_of_bounds_no_message)
    }

    #[inline]
    fn read_short_at(&mut self, pos: i64) -> Result<i16> {
        self.0
            .get_i16_le(pos)
            .ok_or_else(crate::store::index_out_of_bounds_no_message)
    }

    #[inline]
    fn read_int_at(&mut self, pos: i64) -> Result<i32> {
        self.0
            .get_i32_le(pos)
            .ok_or_else(crate::store::index_out_of_bounds_no_message)
    }

    #[inline]
    fn read_long_at(&mut self, pos: i64) -> Result<i64> {
        self.0
            .get_i64_le(pos)
            .ok_or_else(crate::store::index_out_of_bounds_no_message)
    }
}

/// The reads of [`DirectReader::fill_checked`]: those of [`SegmentReads`] over
/// the segment's bytes, borrowed once per batch.
struct SegmentBytes<'a>(&'a [u8]);

impl SegmentBytes<'_> {
    #[inline]
    fn window<const N: usize>(&self, pos: i64) -> Result<[u8; N]> {
        usize::try_from(pos)
            .ok()
            .and_then(|pos| self.0.get(pos..)?.first_chunk().copied())
            .ok_or_else(crate::store::index_out_of_bounds_no_message)
    }
}

impl PositionalRead for SegmentBytes<'_> {
    #[inline]
    fn read_byte_at(&mut self, pos: i64) -> Result<u8> {
        self.window(pos).map(u8::from_le_bytes)
    }

    #[inline]
    fn read_short_at(&mut self, pos: i64) -> Result<i16> {
        self.window(pos).map(i16::from_le_bytes)
    }

    #[inline]
    fn read_int_at(&mut self, pos: i64) -> Result<i32> {
        self.window(pos).map(i32::from_le_bytes)
    }

    #[inline]
    fn read_long_at(&mut self, pos: i64) -> Result<i64> {
        self.window(pos).map(i64::from_le_bytes)
    }
}

impl PositionalRead for SliceRandomAccess<'_> {
    fn read_byte_at(&mut self, pos: i64) -> Result<u8> {
        Ok(self.window(pos, 1)?[0])
    }

    fn read_short_at(&mut self, pos: i64) -> Result<i16> {
        let w = self.window(pos, 2)?;
        Ok(i16::from_le_bytes([w[0], w[1]]))
    }

    fn read_int_at(&mut self, pos: i64) -> Result<i32> {
        let w = self.window(pos, 4)?;
        Ok(i32::from_le_bytes([w[0], w[1], w[2], w[3]]))
    }

    fn read_long_at(&mut self, pos: i64) -> Result<i64> {
        let w = self.window(pos, 8)?;
        let mut le = [0u8; 8];
        le.copy_from_slice(w);
        Ok(i64::from_le_bytes(le))
    }
}

/// A [`DirectMonotonicReader`] over a shared, immutable copy of its data, which
/// can be read from any thread and handed to any number of owners.
///
/// Equivalent to the `LongValues` that
/// `DirectMonotonicReader.getInstance(Meta, RandomAccessInput)` returns, as the
/// off-heap vector values build it once in their constructor
/// (`OffHeapFloatVectorValues.java:225`) and query it on every `ordToDoc`.
///
/// This type holds the block metadata and an `Arc<[u8]>` copy of the encoded
/// blocks, and decodes each value with the same arithmetic. It was introduced
/// while [`DirectMonotonicReader`] read through an `Rc<RefCell<..>>` input and
/// was therefore neither `Send` nor `Sync`, which a vector values object must
/// be; [`DirectMonotonicReader`] now reads through a
/// [`SharedRandomAccessInput`] and is both, so the copy is no longer forced.
#[derive(Debug)]
pub struct SharedDirectMonotonicReader {
    block_shift: i32,
    block_mask: i64,
    mins: Vec<i64>,
    avgs: Vec<f32>,
    offsets: Vec<i64>,
    bpvs: Vec<i8>,
    data: Arc<[u8]>,
}

impl SharedDirectMonotonicReader {
    /// Builds the reader over `data`, the encoded blocks `meta` describes.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when a block's width is not one
    /// `DirectWriter` can produce, as [`DirectMonotonicReader`] does.
    pub fn new(meta: DirectMonotonicMeta, data: Arc<[u8]>) -> Result<Self> {
        count_monotonic_reader_construction();
        for &bpv in &meta.bpvs {
            if bpv != 0 {
                DirectWriter::check_bits_per_value(i32::from(bpv))?;
            }
        }
        let block_mask = 1i64.wrapping_shl(meta.block_shift as u32).wrapping_sub(1);
        Ok(Self {
            block_shift: meta.block_shift,
            block_mask,
            mins: meta.mins,
            avgs: meta.avgs,
            offsets: meta.offsets,
            bpvs: meta.bpvs,
            data,
        })
    }

    /// Returns the value at `index`.
    ///
    /// Equivalent to `DirectMonotonicReader.get(long)`.
    ///
    /// # Errors
    ///
    /// As [`DirectMonotonicReader::get_checked`].
    pub fn get_checked(&self, index: i64) -> Result<i64> {
        // `(int) (index >>> blockShift)` and `readers[block]`
        // (`DirectMonotonicReader.java:135-140`): the JVM's
        // `ArrayIndexOutOfBoundsException` for a block outside the metadata.
        let block = ((index as u64).wrapping_shr(self.block_shift as u32)) as i32;
        if block < 0 || block as usize >= self.bpvs.len() {
            return Err(crate::store::array_index_out_of_bounds(
                i64::from(block),
                self.bpvs.len(),
            ));
        }
        let block = block as usize;
        let block_index = index & self.block_mask;
        let delta = if self.bpvs[block] == 0 {
            0
        } else {
            DirectReader::decode(
                &mut SliceRandomAccess(&self.data),
                i32::from(self.bpvs[block]),
                self.offsets[block],
                block_index,
            )?
        };
        Ok(self.mins[block]
            .wrapping_add((self.avgs[block] * block_index as f32) as i64)
            .wrapping_add(delta))
    }
}

impl LongValues for SharedDirectMonotonicReader {
    fn get(&self, index: i64) -> i64 {
        self.get_checked(index)
            .expect("INVARIANT: index is within the encoded range")
    }
}

thread_local! {
    /// How many monotonic readers this thread has built.
    static MONOTONIC_READER_CONSTRUCTIONS: Cell<u64> = const { Cell::new(0) };
}

/// Returns how many [`DirectMonotonicReader`]s and
/// [`SharedDirectMonotonicReader`]s the calling thread has built so far.
///
/// Instrumentation with no Lucene counterpart and no effect on behaviour: it
/// lets a test check, deterministically, that a search builds a constant
/// number of ordinal-to-document readers rather than one per lookup, as
/// Lucene builds them once per values object. The count is per thread, so
/// tests running in parallel do not disturb each other.
#[doc(hidden)]
pub fn monotonic_reader_constructions() -> u64 {
    MONOTONIC_READER_CONSTRUCTIONS.with(Cell::get)
}

fn count_monotonic_reader_construction() {
    MONOTONIC_READER_CONSTRUCTIONS.with(|count| count.set(count.get() + 1));
}

/// Port of `org.apache.lucene.util.packed.DirectMonotonicReader`.
///
/// The block readers share one [`SharedRandomAccessInput`], so a reader is
/// `Send + Sync` and can be built once and kept, as Java keeps it.
pub struct DirectMonotonicReader {
    block_shift: i32,
    block_mask: i64,
    readers: Vec<MonotonicBlockReader>,
    /// The metadata whose `mins`, `avgs` and `bpvs` the reader reads: Java's
    /// reader keeps references to the meta's arrays
    /// (`DirectMonotonicReader.java:109, 119-131`), and the meta is shared
    /// with its owner, which builds readers over it again and again.
    meta: Arc<DirectMonotonicMeta>,
}

impl DirectMonotonicReader {
    pub fn new(meta: impl Into<Arc<DirectMonotonicMeta>>, data: Vec<u8>) -> Result<Self> {
        let data_input = ByteBuffersDataInput::new(vec![data])?;
        let index_input = ByteBuffersIndexInput::new(data_input, "direct-monotonic-data");
        Self::with_random_access(meta, shared_random_access_input(Box::new(index_input)))
    }

    /// Builds a reader over a live input instead of a copy of its bytes.
    ///
    /// Equivalent to `DirectMonotonicReader.getInstance(Meta meta,
    /// RandomAccessInput data)`: the block readers all address the same slice,
    /// so nothing is copied out of the file to answer a lookup.
    pub fn with_random_access(
        meta: impl Into<Arc<DirectMonotonicMeta>>,
        input: SharedRandomAccessInput,
    ) -> Result<Self> {
        Self::with_random_access_merging(meta, input, false)
    }

    /// Builds a reader over a live input, optionally using block readers that
    /// are specialised for merges.
    ///
    /// Equivalent to `DirectMonotonicReader.getInstance(Meta,
    /// RandomAccessInput, boolean)`: when `merging` is set, every block but the
    /// last — the only one whose value count is known — is read through
    /// `DirectReader.getMergeInstance`, provided the block is at least as large
    /// as the merge buffer.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when a block's width is not one
    /// [`DirectWriter`] can produce.
    pub fn with_random_access_merging(
        meta: impl Into<Arc<DirectMonotonicMeta>>,
        input: SharedRandomAccessInput,
        merging: bool,
    ) -> Result<Self> {
        count_monotonic_reader_construction();
        let meta = meta.into();
        let mut readers = Vec::with_capacity(meta.num_blocks);
        for i in 0..meta.num_blocks {
            if meta.bpvs[i] == 0 {
                readers.push(MonotonicBlockReader::Zeroes);
            } else if merging
                // we only know the number of values for the last block
                && i < meta.num_blocks - 1
                && meta.block_shift >= DirectReader::MERGE_BUFFER_SHIFT
            {
                readers.push(MonotonicBlockReader::Merge(
                    DirectReader::get_merge_instance(
                        input.clone(),
                        meta.bpvs[i] as i32,
                        meta.offsets[i],
                        1i64.wrapping_shl(meta.block_shift as u32),
                    ),
                ));
            } else {
                readers.push(MonotonicBlockReader::Direct(DirectReader::with_input(
                    input.clone(),
                    meta.bpvs[i] as i32,
                    meta.offsets[i],
                )?));
            }
        }

        let block_mask = 1i64.wrapping_shl(meta.block_shift as u32).wrapping_sub(1);

        Ok(Self {
            block_shift: meta.block_shift,
            block_mask,
            readers,
            meta,
        })
    }

    /// Returns the value at `index`, reporting an index the encoded blocks
    /// cannot serve instead of panicking.
    ///
    /// [`LongValues::get`] cannot fail, so it turns both an out-of-range block
    /// and an I/O error into a panic — right for a caller that has already
    /// validated the metadata, wrong for one whose `numValues` came off disk.
    /// Java's equivalent throws `ArrayIndexOutOfBoundsException` or wraps the
    /// `IOException` in an `UncheckedIOException`; both are catchable, an abort
    /// is not.
    ///
    /// # Errors
    ///
    /// As [`DirectMonotonicReader::get_java`]: the JVM's
    /// `ArrayIndexOutOfBoundsException` for a block outside the metadata, and
    /// the I/O error when the encoded block is shorter than the index it is
    /// asked for.
    pub fn get_checked(&self, index: i64) -> Result<i64> {
        self.get_java(index)
    }

    /// Returns the value at `index` exactly as Java's
    /// `DirectMonotonicReader.get(long)` computes it, with no bounds check of
    /// its own (`DirectMonotonicReader.java:135-140`): the block number is
    /// `(int) (index >>> blockShift)`, and a block outside the metadata makes
    /// `readers[block]` raise `ArrayIndexOutOfBoundsException`.
    ///
    /// # Errors
    ///
    /// `java.lang.ArrayIndexOutOfBoundsException` for a block outside the
    /// metadata, and whatever the block reader raises for an index past its
    /// encoded data.
    pub fn get_java(&self, index: i64) -> Result<i64> {
        let block = (index as u64).wrapping_shr(self.block_shift as u32) as i32;
        if block < 0 || block as usize >= self.readers.len() {
            return Err(LuceneError::unchecked(
                "java.lang.ArrayIndexOutOfBoundsException",
                format!(
                    "Index {block} out of bounds for length {}",
                    self.readers.len()
                ),
            ));
        }
        let block = block as usize;
        let block_index = index & self.block_mask;
        let delta = self.readers[block].get_checked(block_index)?;
        Ok(self.meta.mins[block]
            .wrapping_add((self.meta.avgs[block] * block_index as f32) as i64)
            .wrapping_add(delta))
    }

    /// Returns lower and upper bounds for the value at `index` without hitting
    /// the direct reader.
    ///
    /// Equivalent to the private `DirectMonotonicReader.getBounds(long)`, which
    /// returns the two bounds in a `long[2]`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::Arithmetic`] when the block number
    /// `index >>> blockShift` does not fit an `int` — Java's
    /// `Math.toIntExact(index >>> blockShift)` (`DirectMonotonicReader.java:144`),
    /// which a negative `index` reaches through the unsigned shift — and the
    /// JVM's `ArrayIndexOutOfBoundsException` of `mins[block]` when the block
    /// falls outside the blocks the metadata describes.
    fn get_bounds(&self, index: i64) -> Result<[i64; 2]> {
        // Java's `index >>> blockShift` on a `long`, whose shift distance is
        // masked to six bits.
        let block = crate::error::to_int_exact(
            (index as u64).wrapping_shr(self.block_shift as u32) as i64,
        )?;
        if block as usize >= self.meta.mins.len() {
            return Err(crate::store::array_index_out_of_bounds(
                i64::from(block),
                self.meta.mins.len(),
            ));
        }
        let block = block as usize;
        let block_index = index & self.block_mask;
        // Java composes both bounds with plain `long` arithmetic, which wraps;
        // every term comes off disk, so the sums have to wrap here too rather
        // than abort a debug build on bytes Lucene reads without complaint.
        let lower_bound =
            self.meta.mins[block].wrapping_add((self.meta.avgs[block] * block_index as f32) as i64);
        // Java's `1L << bpvs[block]` takes the shift distance modulo 64, so a
        // width of 64 yields 1 instead of overflowing; `wrapping_shl` does the
        // same, and the `== 64` test below then answers the saturated bounds.
        let upper_bound = lower_bound.wrapping_add(
            1i64.wrapping_shl(self.meta.bpvs[block] as u32)
                .wrapping_sub(1),
        );
        if self.meta.bpvs[block] == 64 || upper_bound < lower_bound {
            // overflow
            Ok([i64::MIN, i64::MAX])
        } else {
            Ok([lower_bound, upper_bound])
        }
    }

    /// Returns the index of `key` if it exists, or its insertion point
    /// otherwise, searching `from_index..to_index`.
    ///
    /// Equivalent to `DirectMonotonicReader.binarySearch(long, long, long)`,
    /// whose insertion point follows `Arrays.binarySearch(long[], int, int,
    /// long)`: `-1 - insertionPoint`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when `from_index` is negative
    /// or greater than `to_index`; [`LuceneErrorKind::Arithmetic`] when a probed
    /// index lies in a block whose number does not fit an `int`, as Java's
    /// `getBounds` throws `ArithmeticException("integer overflow")`; and
    /// [`LuceneErrorKind::CorruptIndex`] or the underlying I/O error when the range
    /// addresses values the encoded blocks do not hold.
    pub fn binary_search(&self, from_index: i64, to_index: i64, key: i64) -> Result<i64> {
        if from_index < 0 || from_index > to_index {
            return Err(LuceneError::illegal_argument(format!(
                "fromIndex={from_index},toIndex={to_index}"
            )));
        }
        let mut lo = from_index;
        let mut hi = to_index - 1;

        while lo <= hi {
            // Java's `(lo + hi) >>> 1` lets the sum wrap and then shifts it
            // logically, so the midpoint stays correct for large bounds.
            let mid = (lo.wrapping_add(hi) as u64 >> 1) as i64;
            // Try to run as many iterations of the binary search as possible
            // without hitting the direct readers, since they might hit a page
            // fault.
            let bounds = self.get_bounds(mid)?;
            if bounds[1] < key {
                lo = mid + 1;
            } else if bounds[0] > key {
                hi = mid - 1;
            } else {
                let mid_val = self.get_checked(mid)?;
                match mid_val.cmp(&key) {
                    cmp::Ordering::Less => lo = mid + 1,
                    cmp::Ordering::Greater => hi = mid - 1,
                    cmp::Ordering::Equal => return Ok(mid),
                }
            }
        }

        Ok((-1i64).wrapping_sub(lo))
    }

    fn get_inner(&self, index: i64) -> Result<i64> {
        self.get_checked(index)
    }
}

impl LongValues for DirectMonotonicReader {
    fn get(&self, index: i64) -> i64 {
        self.get_inner(index)
            .expect("INVARIANT: index is within the encoded range")
    }
}

// -----------------------------------------------------------------------------
// BlockPackedWriter / BlockPackedReaderIterator
// -----------------------------------------------------------------------------

/// Writes large sequences of longs, block by block.
///
/// Equivalent to `org.apache.lucene.util.packed.BlockPackedWriter`.
///
/// The sequence is divided into fixed-size blocks; each block stores the
/// difference between every value and the block minimum in as few bits as
/// possible. Each block costs between one and ten bytes of header.
///
/// The format of each block is a token byte whose upper seven bits hold the
/// number of bits per value and whose lowest bit says the minimum is zero,
/// then, when it is not, a zig-zag encoded variable-length minimum, then the
/// packed differences — or nothing at all when the block needs no bits.
///
/// See [`BlockPackedReaderIterator`] for the reading side.
pub struct BlockPackedWriter<'a> {
    base: AbstractBlockPackedWriter<'a>,
}

const MIN_BLOCK_SIZE: usize = block_packed::MIN_BLOCK_SIZE;
const MAX_BLOCK_SIZE: usize = block_packed::MAX_BLOCK_SIZE;
const MIN_VALUE_EQUALS_0: i32 = block_packed::MIN_VALUE_EQUALS_0;
const BPV_SHIFT: i32 = block_packed::BPV_SHIFT;

impl<'a> BlockPackedWriter<'a> {
    /// Creates a writer over blocks of `block_size` values.
    ///
    /// Equivalent to `new BlockPackedWriter(DataOutput, int)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when `block_size` is not a
    /// power of two in `[64, 1 << 27]`.
    pub fn new(out: &'a mut dyn DataOutput, block_size: usize) -> Result<Self> {
        Ok(Self {
            base: AbstractBlockPackedWriter::new(out, block_size)?,
        })
    }

    /// Appends a value.
    ///
    /// Equivalent to `AbstractBlockPackedWriter.add(long)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`] once the writer is finished, or
    /// the I/O error raised while flushing a full block.
    pub fn add(&mut self, value: i64) -> Result<()> {
        AbstractBlockPackedWriterOps::add(self, value)
    }

    /// Flushes everything buffered and closes the stream.
    ///
    /// Equivalent to `AbstractBlockPackedWriter.finish()`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`] when already finished, or the I/O
    /// error raised while flushing.
    pub fn finish(&mut self) -> Result<()> {
        AbstractBlockPackedWriterOps::finish(self)
    }

    /// Returns the number of values added so far.
    ///
    /// Equivalent to `AbstractBlockPackedWriter.ord()`.
    pub fn ord(&self) -> i64 {
        self.base.ord()
    }
}

impl<'a> AbstractBlockPackedWriterOps<'a> for BlockPackedWriter<'a> {
    fn base(&self) -> &AbstractBlockPackedWriter<'a> {
        &self.base
    }

    fn base_mut(&mut self) -> &mut AbstractBlockPackedWriter<'a> {
        &mut self.base
    }

    fn flush(&mut self) -> Result<()> {
        debug_assert!(self.base.off > 0);
        let off = self.base.off;

        let mut min = i64::MAX;
        let mut max = i64::MIN;
        for &value in &self.base.values[..off] {
            min = cmp::min(min, value);
            max = cmp::max(max, value);
        }

        let delta = max.wrapping_sub(min);
        let bits_required = if delta == 0 {
            0
        } else {
            PackedInts::unsigned_bits_required(delta)
        };

        if bits_required == 64 {
            // no need to delta-encode
            min = 0;
        } else if min > 0 {
            // make min as small as possible so that writeVLong requires fewer bytes
            let candidate = max.saturating_sub(PackedInts::max_value(bits_required));
            min = cmp::max(0, candidate);
        }

        let token = (bits_required << BPV_SHIFT) | if min == 0 { MIN_VALUE_EQUALS_0 } else { 0 };
        self.base.out.write_byte(token as u8)?;

        if min != 0 {
            let encoded = BitUtil::zig_zag_encode_long(min).wrapping_sub(1);
            write_block_packed_v_long(self.base.out, encoded)?;
        }

        if bits_required > 0 {
            if min != 0 {
                for value in &mut self.base.values[..off] {
                    *value -= min;
                }
            }
            self.base.write_values(bits_required)?;
        }

        self.base.off = 0;
        Ok(())
    }
}

/// Writes the variable-length `long` `BlockPackedReaderIterator` reads back.
///
/// Equivalent to `AbstractBlockPackedWriter.writeVLong(DataOutput, long)`,
/// whose loop stops after **eight** continuation bytes so that the encoding
/// never exceeds nine bytes: the ninth carries the top eight bits whole. An
/// unbounded loop would spend ten bytes on a negative value — the block minimum
/// of a delta-encoded block is routinely negative — which Lucene's reader,
/// bounded to nine, would decode as a different number.
fn write_block_packed_v_long(out: &mut dyn DataOutput, i: i64) -> Result<()> {
    block_packed::write_v_long(out, i)
}

/// Reads the variable-length `long` `BlockPackedWriter` emits.
///
/// Equivalent to `BlockPackedReaderIterator.readVLong(DataInput)`, which reads
/// **at most nine bytes**: eight groups of seven bits, then a ninth byte whose
/// full eight bits land at bit 56. An unbounded loop instead would shift past
/// the width of the type on a corrupt stream — undefined in Java, an abort in a
/// Rust debug build — for a stream Lucene simply stops reading.
fn read_block_packed_v_long<I: DataInput + ?Sized>(input: &mut I) -> Result<i64> {
    let mut l: u64 = 0;
    let mut shift: u32 = 0;
    while shift < 56 {
        let b = input.read_byte()?;
        l |= u64::from(b & 0x7F) << shift;
        if (b & 0x80) == 0 {
            return Ok(l as i64);
        }
        shift += 7;
    }
    Ok((l | (u64::from(input.read_byte()?) << 56)) as i64)
}

#[cfg(test)]
thread_local! {
    /// Records the calls a test asks to watch, so that it can check where a
    /// caller resets, skips and batches (rmp #294).
    pub(crate) static BLOCK_PACKED_TRACE: std::cell::RefCell<Option<Vec<String>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn trace_block_packed(event: impl FnOnce() -> String) {
    BLOCK_PACKED_TRACE.with(|trace| {
        if let Some(events) = trace.borrow_mut().as_mut() {
            events.push(event());
        }
    });
}

/// Port of `org.apache.lucene.util.packed.BlockPackedReaderIterator`.
///
/// `I` is the type of the stream read, so that a caller reading an
/// [`IndexInput`](crate::store::IndexInput) between two resets keeps its
/// position and length through [`input`](Self::input).
pub struct BlockPackedReaderIterator<'a, I: DataInput + ?Sized = dyn DataInput> {
    input: &'a mut I,
    packed_ints_version: i32,
    value_count: i64,
    block_size: usize,
    values: Vec<i64>,
    blocks: Vec<u8>,
    off: usize,
    ord: i64,
}

impl<'a, I: DataInput + ?Sized> BlockPackedReaderIterator<'a, I> {
    /// Equivalent to `BlockPackedReaderIterator(DataInput, int, int, long)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] for a block size or a version
    /// Java refuses, or a negative value count.
    pub fn new(
        input: &'a mut I,
        packed_ints_version: i32,
        block_size: usize,
        value_count: i64,
    ) -> Result<Self> {
        // `BlockPackedReaderIterator(DataInput, int, int, long)`
        // (`BlockPackedReaderIterator.java:66-74`): only the block size is
        // checked; `reset` asserts the value count.
        PackedInts::check_block_size(block_size, MIN_BLOCK_SIZE, MAX_BLOCK_SIZE)?;
        debug_assert!(value_count >= 0);
        Ok(Self {
            input,
            packed_ints_version,
            value_count,
            block_size,
            values: vec![0i64; block_size],
            blocks: Vec::new(),
            off: block_size,
            ord: 0,
        })
    }

    /// Resets the iterator to read `value_count` values from its stream.
    ///
    /// Equivalent to `BlockPackedReaderIterator.reset(DataInput, long)`
    /// (`BlockPackedReaderIterator.java:84-91`).
    ///
    /// **Divergence from Lucene 10.5.0.** Java hands `reset` the stream to
    /// read next; its only caller, `Lucene90CompressingTermVectorsReader`,
    /// always hands it the `vectorsStream` the iterator was built over, and
    /// reads that stream itself between two resets. A Rust iterator holds the
    /// only mutable borrow of its stream, which cannot be handed to it a second
    /// time, so `reset` keeps the stream it holds and the caller reads it
    /// through [`input`](Self::input).
    pub fn reset(&mut self, value_count: i64) {
        #[cfg(test)]
        trace_block_packed(|| format!("reset({value_count})"));
        // `assert valueCount >= 0`.
        debug_assert!(value_count >= 0);
        self.value_count = value_count;
        self.off = self.block_size;
        self.ord = 0;
    }

    /// The stream this iterator reads, for the caller's own reads between two
    /// resets; see [`reset`](Self::reset).
    pub fn input(&mut self) -> &mut I {
        self.input
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<i64> {
        if self.ord == self.value_count {
            return Err(crate::store::eof_exception());
        }
        if self.off == self.block_size {
            self.refill()?;
        }
        let value = self.values[self.off];
        self.off += 1;
        self.ord += 1;
        Ok(value)
    }

    /// Reads between 1 and `count` values, the rest of the current block at
    /// most.
    ///
    /// Equivalent to `BlockPackedReaderIterator.next(int)`, whose `LongsRef`
    /// becomes the returned slice.
    ///
    /// # Errors
    ///
    /// Returns Java's `EOFException` past the last value, and propagates the
    /// errors of reading the stream.
    pub fn next_batch(&mut self, count: usize) -> Result<&[i64]> {
        #[cfg(test)]
        trace_block_packed(|| format!("next_batch({count})"));
        debug_assert!(count > 0);
        if self.ord == self.value_count {
            return Err(crate::store::eof_exception());
        }
        if self.off == self.block_size {
            self.refill()?;
        }

        let count = cmp::min(count, self.block_size - self.off);
        let count = cmp::min(count, (self.value_count - self.ord) as usize);

        let start = self.off;
        self.off += count;
        self.ord += count as i64;
        Ok(&self.values[start..start + count])
    }

    /// Skips `count` values.
    ///
    /// Equivalent to `BlockPackedReaderIterator.skip(long)`.
    ///
    /// # Errors
    ///
    /// Returns Java's `EOFException` when fewer values are left, and
    /// propagates the errors of reading the stream.
    pub fn skip(&mut self, mut count: i64) -> Result<()> {
        #[cfg(test)]
        trace_block_packed(|| format!("skip({count})"));
        debug_assert!(count >= 0);
        if self.ord + count > self.value_count || self.ord + count < 0 {
            return Err(crate::store::eof_exception());
        }

        let skip_buffer = cmp::min(count, (self.block_size - self.off) as i64);
        self.off += skip_buffer as usize;
        self.ord += skip_buffer;
        count -= skip_buffer;
        if count == 0 {
            return Ok(());
        }

        debug_assert_eq!(self.off, self.block_size);
        while count >= self.block_size as i64 {
            let token = self.input.read_byte()? as i32;
            let bits_per_value = token >> BPV_SHIFT;
            if bits_per_value > 64 {
                return Err(LuceneError::from(LuceneErrorKind::Io(
                    std::io::Error::other("Corrupted"),
                )));
            }
            if (token & MIN_VALUE_EQUALS_0) == 0 {
                read_block_packed_v_long(self.input)?;
            }
            let block_bytes = Format::Packed.byte_count(
                self.packed_ints_version,
                self.block_size as i32,
                bits_per_value,
            )?;
            self.skip_bytes(block_bytes)?;
            self.ord += self.block_size as i64;
            count -= self.block_size as i64;
        }
        if count == 0 {
            return Ok(());
        }

        // 3. skip last values
        debug_assert!(count < self.block_size as i64);
        self.refill()?;
        self.ord += count;
        self.off += count as usize;
        Ok(())
    }

    fn skip_bytes(&mut self, count: i64) -> Result<()> {
        let mut skipped: i64 = 0;
        while skipped < count {
            let to_skip = cmp::min(self.blocks.len().max(1), (count - skipped) as usize);
            if self.blocks.len() < to_skip {
                self.blocks.resize(to_skip, 0);
            }
            self.input.read_bytes(Some(&mut self.blocks), 0, to_skip)?;
            skipped += to_skip as i64;
        }
        Ok(())
    }

    fn refill(&mut self) -> Result<()> {
        let token = self.input.read_byte()? as i32;
        let min_equals_0 = (token & MIN_VALUE_EQUALS_0) != 0;
        let bits_per_value = token >> BPV_SHIFT;
        // `throw new IOException("Corrupted")` (`BlockPackedReaderIterator.java:168-170`).
        if bits_per_value > 64 {
            return Err(LuceneError::from(LuceneErrorKind::Io(
                std::io::Error::other("Corrupted"),
            )));
        }

        let min_value = if min_equals_0 {
            0i64
        } else {
            let encoded = read_block_packed_v_long(self.input)?.wrapping_add(1);
            BitUtil::zig_zag_decode_long(encoded)
        };
        debug_assert!(min_equals_0 || min_value != 0);

        if bits_per_value == 0 {
            let value_count =
                cmp::min(self.value_count - self.ord, self.block_size as i64) as usize;
            self.values[..value_count].fill(min_value);
        } else {
            let decoder = BulkOperationPacked::new(bits_per_value as usize)?;
            let iterations = self.block_size / decoder.byte_value_count();
            let blocks_size = iterations * decoder.byte_block_count();
            if self.blocks.len() < blocks_size {
                self.blocks.resize(blocks_size, 0);
            }

            let value_count =
                cmp::min(self.value_count - self.ord, self.block_size as i64) as usize;
            let blocks_count = Format::Packed.byte_count(
                self.packed_ints_version,
                value_count as i32,
                bits_per_value,
            )? as usize;
            self.input
                .read_bytes(Some(&mut self.blocks), 0, blocks_count)?;

            decoder.decode_byte_blocks_to_longs(
                &self.blocks,
                0,
                &mut self.values,
                0,
                iterations,
            )?;

            if min_value != 0 {
                // `values[i] += minValue` on `long`s in Java
                // (`BlockPackedReaderIterator.refill`), which wraps. Both the
                // decoded value and the block minimum come off disk — a corrupt
                // block header can pair a large `bitsPerValue` with an extreme
                // zig-zag minimum — so the sum has to wrap here too rather than
                // abort a debug build on bytes Lucene decodes without complaint.
                for value in &mut self.values[..value_count] {
                    *value = value.wrapping_add(min_value);
                }
            }
        }

        self.off = 0;
        Ok(())
    }

    /// The number of values read or skipped so far.
    ///
    /// Equivalent to `BlockPackedReaderIterator.ord()`.
    pub fn ord(&self) -> i64 {
        #[cfg(test)]
        trace_block_packed(|| "ord".to_string());
        self.ord
    }
}

// -----------------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        ByteArrayDataInput, ByteBuffersDataOutput, ByteBuffersIndexOutput, VecDataOutput,
    };

    fn lcg_next(state: &mut u64) -> u64 {
        *state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        *state
    }

    fn random_values(max_value: i64, count: usize, seed: u64) -> Vec<i64> {
        let mut state = seed;
        let range = if max_value == i64::MAX {
            u64::MAX
        } else {
            (max_value as u64).wrapping_add(1)
        };
        (0..count)
            .map(|_| {
                let v = lcg_next(&mut state);
                if range == u64::MAX {
                    v as i64
                } else {
                    (v % range) as i64
                }
            })
            .collect()
    }

    fn monotonic_values(count: usize, seed: u64) -> Vec<i64> {
        let mut state = seed;
        let mut prev = 0i64;
        (0..count)
            .map(|_| {
                let inc = (lcg_next(&mut state) % 1024) as i64;
                prev = prev.saturating_add(inc);
                prev
            })
            .collect()
    }

    #[test]
    fn direct_writer_reader_all_supported_bit_widths() {
        for &bpv in SUPPORTED_BITS_PER_VALUE {
            let max_value = PackedInts::max_value(bpv);
            for &count in &[0usize, 1, 64, 100, 1000] {
                let values = random_values(max_value, count, bpv as u64 * 31 + count as u64);
                let mut out = VecDataOutput::new();
                let mut writer = DirectWriter::new(&mut out, count as i64, bpv).unwrap();
                for &v in &values {
                    writer.add(v).unwrap();
                }
                writer.finish().unwrap();

                let bytes = out.into_inner();
                let reader = DirectReader::new(bytes, bpv).unwrap();
                for (i, &expected) in values.iter().enumerate() {
                    assert_eq!(
                        reader.get(i as i64),
                        expected,
                        "mismatch for bpv={bpv}, count={count}, index={i}"
                    );
                }
            }
        }
    }

    /// rmp #768: a reader over the mapped bytes answers every index, those past
    /// the end included, as the reader over the input alone, and once the
    /// mapping is closed it fails like it.
    #[test]
    fn direct_reader_over_a_segment_equals_the_one_over_its_input() {
        use crate::store::mmap::MMapDirectory;
        use crate::store::{Directory, IOContext};

        let temp = tempfile::tempdir().unwrap();
        let dir = MMapDirectory::open(temp.path().canonicalize().unwrap()).unwrap();
        let context: &dyn IOContext = &*crate::store::DEFAULT_IO_CONTEXT;
        for &bpv in SUPPORTED_BITS_PER_VALUE {
            let count = 150i64;
            let values = random_values(PackedInts::max_value(bpv), count as usize, bpv as u64);
            let name = format!("values_{bpv}");
            let mut out = dir.create_output(&name, context).unwrap();
            out.write_byte(0x5A).unwrap();
            let mut writer = DirectWriter::new(&mut *out, count, bpv).unwrap();
            for &v in &values {
                writer.add(v).unwrap();
            }
            writer.finish().unwrap();
            out.close().unwrap();

            let mut data = dir.open_input(&name, context).unwrap();
            let length = data.length() - 1;
            let segment = data
                .as_memory_segment_access_input()
                .unwrap()
                .segment_slice_or_null(1, length)
                .unwrap();
            assert!(segment.is_some());
            let input = shared_random_access_input(data.random_access_slice(1, length).unwrap());
            let plain = DirectReader::with_random_access(Arc::clone(&input), bpv, 0).unwrap();
            let mapped = DirectReader::with_random_access(input, bpv, 0)
                .unwrap()
                .with_segment(segment);
            let answer = |reader: &DirectReader, index: i64| {
                reader.get_checked(index).map_err(|e| e.to_string())
            };
            for (i, &expected) in values.iter().enumerate() {
                assert_eq!(
                    answer(&mapped, i as i64),
                    Ok(expected),
                    "bpv {bpv} index {i}"
                );
            }
            for index in (-3..0).chain(0..count + 200) {
                assert_eq!(
                    answer(&mapped, index),
                    answer(&plain, index),
                    "bpv {bpv} index {index}"
                );
            }
            // #786: a run read in one call is the values read one by one, up to
            // the first that fails.
            for start in [-1, 0, 3, count - 64, count + 180, 8 * length + 8] {
                for reader in [&mapped, &plain] {
                    let expected: std::result::Result<Vec<i64>, String> =
                        (start..start + 67).map(|i| answer(&plain, i)).collect();
                    let mut run = vec![0i64; 67];
                    let filled = reader.fill_checked(start, &mut run);
                    assert_eq!(
                        filled.map(|()| run).map_err(|e| e.to_string()),
                        expected,
                        "bpv {bpv} run from {start}"
                    );
                }
            }
            assert!(answer(&mapped, 8 * length + 8).is_err());
            data.close().unwrap();
            assert!(answer(&mapped, 0).is_err(), "bpv {bpv}: read after close");
            assert_eq!(answer(&mapped, 0), answer(&plain, 0));
        }
    }

    /// `return allValuesZero ? Meta.SINGLE_ZERO_BLOCK : meta`
    /// (`DirectMonotonicReader.java:82`): blocks whose `min`, `avg` and `bpv`
    /// are all zero load as the single zero block whatever their offsets, and
    /// the vectors that held them are cut down to its one entry.
    #[test]
    fn direct_monotonic_all_zero_blocks_load_as_the_single_zero_block() {
        for num_blocks in [1usize, 3] {
            let mut meta_out = ByteBuffersIndexOutput::new(
                crate::store::ByteBuffersDataOutput::new(),
                "meta",
                "meta",
            );
            for block in 0..num_blocks {
                meta_out.write_long(0).unwrap();
                meta_out.write_int(0).unwrap();
                meta_out.write_long(7 + block as i64).unwrap();
                meta_out.write_byte(0).unwrap();
            }
            let meta_bytes = meta_out.to_array_copy().unwrap();
            let mut meta_input = ByteArrayDataInput::new(&meta_bytes);
            // Block shift 2: four values per block.
            let meta =
                DirectMonotonicMeta::load(&mut meta_input, 4 * num_blocks as i64, 2).unwrap();
            assert_eq!(
                format!("{meta:?}"),
                format!("{:?}", DirectMonotonicMeta::single_zero_block())
            );
            assert_eq!(meta.offsets, vec![0]);
            assert_eq!(
                [
                    meta.mins.capacity(),
                    meta.avgs.capacity(),
                    meta.offsets.capacity(),
                    meta.bpvs.capacity()
                ],
                [1, 1, 1, 1]
            );
        }
    }

    /// A count the input cannot back still fails on the input's end, as it did
    /// before each array was reserved at the block count.
    #[test]
    fn direct_monotonic_corrupt_count_fails_on_the_input_end() {
        let bytes = [0u8; 21];
        let mut meta_input = ByteArrayDataInput::new(&bytes);
        assert!(DirectMonotonicMeta::load(&mut meta_input, i64::from(i32::MAX) << 2, 2).is_err());
    }

    #[test]
    fn direct_monotonic_round_trip() {
        for &block_shift in &[3i32, 6, 10] {
            for &count in &[0usize, 1, 64, 100, 1000] {
                let values = monotonic_values(count, block_shift as u64 * 17 + count as u64);

                let mut meta_out = ByteBuffersIndexOutput::new(
                    crate::store::ByteBuffersDataOutput::new(),
                    "meta",
                    "meta",
                );
                let mut data_out = ByteBuffersIndexOutput::new(
                    crate::store::ByteBuffersDataOutput::new(),
                    "data",
                    "data",
                );

                {
                    let mut writer = DirectMonotonicWriter::new(
                        &mut meta_out,
                        &mut data_out,
                        count as i64,
                        block_shift,
                    )
                    .unwrap();
                    for &v in &values {
                        writer.add(v).unwrap();
                    }
                    writer.finish().unwrap();
                }

                let meta_bytes = meta_out.to_array_copy().unwrap();
                let data_bytes = data_out.to_array_copy().unwrap();

                let mut meta_input = ByteArrayDataInput::new(&meta_bytes);
                let meta =
                    DirectMonotonicMeta::load(&mut meta_input, count as i64, block_shift).unwrap();
                let reader = DirectMonotonicReader::new(meta, data_bytes).unwrap();

                for (i, &expected) in values.iter().enumerate() {
                    assert_eq!(
                        reader.get(i as i64),
                        expected,
                        "monotonic mismatch for block_shift={block_shift}, count={count}, index={i}"
                    );
                }
            }
        }
    }

    /// Writes `values` with `DirectMonotonicWriter` and returns the metadata
    /// and the encoded blocks.
    fn write_monotonic(values: &[i64], block_shift: i32) -> (DirectMonotonicMeta, Vec<u8>) {
        let mut meta_out =
            ByteBuffersIndexOutput::new(crate::store::ByteBuffersDataOutput::new(), "meta", "meta");
        let mut data_out =
            ByteBuffersIndexOutput::new(crate::store::ByteBuffersDataOutput::new(), "data", "data");
        {
            let mut writer = DirectMonotonicWriter::new(
                &mut meta_out,
                &mut data_out,
                values.len() as i64,
                block_shift,
            )
            .unwrap();
            for &v in values {
                writer.add(v).unwrap();
            }
            writer.finish().unwrap();
        }
        let meta_bytes = meta_out.to_array_copy().unwrap();
        let mut meta_input = ByteArrayDataInput::new(&meta_bytes);
        let meta =
            DirectMonotonicMeta::load(&mut meta_input, values.len() as i64, block_shift).unwrap();
        (meta, data_out.to_array_copy().unwrap())
    }

    /// `DirectMonotonicReader.getInstance(meta, data)` keeps references to the
    /// meta's arrays (`DirectMonotonicReader.java:92-109`), and its owners
    /// (`FieldsIndexReader.java:89-90, 110-111`,
    /// `Lucene90DocValuesProducer.java:1594-1600`) build reader after reader
    /// over one meta: every reader shares the meta it was given, none copies
    /// it, and each answers the values the meta describes.
    #[test]
    fn direct_monotonic_readers_share_their_meta() {
        let values: Vec<i64> = (0..300i64).map(|i| i * 5 + (i % 3)).collect();
        let (meta, data) = write_monotonic(&values, 6);
        let meta = Arc::new(meta);
        let first = DirectMonotonicReader::new(Arc::clone(&meta), data.clone()).unwrap();
        let second = DirectMonotonicReader::new(Arc::clone(&meta), data).unwrap();
        assert_eq!(
            Arc::strong_count(&meta),
            3,
            "both readers hold the one meta"
        );
        assert!(Arc::ptr_eq(&first.meta, &meta) && Arc::ptr_eq(&second.meta, &meta));
        for (i, &value) in values.iter().enumerate() {
            assert_eq!(first.get_checked(i as i64).unwrap(), value);
            assert_eq!(second.get_checked(i as i64).unwrap(), value);
        }
    }

    /// `binarySearch(0, Long.MAX_VALUE, 9)` over ten values written with
    /// `blockShift = 2` probes an index whose block number,
    /// `index >>> blockShift`, is past an `int`: `getBounds` throws
    /// `java.lang.ArithmeticException: integer overflow` from
    /// `Math.toIntExact` (`DirectMonotonicReader.java:144`), observed with the
    /// 10.5.0 oracle (`PassAOracle`, section 6), which also answers `3` for
    /// `binarySearch(0, 10, 9)`.
    #[test]
    fn binary_search_past_an_int_block_is_an_integer_overflow() {
        let values: Vec<i64> = (0..10i64).map(|i| i * 3).collect();
        let (meta, data) = write_monotonic(&values, 2);
        let reader = DirectMonotonicReader::new(meta, data).unwrap();
        assert_eq!(reader.binary_search(0, 10, 9).unwrap(), 3);
        let error = reader.binary_search(0, i64::MAX, 9).unwrap_err();
        assert!(
            matches!(&error.kind, LuceneErrorKind::Arithmetic(m) if m == "integer overflow"),
            "{error:?}"
        );
    }

    /// The merge instance takes its width, base offset and value count as
    /// given, off disk, without validating them, as
    /// `DirectReader.getMergeInstance` does; its buffer fill then computes
    /// with Java's `long`/`int` arithmetic, which wraps, and Java's masked
    /// shifts (`DirectReader.java:128-185`). Every `i8` width a block header can
    /// carry, at extreme offsets, counts and indexes, must answer a value or an
    /// error, never abort — the shapes `fuzz_doc_values`'s hostile-metadata
    /// sweep reached.
    #[test]
    fn merge_instance_survives_every_width_offset_and_index_off_disk() {
        let data = vec![0xA5u8; 4096];
        let shapes: [(i64, i64); 6] = [
            (0, 1_000),
            (0, i64::MAX),
            (i64::MAX, 1_000),
            (i64::MIN, 1_000),
            (-8, 300),
            (0, i64::MIN + 5),
        ];
        let indexes = [
            0,
            1,
            127,
            128,
            999,
            i64::MAX - 1,
            i64::MAX - 128,
            i64::MIN,
            -1,
        ];
        let mut answered = 0;
        for bits_per_value in i8::MIN..=i8::MAX {
            for (base_offset, num_values) in shapes {
                let input = ByteBuffersIndexInput::new(
                    ByteBuffersDataInput::new(vec![data.clone()]).unwrap(),
                    "merge-instance",
                );
                let merge = DirectReader::get_merge_instance(
                    shared_random_access_input(Box::new(input)),
                    i32::from(bits_per_value),
                    base_offset,
                    num_values,
                );
                // Java's `assert index < numValues` is kept; respect it.
                for index in indexes.into_iter().filter(|&index| index < num_values) {
                    if merge.get_checked(index).is_ok() {
                        answered += 1;
                    }
                }
            }
        }
        assert!(answered > 0, "the valid shapes must still decode");
    }

    /// rmp #295: the direct readers can be built once and kept by a value
    /// that must be `Send + Sync`, as the stored-fields `FieldsIndexReader`
    /// keeps its `docs` and `startPointers` (`FieldsIndexReader.java:46`); and
    /// a monotonic reader shared between threads answers each of them exactly
    /// as it answers one.
    #[test]
    fn direct_readers_are_send_and_sync_and_answer_every_thread_alike() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<DirectReader>();
        assert_send_sync::<DirectReaderMergeInstance>();
        assert_send_sync::<DirectMonotonicReader>();

        let values: Vec<i64> = (0..4096i64).map(|i| i * 8 + (i % 7)).collect();
        let (meta, data) = write_monotonic(&values, 7);
        let reader = DirectMonotonicReader::new(meta, data).unwrap();
        std::thread::scope(|scope| {
            for t in 0..4i64 {
                let reader = &reader;
                let values = &values;
                scope.spawn(move || {
                    for i in (t..values.len() as i64).step_by(3) {
                        assert_eq!(reader.get_checked(i).unwrap(), values[i as usize]);
                        assert_eq!(
                            reader
                                .binary_search(0, values.len() as i64, values[i as usize])
                                .unwrap(),
                            i
                        );
                    }
                });
            }
        });
    }

    /// `SharedDirectMonotonicReader` answers every index exactly as
    /// `DirectMonotonicReader` does over the same encoding: at every width
    /// `DirectWriter` supports, for an all-zero field (`SINGLE_ZERO_BLOCK`), a
    /// constant one, and random monotonic fields over several block sizes.
    #[test]
    fn shared_direct_monotonic_reader_matches_direct_monotonic_reader() {
        let compare = |values: &[i64], block_shift: i32, widths: &mut BTreeSet<i8>| {
            let (meta, data) = write_monotonic(values, block_shift);
            widths.extend(meta.bpvs.iter().copied());
            let reference = DirectMonotonicReader::new(meta.clone(), data.clone()).unwrap();
            let shared = SharedDirectMonotonicReader::new(meta, Arc::from(data)).unwrap();
            for i in 0..values.len() as i64 {
                assert_eq!(
                    shared.get_checked(i).unwrap(),
                    reference.get(i),
                    "index {i}"
                );
                assert_eq!(shared.get(i), values[i as usize], "index {i}");
            }
        };
        use std::collections::BTreeSet;
        let mut widths = BTreeSet::new();
        // Two blocks of 16 values; inside each block the first value is the
        // block's base and the other fifteen sit `m` above it, which leaves
        // residuals spanning about `m` around the block's linear fit.
        for bits in 1..=61u32 {
            let m = (1i64 << bits) - 1;
            let values: Vec<i64> = (0..32i64)
                .map(|i| (i / 16) * (m + 1) + if i % 16 == 0 { 0 } else { m })
                .collect();
            compare(&values, 4, &mut widths);
        }
        let supported: BTreeSet<i8> = [1i8, 2, 4, 8, 12, 16, 20, 24, 28, 32, 40, 48, 56, 64]
            .into_iter()
            .collect();
        assert_eq!(
            widths, supported,
            "every width DirectWriter supports was encoded"
        );

        let mut zero_widths = BTreeSet::new();
        compare(&[0i64; 100], 4, &mut zero_widths);
        compare(&[42i64; 100], 4, &mut zero_widths);
        assert_eq!(zero_widths, BTreeSet::from([0i8]), "zero-width blocks");
        for &block_shift in &[2i32, 6, 10] {
            for &count in &[1usize, 100, 3000] {
                let values = monotonic_values(count, block_shift as u64 * 31 + count as u64);
                compare(&values, block_shift, &mut widths);
            }
        }
    }

    #[test]
    fn direct_monotonic_constant_and_zero() {
        let cases = [&[0i64; 0][..], &[42i64; 100][..], &[0i64; 1000][..]];
        for values in cases {
            let count = values.len();
            let block_shift = 4i32;

            let mut meta_out = ByteBuffersIndexOutput::new(
                crate::store::ByteBuffersDataOutput::new(),
                "meta",
                "meta",
            );
            let mut data_out = ByteBuffersIndexOutput::new(
                crate::store::ByteBuffersDataOutput::new(),
                "data",
                "data",
            );

            {
                let mut writer = DirectMonotonicWriter::new(
                    &mut meta_out,
                    &mut data_out,
                    count as i64,
                    block_shift,
                )
                .unwrap();
                for &v in values {
                    writer.add(v).unwrap();
                }
                writer.finish().unwrap();
            }

            let meta_bytes = meta_out.to_array_copy().unwrap();
            let data_bytes = data_out.to_array_copy().unwrap();

            let mut meta_input = ByteArrayDataInput::new(&meta_bytes);
            let meta =
                DirectMonotonicMeta::load(&mut meta_input, count as i64, block_shift).unwrap();
            let reader = DirectMonotonicReader::new(meta, data_bytes).unwrap();

            for (i, &expected) in values.iter().enumerate() {
                assert_eq!(reader.get(i as i64), expected);
            }
        }
    }

    #[test]
    fn block_packed_round_trip_various_patterns() {
        for &block_size in &[64usize, 128, 256] {
            for &count in &[0usize, 1, 64, 100, 1000] {
                let seed = block_size as u64 * 7 + count as u64;
                let values = random_values(i64::MAX, count, seed);

                let mut out = VecDataOutput::new();
                {
                    let mut writer = BlockPackedWriter::new(&mut out, block_size).unwrap();
                    for &v in &values {
                        writer.add(v).unwrap();
                    }
                    writer.finish().unwrap();
                }

                let bytes = out.into_inner();
                let mut input = ByteArrayDataInput::new(&bytes);
                let mut iter = BlockPackedReaderIterator::new(
                    &mut input,
                    PackedInts::VERSION_CURRENT,
                    block_size,
                    count as i64,
                )
                .unwrap();

                for (i, &expected) in values.iter().enumerate() {
                    assert_eq!(
                        iter.next().unwrap(),
                        expected,
                        "block-packed mismatch for block_size={block_size}, count={count}, index={i}"
                    );
                }
            }
        }
    }

    #[test]
    fn block_packed_batch_and_skip() {
        let block_size = 128usize;
        let count = 1000usize;
        let values = random_values(i64::MAX, count, 12345);

        let mut out = VecDataOutput::new();
        {
            let mut writer = BlockPackedWriter::new(&mut out, block_size).unwrap();
            for &v in &values {
                writer.add(v).unwrap();
            }
            writer.finish().unwrap();
        }

        let bytes = out.into_inner();
        let mut input = ByteArrayDataInput::new(&bytes);
        let mut iter = BlockPackedReaderIterator::new(
            &mut input,
            PackedInts::VERSION_CURRENT,
            block_size,
            count as i64,
        )
        .unwrap();

        let mut decoded = Vec::with_capacity(count);
        // read first 50 via next()
        for _ in 0..50 {
            decoded.push(iter.next().unwrap());
        }
        // skip 200 values
        iter.skip(200).unwrap();
        // read next 150 via batches of up to 37
        while decoded.len() < 50 + 150 {
            let needed = 50 + 150 - decoded.len();
            let batch = iter.next_batch(needed.min(37)).unwrap();
            decoded.extend_from_slice(batch);
        }
        // skip remaining
        iter.skip((count - iter.ord() as usize) as i64).unwrap();

        assert_eq!(&decoded[..50], &values[..50]);
        assert_eq!(&decoded[50..], &values[250..250 + decoded.len() - 50]);
    }

    #[test]
    fn block_packed_small_deltas_and_min_optimisation() {
        let block_size = 64usize;
        let count = 500usize;
        let base = 1_000_000i64;
        let values: Vec<i64> = (0..count).map(|i| base + (i % 17) as i64).collect();

        let mut out = VecDataOutput::new();
        {
            let mut writer = BlockPackedWriter::new(&mut out, block_size).unwrap();
            for &v in &values {
                writer.add(v).unwrap();
            }
            writer.finish().unwrap();
        }

        let bytes = out.into_inner();
        let mut input = ByteArrayDataInput::new(&bytes);
        let mut iter = BlockPackedReaderIterator::new(
            &mut input,
            PackedInts::VERSION_CURRENT,
            block_size,
            count as i64,
        )
        .unwrap();

        for (i, &expected) in values.iter().enumerate() {
            assert_eq!(iter.next().unwrap(), expected, "index={i}");
        }
    }

    #[test]
    fn block_packed_negative_values_and_long_min() {
        let block_size = 64usize;
        let values: Vec<i64> = vec![
            i64::MIN,
            i64::MIN + 1,
            i64::MIN + 2,
            -1000,
            -1,
            0,
            1,
            1000,
            i64::MAX - 1,
            i64::MAX,
        ];

        let mut out = VecDataOutput::new();
        {
            let mut writer = BlockPackedWriter::new(&mut out, block_size).unwrap();
            for &v in &values {
                writer.add(v).unwrap();
            }
            writer.finish().unwrap();
        }

        let bytes = out.into_inner();
        let mut input = ByteArrayDataInput::new(&bytes);
        let mut iter = BlockPackedReaderIterator::new(
            &mut input,
            PackedInts::VERSION_CURRENT,
            block_size,
            values.len() as i64,
        )
        .unwrap();

        for (i, &expected) in values.iter().enumerate() {
            assert_eq!(iter.next().unwrap(), expected, "index={i}");
        }
    }

    #[test]
    fn packed_ints_helpers() {
        assert_eq!(PackedInts::bits_required(0).unwrap(), 1);
        assert_eq!(PackedInts::bits_required(1).unwrap(), 1);
        assert_eq!(PackedInts::bits_required(255).unwrap(), 8);
        assert_eq!(PackedInts::bits_required(256).unwrap(), 9);

        assert_eq!(DirectWriter::bits_required(100).unwrap(), 8);
        assert_eq!(DirectWriter::bits_required(256).unwrap(), 12);
        assert_eq!(DirectWriter::bits_required(i64::MAX).unwrap(), 64);

        assert_eq!(PackedInts::max_value(8), 255);
        assert_eq!(PackedInts::max_value(64), i64::MAX);

        assert_eq!(Format::Packed.byte_count(2, 10, 12).unwrap(), 15);
    }

    // -- Corrupt input ------------------------------------------------------

    #[test]
    fn a_block_packed_v_long_never_reads_past_nine_bytes() {
        // `BlockPackedReaderIterator.readVLong` reads eight groups of seven
        // bits and then one final byte at bit 56. A stream of continuation
        // bytes must stop there rather than shifting past the width of the
        // type, which Java leaves undefined and Rust aborts on.
        let input_src = vec![0xFF; 64];
        let mut input = ByteArrayDataInput::new(&input_src);
        let value = read_block_packed_v_long(&mut input).expect("nine bytes are always available");
        assert_eq!(
            input.position(),
            9,
            "exactly nine bytes may be consumed, whatever the stream holds"
        );
        assert_eq!(value, -1, "the ninth byte contributes its full eight bits");
    }

    #[test]
    fn a_block_packed_v_long_round_trips_every_width() {
        for value in [
            0i64,
            1,
            127,
            128,
            16_383,
            16_384,
            i64::from(i32::MAX),
            1 << 40,
            1 << 55,
            1 << 56,
            i64::MAX,
            -1,
            i64::MIN,
        ] {
            let mut out = ByteBuffersDataOutput::new();
            write_block_packed_v_long(&mut out, value).expect("write");
            let bytes = out.to_array_copy().unwrap();
            assert!(bytes.len() <= 9, "{value} took {} bytes", bytes.len());
            let mut input = ByteArrayDataInput::new(&bytes);
            assert_eq!(
                read_block_packed_v_long(&mut input).expect("read"),
                value,
                "value {value}"
            );
        }
    }

    #[test]
    fn a_direct_reader_reports_a_read_past_its_block() {
        let mut out = ByteBuffersDataOutput::new();
        let mut writer = DirectWriter::new(&mut out, 4, 8).expect("writer");
        for value in 0..4i64 {
            writer.add(value).expect("add");
        }
        writer.finish().expect("finish");
        let reader = DirectReader::new(out.to_array_copy().unwrap(), 8).expect("reader");
        assert_eq!(reader.get_checked(3).expect("in range"), 3);
        assert!(
            reader.get_checked(1_000_000).is_err(),
            "an index the block cannot hold must be an error, not a panic"
        );
    }
}
