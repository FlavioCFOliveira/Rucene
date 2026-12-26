//! Low-level data I/O traits ported from `org.apache.lucene.store`.
//!
//! `DataInput` and `DataOutput` define the primitive Lucene data types and
//! variable-length encodings. Byte order is little-endian, matching Apache
//! Lucene Core 10.6.1.

#![deny(unsafe_code)]

pub mod exceptions;
pub mod java_nio_file;
pub mod lock_stress_test;
pub mod lock_validating_directory_wrapper;
pub mod lock_verify_server;
#[cfg(feature = "mmap")]
pub mod memory_segment;
#[cfg(feature = "mmap")]
pub mod memory_segment_index_input;
#[cfg(feature = "mmap")]
pub mod memory_segment_index_input_provider;
#[cfg(feature = "mmap")]
pub mod mmap;
#[cfg(feature = "mmap")]
pub mod native_access;
pub mod rate_limited_index_output;
pub mod sleeping_lock_wrapper;
pub mod verifying_lock_factory;

pub use exceptions::{
    AlreadyClosedException, LockObtainFailedException, LockReleaseFailedException,
};
pub use lock_stress_test::LockStressTest;
pub use lock_validating_directory_wrapper::LockValidatingDirectoryWrapper;
pub use lock_verify_server::LockVerifyServer;
#[cfg(feature = "mmap")]
pub use memory_segment::{Arena, MemorySegment, RefCountedSharedArena, Scope};
#[cfg(feature = "mmap")]
pub use memory_segment_index_input::{
    MemorySegmentAccessInput, MemorySegmentIndexInput, ToReadAdvice,
};
#[cfg(feature = "mmap")]
pub use memory_segment_index_input_provider::MemorySegmentIndexInputProvider;
#[cfg(feature = "mmap")]
pub use native_access::{NativeAccess, PosixNativeAccess};
pub use rate_limited_index_output::RateLimitedIndexOutput;
pub use sleeping_lock_wrapper::SleepingLockWrapper;
pub use verifying_lock_factory::VerifyingLockFactory;

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    io::{self, Read, Write},
    sync::{
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::SystemTime,
};

use crc32fast;

use self::java_nio_file as nio;
use self::java_nio_file::file_time_to_string;
use crate::{
    error::{LuceneError, LuceneErrorKind, Result},
    util::java_collections::{
        JavaHashSet, JavaOrderedMap, JavaOrderedSet, JavaStringMap, JavaStringSet,
    },
    util::BitUtil,
};

/// Buffer size used by [`DataOutput::copy_bytes`].
const COPY_BUFFER_SIZE: usize = 16 * 1024;

/// Canonical NaN bit pattern used by Java's `Float.floatToIntBits`.
const CANONICAL_FLOAT_NAN_BITS: u32 = 0x7fc0_0000;
/// Canonical NaN bit pattern used by Java's `Double.doubleToLongBits`.
const CANONICAL_DOUBLE_NAN_BITS: u64 = 0x7ff8_0000_0000_0000;

/// Returns the integer bit pattern for a `f32`, canonicalizing NaN to match
/// Java's `Float.floatToIntBits`.
fn float_to_int_bits(value: f32) -> u32 {
    if value.is_nan() {
        CANONICAL_FLOAT_NAN_BITS
    } else {
        value.to_bits()
    }
}

/// Returns the integer bit pattern for a `f64`, canonicalizing NaN to match
/// Java's `Double.doubleToLongBits`.
fn double_to_long_bits(value: f64) -> u64 {
    if value.is_nan() {
        CANONICAL_DOUBLE_NAN_BITS
    } else {
        value.to_bits()
    }
}

/// The array a Java `read*(T[] dst, …)` method dereferences: `None` stands
/// for Java's `null`, which raises `NullPointerException` where Java first
/// touches the array (`dst.length`, `System.arraycopy`, `MemorySegment.copy`).
///
/// # Errors
///
/// `NullPointerException` for `None`.
pub fn require_array<T>(array: Option<&mut [T]>) -> Result<&mut [T]> {
    array.ok_or_else(LuceneError::null_pointer)
}

/// `in.readBytes(b, offset, len)` with Java's `int` arguments: the plain
/// [`DataInput::read_bytes`] when both are non-negative, else the input's
/// [`DataInput::read_bytes_out_of_range`].
///
/// # Errors
///
/// What the input raises.
pub fn read_bytes_java(
    input: &mut (impl DataInput + ?Sized),
    b: &mut [u8],
    offset: i32,
    len: i32,
) -> Result<()> {
    if offset >= 0 && len >= 0 {
        input.read_bytes(Some(b), offset as usize, len as usize)
    } else {
        input.read_bytes_out_of_range(b, offset, len)
    }
}

/// `in.readInts(dst, offset, length)` with Java's `int` arguments: the plain
/// [`DataInput::read_ints`] when they name a range of `dst`, else the input's
/// [`DataInput::read_ints_out_of_range`].
///
/// # Errors
///
/// What the input raises.
pub(crate) fn read_ints_java(
    input: &mut (impl DataInput + ?Sized),
    dst: &mut [i32],
    offset: i32,
    length: i32,
) -> Result<()> {
    if offset >= 0 && length >= 0 && i64::from(offset) + i64::from(length) <= dst.len() as i64 {
        input.read_ints(Some(dst), offset as usize, length as usize)
    } else {
        input.read_ints_out_of_range(dst, offset, length)
    }
}

/// The `IndexOutOfBoundsException` of `Objects.checkFromIndexSize(offset,
/// len, length)`: `Range [offset, offset + len) out of bounds for length
/// length`.
pub(crate) fn check_from_index_size_ioobe(offset: i32, len: i32, length: usize) -> LuceneError {
    LuceneError::from(LuceneErrorKind::Unchecked {
        class: "java.lang.IndexOutOfBoundsException",
        message: Some(format!(
            "Range [{offset}, {offset} + {len}) out of bounds for length {length}"
        )),
        cause: None,
    })
}

/// `new EOFException()`: Java's end-of-file exception with a `null` message.
pub(crate) fn eof_exception() -> LuceneError {
    LuceneError::from(LuceneErrorKind::Io(
        crate::store::java_nio_file::JavaIoException::new(
            crate::store::java_nio_file::EOF_EXCEPTION,
            None,
        )
        .into_io_error(),
    ))
}

/// The JVM's `IndexOutOfBoundsException` with a `null` message, which the
/// absolute `ByteBuffer` getters (`get(int)`, `getShort(int)`, ...) throw for
/// an index past the limit.
pub(crate) fn index_out_of_bounds_no_message() -> LuceneError {
    LuceneError::from(LuceneErrorKind::Unchecked {
        class: "java.lang.IndexOutOfBoundsException",
        message: None,
        cause: None,
    })
}

/// The JVM's `ArrayIndexOutOfBoundsException` for `array[index]` on an array
/// of `length` elements: `Index <index> out of bounds for length <length>`.
pub(crate) fn array_index_out_of_bounds(index: i64, length: usize) -> LuceneError {
    LuceneError::unchecked(
        "java.lang.ArrayIndexOutOfBoundsException",
        format!("Index {index} out of bounds for length {length}"),
    )
}

/// Copies `src` into `dst[offset..]`, with the destination check of the bulk
/// `ByteBuffer.get(..., byte[] dst, int offset, int length)` and of
/// `InputStream.read(byte[], int, int)`: `Objects.checkFromIndexSize(offset,
/// length, dst.length)`, an `IndexOutOfBoundsException` when the range does
/// not fit.
pub(crate) fn copy_into_checked(dst: &mut [u8], offset: usize, src: &[u8]) -> Result<()> {
    let len = src.len();
    if offset > dst.len() || len > dst.len() - offset {
        return Err(check_from_index_size_ioobe(
            offset as i32,
            len as i32,
            dst.len(),
        ));
    }
    dst[offset..offset + len].copy_from_slice(src);
    Ok(())
}

/// Abstract base trait for reading Lucene's low-level data types.
///
/// Equivalent to `org.apache.lucene.store.DataInput`. Implementations are not
/// thread-safe; each thread must use its own instance.
pub trait DataInput {
    /// Reads and returns a single byte.
    fn read_byte(&mut self) -> Result<u8>;

    /// Java's `toString()` of this input, which an exception quotes as its
    /// resource: `CorruptIndexException(String, DataInput)` and the
    /// `IndexFormatTooOldException` / `IndexFormatTooNewException`
    /// constructors that take a `DataInput` all use `Objects.toString(in)`.
    ///
    /// Every [`IndexInput`] returns its resource description, which is what
    /// Java's `IndexInput.toString()` returns, and every other input the
    /// `toString()` of its Java class.
    ///
    /// **This has no counterpart in Lucene 10.6.1.** It stands for the
    /// `toString()` every Java object inherits; Rust has no such method on a
    /// trait object, so the trait carries it. It has no default, so that every
    /// input states the text of its Java class rather than inherit one.
    ///
    /// The text is lent when the input holds it, as Java's
    /// `IndexInput.toString()` returns the `resourceDescription` field itself
    /// (`IndexInput.java:98-100`), and owned when it is built per call, as a
    /// `toString()` that concatenates builds a new `String`.
    fn to_java_string(&self) -> std::borrow::Cow<'_, str>;

    /// Reads `len` bytes into `b[offset..offset + len]`.
    ///
    /// Equivalent to `DataInput.readBytes(byte[], int, int)`. `b` is `None`
    /// for Java's `null` array, which raises `NullPointerException` (see
    /// [`require_array`]); this holds for every array-taking `read*` method.
    fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()>;

    /// Reads `len` bytes into `b[offset..offset + len]`.
    ///
    /// The `use_buffer` parameter is a hint that callers may ignore in the
    /// default implementation. Subclasses that perform their own buffering can
    /// override this method to bypass internal buffers.
    fn read_bytes_buffered(
        &mut self,
        b: Option<&mut [u8]>,
        offset: usize,
        len: usize,
        _use_buffer: bool,
    ) -> Result<()> {
        self.read_bytes(b, offset, len)
    }

    /// `readBytes(b, offset, len)` with an `offset` or a `len` that a `usize`
    /// cannot carry: Java's `int` parameters accept negative ones, which a
    /// corrupt file can produce (`BKDReader` reads `bytesPerDim - prefix`
    /// bytes after a `prefix` it read unchecked, `BKDReader.java:942-993`).
    /// [`read_bytes_java`] calls it for exactly those arguments.
    ///
    /// What happens is the input's own: the default is what
    /// `BufferedIndexInput` does — a negative `len` reads nothing (it guards
    /// its copy with `len > 0`), and a negative
    /// `offset` with a positive `len` fails the destination range check of
    /// `ByteBuffer.get` with `IndexOutOfBoundsException("Range [offset,
    /// offset + len) out of bounds for length n")`. An input of another
    /// behaviour, or one that delegates its reads, overrides it.
    fn read_bytes_out_of_range(&mut self, b: &mut [u8], offset: i32, len: i32) -> Result<()> {
        if len <= 0 {
            return Ok(());
        }
        Err(check_from_index_size_ioobe(offset, len, b.len()))
    }

    /// Skips `num_bytes` bytes.
    ///
    /// Negative values are not supported.
    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()>;

    /// Reads two bytes and returns a little-endian `i16`.
    fn read_short(&mut self) -> Result<i16> {
        let b1 = self.read_byte()? as u16;
        let b2 = self.read_byte()? as u16;
        Ok(((b2 << 8) | b1) as i16)
    }

    /// Reads four bytes and returns a little-endian `i32`.
    fn read_int(&mut self) -> Result<i32> {
        let b1 = self.read_byte()? as u32;
        let b2 = self.read_byte()? as u32;
        let b3 = self.read_byte()? as u32;
        let b4 = self.read_byte()? as u32;
        Ok(((b4 << 24) | (b3 << 16) | (b2 << 8) | b1) as i32)
    }

    /// Reads a single group of four group-varint encoded integers into
    /// `dst[offset..offset + 4]`.
    ///
    /// Equivalent to `org.apache.lucene.store.DataInput#readGroupVInt`, which
    /// Lucene deprecates: it is no longer called by Lucene's own code and is
    /// kept only for backwards compatibility. Callers should use
    /// [`crate::util::GroupVIntUtil::read_group_vints_input`] to decode a full
    /// group including tails instead.
    ///
    /// # Errors
    ///
    /// Returns any error raised while reading.
    #[deprecated(
        note = "no longer called by Lucene; use GroupVIntUtil::read_group_vints_input instead"
    )]
    fn read_group_vint(&mut self, dst: Option<&mut [i32]>, offset: usize) -> Result<()> {
        let dst = require_array(dst)?;
        crate::util::GroupVIntUtil::read_group_vint_input(self, dst, offset)
    }

    /// Reads a single group of four group-varint encoded integers into
    /// `dst[offset..offset + 4]` through absolute reads, when this input can.
    ///
    /// This is the branch-less branch of `GroupVIntUtil.readGroupVInt(DataInput,
    /// int[], int)` (`GroupVIntUtil.java:75-90`), taken `if (in instanceof
    /// RandomAccessInput rin && in instanceof IndexInput iin)` and four whole
    /// ints remain after the flag. A trait object has no `instanceof`, so the
    /// inputs that are both override this method.
    ///
    /// Returns `false`, having read nothing, when the input is not both or too
    /// few bytes remain: the caller then reads the group byte by byte.
    ///
    /// # Errors
    ///
    /// Returns any error raised while reading.
    #[inline]
    fn try_read_group_vint(&mut self, _dst: &mut [i32], _offset: usize) -> Result<bool> {
        Ok(false)
    }

    /// Reads an `i32` stored in variable-length format.
    ///
    /// Reads between one and five bytes. Negative numbers are supported but
    /// should be avoided for compactness.
    fn read_v_int(&mut self) -> Result<i32> {
        let mut b = self.read_byte()? as i32;
        let mut i = b & 0x7F;
        let mut shift = 0u32;
        while (b & 0x80) != 0 {
            b = self.read_byte()? as i32;
            shift += 7;
            // Java's loop is unbounded too (`DataInput.java:127-135`) and the
            // JVM masks the shift count to five bits, so a malformed varint
            // yields a garbage value rather than an error. `wrapping_shl` is
            // that same masked shift; a plain `<<` would abort a debug build on
            // bytes that Lucene decodes without complaint. Termination is
            // bounded by the input either way: the loop only continues while
            // the continuation bit is set, and a truncated stream ends in an
            // I/O error.
            i |= (b & 0x7F).wrapping_shl(shift);
        }
        Ok(i)
    }

    /// Reads a zig-zag-encoded variable-length `i32`.
    fn read_z_int(&mut self) -> Result<i32> {
        Ok(BitUtil::zig_zag_decode(self.read_v_int()?))
    }

    /// Reads eight bytes and returns a little-endian `i64`.
    fn read_long(&mut self) -> Result<i64> {
        let low = self.read_int()? as u32 as i64;
        let high = self.read_int()? as i64;
        Ok((high << 32) | low)
    }

    /// Reads an `i64` stored in variable-length format.
    ///
    /// Reads between one and nine bytes. Negative numbers are not supported.
    fn read_v_long(&mut self) -> Result<i64> {
        let mut b = self.read_byte()? as i64;
        let mut i = b & 0x7F;
        let mut shift = 0u32;
        while (b & 0x80) != 0 {
            b = self.read_byte()? as i64;
            shift += 7;
            // See `read_v_int`: Java masks the shift count, here to six bits.
            i |= (b & 0x7F_i64).wrapping_shl(shift);
        }
        Ok(i)
    }

    /// Reads a zig-zag-encoded variable-length `i64`.
    fn read_z_long(&mut self) -> Result<i64> {
        Ok(BitUtil::zig_zag_decode_long(self.read_v_long()?))
    }

    /// Reads four bytes and returns a `f32`.
    fn read_float(&mut self) -> Result<f32> {
        Ok(f32::from_bits(self.read_int()? as u32))
    }

    /// Reads eight bytes and returns a `f64`.
    fn read_double(&mut self) -> Result<f64> {
        Ok(f64::from_bits(self.read_long()? as u64))
    }

    /// Reads a string written as a VInt length followed by UTF-8 bytes.
    ///
    /// Equivalent to `DataInput.readString()` (`DataInput.java:230-235`). The
    /// bytes are decoded as `new String(bytes, 0, length, UTF_8)` does: every
    /// malformed sequence becomes U+FFFD, by the JDK's rules rather than
    /// [`String::from_utf8_lossy`]'s (see `util::java_fmt::java_utf8_to_string`),
    /// and bytes that are not valid UTF-8 are never a failure.
    ///
    /// # Errors
    ///
    /// Returns Java's `NegativeArraySizeException` (message: the length) when
    /// the length is negative, and its `OutOfMemoryError` (`Java heap space`)
    /// when the heap cannot reserve the length: Java reaches
    /// `new byte[length]` with it (`DataInput.java:230-234`). The last two
    /// `int` lengths are past the JVM's own limit and always fail, with the
    /// text `Requested array size exceeds VM limit`.
    ///
    /// Otherwise propagates the end of file the underlying input raises when
    /// the length is longer than what is left to read. The whole length is
    /// reserved up front as Java allocates it; the bytes are then filled in
    /// chunks, so pages the input never delivers are never touched.
    fn read_string(&mut self) -> Result<String> {
        /// How much is filled per read.
        const CHUNK: usize = 16 * 1024;
        /// The longest array HotSpot allocates, whatever the heap.
        const MAX_ARRAY_LENGTH: i32 = i32::MAX - 2;
        let length = self.read_v_int()?;
        if length < 0 {
            return Err(LuceneError::unchecked(
                "java.lang.NegativeArraySizeException",
                length.to_string(),
            ));
        }
        if length > MAX_ARRAY_LENGTH {
            return Err(LuceneError::jvm_out_of_memory(
                "Requested array size exceeds VM limit",
            ));
        }
        let mut remaining = length as usize;
        let mut bytes: Vec<u8> = Vec::new();
        bytes
            .try_reserve_exact(remaining)
            .map_err(|_| LuceneError::jvm_out_of_memory("Java heap space"))?;
        while remaining > 0 {
            let take = remaining.min(CHUNK);
            let filled = bytes.len();
            bytes.resize(filled + take, 0u8);
            self.read_bytes(Some(&mut bytes), filled, take)?;
            remaining -= take;
        }
        Ok(crate::util::java_fmt::java_utf8_vec_to_string(bytes))
    }

    /// Reads the map previously written with
    /// [`DataOutput::write_map_of_strings`].
    ///
    /// Equivalent to `DataInput.readMapOfStrings()` (`DataInput.java:261-276`).
    /// The return type carries the iteration order because Java's does: the
    /// method hands back `Collections.emptyMap()`, `Collections.singletonMap`,
    /// an unmodifiable `TreeMap` for two to ten entries or an unmodifiable
    /// `HashMap` beyond that, and whichever it is decides the byte order if the
    /// map is ever written back out. See [`JavaStringMap`].
    ///
    /// It sizes nothing from the count — Java lets the entries grow the map —
    /// and its loop runs zero times for a negative count, returning an empty
    /// map. Reserving the count instead would allocate whatever a corrupt file
    /// names before a single entry has been read.
    fn read_map_of_strings(&mut self) -> Result<JavaStringMap> {
        let count = self.read_v_int()?;
        let mut entries = Vec::new();
        for _ in 0..count {
            let key = self.read_string()?;
            let value = self.read_string()?;
            entries.push((key, value));
        }
        Ok(JavaStringMap::from_read(entries))
    }

    /// Reads the set previously written with
    /// [`DataOutput::write_set_of_strings`].
    ///
    /// Equivalent to `DataInput.readSetOfStrings()` (`DataInput.java:283-296`),
    /// which dispatches over the count exactly as `readMapOfStrings` does; see
    /// [`read_map_of_strings`](Self::read_map_of_strings) for why the return
    /// type carries the iteration order and why neither the capacity nor the
    /// loop trusts the count.
    fn read_set_of_strings(&mut self) -> Result<JavaStringSet> {
        let count = self.read_v_int()?;
        let mut values = Vec::new();
        for _ in 0..count {
            values.push(self.read_string()?);
        }
        Ok(JavaStringSet::from_read(values))
    }

    /// Reads `length` little-endian `i32` values into `dst[offset..]`.
    fn read_ints(&mut self, dst: Option<&mut [i32]>, offset: usize, length: usize) -> Result<()> {
        let dst = require_array(dst)?;
        check_from_index_size(offset, length, dst.len())?;
        for i in 0..length {
            dst[offset + i] = self.read_int()?;
        }
        Ok(())
    }

    /// `readInts(dst, offset, length)` with a range that is not inside `dst`:
    /// Java's `int` parameters accept it, and a corrupt file can produce it
    /// (`DocIdsWriter` reads as many ints as the unchecked count of a leaf
    /// says, `DocIdsWriter.java:315,345,381,436,529`). `read_ints_java`
    /// calls it for exactly those arguments.
    ///
    /// What happens is the input's own. The default is
    /// `DataInput.readInts` (`DataInput.java:176-181`): the range is checked
    /// before anything is read.
    ///
    /// # Errors
    ///
    /// `IndexOutOfBoundsException("Range [offset, offset + length) out of
    /// bounds for length n")`.
    fn read_ints_out_of_range(&mut self, dst: &mut [i32], offset: i32, length: i32) -> Result<()> {
        Err(check_from_index_size_ioobe(offset, length, dst.len()))
    }

    /// Reads `length` little-endian `i64` values into `dst[offset..]`.
    fn read_longs(&mut self, dst: Option<&mut [i64]>, offset: usize, length: usize) -> Result<()> {
        let dst = require_array(dst)?;
        check_from_index_size(offset, length, dst.len())?;
        for i in 0..length {
            dst[offset + i] = self.read_long()?;
        }
        Ok(())
    }

    /// Reads `length` `f32` values into `floats[offset..]`.
    fn read_floats(
        &mut self,
        floats: Option<&mut [f32]>,
        offset: usize,
        length: usize,
    ) -> Result<()> {
        let floats = require_array(floats)?;
        check_from_index_size(offset, length, floats.len())?;
        for i in 0..length {
            floats[offset + i] = self.read_float()?;
        }
        Ok(())
    }

    /// Reads `length` `f64` values into `doubles[offset..]`.
    fn read_doubles(&mut self, doubles: &mut [f64], offset: usize, length: usize) -> Result<()> {
        check_from_index_size(offset, length, doubles.len())?;
        for i in 0..length {
            doubles[offset + i] = self.read_double()?;
        }
        Ok(())
    }
}

/// Abstract base trait for writing Lucene's low-level data types.
///
/// Equivalent to `org.apache.lucene.store.DataOutput`. Implementations are not
/// thread-safe; each thread must use its own instance.
pub trait DataOutput {
    /// Writes a single byte.
    fn write_byte(&mut self, b: u8) -> Result<()>;

    /// Java's `toString()` of this output, which a message quotes — for
    /// example `FSTCompiler.getFSTReader`'s `", but got " + dataOutput`
    /// (`FSTCompiler.java:231-232`).
    ///
    /// The default is the `Object.toString()` every Java object inherits:
    /// [`java_class_name`](Self::java_class_name), `@`, and the identity hash
    /// in hexadecimal. Every [`IndexOutput`] overrides it with its resource
    /// description, as `IndexOutput.toString()` does
    /// (`IndexOutput.java:73-75`), and [`ByteBuffersDataOutput`] with its own
    /// `toString()`.
    ///
    /// **This has no counterpart in Lucene 10.6.1.** It stands for the
    /// `toString()` every Java object has; a Rust trait object has none, so
    /// the trait carries it. Rust has no identity hash: the address of the
    /// value stands in for it, the crate's convention for
    /// `System.identityHashCode`, so the digits differ from a JVM's exactly as
    /// two JVM runs differ from each other.
    fn to_java_string(&self) -> String {
        format!(
            "{}@{}",
            self.java_class_name(),
            crate::util::java_fmt::to_hex_string(self as *const Self as *const () as usize as i32)
        )
    }

    /// Java's `getClass().getName()` of this output, which the default
    /// [`to_java_string`](Self::to_java_string) prints. The default is the
    /// Rust type name; the ports of Lucene's `DataOutput` classes return the
    /// Java binary name.
    fn java_class_name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }

    /// Writes `b[offset..offset + len]`.
    fn write_bytes(&mut self, b: &[u8], offset: usize, len: usize) -> Result<()>;

    /// Writes the first `len` bytes of `b`.
    fn write_bytes_full(&mut self, b: &[u8], len: usize) -> Result<()> {
        self.write_bytes(b, 0, len)
    }

    /// Writes a little-endian `i16`.
    fn write_short(&mut self, i: i16) -> Result<()> {
        self.write_byte(i as u8)?;
        self.write_byte((i >> 8) as u8)?;
        Ok(())
    }

    /// Writes a little-endian `i32`.
    fn write_int(&mut self, i: i32) -> Result<()> {
        self.write_byte(i as u8)?;
        self.write_byte((i >> 8) as u8)?;
        self.write_byte((i >> 16) as u8)?;
        self.write_byte((i >> 24) as u8)?;
        Ok(())
    }

    /// Writes an `i32` in variable-length format.
    fn write_v_int(&mut self, mut i: i32) -> Result<()> {
        while (i & !0x7F) != 0 {
            self.write_byte((0x80 | (i & 0x7F)) as u8)?;
            i = ((i as u32) >> 7) as i32;
        }
        self.write_byte(i as u8)
    }

    /// Writes a zig-zag-encoded variable-length `i32`.
    fn write_z_int(&mut self, i: i32) -> Result<()> {
        self.write_v_int(BitUtil::zig_zag_encode(i))
    }

    /// Writes a little-endian `i64`.
    fn write_long(&mut self, i: i64) -> Result<()> {
        self.write_int(i as i32)?;
        self.write_int((i >> 32) as i32)?;
        Ok(())
    }

    /// Writes an `i64` in variable-length format.
    ///
    /// # Errors
    ///
    /// Returns `LuceneErrorKind::IllegalArgument` if `i` is negative.
    /// Writes an `i64` in variable-length format.
    ///
    /// # Errors
    ///
    /// Returns `LuceneErrorKind::IllegalArgument` if `i` is negative.
    fn write_v_long(&mut self, i: i64) -> Result<()> {
        if i < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "cannot write negative vLong (got: {i})"
            )));
        }
        self.write_signed_v_long(i)
    }

    /// Writes a possibly negative `i64` in variable-length format.
    ///
    /// Equivalent to the private `DataOutput.writeSignedVLong(long)`, which
    /// `writeVLong` and `writeZLong` both end in: the shift is unsigned, so a
    /// negative value simply takes all ten bytes.
    ///
    /// # Errors
    ///
    /// Propagates whatever writing a byte raises.
    fn write_signed_v_long(&mut self, mut i: i64) -> Result<()> {
        while (i & !0x7F_i64) != 0 {
            self.write_byte((0x80 | (i & 0x7F_i64)) as u8)?;
            i = (i as u64 >> 7) as i64;
        }
        self.write_byte(i as u8)
    }

    /// Writes a zig-zag-encoded variable-length `i64`.
    fn write_z_long(&mut self, i: i64) -> Result<()> {
        self.write_signed_v_long(BitUtil::zig_zag_encode_long(i))
    }

    /// Writes a `f32`.
    ///
    /// NaN values are canonicalized to match Java's `Float.floatToIntBits`.
    fn write_float(&mut self, v: f32) -> Result<()> {
        self.write_int(float_to_int_bits(v) as i32)
    }

    /// Writes a `f64`.
    ///
    /// NaN values are canonicalized to match Java's `Double.doubleToLongBits`.
    fn write_double(&mut self, v: f64) -> Result<()> {
        self.write_long(double_to_long_bits(v) as i64)
    }

    /// Writes a string as a VInt length followed by UTF-8 bytes.
    ///
    /// Equivalent to `DataOutput.writeString(String)` (`DataOutput.java:270-274`),
    /// which encodes through `new BytesRef(s)` and writes its `length` bytes
    /// from `offset`.
    fn write_string(&mut self, s: &str) -> Result<()> {
        let utf8_result = crate::util::BytesRef::from_char_sequence(s);
        self.write_v_int(utf8_result.length as i32)?;
        self.write_bytes(&utf8_result.bytes, utf8_result.offset, utf8_result.length)
    }

    /// Writes a map as a VInt size followed by key-value string pairs.
    ///
    /// Equivalent to `DataOutput.writeMapOfStrings(Map)`
    /// (`DataOutput.java:304-310`), which walks `map.entrySet()` — so the
    /// argument's *iteration order* is what lands in the file. That is why the
    /// parameter is a [`JavaStringMap`] and not a
    /// [`std::collections::HashMap`], whose order comes from a per-process
    /// random seed and would make the bytes differ between two runs of this
    /// crate, let alone from Lucene's.
    fn write_map_of_strings(&mut self, map: &dyn JavaOrderedMap) -> Result<()> {
        self.write_v_int(map.entry_count() as i32)?;
        for (key, value) in map.entries() {
            self.write_string(key)?;
            self.write_string(value)?;
        }
        Ok(())
    }

    /// Writes a set as a VInt size followed by strings.
    ///
    /// Equivalent to `DataOutput.writeSetOfStrings(Set)`
    /// (`DataOutput.java:321-326`); see
    /// [`write_map_of_strings`](Self::write_map_of_strings) for why the
    /// parameter carries an iteration order.
    fn write_set_of_strings(&mut self, set: &dyn JavaOrderedSet) -> Result<()> {
        self.write_v_int(set.value_count() as i32)?;
        for value in set.values() {
            self.write_string(value)?;
        }
        Ok(())
    }

    /// Writes `length` little-endian `i32` values from `src[offset..]`.
    fn write_ints(&mut self, src: &[i32], offset: usize, length: usize) -> Result<()> {
        check_from_index_size(offset, length, src.len())?;
        for i in 0..length {
            self.write_int(src[offset + i])?;
        }
        Ok(())
    }

    /// Writes `length` little-endian `i64` values from `src[offset..]`.
    fn write_longs(&mut self, src: &[i64], offset: usize, length: usize) -> Result<()> {
        check_from_index_size(offset, length, src.len())?;
        for i in 0..length {
            self.write_long(src[offset + i])?;
        }
        Ok(())
    }

    /// Writes `length` `f32` values from `src[offset..]`.
    fn write_floats(&mut self, src: &[f32], offset: usize, length: usize) -> Result<()> {
        check_from_index_size(offset, length, src.len())?;
        for i in 0..length {
            self.write_float(src[offset + i])?;
        }
        Ok(())
    }

    /// Writes `length` `f64` values from `src[offset..]`.
    fn write_doubles(&mut self, src: &[f64], offset: usize, length: usize) -> Result<()> {
        check_from_index_size(offset, length, src.len())?;
        for i in 0..length {
            self.write_double(src[offset + i])?;
        }
        Ok(())
    }

    /// Copies `num_bytes` bytes from `input` to this output.
    /// Encodes `values[0..limit]` using group-varint, falling back to
    /// [`DataOutput::write_v_int`] for the tail values that do not fill a
    /// group.
    ///
    /// Equivalent to `org.apache.lucene.store.DataOutput#writeGroupVInts(int[],
    /// int)`.
    ///
    /// Divergence: Lucene lazily allocates a `groupVIntBytes` field the first
    /// time this is called and reuses it across calls, because a Java array
    /// would otherwise be heap-allocated on every call. This port stages the
    /// group in a stack array of the same [`crate::util::MAX_LENGTH_PER_GROUP`]
    /// size, which needs no field and no allocation at all. The bytes written
    /// are identical; only the provenance of the scratch buffer differs.
    ///
    /// # Errors
    ///
    /// Returns any error raised while writing.
    fn write_group_vints(&mut self, values: &[i32], limit: usize) -> Result<()> {
        let mut scratch = [0u8; crate::util::MAX_LENGTH_PER_GROUP];
        crate::util::GroupVIntUtil::write_group_vints_output(self, &mut scratch, values, limit)
    }

    /// Encodes `values[0..limit]` using group-varint from an `i64` array whose
    /// entries are all required to be integers, which is the shape the postings
    /// use.
    ///
    /// Equivalent to
    /// `org.apache.lucene.store.DataOutput#writeGroupVInts(long[], int)`, which
    /// Lucene deprecates and preserves only for the backwards codecs.
    ///
    /// The same scratch-buffer divergence as [`DataOutput::write_group_vints`]
    /// applies.
    ///
    /// # Errors
    ///
    /// Returns any error raised while writing, and
    /// `LuceneErrorKind::IllegalArgument` when a value does not fit in an unsigned
    /// 32-bit integer.
    #[deprecated(note = "preserved only for backwards codecs")]
    fn write_group_vints_long(&mut self, values: &[i64], limit: usize) -> Result<()> {
        let mut scratch = [0u8; crate::util::MAX_LENGTH_PER_GROUP];
        crate::util::GroupVIntUtil::write_group_vints_output_long(self, &mut scratch, values, limit)
    }

    /// Copies `num_bytes` bytes from `input` to this output.
    ///
    /// Equivalent to `DataOutput.copyBytes(DataInput, long)`.
    ///
    /// # Errors
    ///
    /// Propagates whatever reading or writing raises. A negative `num_bytes`
    /// is only asserted against, as in Java: it copies nothing.
    ///
    /// A trait method cannot hold Java's per-instance `copyBuffer`, so this
    /// default allocates the 16 KiB buffer per call; the outputs that copy
    /// large files keep one buffer each instead, as Java does
    /// (`CopyBuffer`).
    fn copy_bytes(&mut self, input: &mut dyn DataInput, num_bytes: i64) -> Result<()> {
        let mut buffer = vec![0u8; COPY_BUFFER_SIZE];
        copy_bytes_through(self, &mut buffer, input, num_bytes)
    }
}

/// The loop of `DataOutput.copyBytes(DataInput, long)`
/// (`DataOutput.java:284-293`): `num_bytes` bytes, at most `buffer.len()` at a
/// time, read from `input` and written to `out`.
pub(crate) fn copy_bytes_through<O: DataOutput + ?Sized>(
    out: &mut O,
    buffer: &mut [u8],
    input: &mut dyn DataInput,
    mut num_bytes: i64,
) -> Result<()> {
    // `assert numBytes >= 0 : "numBytes=" + numBytes`; a negative count
    // copies nothing, as Java's loop does.
    debug_assert!(num_bytes >= 0, "numBytes={}", num_bytes);
    while num_bytes > 0 {
        let to_copy = (num_bytes as usize).min(buffer.len());
        input.read_bytes(Some(buffer), 0, to_copy)?;
        out.write_bytes(buffer, 0, to_copy)?;
        num_bytes -= to_copy as i64;
    }
    Ok(())
}

/// The `copyBuffer` field of a `DataOutput` (`DataOutput.java:278-279`): the
/// 16 KiB buffer `copyBytes` allocates on its first call
/// (`if (copyBuffer == null) copyBuffer = new byte[COPY_BUFFER_SIZE]`,
/// `DataOutput.java:284`) and reuses on the next ones.
///
/// An output that owns one copies with [`take`](Self::take), then
/// [`copy_bytes_through`], then [`restore`](Self::restore).
#[derive(Default)]
pub(crate) struct CopyBuffer(Option<Box<[u8]>>);

impl CopyBuffer {
    /// The buffer, allocated on first use.
    pub(crate) fn take(&mut self) -> Box<[u8]> {
        self.0
            .take()
            .unwrap_or_else(|| vec![0u8; COPY_BUFFER_SIZE].into_boxed_slice())
    }

    /// Keeps `buffer` for the next copy.
    pub(crate) fn restore(&mut self, buffer: Box<[u8]>) {
        self.0 = Some(buffer);
    }
}

/// Random-access input API.
///
/// Equivalent to `org.apache.lucene.store.RandomAccessInput`. All reads are
/// absolute; there is no file pointer. Like `IndexInput`, implementations are
/// intended for use by a single thread.
///
/// This is a subtrait of [`IndexInput`]: every `RandomAccessInput` can also be
/// used as a sequential input. The `_at` suffix on the absolute read methods
/// avoids name collisions with the sequential [`DataInput`] methods, which
/// Rust does not overload by parameter list.
pub trait RandomAccessInput: IndexInput {
    /// Reads a single byte at the given absolute position.
    fn read_byte_at(&mut self, pos: i64) -> Result<u8>;

    /// Reads `len` bytes starting at `pos` into `bytes[offset..offset + len]`.
    fn read_bytes_at(
        &mut self,
        pos: i64,
        bytes: &mut [u8],
        offset: usize,
        len: usize,
    ) -> Result<()> {
        for i in 0..len {
            bytes[offset + i] = self.read_byte_at(pos + i as i64)?;
        }
        Ok(())
    }

    /// Reads a little-endian `i16` at the given absolute position.
    fn read_short_at(&mut self, pos: i64) -> Result<i16>;

    /// Reads a little-endian `i32` at the given absolute position.
    fn read_int_at(&mut self, pos: i64) -> Result<i32>;

    /// Reads a little-endian `i64` at the given absolute position.
    fn read_long_at(&mut self, pos: i64) -> Result<i64>;
}

/// Abstract base trait for random-access input from a file in a Lucene
/// `Directory`.
///
/// Equivalent to `org.apache.lucene.store.IndexInput`. Implementations are not
/// thread-safe; each thread must use its own instance, obtained by cloning.
pub trait IndexInput: DataInput + Send + Sync {
    /// Closes this stream to further operations.
    fn close(&mut self) -> Result<()>;

    /// Returns the current position in this file, where the next read will
    /// occur.
    ///
    /// Equivalent to `org.apache.lucene.store.IndexInput.getFilePointer()`.
    ///
    /// # Errors
    ///
    /// An implementation that checks it is open, as
    /// `MemorySegmentIndexInput.getFilePointer()` does through `ensureOpen()`
    /// (`MemorySegmentIndexInput.java:337-340`, `:787-790`), returns
    /// `AlreadyClosed` on a closed input.
    fn file_pointer(&self) -> Result<i64>;

    /// Returns the total number of bytes in this file.
    fn length(&self) -> i64;

    /// Sets the current position in this file, where the next read will occur.
    ///
    /// Seeking past the end of the file is an error.
    fn seek(&mut self, pos: i64) -> Result<()>;

    /// Creates a slice of this input, with the given description, offset, and
    /// length. The slice is positioned at its beginning.
    ///
    /// The returned input operates on the same underlying data but maintains
    /// an independent position.
    fn slice(
        &self,
        slice_description: &str,
        offset: i64,
        length: i64,
    ) -> Result<Box<dyn IndexInput>>;

    /// Creates a slice with a new [`IOContext`]. Compound formats use this to
    /// give each file inside the compound file its own context.
    ///
    /// The default implementation delegates to [`slice`](Self::slice) and
    /// ignores the context.
    ///
    /// Equivalent to `IndexInput.slice(String, long, long, IOContext)`
    /// (`IndexInput.java:126-139`); Rust has no overloading, hence the name.
    ///
    /// # Errors
    ///
    /// Returns whatever [`slice`](Self::slice) returns.
    fn slice_with_context(
        &self,
        slice_description: &str,
        offset: i64,
        length: i64,
        _context: &dyn IOContext,
    ) -> Result<Box<dyn IndexInput>> {
        self.slice(slice_description, offset, length)
    }

    /// Returns an independent clone of this input, positioned at the same
    /// location.
    ///
    /// This is the Rust equivalent of Java's `IndexInput.clone()`.
    fn clone_input(&self) -> Result<Box<dyn IndexInput>>;

    /// Returns the opaque resource description for this input.
    ///
    /// This is also the whole of Java's `IndexInput.toString()`, whose body is
    /// `return resourceDescription;`, so an input's Java string is exactly what
    /// this returns.
    fn resource_description(&self) -> &str;

    /// Hints that bytes in `[offset, offset + length)` will be read soon.
    ///
    /// The default implementation does nothing.
    fn prefetch(&self, _offset: i64, _length: i64) -> Result<()> {
        Ok(())
    }

    /// Optional method: updates the [`IOContext`] to specify a new read access
    /// pattern. Implementations may take advantage of this hint to optimize
    /// reads from storage.
    ///
    /// The default implementation does nothing.
    ///
    /// Equivalent to `org.apache.lucene.store.IndexInput#updateIOContext`.
    ///
    /// # Errors
    ///
    /// Returns whatever the implementation raises while applying the new
    /// access pattern. The default never fails.
    fn update_io_context(&self, _context: &dyn IOContext) -> Result<()> {
        Ok(())
    }

    /// Returns `false` if a caller reading with `context` should open the file
    /// again rather than read through this input. This is a hint based on the
    /// advice applied when this input was opened or sliced.
    ///
    /// The default implementation returns `true`, so callers never open the
    /// file again.
    ///
    /// Equivalent to `org.apache.lucene.store.IndexInput#isEfficientFor`.
    fn is_efficient_for(&self, _context: &dyn IOContext) -> bool {
        true
    }

    /// Returns a hint whether the entire input is resident in physical memory.
    ///
    /// `Some(true)` suggests it is likely resident. `Some(false)` and `None`
    /// carry no guarantee. The default returns `None`.
    fn is_loaded(&self) -> Option<bool> {
        None
    }

    /// Returns a random-access view over a slice of this input.
    ///
    /// Equivalent to `IndexInput.randomAccessSlice` in Lucene. The default
    /// implementation creates a regular slice and wraps it in a seek+read
    /// adapter.
    fn random_access_slice(&self, offset: i64, length: i64) -> Result<Box<dyn RandomAccessInput>> {
        let slice = self.slice("randomaccess", offset, length)?;
        Ok(Box::new(RandomAccessInputAdapter::new(slice, length)))
    }

    /// Returns this input as a [`MemorySegmentAccessInput`] when it is one,
    /// and `None` otherwise.
    ///
    /// Equivalent to Java's `input instanceof MemorySegmentAccessInput`, which
    /// `Lucene99MemorySegmentScalarQuantizedVectorScorer` and its siblings ask
    /// of a values object's slice. Rust cannot narrow a `dyn IndexInput` to
    /// another trait, so the question is asked of the input itself; the
    /// default answers `None`, the `false` branch of `instanceof`.
    ///
    /// Only with the `mmap` feature, which provides
    /// [`MemorySegmentAccessInput`].
    #[cfg(feature = "mmap")]
    fn as_memory_segment_access_input(&self) -> Option<&dyn MemorySegmentAccessInput> {
        None
    }

    /// Returns this input's runtime class and its delegate when it is a
    /// [`FilterIndexInput`], and `None` otherwise.
    ///
    /// Equivalent to what `FilterIndexInput.unwrapOnlyTest` asks of an input
    /// (`FilterIndexInput.java:55-60`): `in instanceof FilterIndexInput`,
    /// `in.getClass()` and `((FilterIndexInput) in).in`. Rust cannot narrow a
    /// `dyn IndexInput` to a concrete type, so the question is asked of the
    /// input itself; the default answers `None`, the `false` branch of
    /// `instanceof`. A type that extends `FilterIndexInput` — a struct that
    /// composes one — answers with its own [`TypeId`](std::any::TypeId),
    /// which is what the test framework registers through
    /// [`FilterIndexInputAccess`](crate::internal::tests_hooks::FilterIndexInputAccess).
    fn as_filter_index_input(&self) -> Option<(std::any::TypeId, &dyn IndexInput)> {
        None
    }

    /// Builds the resource description for a slice of this input.
    fn full_slice_description(&self, slice_description: &str) -> String {
        if slice_description.is_empty() {
            self.resource_description().to_string()
        } else {
            // PERF: sized once, as Java's `toString() + " [slice=" + sliceDescription
            // + "]"` (`IndexInput.java:150`) is; `format!` grew it twice.
            [
                self.resource_description(),
                " [slice=",
                slice_description,
                "]",
            ]
            .concat()
        }
    }
}

/// Concatenates `parts` into one shared immutable string, Java's `a + b + c`
/// whose `String` every holder then shares by reference.
///
/// The text is assembled on the stack and copied into the shared string, so
/// it costs one allocation, as Java's concatenation does; a text longer than
/// the stack buffer is assembled on the heap first.
pub(crate) fn concat_shared(parts: &[&str]) -> Arc<str> {
    // PERF: `Arc::<str>::from(String)` would copy a concatenated `String`
    // into a second allocation.
    const STACK: usize = 512;
    let len: usize = parts.iter().map(|part| part.len()).sum();
    if len <= STACK {
        let mut buffer = [0u8; STACK];
        let mut at = 0;
        for part in parts {
            buffer[at..at + part.len()].copy_from_slice(part.as_bytes());
            at += part.len();
        }
        // Whole `str`s joined end to end are always valid UTF-8.
        if let Ok(text) = std::str::from_utf8(&buffer[..len]) {
            return Arc::from(text);
        }
    }
    Arc::from(parts.concat().as_str())
}

/// Default seek+read adapter used by [`IndexInput::random_access_slice`].
///
/// This is equivalent to the anonymous `RandomAccessInput` implementation
/// returned by `IndexInput.randomAccessSlice` in Lucene when the concrete
/// slice does not already support random access.
struct RandomAccessInputAdapter {
    input: Box<dyn IndexInput>,
    /// The `length` argument of `randomAccessSlice`, which Java's anonymous
    /// class captures only to assert it against the slice's length.
    length: i64,
}

impl RandomAccessInputAdapter {
    fn new(input: Box<dyn IndexInput>, length: i64) -> Self {
        Self { input, length }
    }
}

impl DataInput for RandomAccessInputAdapter {
    /// `IndexInput.toString()` returns the resource description.
    fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(crate::store::IndexInput::resource_description(self))
    }

    fn read_byte(&mut self) -> Result<u8> {
        self.input.read_byte()
    }

    fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
        self.input.read_bytes(b, offset, len)
    }

    fn read_bytes_buffered(
        &mut self,
        b: Option<&mut [u8]>,
        offset: usize,
        len: usize,
        use_buffer: bool,
    ) -> Result<()> {
        self.input.read_bytes_buffered(b, offset, len, use_buffer)
    }

    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
        self.input.skip_bytes(num_bytes)
    }

    fn read_short(&mut self) -> Result<i16> {
        self.input.read_short()
    }

    fn read_int(&mut self) -> Result<i32> {
        self.input.read_int()
    }

    fn read_long(&mut self) -> Result<i64> {
        self.input.read_long()
    }
}

impl IndexInput for RandomAccessInputAdapter {
    fn close(&mut self) -> Result<()> {
        self.input.close()
    }

    fn file_pointer(&self) -> Result<i64> {
        self.input.file_pointer()
    }

    fn length(&self) -> i64 {
        debug_assert!(self.length == self.input.length());
        self.input.length()
    }

    fn seek(&mut self, pos: i64) -> Result<()> {
        self.input.seek(pos)
    }

    fn slice(
        &self,
        slice_description: &str,
        offset: i64,
        length: i64,
    ) -> Result<Box<dyn IndexInput>> {
        self.input.slice(slice_description, offset, length)
    }

    fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
        self.input.clone_input()
    }

    fn resource_description(&self) -> &str {
        self.input.resource_description()
    }

    fn prefetch(&self, offset: i64, length: i64) -> Result<()> {
        self.input.prefetch(offset, length)
    }

    fn is_loaded(&self) -> Option<bool> {
        self.input.is_loaded()
    }

    fn random_access_slice(&self, offset: i64, length: i64) -> Result<Box<dyn RandomAccessInput>> {
        self.input.random_access_slice(offset, length)
    }
}

impl RandomAccessInput for RandomAccessInputAdapter {
    fn read_byte_at(&mut self, pos: i64) -> Result<u8> {
        self.input.seek(pos)?;
        self.input.read_byte()
    }

    fn read_bytes_at(
        &mut self,
        pos: i64,
        bytes: &mut [u8],
        offset: usize,
        len: usize,
    ) -> Result<()> {
        self.input.seek(pos)?;
        self.input.read_bytes(Some(bytes), offset, len)
    }

    fn read_short_at(&mut self, pos: i64) -> Result<i16> {
        self.input.seek(pos)?;
        self.input.read_short()
    }

    fn read_int_at(&mut self, pos: i64) -> Result<i32> {
        self.input.seek(pos)?;
        self.input.read_int()
    }

    fn read_long_at(&mut self, pos: i64) -> Result<i64> {
        self.input.seek(pos)?;
        self.input.read_long()
    }
}

/// An [`IndexInput`] implementation that delegates every call to a wrapped
/// input.
///
/// Equivalent to `org.apache.lucene.store.FilterIndexInput`. This wrapper is the
/// standard Lucene mechanism for layering behavior (validation, tracking,
/// accounting) on top of an existing input implementation.
///
/// The wrapped input is stored as a trait object; callers that need to unwrap
/// can use [`FilterIndexInput::get_delegate`] or match on a concrete wrapper
/// type.
pub struct FilterIndexInput {
    resource_description: String,
    inner: Box<dyn IndexInput>,
}

impl FilterIndexInput {
    /// Creates a new filter input delegating to `inner`.
    pub fn new(resource_description: impl Into<String>, inner: Box<dyn IndexInput>) -> Self {
        Self {
            resource_description: resource_description.into(),
            inner,
        }
    }

    /// Returns the wrapped input.
    pub fn get_delegate(&self) -> &dyn IndexInput {
        self.inner.as_ref()
    }

    /// Unwraps all `FilterIndexInput`s until the first input that is not one,
    /// and returns it.
    ///
    /// Equivalent to `org.apache.lucene.store.FilterIndexInput#unwrap`
    /// (`FilterIndexInput.java:44-49`): while the input is a
    /// `FilterIndexInput`, step into its `in`. Each input reports whether it
    /// is one, and its delegate, through
    /// [`IndexInput::as_filter_index_input`].
    pub fn unwrap(input: &dyn IndexInput) -> &dyn IndexInput {
        let mut input = input;
        while let Some((_, delegate)) = input.as_filter_index_input() {
            input = delegate;
        }
        input
    }

    /// Unwraps all test `FilterIndexInput` wrappers until the first non-test
    /// input and returns it.
    ///
    /// Equivalent to `org.apache.lucene.store.FilterIndexInput#unwrapOnlyTest`
    /// (`FilterIndexInput.java:51-60`): while the input is a
    /// `FilterIndexInput` whose class the test framework registered in
    /// `TEST_FILTER_INPUTS` ([`is_test_filter_input`]), step into its
    /// delegate. Each input reports its class and delegate through
    /// [`IndexInput::as_filter_index_input`].
    pub fn unwrap_only_test(input: &dyn IndexInput) -> &dyn IndexInput {
        let mut input = input;
        while let Some((class, delegate)) = input.as_filter_index_input() {
            if !is_test_filter_input(class) {
                break;
            }
            input = delegate;
        }
        input
    }
}

impl DataInput for FilterIndexInput {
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

    fn read_bytes_out_of_range(&mut self, b: &mut [u8], offset: i32, len: i32) -> Result<()> {
        self.inner.read_bytes_out_of_range(b, offset, len)
    }

    // `readBytes(byte[], int, int, boolean)` is not overridden: `DataInput`'s
    // routes it through this class's `readBytes`.

    /// `FilterIndexInput` does not override `skipBytes`, so Java runs
    /// `IndexInput.skipBytes` (`IndexInput.java:86-92`): a seek on this input.
    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
        if num_bytes < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "numBytes must be >= 0, got {num_bytes}"
            )));
        }
        let skip_to = IndexInput::file_pointer(self)? + num_bytes;
        IndexInput::seek(self, skip_to)
    }
}

impl IndexInput for FilterIndexInput {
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
        &self.resource_description
    }

    // `prefetch`, `isLoaded` and `randomAccessSlice` are not overridden
    // (`FilterIndexInput.java`): `IndexInput`'s defaults apply.

    /// A `FilterIndexInput` of class `FilterIndexInput` itself, over its `in`.
    fn as_filter_index_input(&self) -> Option<(std::any::TypeId, &dyn IndexInput)> {
        Some((
            std::any::TypeId::of::<FilterIndexInput>(),
            self.inner.as_ref(),
        ))
    }
}

impl std::fmt::Debug for FilterIndexInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FilterIndexInput")
            .field("resource_description", &self.resource_description)
            .field("inner", &self.inner.resource_description())
            .finish()
    }
}

/// Default buffer size for [`BufferedIndexInput`].
pub const BUFFER_SIZE: usize = 1024;

/// Minimum buffer size allowed for [`BufferedIndexInput`].
pub const MIN_BUFFER_SIZE: usize = 8;

/// Buffer size used for merge operations.
pub const MERGE_BUFFER_SIZE: usize = 4096;

/// Base implementation of a buffered [`IndexInput`].
///
/// Equivalent to `org.apache.lucene.store.BufferedIndexInput`. This wrapper
/// adds read buffering, efficient multi-byte primitive reads, absolute
/// random-access reads, and slicing on top of any unbuffered [`IndexInput`].
pub struct BufferedIndexInput {
    source: Box<dyn IndexInput>,
    buffer: Vec<u8>,
    buffer_start: i64,
    buffer_position: usize,
    buffer_limit: usize,
    buffer_size: usize,
    resource_description: String,
}

impl BufferedIndexInput {
    /// Creates a buffered input over `source` using the given buffer size.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] if `buffer_size` is smaller
    /// than [`MIN_BUFFER_SIZE`].
    pub fn new(source: Box<dyn IndexInput>, buffer_size: usize) -> Result<Self> {
        Self::check_buffer_size(buffer_size)?;
        let resource_description = source.resource_description().to_string();
        Ok(Self {
            source,
            buffer: vec![0u8; buffer_size],
            buffer_start: 0,
            buffer_position: 0,
            buffer_limit: 0,
            buffer_size,
            resource_description,
        })
    }

    /// Creates a buffered input over `source` with the default buffer size.
    pub fn with_default_size(source: Box<dyn IndexInput>) -> Result<Self> {
        Self::new(source, BUFFER_SIZE)
    }

    /// Returns the configured buffer size.
    ///
    /// Equivalent to `BufferedIndexInput.getBufferSize()`.
    pub fn buffer_size(&self) -> usize {
        self.buffer_size
    }

    /// Returns the default buffer size for `context`: [`MERGE_BUFFER_SIZE`]
    /// for a merge, [`BUFFER_SIZE`] otherwise.
    ///
    /// Equivalent to the static `BufferedIndexInput.bufferSize(IOContext)`
    /// (`BufferedIndexInput.java:359-369`).
    pub fn buffer_size_for_context(context: &dyn IOContext) -> usize {
        match context.context() {
            Context::Merge => MERGE_BUFFER_SIZE,
            _ => BUFFER_SIZE,
        }
    }

    /// Returns an independent clone positioned where this input is, with an
    /// empty buffer of the same size.
    ///
    /// Equivalent to `BufferedIndexInput.clone()`, typed so that an input that
    /// holds one (`NIOFSIndexInput`) can clone itself as Java's `super.clone()`
    /// does.
    pub(crate) fn clone_buffered(&self) -> Result<Self> {
        let mut source_clone = self.source.clone_input()?;
        source_clone.seek(self.file_pointer()?)?;
        Ok(Self {
            source: source_clone,
            buffer: vec![0u8; self.buffer_size],
            buffer_start: self.file_pointer()?,
            buffer_position: 0,
            buffer_limit: 0,
            buffer_size: self.buffer_size,
            resource_description: self.resource_description.clone(),
        })
    }

    /// Rejects a buffer size smaller than [`MIN_BUFFER_SIZE`].
    ///
    /// Equivalent to the private
    /// `org.apache.lucene.store.BufferedIndexInput#checkBufferSize`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when `buffer_size` is smaller
    /// than [`MIN_BUFFER_SIZE`], which is the `IllegalArgumentException` Java
    /// throws.
    fn check_buffer_size(buffer_size: usize) -> Result<()> {
        if buffer_size < MIN_BUFFER_SIZE {
            return Err(LuceneError::illegal_argument(format!(
                "bufferSize must be at least MIN_BUFFER_SIZE (got {buffer_size})"
            )));
        }
        Ok(())
    }

    fn remaining_in_buffer(&self) -> usize {
        self.buffer_limit.saturating_sub(self.buffer_position)
    }

    fn refill(&mut self) -> Result<()> {
        // `BufferedIndexInput.refill` (`BufferedIndexInput.java:289-295`), in
        // Java's wrapping `long` arithmetic: a position near `Long.MAX_VALUE`
        // wraps `end` negative and is rejected as a read past EOF.
        let start = self.buffer_start.wrapping_add(self.buffer_position as i64);
        let end = start
            .wrapping_add(self.buffer_size as i64)
            .min(self.source.length());
        let new_length = end.wrapping_sub(start);
        if new_length <= 0 {
            return Err(LuceneError::from(LuceneErrorKind::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "read past EOF",
            ))));
        }
        let new_length = new_length as usize;
        if self.buffer.capacity() < self.buffer_size {
            self.buffer
                .reserve(self.buffer_size - self.buffer.capacity());
        }
        self.seek_internal(start)?;
        // `read_internal` borrows all of `self`, and the destination is a field
        // of `self`, so the buffer is moved out for the duration of the read
        // and put back immediately afterwards. Taking a `Vec` moves a pointer;
        // it neither copies nor allocates.
        let mut buffer = std::mem::take(&mut self.buffer);
        let result = self.read_internal(&mut buffer[..new_length]);
        self.buffer = buffer;
        result?;
        self.buffer_start = start;
        self.buffer_position = 0;
        self.buffer_limit = new_length;
        Ok(())
    }

    /// Expert: implements buffer refill. Reads `b.len()` bytes into `b` from
    /// the current position in the input.
    ///
    /// Equivalent to the protected abstract
    /// `org.apache.lucene.store.BufferedIndexInput#readInternal(ByteBuffer)`,
    /// which every Java subclass supplies. This port is a concrete wrapper
    /// around a delegate [`IndexInput`] rather than an abstract base, so the
    /// delegate is what it reads from.
    ///
    /// # Errors
    ///
    /// Returns whatever reading from the delegate raises, including the end of
    /// file Java reports as `EOFException`.
    fn read_internal(&mut self, b: &mut [u8]) -> Result<()> {
        let len = b.len();
        self.source.read_bytes(Some(b), 0, len)
    }

    /// Expert: implements seek. Sets the current position in this file, where
    /// the next [`read_internal`](Self::read_internal) will occur.
    ///
    /// Equivalent to the protected abstract
    /// `org.apache.lucene.store.BufferedIndexInput#seekInternal(long)`. Java
    /// calls it from `seek(long)` for a position outside the buffer, and from
    /// `refill()` only when it allocates its buffer lazily, because a subclass
    /// owns its own read position; this port shares the delegate's position
    /// with the absolute random-access reads, so `refill()` calls it before
    /// every read, which is what the port already did.
    ///
    /// # Errors
    ///
    /// Returns whatever seeking the delegate raises.
    fn seek_internal(&mut self, pos: i64) -> Result<()> {
        self.source.seek(pos)
    }

    fn resolve_position_in_buffer(&mut self, pos: i64, width: usize) -> Result<usize> {
        let width_i64 = width as i64;
        let index = pos.wrapping_sub(self.buffer_start);
        if index >= 0 && index.wrapping_add(width_i64) <= self.buffer_limit as i64 {
            return Ok(index as usize);
        }
        let new_start = if index < 0 {
            let mut s = self.buffer_start - self.buffer_size as i64;
            s = s.max(pos.wrapping_add(width_i64) - self.buffer_size as i64);
            s = s.max(0);
            s.min(pos)
        } else {
            pos
        };
        self.buffer_start = new_start;
        self.buffer_position = 0;
        self.buffer_limit = 0;
        self.refill()?;
        let result = pos.wrapping_sub(self.buffer_start);
        if result < 0 || result.wrapping_add(width_i64) > self.buffer_limit as i64 {
            return Err(LuceneError::from(LuceneErrorKind::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "read past EOF",
            ))));
        }
        Ok(result as usize)
    }

    /// Wraps a portion of another [`IndexInput`] with buffering.
    ///
    /// **Please note:** this is in most cases ineffective, because it may
    /// double buffer.
    ///
    /// Divergence: Java declares the return type as `BufferedIndexInput`
    /// because its `SlicedIndexInput` extends it
    /// (`BufferedIndexInput.java:376-380`). Rust has no inheritance, so this
    /// port returns [`SlicedIndexInput`], the struct that already stands for
    /// that inner class, which is the same object Java hands back.
    ///
    /// Equivalent to `org.apache.lucene.store.BufferedIndexInput#wrap`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when the slice is out of
    /// bounds, which is the `IllegalArgumentException` the Java constructor
    /// throws.
    pub fn wrap(
        slice_description: &str,
        other: Box<dyn IndexInput>,
        offset: i64,
        length: i64,
    ) -> Result<SlicedIndexInput> {
        SlicedIndexInput::new(slice_description, other, offset, length)
    }
}

/// The buffer of a `BufferedIndexInput`, which [`BufferedIndexInput`] and its
/// [`SlicedIndexInput`] both hold; in Java the second extends the first.
trait BufferWindow: DataInput {
    /// The bytes of the buffer that have not been read.
    fn window(&self) -> &[u8];

    /// Moves the position of the buffer past `count` bytes of the window.
    fn consume(&mut self, count: usize);

    /// `BufferedIndexInput.refill()`.
    fn refill_window(&mut self) -> Result<()>;
}

#[cfg(test)]
thread_local! {
    /// How many bulk reads of an array reached a [`BufferWindow`].
    static BUFFERED_ARRAY_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// `BufferedIndexInput.readFloats`, `readLongs` and `readInts`
/// (`BufferedIndexInput.java:162-217`), for values of `WIDTH` bytes that
/// `decode` reads from the buffer and `read_one` through the input.
///
/// No range is checked up front: a `length` that is not positive reads
/// nothing, and any other one is copied buffer by buffer until the bulk `get`
/// refuses a run that leaves `dst`.
///
/// # Errors
///
/// * `IndexOutOfBoundsException` of `Objects.checkFromIndexSize` for a run that
///   leaves `dst`, and `ArrayIndexOutOfBoundsException` for a single value that
///   does.
/// * `EOFException` past the end of the input.
fn read_buffered_array<I: BufferWindow, T, const WIDTH: usize>(
    input: &mut I,
    dst: &mut [T],
    offset: i64,
    length: i64,
    decode: impl Fn([u8; WIDTH]) -> T,
    read_one: impl Fn(&mut I) -> Result<T>,
) -> Result<()> {
    #[cfg(test)]
    BUFFERED_ARRAY_READS.with(|reads| reads.set(reads.get() + 1));
    let dst_length = dst.len();
    let mut remaining = length;
    while remaining > 0 {
        let window = input.window();
        let cnt = remaining.min((window.len() / WIDTH) as i64);
        // `buffer.asXBuffer().get(dst, offset + len - remainingDst, cnt)`.
        let start = offset + length - remaining;
        let run = usize::try_from(start)
            .ok()
            .and_then(|start| dst.get_mut(start..start + cnt as usize))
            .ok_or_else(|| check_from_index_size_ioobe(start as i32, cnt as i32, dst_length))?;
        for (slot, &bytes) in run.iter_mut().zip(window.as_chunks::<WIDTH>().0) {
            *slot = decode(bytes);
        }
        input.consume(cnt as usize * WIDTH);
        remaining -= cnt;
        if remaining > 0 {
            if input.window().is_empty() {
                input.refill_window()?;
            } else {
                // `dst[offset + len - remainingDst] = readX()`: the value is
                // read before the index is checked.
                let value = read_one(input)?;
                let index = start + cnt;
                *usize::try_from(index)
                    .ok()
                    .and_then(|index| dst.get_mut(index))
                    .ok_or_else(|| array_index_out_of_bounds(index, dst_length))? = value;
                remaining -= 1;
            }
        }
    }
    Ok(())
}

impl BufferWindow for BufferedIndexInput {
    fn window(&self) -> &[u8] {
        &self.buffer[self.buffer_position.min(self.buffer_limit)..self.buffer_limit]
    }

    fn consume(&mut self, count: usize) {
        self.buffer_position += count;
    }

    fn refill_window(&mut self) -> Result<()> {
        self.refill()
    }
}

impl DataInput for BufferedIndexInput {
    fn try_read_group_vint(&mut self, dst: &mut [i32], offset: usize) -> Result<bool> {
        crate::util::GroupVIntUtil::read_group_vint_random_access(self, dst, offset)
    }

    /// `IndexInput.toString()` returns the resource description.
    fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(crate::store::IndexInput::resource_description(self))
    }

    fn read_byte(&mut self) -> Result<u8> {
        if self.buffer_position >= self.buffer_limit {
            self.refill()?;
        }
        let b = self.buffer[self.buffer_position];
        self.buffer_position += 1;
        Ok(b)
    }

    fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
        self.read_bytes_buffered(b, offset, len, true)
    }

    fn read_bytes_buffered(
        &mut self,
        b: Option<&mut [u8]>,
        offset: usize,
        len: usize,
        use_buffer: bool,
    ) -> Result<()> {
        let b = crate::store::require_array(b)?;
        let available = self.remaining_in_buffer();
        if len <= available {
            if len > 0 {
                copy_into_checked(
                    b,
                    offset,
                    &self.buffer[self.buffer_position..self.buffer_position + len],
                )?;
                self.buffer_position += len;
            }
        } else {
            let mut offset = offset;
            let mut len = len;
            if available > 0 {
                copy_into_checked(
                    b,
                    offset,
                    &self.buffer[self.buffer_position..self.buffer_limit],
                )?;
                offset += available;
                len -= available;
                self.buffer_position = self.buffer_limit;
            }
            if use_buffer && len < self.buffer_size {
                self.refill()?;
                let remaining = self.remaining_in_buffer();
                if remaining < len {
                    copy_into_checked(
                        b,
                        offset,
                        &self.buffer[self.buffer_position..self.buffer_position + remaining],
                    )?;
                    return Err(LuceneError::from(LuceneErrorKind::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "read past EOF",
                    ))));
                } else {
                    copy_into_checked(
                        b,
                        offset,
                        &self.buffer[self.buffer_position..self.buffer_position + len],
                    )?;
                    self.buffer_position += len;
                }
            } else {
                let after = self.file_pointer()? + len as i64;
                if after > self.source.length() {
                    return Err(LuceneError::from(LuceneErrorKind::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "read past EOF",
                    ))));
                }
                // `ByteBuffer.wrap(b, offset, len)`: the destination range check.
                if offset > b.len() || len > b.len() - offset {
                    return Err(check_from_index_size_ioobe(
                        offset as i32,
                        len as i32,
                        b.len(),
                    ));
                }
                self.source.seek(self.file_pointer()?)?;
                self.source.read_bytes(Some(b), offset, len)?;
                self.buffer_start = after;
                self.buffer_position = 0;
                self.buffer_limit = 0;
            }
        }
        Ok(())
    }

    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
        if num_bytes < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "numBytes must be >= 0, got {num_bytes}"
            )));
        }
        let target = self.file_pointer()? + num_bytes;
        self.seek(target)
    }

    fn read_short(&mut self) -> Result<i16> {
        if self.remaining_in_buffer() >= 2 {
            let v = BitUtil::read_le_short(&self.buffer, self.buffer_position);
            self.buffer_position += 2;
            Ok(v)
        } else {
            let b1 = self.read_byte()? as u16;
            let b2 = self.read_byte()? as u16;
            Ok(((b2 << 8) | b1) as i16)
        }
    }

    fn read_int(&mut self) -> Result<i32> {
        if self.remaining_in_buffer() >= 4 {
            let v = BitUtil::read_le_int(&self.buffer, self.buffer_position);
            self.buffer_position += 4;
            Ok(v)
        } else {
            let b1 = self.read_byte()? as u32;
            let b2 = self.read_byte()? as u32;
            let b3 = self.read_byte()? as u32;
            let b4 = self.read_byte()? as u32;
            Ok(((b4 << 24) | (b3 << 16) | (b2 << 8) | b1) as i32)
        }
    }

    fn read_long(&mut self) -> Result<i64> {
        if self.remaining_in_buffer() >= 8 {
            let v = BitUtil::read_le_long(&self.buffer, self.buffer_position);
            self.buffer_position += 8;
            Ok(v)
        } else {
            let low = self.read_int()? as u32 as i64;
            let high = self.read_int()? as i64;
            Ok((high << 32) | low)
        }
    }

    /// `BufferedIndexInput.readFloats` (`BufferedIndexInput.java:162-178`).
    fn read_floats(
        &mut self,
        floats: Option<&mut [f32]>,
        offset: usize,
        length: usize,
    ) -> Result<()> {
        let floats = require_array(floats)?;
        read_buffered_array(
            self,
            floats,
            offset as i64,
            length as i64,
            f32::from_le_bytes,
            // `Float.intBitsToFloat(readInt())`.
            |input| Ok(f32::from_bits(input.read_int()? as u32)),
        )
    }

    /// `BufferedIndexInput.readLongs` (`BufferedIndexInput.java:181-197`).
    fn read_longs(
        &mut self,
        longs: Option<&mut [i64]>,
        offset: usize,
        length: usize,
    ) -> Result<()> {
        let longs = require_array(longs)?;
        read_buffered_array(
            self,
            longs,
            offset as i64,
            length as i64,
            i64::from_le_bytes,
            Self::read_long,
        )
    }

    /// `BufferedIndexInput.readInts` (`BufferedIndexInput.java:200-217`).
    fn read_ints(&mut self, ints: Option<&mut [i32]>, offset: usize, length: usize) -> Result<()> {
        let ints = require_array(ints)?;
        read_buffered_array(
            self,
            ints,
            offset as i64,
            length as i64,
            i32::from_le_bytes,
            Self::read_int,
        )
    }

    /// `BufferedIndexInput.readInts` checks no range up front: a `length` that
    /// is not positive reads nothing, and the runs of any other one fail when
    /// they leave `dst`.
    fn read_ints_out_of_range(&mut self, dst: &mut [i32], offset: i32, length: i32) -> Result<()> {
        read_buffered_array(
            self,
            dst,
            i64::from(offset),
            i64::from(length),
            i32::from_le_bytes,
            Self::read_int,
        )
    }
}

impl IndexInput for BufferedIndexInput {
    fn close(&mut self) -> Result<()> {
        self.source.close()
    }

    fn file_pointer(&self) -> Result<i64> {
        Ok(self.buffer_start + self.buffer_position as i64)
    }

    fn length(&self) -> i64 {
        self.source.length()
    }

    /// Equivalent to `BufferedIndexInput.seek(long)`
    /// (`BufferedIndexInput.java:326-334`): no check of its own, but a
    /// position outside the buffer reaches `seekInternal(pos)`, whose check is
    /// the subclass's — `NIOFSIndexInput` throws `EOFException` past the end
    /// (`NIOFSDirectory.java:207-213`); here, the delegate's [`seek`].
    ///
    /// [`seek`]: IndexInput::seek
    fn seek(&mut self, pos: i64) -> Result<()> {
        let end = self.buffer_start + self.buffer_limit as i64;
        if pos >= self.buffer_start && pos < end {
            self.buffer_position = (pos - self.buffer_start) as usize;
        } else {
            self.buffer_start = pos;
            self.buffer_position = 0;
            self.buffer_limit = 0;
            self.seek_internal(pos)?;
        }
        Ok(())
    }

    fn slice(
        &self,
        slice_description: &str,
        offset: i64,
        length: i64,
    ) -> Result<Box<dyn IndexInput>> {
        // `return wrap(sliceDescription, this, offset, length)`
        // (`BufferedIndexInput.java:355-357`).
        let base = self.source.clone_input()?;
        Ok(Box::new(Self::wrap(
            slice_description,
            base,
            offset,
            length,
        )?))
    }

    fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
        Ok(Box::new(self.clone_buffered()?))
    }

    fn resource_description(&self) -> &str {
        &self.resource_description
    }

    fn random_access_slice(&self, offset: i64, length: i64) -> Result<Box<dyn RandomAccessInput>> {
        let base = self.source.clone_input()?;
        Ok(Box::new(SlicedIndexInput::new(
            "randomaccess",
            base,
            offset,
            length,
        )?))
    }
}

impl RandomAccessInput for BufferedIndexInput {
    fn read_byte_at(&mut self, pos: i64) -> Result<u8> {
        let index = self.resolve_position_in_buffer(pos, 1)?;
        Ok(self.buffer[index])
    }

    fn read_bytes_at(
        &mut self,
        pos: i64,
        bytes: &mut [u8],
        offset: usize,
        len: usize,
    ) -> Result<()> {
        // `BufferedIndexInput.readBytes(long, byte[], int, int)`
        // (`BufferedIndexInput.java:251-269`): each `buffer.get(index, bytes,
        // offset, len)` checks the destination range after the buffer was
        // filled, an `IndexOutOfBoundsException` when it does not fit.
        if len <= self.buffer_size {
            if len > 0 {
                let index = self.resolve_position_in_buffer(pos, len)?;
                copy_into_checked(bytes, offset, &self.buffer[index..index + len])?;
            }
        } else {
            let mut pos = pos;
            let mut offset = offset;
            let mut len = len;
            while len > self.buffer_size {
                let index = self.resolve_position_in_buffer(pos, self.buffer_size)?;
                copy_into_checked(bytes, offset, &self.buffer[index..index + self.buffer_size])?;
                len -= self.buffer_size;
                offset += self.buffer_size;
                pos += self.buffer_size as i64;
            }
            let index = self.resolve_position_in_buffer(pos, len)?;
            copy_into_checked(bytes, offset, &self.buffer[index..index + len])?;
        }
        Ok(())
    }

    fn read_short_at(&mut self, pos: i64) -> Result<i16> {
        let index = self.resolve_position_in_buffer(pos, 2)?;
        Ok(BitUtil::read_le_short(&self.buffer, index))
    }

    fn read_int_at(&mut self, pos: i64) -> Result<i32> {
        let index = self.resolve_position_in_buffer(pos, 4)?;
        Ok(BitUtil::read_le_int(&self.buffer, index))
    }

    fn read_long_at(&mut self, pos: i64) -> Result<i64> {
        let index = self.resolve_position_in_buffer(pos, 8)?;
        Ok(BitUtil::read_le_long(&self.buffer, index))
    }
}

/// A buffered input that presents a slice of another [`IndexInput`].
///
/// Equivalent to the private `SlicedIndexInput` inner class of
/// `org.apache.lucene.store.BufferedIndexInput`.
pub struct SlicedIndexInput {
    base: Box<dyn IndexInput>,
    file_offset: i64,
    length: i64,
    buffer: Vec<u8>,
    buffer_start: i64,
    buffer_position: usize,
    buffer_limit: usize,
    buffer_size: usize,
    resource_description: String,
}

impl SlicedIndexInput {
    /// Creates a slice of `base` starting at `offset` with the given `length`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] if the slice is out of bounds.
    pub fn new(
        slice_description: &str,
        base: Box<dyn IndexInput>,
        offset: i64,
        length: i64,
    ) -> Result<Self> {
        if offset < 0 || length < 0 || length > base.length() - offset {
            return Err(LuceneError::illegal_argument(format!(
                "slice() {slice_description} out of bounds: {}",
                base.resource_description()
            )));
        }
        let resource_description = if slice_description.is_empty() {
            base.resource_description().to_string()
        } else {
            format!(
                "{} [slice={slice_description}]",
                base.resource_description()
            )
        };
        let mut base = base.clone_input()?;
        base.seek(offset)?;
        Ok(Self {
            base,
            file_offset: offset,
            length,
            buffer: vec![0u8; BUFFER_SIZE],
            buffer_start: 0,
            buffer_position: 0,
            buffer_limit: 0,
            buffer_size: BUFFER_SIZE,
            resource_description,
        })
    }

    fn remaining_in_buffer(&self) -> usize {
        self.buffer_limit.saturating_sub(self.buffer_position)
    }

    fn refill(&mut self) -> Result<()> {
        // `BufferedIndexInput.refill` (`BufferedIndexInput.java:289-295`), in
        // Java's wrapping `long` arithmetic: a position near `Long.MAX_VALUE`
        // wraps `end` negative and is rejected as a read past EOF.
        let start = self.buffer_start.wrapping_add(self.buffer_position as i64);
        let end = start.wrapping_add(self.buffer_size as i64).min(self.length);
        let new_length = end.wrapping_sub(start);
        if new_length <= 0 {
            return Err(LuceneError::from(LuceneErrorKind::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "read past EOF",
            ))));
        }
        let new_length = new_length as usize;
        if self.buffer.capacity() < self.buffer_size {
            self.buffer
                .reserve(self.buffer_size - self.buffer.capacity());
        }
        // Java's `fileOffset + start` wraps; the base rejects the result.
        self.base.seek(self.file_offset.wrapping_add(start))?;
        self.base
            .read_bytes(Some(&mut self.buffer), 0, new_length)?;
        self.buffer_start = start;
        self.buffer_position = 0;
        self.buffer_limit = new_length;
        Ok(())
    }

    fn resolve_position_in_buffer(&mut self, pos: i64, width: usize) -> Result<usize> {
        let width_i64 = width as i64;
        let index = pos.wrapping_sub(self.buffer_start);
        if index >= 0 && index.wrapping_add(width_i64) <= self.buffer_limit as i64 {
            return Ok(index as usize);
        }
        let new_start = if index < 0 {
            let mut s = self.buffer_start - self.buffer_size as i64;
            s = s.max(pos.wrapping_add(width_i64) - self.buffer_size as i64);
            s = s.max(0);
            s.min(pos)
        } else {
            pos
        };
        self.buffer_start = new_start;
        self.buffer_position = 0;
        self.buffer_limit = 0;
        self.refill()?;
        let result = pos.wrapping_sub(self.buffer_start);
        if result < 0 || result.wrapping_add(width_i64) > self.buffer_limit as i64 {
            return Err(LuceneError::from(LuceneErrorKind::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "read past EOF",
            ))));
        }
        Ok(result as usize)
    }
}

impl BufferWindow for SlicedIndexInput {
    fn window(&self) -> &[u8] {
        &self.buffer[self.buffer_position.min(self.buffer_limit)..self.buffer_limit]
    }

    fn consume(&mut self, count: usize) {
        self.buffer_position += count;
    }

    fn refill_window(&mut self) -> Result<()> {
        self.refill()
    }
}

impl DataInput for SlicedIndexInput {
    fn try_read_group_vint(&mut self, dst: &mut [i32], offset: usize) -> Result<bool> {
        crate::util::GroupVIntUtil::read_group_vint_random_access(self, dst, offset)
    }

    /// `IndexInput.toString()` returns the resource description.
    fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(crate::store::IndexInput::resource_description(self))
    }

    fn read_byte(&mut self) -> Result<u8> {
        if self.buffer_position >= self.buffer_limit {
            self.refill()?;
        }
        let b = self.buffer[self.buffer_position];
        self.buffer_position += 1;
        Ok(b)
    }

    fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
        self.read_bytes_buffered(b, offset, len, true)
    }

    fn read_bytes_buffered(
        &mut self,
        b: Option<&mut [u8]>,
        offset: usize,
        len: usize,
        use_buffer: bool,
    ) -> Result<()> {
        let b = crate::store::require_array(b)?;
        let available = self.remaining_in_buffer();
        if len <= available {
            if len > 0 {
                copy_into_checked(
                    b,
                    offset,
                    &self.buffer[self.buffer_position..self.buffer_position + len],
                )?;
                self.buffer_position += len;
            }
        } else {
            let mut offset = offset;
            let mut len = len;
            if available > 0 {
                copy_into_checked(
                    b,
                    offset,
                    &self.buffer[self.buffer_position..self.buffer_limit],
                )?;
                offset += available;
                len -= available;
                self.buffer_position = self.buffer_limit;
            }
            if use_buffer && len < self.buffer_size {
                self.refill()?;
                let remaining = self.remaining_in_buffer();
                if remaining < len {
                    copy_into_checked(
                        b,
                        offset,
                        &self.buffer[self.buffer_position..self.buffer_position + remaining],
                    )?;
                    return Err(LuceneError::from(LuceneErrorKind::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "read past EOF",
                    ))));
                } else {
                    copy_into_checked(
                        b,
                        offset,
                        &self.buffer[self.buffer_position..self.buffer_position + len],
                    )?;
                    self.buffer_position += len;
                }
            } else {
                let after = self.file_pointer()? + len as i64;
                if after > self.length {
                    return Err(LuceneError::from(LuceneErrorKind::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "read past EOF",
                    ))));
                }
                // `ByteBuffer.wrap(b, offset, len)`: the destination range check.
                if offset > b.len() || len > b.len() - offset {
                    return Err(check_from_index_size_ioobe(
                        offset as i32,
                        len as i32,
                        b.len(),
                    ));
                }
                self.base.seek(self.file_offset + self.file_pointer()?)?;
                self.base.read_bytes(Some(b), offset, len)?;
                self.buffer_start = after;
                self.buffer_position = 0;
                self.buffer_limit = 0;
            }
        }
        Ok(())
    }

    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
        if num_bytes < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "numBytes must be >= 0, got {num_bytes}"
            )));
        }
        let target = self.file_pointer()? + num_bytes;
        self.seek(target)
    }

    fn read_short(&mut self) -> Result<i16> {
        if self.remaining_in_buffer() >= 2 {
            let v = BitUtil::read_le_short(&self.buffer, self.buffer_position);
            self.buffer_position += 2;
            Ok(v)
        } else {
            let b1 = self.read_byte()? as u16;
            let b2 = self.read_byte()? as u16;
            Ok(((b2 << 8) | b1) as i16)
        }
    }

    fn read_int(&mut self) -> Result<i32> {
        if self.remaining_in_buffer() >= 4 {
            let v = BitUtil::read_le_int(&self.buffer, self.buffer_position);
            self.buffer_position += 4;
            Ok(v)
        } else {
            let b1 = self.read_byte()? as u32;
            let b2 = self.read_byte()? as u32;
            let b3 = self.read_byte()? as u32;
            let b4 = self.read_byte()? as u32;
            Ok(((b4 << 24) | (b3 << 16) | (b2 << 8) | b1) as i32)
        }
    }

    fn read_long(&mut self) -> Result<i64> {
        if self.remaining_in_buffer() >= 8 {
            let v = BitUtil::read_le_long(&self.buffer, self.buffer_position);
            self.buffer_position += 8;
            Ok(v)
        } else {
            let low = self.read_int()? as u32 as i64;
            let high = self.read_int()? as i64;
            Ok((high << 32) | low)
        }
    }

    /// `BufferedIndexInput.readFloats` (`BufferedIndexInput.java:162-178`).
    fn read_floats(
        &mut self,
        floats: Option<&mut [f32]>,
        offset: usize,
        length: usize,
    ) -> Result<()> {
        let floats = require_array(floats)?;
        read_buffered_array(
            self,
            floats,
            offset as i64,
            length as i64,
            f32::from_le_bytes,
            // `Float.intBitsToFloat(readInt())`.
            |input| Ok(f32::from_bits(input.read_int()? as u32)),
        )
    }

    /// `BufferedIndexInput.readLongs` (`BufferedIndexInput.java:181-197`).
    fn read_longs(
        &mut self,
        longs: Option<&mut [i64]>,
        offset: usize,
        length: usize,
    ) -> Result<()> {
        let longs = require_array(longs)?;
        read_buffered_array(
            self,
            longs,
            offset as i64,
            length as i64,
            i64::from_le_bytes,
            Self::read_long,
        )
    }

    /// `BufferedIndexInput.readInts` (`BufferedIndexInput.java:200-217`).
    fn read_ints(&mut self, ints: Option<&mut [i32]>, offset: usize, length: usize) -> Result<()> {
        let ints = require_array(ints)?;
        read_buffered_array(
            self,
            ints,
            offset as i64,
            length as i64,
            i32::from_le_bytes,
            Self::read_int,
        )
    }

    /// `BufferedIndexInput.readInts` checks no range up front: a `length` that
    /// is not positive reads nothing, and the runs of any other one fail when
    /// they leave `dst`.
    fn read_ints_out_of_range(&mut self, dst: &mut [i32], offset: i32, length: i32) -> Result<()> {
        read_buffered_array(
            self,
            dst,
            i64::from(offset),
            i64::from(length),
            i32::from_le_bytes,
            Self::read_int,
        )
    }
}

impl IndexInput for SlicedIndexInput {
    fn close(&mut self) -> Result<()> {
        self.base.close()
    }

    fn file_pointer(&self) -> Result<i64> {
        Ok(self.buffer_start + self.buffer_position as i64)
    }

    fn length(&self) -> i64 {
        self.length
    }

    /// Equivalent to `BufferedIndexInput.seek(long)`
    /// (`BufferedIndexInput.java:326-337`), which `SlicedIndexInput` inherits:
    /// no check of its own, so a negative position or one past the end fails
    /// on the next read.
    fn seek(&mut self, pos: i64) -> Result<()> {
        let end = self.buffer_start + self.buffer_limit as i64;
        if pos >= self.buffer_start && pos < end {
            self.buffer_position = (pos - self.buffer_start) as usize;
        } else {
            self.buffer_start = pos;
            self.buffer_position = 0;
            self.buffer_limit = 0;
        }
        Ok(())
    }

    fn slice(
        &self,
        slice_description: &str,
        offset: i64,
        length: i64,
    ) -> Result<Box<dyn IndexInput>> {
        let base = self.clone_input()?;
        Ok(Box::new(SlicedIndexInput::new(
            slice_description,
            base,
            offset,
            length,
        )?))
    }

    fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
        let mut base_clone = self.base.clone_input()?;
        base_clone.seek(self.file_offset + self.file_pointer()?)?;
        Ok(Box::new(Self {
            base: base_clone,
            file_offset: self.file_offset,
            length: self.length,
            buffer: vec![0u8; self.buffer_size],
            buffer_start: self.file_pointer()?,
            buffer_position: 0,
            buffer_limit: 0,
            buffer_size: self.buffer_size,
            resource_description: self.resource_description.clone(),
        }))
    }

    fn resource_description(&self) -> &str {
        &self.resource_description
    }

    fn random_access_slice(&self, offset: i64, length: i64) -> Result<Box<dyn RandomAccessInput>> {
        let base = self.clone_input()?;
        Ok(Box::new(SlicedIndexInput::new(
            "randomaccess",
            base,
            offset,
            length,
        )?))
    }
}

impl RandomAccessInput for SlicedIndexInput {
    fn read_byte_at(&mut self, pos: i64) -> Result<u8> {
        let index = self.resolve_position_in_buffer(pos, 1)?;
        Ok(self.buffer[index])
    }

    fn read_bytes_at(
        &mut self,
        pos: i64,
        bytes: &mut [u8],
        offset: usize,
        len: usize,
    ) -> Result<()> {
        // `BufferedIndexInput.readBytes(long, byte[], int, int)`
        // (`BufferedIndexInput.java:251-269`): each `buffer.get(index, bytes,
        // offset, len)` checks the destination range after the buffer was
        // filled, an `IndexOutOfBoundsException` when it does not fit.
        if len <= self.buffer_size {
            if len > 0 {
                let index = self.resolve_position_in_buffer(pos, len)?;
                copy_into_checked(bytes, offset, &self.buffer[index..index + len])?;
            }
        } else {
            let mut pos = pos;
            let mut offset = offset;
            let mut len = len;
            while len > self.buffer_size {
                let index = self.resolve_position_in_buffer(pos, self.buffer_size)?;
                copy_into_checked(bytes, offset, &self.buffer[index..index + self.buffer_size])?;
                len -= self.buffer_size;
                offset += self.buffer_size;
                pos += self.buffer_size as i64;
            }
            let index = self.resolve_position_in_buffer(pos, len)?;
            copy_into_checked(bytes, offset, &self.buffer[index..index + len])?;
        }
        Ok(())
    }

    fn read_short_at(&mut self, pos: i64) -> Result<i16> {
        let index = self.resolve_position_in_buffer(pos, 2)?;
        Ok(BitUtil::read_le_short(&self.buffer, index))
    }

    fn read_int_at(&mut self, pos: i64) -> Result<i32> {
        let index = self.resolve_position_in_buffer(pos, 4)?;
        Ok(BitUtil::read_le_int(&self.buffer, index))
    }

    fn read_long_at(&mut self, pos: i64) -> Result<i64> {
        let index = self.resolve_position_in_buffer(pos, 8)?;
        Ok(BitUtil::read_le_long(&self.buffer, index))
    }
}

/// Abstract base trait for appending data to a file in a Lucene `Directory`.
///
/// Equivalent to `org.apache.lucene.store.IndexOutput`. Implementations are not
/// thread-safe; each thread must use its own instance.  The trait is marked
/// `Send + Sync` so that `Box<dyn IndexOutput>` can be stored in codecs that
/// require thread-safe trait objects (e.g. `PointsWriter`).
pub trait IndexOutput: DataOutput + Send + Sync {
    /// Closes this stream to further operations.
    fn close(&mut self) -> Result<()>;

    /// Returns the current position in this file, where the next write will
    /// occur.
    fn file_pointer(&self) -> i64;

    /// Returns the current checksum of the bytes written so far.
    fn checksum(&self) -> Result<i64>;

    /// Returns the opaque resource description for this output.
    ///
    /// This is also the whole of Java's `IndexOutput.toString()`, whose body is
    /// `return resourceDescription;`, so an output's Java string is exactly
    /// what this returns.
    fn resource_description(&self) -> &str;

    /// Returns the name used to create this output.
    fn name(&self) -> &str;

    /// The identity Java's `==` compares on an `IndexOutput`: the address of
    /// this object. A handle that stands for another stream — several handles
    /// on one stream, where Java passes the same object several times —
    /// answers the stream's identity instead, so that Lucene's identity tests
    /// (`metaOut == indexOut` in `BKDWriter.writeIndex`) see one stream.
    fn output_identity(&self) -> *const () {
        self as *const Self as *const ()
    }

    /// Returns this output's delegate when it is a [`FilterIndexOutput`], and
    /// `None` otherwise.
    ///
    /// Equivalent to what `FilterIndexOutput.unwrap` asks of an output
    /// (`FilterIndexOutput.java:38-43`): `out instanceof FilterIndexOutput`
    /// and `((FilterIndexOutput) out).out`. Rust cannot narrow a
    /// `dyn IndexOutput` to a concrete type, so the question is asked of the
    /// output itself; the default answers `None`, the `false` branch of
    /// `instanceof`. A type that extends `FilterIndexOutput` — a struct that
    /// composes one, such as
    /// [`RateLimitedIndexOutput`] —
    /// answers with that `out`.
    fn as_filter_index_output(&self) -> Option<&dyn IndexOutput> {
        None
    }

    /// Aligns the file pointer to the next multiple of `alignment_bytes` by
    /// writing zero bytes, and returns the aligned position.
    ///
    /// Equivalent to the `final IndexOutput.alignFilePointer(int)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when the alignment is not a
    /// positive power of two, and propagates whatever writing a byte raises.
    fn align_file_pointer(&mut self, alignment_bytes: i32) -> Result<i64> {
        let offset = self.file_pointer();
        let aligned_offset = align_offset(offset, alignment_bytes)?;
        let count = (aligned_offset - offset) as usize;
        for _ in 0..count {
            self.write_byte(0)?;
        }
        Ok(aligned_offset)
    }
}

/// Rounds `offset` up to the next multiple of `alignment_bytes`.
///
/// Equivalent to the `static final IndexOutput.alignOffset(long, int)`. The
/// alignment must be a power of two.
///
/// # Errors
///
/// Returns [`LuceneErrorKind::IllegalArgument`] when `offset` is negative or the
/// alignment is not a positive power of two — the two
/// `IllegalArgumentException`s Java raises — and
/// [`LuceneErrorKind::Arithmetic`] (`long overflow`) when the aligned offset
/// overflows, as `Math.addExact` throws.
pub fn align_offset(offset: i64, alignment_bytes: i32) -> Result<i64> {
    if offset < 0 {
        return Err(LuceneError::illegal_argument(
            "Offset must be positive".to_string(),
        ));
    }
    if alignment_bytes < 0 || alignment_bytes.count_ones() != 1 {
        return Err(LuceneError::illegal_argument(
            "Alignment must be a power of 2".to_string(),
        ));
    }
    let alignment = i64::from(alignment_bytes);
    // `Math.addExact(offset - 1L, alignmentBytes) & (-alignmentBytes)`
    match (offset - 1).checked_add(alignment) {
        Some(sum) => Ok(sum & -alignment),
        None => Err(LuceneError::from(LuceneErrorKind::Arithmetic(
            "long overflow".to_string(),
        ))),
    }
}

/// An [`IndexOutput`] implementation that delegates every call to a wrapped
/// output.
///
/// Equivalent to `org.apache.lucene.store.FilterIndexOutput`. This wrapper is
/// the standard Lucene mechanism for layering behavior (validation, tracking,
/// accounting) on top of an existing output implementation.
///
/// The wrapped output is stored as a trait object; callers that need to unwrap
/// can use [`FilterIndexOutput::get_delegate`] or match on a concrete wrapper
/// type.
pub struct FilterIndexOutput {
    resource_description: String,
    name: String,
    inner: Box<dyn IndexOutput>,
}

impl FilterIndexOutput {
    /// Creates a new filter output delegating to `inner`.
    pub fn new(
        resource_description: impl Into<String>,
        name: impl Into<String>,
        inner: Box<dyn IndexOutput>,
    ) -> Self {
        Self {
            resource_description: resource_description.into(),
            name: name.into(),
            inner,
        }
    }

    /// Returns the wrapped output.
    pub fn get_delegate(&self) -> &dyn IndexOutput {
        self.inner.as_ref()
    }

    /// Returns the wrapped output for mutation.
    ///
    /// Java exposes the delegate as the `protected final IndexOutput out`
    /// field, which subclasses such as
    /// [`RateLimitedIndexOutput`] write
    /// through directly. Rust has no protected fields, so this accessor takes
    /// its place; `get_delegate` remains the read-only equivalent of
    /// `getDelegate()`.
    pub fn get_delegate_mut(&mut self) -> &mut dyn IndexOutput {
        self.inner.as_mut()
    }

    /// Unwraps all `FilterIndexOutput`s until the first output that is not
    /// one, and returns it.
    ///
    /// Equivalent to `org.apache.lucene.store.FilterIndexOutput#unwrap`
    /// (`FilterIndexOutput.java:38-43`): while the output is a
    /// `FilterIndexOutput`, step into its `out`. Each output reports whether
    /// it is one, and its delegate, through
    /// [`IndexOutput::as_filter_index_output`].
    pub fn unwrap(output: &dyn IndexOutput) -> &dyn IndexOutput {
        let mut output = output;
        while let Some(delegate) = output.as_filter_index_output() {
            output = delegate;
        }
        output
    }
}

impl DataOutput for FilterIndexOutput {
    /// `IndexOutput.toString()`: the resource description
    /// (`IndexOutput.java:73-75`).
    fn to_java_string(&self) -> String {
        self.resource_description().to_string()
    }

    fn write_byte(&mut self, b: u8) -> Result<()> {
        self.inner.write_byte(b)
    }

    fn write_bytes(&mut self, b: &[u8], offset: usize, len: usize) -> Result<()> {
        self.inner.write_bytes(b, offset, len)
    }
}

impl IndexOutput for FilterIndexOutput {
    fn close(&mut self) -> Result<()> {
        self.inner.close()
    }

    fn file_pointer(&self) -> i64 {
        self.inner.file_pointer()
    }

    fn checksum(&self) -> Result<i64> {
        self.inner.checksum()
    }

    fn resource_description(&self) -> &str {
        &self.resource_description
    }

    fn name(&self) -> &str {
        &self.name
    }

    /// A `FilterIndexOutput`, over its `out`.
    fn as_filter_index_output(&self) -> Option<&dyn IndexOutput> {
        Some(self.inner.as_ref())
    }
}

impl std::fmt::Debug for FilterIndexOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FilterIndexOutput")
            .field("name", &self.name)
            .field("resource_description", &self.resource_description)
            .finish()
    }
}

/// `Objects.checkFromIndexSize(offset, length, len)` for an array of `len`
/// elements.
///
/// # Errors
///
/// `IndexOutOfBoundsException("Range [offset, offset + length) out of bounds
/// for length len")` when the range is not inside the array.
pub(crate) fn check_from_index_size(offset: usize, length: usize, len: usize) -> Result<()> {
    if offset > len || length > len - offset {
        return Err(LuceneError::unchecked(
            "java.lang.IndexOutOfBoundsException",
            format!("Range [{offset}, {offset} + {length}) out of bounds for length {len}"),
        ));
    }
    Ok(())
}

/// A [`DataInput`] that reads from a byte buffer owned by the caller.
///
/// Port of `org.apache.lucene.store.ByteArrayDataInput`.
///
/// The input is a *window* over the caller's array. A reset fixes a read
/// position and a limit — `offset + len` of the region it was handed — and
/// every read advances the position by exactly the number of bytes it
/// consumed. Lucene warns that this class "omits all low-level checks"
/// (`ByteArrayDataInput.java:24`).
///
/// The window is what [`length`](Self::length) and [`eof`](Self::eof) answer
/// against; it is **not** a bound on the reads. Java's `readByte` is
/// `bytes[pos++]` and its `readBytes` a bare `System.arraycopy`
/// (`ByteArrayDataInput.java:135-137`, `:141-144`), and neither consults
/// `limit`, so a window that over-reads silently takes the bytes that follow
/// it in the backing array and fails only at the array's own end. This port
/// reproduces that, because callers that hand out one window per record — the
/// term-vectors reader is one — use `length()` to know where a record ends
/// while the reads themselves run against the whole block.
///
/// The little-endian `read_short`, `read_int` and `read_long` overrides are not
/// decoration. Lucene reads the whole width through a `VarHandle` in one move
/// (`ByteArrayDataInput.java:84-109`) rather than assembling it byte by byte;
/// the bytes consumed and the value produced are identical either way, which is
/// what index-file compatibility depends on.
///
/// # Ownership
///
/// Java keeps a reference to a `byte[]` that belongs to the caller, and the
/// caller keeps using its own array while the input reads it. Rust spells that
/// same borrowed, caller-owned buffer `&'a [u8]`, so this type carries a
/// lifetime parameter the Java class has no need for. Nothing else changes: the
/// input allocates nothing, copies nothing, and owns nothing.
///
/// # Reading too much
///
/// Reading past the end of the backing array raises
/// `ArrayIndexOutOfBoundsException` — "NOTE: AIOOBE not EOF if you read too
/// much" (`ByteArrayDataInput.java:133`, `:139`) — as an
/// [`LuceneErrorKind::Unchecked`] error of that class. The position moves as
/// in Java: the fixed-width reads advance it even when they fail, and
/// [`skip_bytes`](DataInput::skip_bytes) checks nothing, so a skip outside the
/// array is reported by the next read.
///
/// # Examples
///
/// ```
/// use rucene::store::{ByteArrayDataInput, DataInput};
///
/// let buffer = [9u8, 9, 1, 0, 0, 0, 9];
/// let mut input = ByteArrayDataInput::with_range(&buffer, 2, 4);
/// assert_eq!(input.read_int()?, 1);
/// assert!(input.eof());
/// assert_eq!(input.length(), 6);
/// # Ok::<(), rucene::error::LuceneError>(())
/// ```
#[derive(Clone, Debug)]
pub struct ByteArrayDataInput<'a> {
    bytes: &'a [u8],
    pos: usize,
    limit: usize,
}

impl<'a> ByteArrayDataInput<'a> {
    /// Creates an input positioned at the start of `bytes`, limited by its
    /// length.
    ///
    /// Equivalent to `ByteArrayDataInput(byte[])`.
    pub fn new(bytes: &'a [u8]) -> Self {
        let mut input = Self::empty();
        input.reset(bytes);
        input
    }

    /// Creates an input over the window `bytes[offset..offset + len]`.
    ///
    /// Equivalent to `ByteArrayDataInput(byte[], int, int)`.
    pub fn with_range(bytes: &'a [u8], offset: usize, len: usize) -> Self {
        let mut input = Self::empty();
        input.reset_range(bytes, offset, len);
        input
    }

    /// Creates an input over an empty buffer, which reads nothing until it is
    /// reset.
    ///
    /// Equivalent to `ByteArrayDataInput()`, which resets over
    /// `BytesRef.EMPTY_BYTES`.
    pub fn empty() -> Self {
        Self {
            bytes: <&[u8]>::default(),
            pos: 0,
            limit: 0,
        }
    }

    /// Points the input at `bytes`, positioned at its start and limited by its
    /// length.
    ///
    /// Equivalent to `ByteArrayDataInput#reset(byte[])`.
    pub fn reset(&mut self, bytes: &'a [u8]) {
        let len = bytes.len();
        self.reset_range(bytes, 0, len);
    }

    /// Points the input at the window `bytes[offset..offset + len]`, positioned
    /// at `offset`.
    ///
    /// Like Lucene, this performs no bounds check of its own: a window outside
    /// `bytes` is reported only when a read reaches past the end of the buffer.
    ///
    /// Equivalent to `ByteArrayDataInput#reset(byte[], int, int)`.
    pub fn reset_range(&mut self, bytes: &'a [u8], offset: usize, len: usize) {
        self.bytes = bytes;
        self.pos = offset;
        self.limit = offset + len;
    }

    /// Rewinds the read position to the start of the backing buffer.
    ///
    /// Lucene notes that this "is not right if you had called reset w/ non-zero
    /// offset" (`ByteArrayDataInput.java:51-52`), and the same caveat applies
    /// here.
    ///
    /// Equivalent to `ByteArrayDataInput#rewind`.
    pub fn rewind(&mut self) {
        self.pos = 0;
    }

    /// Returns the current read position.
    ///
    /// Equivalent to `ByteArrayDataInput#getPosition`.
    pub fn position(&self) -> usize {
        self.pos
    }

    /// Sets the read position.
    ///
    /// Like Lucene, this performs no bounds check; a position past the end of
    /// the buffer is reported only when a later read reaches it.
    ///
    /// Equivalent to `ByteArrayDataInput#setPosition`.
    pub fn set_position(&mut self, pos: usize) {
        self.pos = pos;
    }

    /// Returns the window's limit — `offset + len` of the region this input was
    /// reset over, not the length of the backing buffer.
    ///
    /// Equivalent to `ByteArrayDataInput#length`.
    pub fn length(&self) -> usize {
        self.limit
    }

    /// Returns `true` once the read position has reached the window's limit.
    ///
    /// Equivalent to `ByteArrayDataInput#eof`.
    pub fn eof(&self) -> bool {
        self.pos == self.limit
    }

    /// Reads a little-endian value of `WIDTH` bytes through Java's
    /// `BitUtil.VH_LE_*` byte-array view, then advances the position by `WIDTH`
    /// whether the read failed or not, as Java's `finally { pos += WIDTH; }`
    /// (`ByteArrayDataInput.java:84-109`).
    ///
    /// The view checks `Preconditions.checkIndex(pos, bytes.length - (WIDTH -
    /// 1))`, an `ArrayIndexOutOfBoundsException` (`Index <pos> out of bounds
    /// for length <bytes.length - WIDTH + 1>`) when the value does not fit.
    fn read_le<const WIDTH: usize>(&mut self) -> Result<[u8; WIDTH]> {
        match self
            .pos
            .checked_add(WIDTH)
            .filter(|end| *end <= self.bytes.len())
        {
            Some(end) => {
                let mut value = [0u8; WIDTH];
                value.copy_from_slice(&self.bytes[self.pos..end]);
                self.pos = end;
                Ok(value)
            }
            None => Err(self.read_too_much(WIDTH)),
        }
    }

    /// The `ArrayIndexOutOfBoundsException` of a read of `width` bytes at the
    /// position, which Java has advanced past them by the time it is thrown.
    #[cold]
    fn read_too_much(&mut self, width: usize) -> LuceneError {
        let pos = self.pos as i32;
        self.move_position(width as i64);
        // `bytes.length - (width - 1)`, negative for an array shorter than that.
        let length = self.bytes.len() as i64 - (width as i64 - 1);
        LuceneError::unchecked(
            "java.lang.ArrayIndexOutOfBoundsException",
            format!("Index {pos} out of bounds for length {length}"),
        )
    }

    /// `pos += count`: `int` arithmetic that wraps. A negative position is held
    /// as its two's complement, which is past any array, so the next read fails
    /// as Java's does.
    fn move_position(&mut self, count: i64) {
        self.pos = (i64::from(self.pos as i32).wrapping_add(count) as i32) as isize as usize;
    }
}

impl DataInput for ByteArrayDataInput<'_> {
    /// `ByteArrayDataInput` overrides no `toString()`, so `Object`'s applies.
    fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Owned(crate::index::index_reader::java_object_to_string(
            "org.apache.lucene.store.ByteArrayDataInput",
            self,
        ))
    }

    /// Equivalent to `ByteArrayDataInput#readByte` (`return bytes[pos++]`):
    /// an `ArrayIndexOutOfBoundsException` past the end of the backing array,
    /// with the position advanced.
    fn read_byte(&mut self) -> Result<u8> {
        match self.bytes.get(self.pos) {
            Some(&b) => {
                self.pos += 1;
                Ok(b)
            }
            None => Err(self.read_too_much(1)),
        }
    }

    /// `System.arraycopy(bytes, pos, b, offset, len)`
    /// (`ByteArrayDataInput.java:141-144`): `ArrayIndexOutOfBoundsException`
    /// for a negative length or destination index.
    fn read_bytes_out_of_range(&mut self, b: &mut [u8], offset: i32, len: i32) -> Result<()> {
        let message = if offset < 0 {
            format!(
                "arraycopy: destination index {offset} out of bounds for byte[{}]",
                b.len()
            )
        } else {
            format!("arraycopy: length {len} is negative")
        };
        Err(LuceneError::from(LuceneErrorKind::Unchecked {
            class: "java.lang.ArrayIndexOutOfBoundsException",
            message: Some(message),
            cause: None,
        }))
    }

    /// Equivalent to `ByteArrayDataInput#readBytes(byte[], int, int)`
    /// (`ByteArrayDataInput.java:141-144`): `System.arraycopy(bytes, pos, b,
    /// offset, len)`, with its checks and messages, then `pos += len`.
    fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
        let b = crate::store::require_array(b)?;
        crate::util::java_byte_arraycopy(
            self.bytes,
            self.pos as i32,
            b,
            offset as i32,
            len as i32,
        )?;
        self.pos += len;
        Ok(())
    }

    /// Equivalent to `ByteArrayDataInput#skipBytes(long)`
    /// (`ByteArrayDataInput.java:79-82`): `pos += count`, a compound
    /// assignment that narrows `pos + count` to `int`, with no check of its
    /// own — a negative count moves backwards, and a position past the end
    /// fails only on the next read.
    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
        self.move_position(num_bytes);
        Ok(())
    }

    /// Equivalent to `ByteArrayDataInput#readShort`, which reads the two bytes
    /// through `BitUtil.VH_LE_SHORT` (`ByteArrayDataInput.java:84-91`).
    fn read_short(&mut self) -> Result<i16> {
        Ok(i16::from_le_bytes(self.read_le::<2>()?))
    }

    /// Equivalent to `ByteArrayDataInput#readInt`, which reads the four bytes
    /// through `BitUtil.VH_LE_INT` (`ByteArrayDataInput.java:93-100`).
    fn read_int(&mut self) -> Result<i32> {
        Ok(i32::from_le_bytes(self.read_le::<4>()?))
    }

    /// Equivalent to `ByteArrayDataInput#readLong`, which reads the eight bytes
    /// through `BitUtil.VH_LE_LONG` (`ByteArrayDataInput.java:102-109`).
    fn read_long(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.read_le::<8>()?))
    }

    // `readVInt` and `readVLong` are deliberately not overridden. Java's
    // overrides (`ByteArrayDataInput.java:111-131`) call `super` and do nothing
    // but convert the `IOException` that `DataInput` declares — and that this
    // class can never raise — into an `AssertionError`. They exist to strip a
    // checked exception from the signature, not to decode anything differently.
    // Rust has no checked exceptions, so the inherited default already is that
    // override, byte for byte.
}

/// A [`DataOutput`] backed by an owned, growable [`Vec<u8>`].
///
/// This type is **not** a port of any Lucene class: it has no counterpart in
/// Apache Lucene Core 10.6.1. It is a crate-local test and utility sink that
/// appends to a buffer it owns and never runs out of room, and it takes every
/// encoding (`writeVInt`, `writeString`, ...) from the [`DataOutput`] default
/// methods, so the bytes it produces are the ones Lucene's `DataOutput`
/// produces.
///
/// Do not mistake it for [`ByteArrayDataOutput`], which is the port of
/// `org.apache.lucene.store.ByteArrayDataOutput` and writes into a
/// caller-supplied buffer of fixed size; nor for [`ByteBuffersDataOutput`],
/// which is the port of `org.apache.lucene.store.ByteBuffersDataOutput`,
/// Lucene's own growable in-memory `DataOutput`, and carries the paged blocks,
/// the reuse pool and the random-access API that this type does not have.
#[derive(Clone, Debug, Default)]
pub struct VecDataOutput {
    bytes: Vec<u8>,
}

impl VecDataOutput {
    /// Creates an empty output.
    pub fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    /// Creates an output with the given initial capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(capacity),
        }
    }

    /// Consumes the output and returns the written bytes.
    pub fn into_inner(self) -> Vec<u8> {
        self.bytes
    }

    /// Returns a reference to the written bytes.
    pub fn as_inner(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns the number of bytes written.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Returns true if no bytes have been written.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

impl DataOutput for VecDataOutput {
    fn write_byte(&mut self, b: u8) -> Result<()> {
        self.bytes.push(b);
        Ok(())
    }

    fn write_bytes(&mut self, b: &[u8], offset: usize, len: usize) -> Result<()> {
        let end = offset
            .checked_add(len)
            .ok_or_else(|| LuceneError::illegal_argument("offset + len overflowed".to_string()))?;
        if end > b.len() {
            return Err(LuceneError::illegal_argument(format!(
                "source buffer too small: offset={offset}, len={len}, buf.len()={}",
                b.len()
            )));
        }
        self.bytes.extend_from_slice(&b[offset..end]);
        Ok(())
    }
}

/// A [`DataOutput`] that writes into a byte buffer owned by the caller.
///
/// Port of `org.apache.lucene.store.ByteArrayDataOutput`.
///
/// The buffer never grows. The output tracks a write position and a limit —
/// `offset + len` of the region it was handed — and every write advances the
/// position by exactly the number of bytes it wrote. Lucene warns that this
/// class "omits most low-level checks, so be sure to test heavily with
/// assertions enabled" (`ByteArrayDataOutput.java:23-24`); the warning applies
/// here unchanged, and the checks sit in the same places.
///
/// The little-endian `write_short`, `write_int` and `write_long` overrides are
/// not decoration. Beyond writing the four or eight bytes in one move, they
/// check the whole width against the limit *before* writing anything
/// (`ByteArrayDataOutput.java:74-92`), so a write that does not fit leaves both
/// the buffer and the position untouched — whereas the byte-at-a-time defaults
/// of [`DataOutput`] would have written part of the value first. The bytes
/// produced are identical either way, which is what index-file compatibility
/// depends on.
///
/// # Ownership
///
/// Java keeps a reference to a `byte[]` that belongs to the caller, and the
/// caller reads its own array back once writing is done. Rust spells that same
/// borrowed, caller-owned buffer `&'a mut [u8]`, so this type carries a
/// lifetime parameter the Java class has no need for. Nothing else changes:
/// the output allocates nothing, grows nothing, owns nothing, and the bytes
/// land in the caller's buffer.
///
/// # Divergence: `assert` becomes `debug_assert!`
///
/// Lucene guards every write with a Java `assert` against the limit
/// (`ByteArrayDataOutput.java:62`, `:68`, `:75`, `:82`, `:89`), which the JVM
/// evaluates only when assertions are enabled — as Lucene's own tests run them,
/// with `-ea` — and skips entirely in a default production JVM.
/// `debug_assert!` is exactly that conditionally-compiled check: active in
/// debug and test builds, compiled out in release. The behaviour therefore
/// matches on both sides of the switch. Past the limit but still inside the
/// buffer, a release build of either implementation writes silently; past the
/// end of the buffer itself, Java's array bound raises
/// `ArrayIndexOutOfBoundsException` and Rust's slice bound panics, in every
/// build profile. Memory safety is never at stake in either language.
///
/// # Examples
///
/// ```
/// use rucene::store::{ByteArrayDataOutput, DataOutput};
///
/// let mut buffer = [0u8; 8];
/// let mut out = ByteArrayDataOutput::new(&mut buffer);
/// out.write_int(1)?;
/// out.write_short(2)?;
/// assert_eq!(out.position(), 6);
/// assert_eq!(buffer, [1, 0, 0, 0, 2, 0, 0, 0]);
/// # Ok::<(), rucene::error::LuceneError>(())
/// ```
#[derive(Debug)]
pub struct ByteArrayDataOutput<'a> {
    bytes: &'a mut [u8],
    pos: usize,
    limit: usize,
}

impl<'a> ByteArrayDataOutput<'a> {
    /// Creates an output positioned at the start of `bytes`, limited by its
    /// length.
    ///
    /// Equivalent to `ByteArrayDataOutput(byte[])`.
    pub fn new(bytes: &'a mut [u8]) -> Self {
        let mut out = Self::empty();
        out.reset(bytes);
        out
    }

    /// Creates an output over `bytes[offset..offset + len]`.
    ///
    /// Equivalent to `ByteArrayDataOutput(byte[], int, int)`.
    pub fn with_range(bytes: &'a mut [u8], offset: usize, len: usize) -> Self {
        let mut out = Self::empty();
        out.reset_range(bytes, offset, len);
        out
    }

    /// Creates an output over an empty buffer, which cannot be written to
    /// until it is reset.
    ///
    /// Equivalent to `ByteArrayDataOutput()`, which resets over
    /// `BytesRef.EMPTY_BYTES`.
    pub fn empty() -> Self {
        Self {
            bytes: <&mut [u8]>::default(),
            pos: 0,
            limit: 0,
        }
    }

    /// Points the output at `bytes`, positioned at its start and limited by
    /// its length.
    ///
    /// Equivalent to `ByteArrayDataOutput#reset(byte[])`.
    pub fn reset(&mut self, bytes: &'a mut [u8]) {
        let len = bytes.len();
        self.reset_range(bytes, 0, len);
    }

    /// Points the output at `bytes[offset..offset + len]`, positioned at
    /// `offset`.
    ///
    /// Like Lucene, this performs no bounds check of its own: a range outside
    /// `bytes` is only reported when a write reaches past the end of the
    /// buffer.
    ///
    /// Equivalent to `ByteArrayDataOutput#reset(byte[], int, int)`.
    pub fn reset_range(&mut self, bytes: &'a mut [u8], offset: usize, len: usize) {
        self.bytes = bytes;
        self.pos = offset;
        self.limit = offset + len;
    }

    /// Returns the current write position.
    ///
    /// Equivalent to `ByteArrayDataOutput#getPosition`.
    pub fn position(&self) -> usize {
        self.pos
    }
}

impl DataOutput for ByteArrayDataOutput<'_> {
    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.store.ByteArrayDataOutput"
    }

    fn write_byte(&mut self, b: u8) -> Result<()> {
        debug_assert!(
            self.pos < self.limit,
            "write past limit: pos={}, limit={}",
            self.pos,
            self.limit
        );
        self.bytes[self.pos] = b;
        self.pos += 1;
        Ok(())
    }

    fn write_bytes(&mut self, b: &[u8], offset: usize, len: usize) -> Result<()> {
        debug_assert!(
            self.pos + len <= self.limit,
            "write past limit: pos={}, len={len}, limit={}",
            self.pos,
            self.limit
        );
        self.bytes[self.pos..self.pos + len].copy_from_slice(&b[offset..offset + len]);
        self.pos += len;
        Ok(())
    }

    fn write_short(&mut self, i: i16) -> Result<()> {
        debug_assert!(
            self.pos + 2 <= self.limit,
            "write past limit: pos={}, limit={}",
            self.pos,
            self.limit
        );
        self.bytes[self.pos..self.pos + 2].copy_from_slice(&i.to_le_bytes());
        self.pos += 2;
        Ok(())
    }

    fn write_int(&mut self, i: i32) -> Result<()> {
        debug_assert!(
            self.pos + 4 <= self.limit,
            "write past limit: pos={}, limit={}",
            self.pos,
            self.limit
        );
        self.bytes[self.pos..self.pos + 4].copy_from_slice(&i.to_le_bytes());
        self.pos += 4;
        Ok(())
    }

    fn write_long(&mut self, i: i64) -> Result<()> {
        debug_assert!(
            self.pos + 8 <= self.limit,
            "write past limit: pos={}, limit={}",
            self.pos,
            self.limit
        );
        self.bytes[self.pos..self.pos + 8].copy_from_slice(&i.to_le_bytes());
        self.pos += 8;
        Ok(())
    }
}

/// A [`DataInput`] wrapping any [`std::io::Read`] stream.
///
/// Equivalent to `org.apache.lucene.store.InputStreamDataInput`.
pub struct InputStreamDataInput<R: Read> {
    input: R,
}

impl<R: Read> InputStreamDataInput<R> {
    /// Creates a new input wrapping `input`.
    pub fn new(input: R) -> Self {
        Self { input }
    }

    /// Closes the underlying stream.
    ///
    /// Equivalent to `InputStreamDataInput.close()`, which is the whole of the
    /// `java.io.Closeable` the class implements: `is.close()`
    /// (`InputStreamDataInput.java:52-54`).
    ///
    /// **Divergence from Lucene 10.6.1.** Java's `close()` leaves the
    /// `InputStreamDataInput` alive, and a read after it fails at run time with
    /// whatever the closed stream raises. Rust has no `close` on
    /// [`Read`] — a handle is released when its owner is dropped
    /// — so this takes `self`, drops the owned stream, and turns "no reads
    /// after close" into a compile error instead of a run-time one. The
    /// signature still returns [`Result`] so that a stream whose release can
    /// fail has somewhere to report it.
    ///
    /// # Errors
    ///
    /// Never fails for a plain [`Read`]; the result is part of
    /// the ported signature.
    pub fn close(self) -> Result<()> {
        drop(self.input);
        Ok(())
    }
}

impl<R: Read> DataInput for InputStreamDataInput<R> {
    /// `InputStreamDataInput` overrides no `toString()`, so `Object`'s applies.
    fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Owned(crate::index::index_reader::java_object_to_string(
            "org.apache.lucene.store.InputStreamDataInput",
            self,
        ))
    }

    /// Equivalent to `InputStreamDataInput.readByte()`
    /// (`InputStreamDataInput.java:32-37`): `is.read()`, whose own failure
    /// propagates, and `new EOFException()` at the end of the stream.
    fn read_byte(&mut self) -> Result<u8> {
        let mut buf = [0u8; 1];
        loop {
            match self.input.read(&mut buf) {
                Ok(0) => return Err(eof_exception()),
                Ok(_) => return Ok(buf[0]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(LuceneError::from(e)),
            }
        }
    }

    /// Equivalent to `InputStreamDataInput.readBytes(byte[], int, int)`
    /// (`InputStreamDataInput.java:39-50`): `is.read(b, offset, len)` while
    /// `len > 0`, whose `Objects.checkFromIndexSize` range check throws
    /// `IndexOutOfBoundsException`, and `new EOFException()` when the stream
    /// ends first.
    fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
        let b = crate::store::require_array(b)?;
        let mut offset = offset;
        let mut len = len;
        while len > 0 {
            if offset > b.len() || len > b.len() - offset {
                return Err(check_from_index_size_ioobe(
                    offset as i32,
                    len as i32,
                    b.len(),
                ));
            }
            match self.input.read(&mut b[offset..offset + len]) {
                Ok(0) => return Err(eof_exception()),
                Ok(cnt) => {
                    len -= cnt;
                    offset += cnt;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(LuceneError::from(e)),
            }
        }
        Ok(())
    }

    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
        // `InputStreamDataInput.skipBytes` (`InputStreamDataInput.java:58-67`).
        if num_bytes < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "numBytes must be >= 0, got {num_bytes}"
            )));
        }
        let skipped = io::copy(
            &mut self.input.by_ref().take(num_bytes as u64),
            &mut io::sink(),
        )
        .map_err(LuceneError::from)?;
        debug_assert!(skipped as i64 <= num_bytes);
        if (skipped as i64) < num_bytes {
            // `throw new EOFException()`
            return Err(LuceneError::from(LuceneErrorKind::Io(
                crate::store::java_nio_file::JavaIoException::new(
                    crate::store::java_nio_file::EOF_EXCEPTION,
                    None,
                )
                .into_io_error(),
            )));
        }
        Ok(())
    }
}

impl<R: Read> std::fmt::Debug for InputStreamDataInput<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InputStreamDataInput")
            .finish_non_exhaustive()
    }
}

/// A [`DataOutput`] wrapping any [`std::io::Write`] stream.
///
/// Equivalent to `org.apache.lucene.store.OutputStreamDataOutput`.
pub struct OutputStreamDataOutput<W: Write> {
    output: W,
}

impl<W: Write> OutputStreamDataOutput<W> {
    /// Creates a new output wrapping `output`.
    pub fn new(output: W) -> Self {
        Self { output }
    }

    /// Consumes this wrapper and returns the underlying stream.
    pub fn into_inner(self) -> W {
        self.output
    }

    /// Flushes and closes the underlying stream.
    ///
    /// Equivalent to `OutputStreamDataOutput.close()`, which is the whole of
    /// the `java.io.Closeable` the class implements: `os.close()`
    /// (`OutputStreamDataOutput.java:38-41`). Closing a buffered
    /// `java.io.OutputStream` writes out whatever it still holds before
    /// releasing the file, and that is the half that is observable in the
    /// bytes on disk — so this flushes and **propagates** the error.
    ///
    /// Dropping the writer instead is not the same thing:
    /// [`BufWriter`](std::io::BufWriter) flushes on drop but discards any error
    /// it hits, so a truncated file would be reported as a successful write.
    ///
    /// **Divergence from Lucene 10.6.1.** As with
    /// [`InputStreamDataInput::close`], Java's `close()` leaves the object
    /// alive and later writes fail at run time; this takes `self`, so the
    /// release of the handle happens when the owned writer is dropped and a
    /// write after close does not compile.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::Io`] if the buffered bytes cannot be written out.
    pub fn close(mut self) -> Result<()> {
        self.output.flush().map_err(LuceneError::from)
    }
}

impl<W: Write> DataOutput for OutputStreamDataOutput<W> {
    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.store.OutputStreamDataOutput"
    }

    fn write_byte(&mut self, b: u8) -> Result<()> {
        self.output.write_all(&[b]).map_err(LuceneError::from)
    }

    /// Equivalent to `OutputStreamDataOutput.writeBytes(byte[], int, int)`
    /// (`OutputStreamDataOutput.java:36-39`): `os.write(b, offset, length)`,
    /// whose `Objects.checkFromIndexSize` range check throws
    /// `IndexOutOfBoundsException`.
    fn write_bytes(&mut self, b: &[u8], offset: usize, len: usize) -> Result<()> {
        if offset > b.len() || len > b.len() - offset {
            return Err(check_from_index_size_ioobe(
                offset as i32,
                len as i32,
                b.len(),
            ));
        }
        self.output
            .write_all(&b[offset..offset + len])
            .map_err(LuceneError::from)
    }
}

impl<W: Write> std::fmt::Debug for OutputStreamDataOutput<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutputStreamDataOutput")
            .finish_non_exhaustive()
    }
}

/// A mock [`IndexInput`] backed by an in-memory byte buffer.
///
/// This is intended for tests and utilities. Reads, seeks, slices, and clones
/// behave like a real file-based input, and the input becomes unreadable after
/// it is closed.
#[derive(Clone, Debug)]
pub struct MockIndexInput {
    resource_description: String,
    data: Vec<u8>,
    pos: usize,
    closed: bool,
}

impl MockIndexInput {
    /// Creates a new input positioned at the start of `data`.
    pub fn new(data: Vec<u8>, resource_description: impl Into<String>) -> Self {
        Self {
            resource_description: resource_description.into(),
            data,
            pos: 0,
            closed: false,
        }
    }

    /// Borrows the whole buffer as a [`ByteArrayDataInput`] positioned where
    /// the last read left off.
    ///
    /// This mock owns the bytes it serves, which
    /// [`ByteArrayDataInput`] — a window over a buffer the caller owns — cannot
    /// do: a struct holding both the buffer and a view of it is a
    /// self-reference Rust forbids. The read position therefore lives here and
    /// the view is rebuilt around it for each read, so every read still goes
    /// through the same code and behaves identically.
    fn view(&self) -> ByteArrayDataInput<'_> {
        let len = self.data.len();
        ByteArrayDataInput::with_range(&self.data, self.pos, len - self.pos)
    }

    /// Creates a new input over a copy of `slice`.
    pub fn from_slice(slice: &[u8], resource_description: impl Into<String>) -> Self {
        Self::new(slice.to_vec(), resource_description)
    }

    /// Returns `true` if this input has been closed.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    fn ensure_open(&self) -> Result<()> {
        if self.closed {
            return Err(LuceneError::illegal_state(format!(
                "Already closed: {}",
                self.resource_description
            )));
        }
        Ok(())
    }
}

impl DataInput for MockIndexInput {
    /// `IndexInput.toString()` returns the resource description.
    fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(crate::store::IndexInput::resource_description(self))
    }

    fn read_byte(&mut self) -> Result<u8> {
        self.ensure_open()?;
        let mut view = self.view();
        let b = view.read_byte()?;
        let pos = view.position();
        self.pos = pos;
        Ok(b)
    }

    fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
        self.ensure_open()?;
        let mut view = self.view();
        view.read_bytes(b, offset, len)?;
        let pos = view.position();
        self.pos = pos;
        Ok(())
    }

    /// An `IndexInput` that does not override `skipBytes` runs
    /// `IndexInput.skipBytes` (`IndexInput.java:86-92`): a seek on this input,
    /// which refuses a position past the end.
    ///
    /// Routing the skip through the [`ByteArrayDataInput`] view instead would
    /// take its unchecked `pos += count` and leave `pos` past `data`, which the
    /// next `Self::view` cannot window.
    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
        self.ensure_open()?;
        if num_bytes < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "numBytes must be >= 0, got {num_bytes}"
            )));
        }
        let skip_to = self.pos as i64 + num_bytes;
        IndexInput::seek(self, skip_to)
    }
}

impl IndexInput for MockIndexInput {
    fn close(&mut self) -> Result<()> {
        self.closed = true;
        Ok(())
    }

    fn file_pointer(&self) -> Result<i64> {
        Ok(self.pos as i64)
    }

    fn length(&self) -> i64 {
        self.data.len() as i64
    }

    fn seek(&mut self, pos: i64) -> Result<()> {
        self.ensure_open()?;
        if pos < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "position must be non-negative (got: {pos})"
            )));
        }
        let pos = pos as usize;
        if pos > self.data.len() {
            return Err(LuceneError::from(LuceneErrorKind::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("seek past EOF: position={pos}, length={}", self.data.len()),
            ))));
        }
        self.pos = pos;
        Ok(())
    }

    fn slice(
        &self,
        slice_description: &str,
        offset: i64,
        length: i64,
    ) -> Result<Box<dyn IndexInput>> {
        if offset < 0 || length < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "slice offset ({offset}) and length ({length}) must be non-negative"
            )));
        }
        let offset = offset as usize;
        let length = length as usize;
        let end = offset.checked_add(length).ok_or_else(|| {
            LuceneError::illegal_argument("slice offset + length overflowed".to_string())
        })?;
        if end > self.data.len() {
            return Err(LuceneError::illegal_argument(format!(
                "slice(offset={offset}, length={length}) out of bounds, input length={}",
                self.data.len()
            )));
        }
        let bytes = self.data[offset..end].to_vec();
        let desc = format!("{} [slice={slice_description}]", self.resource_description);
        Ok(Box::new(MockIndexInput::new(bytes, desc)))
    }

    fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
        Ok(Box::new(self.clone()))
    }

    fn resource_description(&self) -> &str {
        &self.resource_description
    }
}

/// A mock [`IndexOutput`] backed by an in-memory byte buffer.
///
/// This is intended for tests and utilities. Writes are tracked with a CRC-32
/// checksum matching Java's `java.util.zip.CRC32`, and the output becomes
/// unwritable after it is closed.
#[derive(Clone, Debug)]
pub struct MockIndexOutput {
    resource_description: String,
    name: String,
    data: VecDataOutput,
    closed: bool,
}

impl MockIndexOutput {
    /// Creates a new empty output.
    pub fn new(resource_description: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            resource_description: resource_description.into(),
            name: name.into(),
            data: VecDataOutput::new(),
            closed: false,
        }
    }

    /// Consumes the output and returns the written bytes.
    pub fn into_inner(self) -> Vec<u8> {
        self.data.into_inner()
    }

    /// Returns a reference to the written bytes.
    pub fn as_inner(&self) -> &[u8] {
        self.data.as_inner()
    }

    /// Returns `true` if no bytes have been written yet.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Returns `true` if this output has been closed.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    fn ensure_open(&self) -> Result<()> {
        if self.closed {
            return Err(LuceneError::illegal_state(format!(
                "Already closed: {}",
                self.resource_description
            )));
        }
        Ok(())
    }
}

impl DataOutput for MockIndexOutput {
    /// `IndexOutput.toString()`: the resource description
    /// (`IndexOutput.java:73-75`).
    fn to_java_string(&self) -> String {
        self.resource_description().to_string()
    }

    fn write_byte(&mut self, b: u8) -> Result<()> {
        self.ensure_open()?;
        self.data.write_byte(b)
    }

    fn write_bytes(&mut self, b: &[u8], offset: usize, len: usize) -> Result<()> {
        self.ensure_open()?;
        self.data.write_bytes(b, offset, len)
    }
}

impl IndexOutput for MockIndexOutput {
    fn close(&mut self) -> Result<()> {
        self.closed = true;
        Ok(())
    }

    fn file_pointer(&self) -> i64 {
        self.data.len() as i64
    }

    fn checksum(&self) -> Result<i64> {
        self.ensure_open()?;
        Ok(crc32fast::hash(self.data.as_inner()) as i64)
    }

    fn resource_description(&self) -> &str {
        &self.resource_description
    }

    fn name(&self) -> &str {
        &self.name
    }
}

// -----------------------------------------------------------------------------
// IOContext, hints, and directory metadata
// -----------------------------------------------------------------------------

/// Context in which a [`Directory`] operation is being performed.
///
/// Equivalent to `org.apache.lucene.store.IOContext.Context`. Lucene 10.6.1
/// distinguishes merge, flush, and default contexts; read/write hints are
/// expressed separately via [`FileOpenHint`] values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Context {
    /// Default context for ordinary reads and writes.
    Default,
    /// Context associated with a segment merge.
    Merge,
    /// Context associated with a segment flush.
    Flush,
}

/// Advice regarding the likely read access pattern for a file.
///
/// Equivalent to `org.apache.lucene.store.ReadAdvice`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReadAdvice {
    /// Normal, mostly sequential access with caching of hot pages.
    Normal,
    /// Random access with frequent seeking or short reads.
    Random,
    /// Strictly sequential access; aggressive read-ahead is appropriate.
    Sequential,
}

/// Helper used by [`FileOpenHint`] implementations to enable `dyn Any`
/// downcasting without exposing `Any` in the public API.
pub trait AsAny: 'static {
    /// Returns this hint as `&dyn Any`.
    fn as_any(&self) -> &dyn std::any::Any;
}

impl<T: 'static + Send + Sync + std::fmt::Debug> AsAny for T {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Marker trait for hints that influence how a file is opened.
///
/// Equivalent to `org.apache.lucene.store.IOContext.FileOpenHint`.
pub trait FileOpenHint: AsAny + std::fmt::Debug + Send + Sync {
    /// Returns `true` if `other` is the same concrete hint type as `self`.
    ///
    /// This is used to enforce that a context contains at most one hint of
    /// each type, matching `DefaultIOContext`'s validation in Lucene 10.6.1.
    fn same_type(&self, other: &dyn FileOpenHint) -> bool;

    /// Returns `true` if `other` is the same hint as `self`: of the same type
    /// and equal to it, Java's `equals`, which for the constants of an `enum`
    /// is identity.
    ///
    /// The sets of hints of [`IOContext::with_hints`] and
    /// [`IOContext::union`] tell a hint given twice by it.
    fn hint_equals(&self, other: &dyn FileOpenHint) -> bool;

    /// The hint's Java class name, Java's `getClass().getName()`.
    ///
    /// The default is the Rust type name; the hints of this crate return the
    /// Lucene class name.
    fn java_class_name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }

    /// The hint's Java `toString()`: the enum constant's name for every
    /// Lucene hint.
    ///
    /// The default is the `Debug` rendering.
    fn java_to_string(&self) -> String {
        format!("{self:?}")
    }
}

/// Implements [`FileOpenHint`] for a hint type whose identity, for the
/// "at most one hint of each type" rule, is its own concrete type.
///
/// This is the Rust counterpart of Java grouping hints by
/// `FileOpenHint::getClass()` in `DefaultIOContext`: because every Lucene hint
/// is an `enum`, all constants of one hint enum share a class and therefore
/// count as the same type.
macro_rules! impl_file_open_hint {
    ($name:ident, $class:literal, |$v:ident| $to_string:expr) => {
        impl FileOpenHint for $name {
            fn same_type(&self, other: &dyn FileOpenHint) -> bool {
                other.as_any().downcast_ref::<$name>().is_some()
            }

            fn hint_equals(&self, other: &dyn FileOpenHint) -> bool {
                other.as_any().downcast_ref::<$name>() == Some(self)
            }

            fn java_class_name(&self) -> &'static str {
                $class
            }

            fn java_to_string(&self) -> String {
                let $v = self;
                String::from($to_string)
            }
        }
    };
}

/// Hint on the data access pattern likely to be used.
///
/// Equivalent to `org.apache.lucene.store.DataAccessHint`.
///
/// Both variants are the *same* hint type, so an [`IOContext`] may carry only
/// one of them: supplying both to [`DefaultIOContext::new`] is rejected, just
/// as Lucene rejects two constants of one hint enum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DataAccessHint {
    /// The access pattern is completely random.
    ///
    /// Equivalent to `DataAccessHint.RANDOM`.
    Random,
    /// The access pattern is only sequential (forwards-only).
    ///
    /// Equivalent to `DataAccessHint.SEQUENTIAL`.
    Sequential,
}

impl_file_open_hint!(
    DataAccessHint,
    "org.apache.lucene.store.DataAccessHint",
    |h| match h {
        DataAccessHint::Random => "RANDOM",
        DataAccessHint::Sequential => "SEQUENTIAL",
    }
);

impl DataAccessHint {
    /// The shared handle of this constant, for [`IOContext::with_hints`].
    ///
    /// Java passes the enum constant itself (`DataAccessHint.java:20`), one
    /// object per constant, so `withHints(…, DataAccessHint.RANDOM)` allocates
    /// no hint.
    pub(crate) fn shared(self) -> Arc<dyn FileOpenHint> {
        // PERF: one `Arc` per constant, cloned per call: a call allocates no
        // hint.
        static RANDOM: std::sync::LazyLock<Arc<dyn FileOpenHint>> =
            std::sync::LazyLock::new(|| Arc::new(DataAccessHint::Random));
        static SEQUENTIAL: std::sync::LazyLock<Arc<dyn FileOpenHint>> =
            std::sync::LazyLock::new(|| Arc::new(DataAccessHint::Sequential));
        Arc::clone(match self {
            Self::Random => &RANDOM,
            Self::Sequential => &SEQUENTIAL,
        })
    }
}

/// Port of `org.apache.lucene.store.ReadOnceHint`.
///
/// Hint that the file will only be read once, sequentially.
///
/// Equivalent to `org.apache.lucene.store.ReadOnceHint.INSTANCE`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ReadOnceHint;

impl_file_open_hint!(ReadOnceHint, "org.apache.lucene.store.ReadOnceHint", |_h| {
    "INSTANCE"
});

impl ReadOnceHint {
    /// Returns the singleton instance.
    pub fn instance() -> Self {
        Self
    }
}

/// A hint that a file is not worth keeping in memory.
///
/// The file may be read often; what it lacks is reuse worth caching for,
/// because its reads repeat in no pattern a cache can exploit, or because it is
/// large enough next to the rest of the index that holding it would push out
/// data that does benefit.
///
/// It is close to [`ReadOnceHint`], and weaker: it does not claim the file is
/// read once, or in order, or even that a read never revisits bytes another
/// read has touched.
///
/// Equivalent to `org.apache.lucene.store.NoReuseHint.INSTANCE`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct NoReuseHint;

impl_file_open_hint!(NoReuseHint, "org.apache.lucene.store.NoReuseHint", |_h| {
    "INSTANCE"
});

impl NoReuseHint {
    /// Returns the singleton instance.
    pub fn instance() -> Self {
        Self
    }

    /// The shared handle of the instance, for [`IOContext::with_hints`].
    pub(crate) fn shared(self) -> Arc<dyn FileOpenHint> {
        // PERF: one `Arc`, cloned per call: a call allocates no hint.
        static INSTANCE: std::sync::LazyLock<Arc<dyn FileOpenHint>> =
            std::sync::LazyLock::new(|| Arc::new(NoReuseHint));
        Arc::clone(&INSTANCE)
    }
}

/// Port of `org.apache.lucene.store.PreloadHint`.
///
/// Hint that the file should be preloaded into memory.
///
/// Equivalent to `org.apache.lucene.store.PreloadHint.INSTANCE`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PreloadHint;

impl_file_open_hint!(PreloadHint, "org.apache.lucene.store.PreloadHint", |_h| {
    "INSTANCE"
});

impl PreloadHint {
    /// Returns the singleton instance.
    pub fn instance() -> Self {
        Self
    }
}

/// Hint on the type of file being opened.
///
/// Equivalent to `org.apache.lucene.store.FileTypeHint`.
///
/// There is no variant for metadata files: those are opened with
/// [`Directory::open_checksum_input`], which takes no hints.
///
/// Both variants are the *same* hint type, so an [`IOContext`] may carry only
/// one of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileTypeHint {
    /// The file contains indexes. It is small (~1% or less of the data size)
    /// and generally fits in the page cache.
    ///
    /// Equivalent to `FileTypeHint.INDEX`.
    Index,
    /// The file contains field data.
    ///
    /// Equivalent to `FileTypeHint.DATA`.
    Data,
}

impl_file_open_hint!(
    FileTypeHint,
    "org.apache.lucene.store.FileTypeHint",
    |h| match h {
        FileTypeHint::Index => "INDEX",
        FileTypeHint::Data => "DATA",
    }
);

impl FileTypeHint {
    /// The shared handle of this constant, for [`IOContext::with_hints`].
    ///
    /// Java passes the enum constant itself (`FileTypeHint.java:25`), one
    /// object per constant, so `withHints(FileTypeHint.DATA)` allocates no
    /// hint.
    pub(crate) fn shared(self) -> Arc<dyn FileOpenHint> {
        // PERF: one `Arc` per constant, cloned per call: a call allocates no
        // hint.
        static INDEX: std::sync::LazyLock<Arc<dyn FileOpenHint>> =
            std::sync::LazyLock::new(|| Arc::new(FileTypeHint::Index));
        static DATA: std::sync::LazyLock<Arc<dyn FileOpenHint>> =
            std::sync::LazyLock::new(|| Arc::new(FileTypeHint::Data));
        Arc::clone(match self {
            Self::Index => &INDEX,
            Self::Data => &DATA,
        })
    }
}

/// Hint on the type of data stored in the file.
///
/// Equivalent to `org.apache.lucene.store.FileDataHint`.
///
/// Both variants are the *same* hint type, so an [`IOContext`] may carry only
/// one of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileDataHint {
    /// The file contains postings data.
    ///
    /// Equivalent to `FileDataHint.POSTINGS`.
    Postings,
    /// The file contains vector data for kNN search.
    ///
    /// Equivalent to `FileDataHint.KNN_VECTORS`.
    KnnVectors,
}

impl_file_open_hint!(
    FileDataHint,
    "org.apache.lucene.store.FileDataHint",
    |h| match h {
        FileDataHint::Postings => "POSTINGS",
        FileDataHint::KnnVectors => "KNN_VECTORS",
    }
);

impl FileDataHint {
    /// The shared handle of this constant, for [`IOContext::with_hints`].
    ///
    /// Java passes the enum constant itself (`FileDataHint.java:20`), one
    /// object per constant, so `withHints(…, FileDataHint.POSTINGS)`
    /// allocates no hint.
    pub(crate) fn shared(self) -> Arc<dyn FileOpenHint> {
        // PERF: one `Arc` per constant, cloned per call: a call allocates no
        // hint.
        static POSTINGS: std::sync::LazyLock<Arc<dyn FileOpenHint>> =
            std::sync::LazyLock::new(|| Arc::new(FileDataHint::Postings));
        static KNN_VECTORS: std::sync::LazyLock<Arc<dyn FileOpenHint>> =
            std::sync::LazyLock::new(|| Arc::new(FileDataHint::KnnVectors));
        Arc::clone(match self {
            Self::Postings => &POSTINGS,
            Self::KnnVectors => &KNN_VECTORS,
        })
    }
}

/// Metadata associated with a merge [`Context`].
///
/// Equivalent to `org.apache.lucene.store.MergeInfo`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MergeInfo {
    /// Total maximum document count across segments being merged.
    pub total_max_doc: i32,
    /// Estimated number of bytes in the merged segment.
    pub estimated_merge_bytes: i64,
    /// Whether this is an external merge.
    pub is_external: bool,
    /// Maximum number of segments to merge down to.
    pub merge_max_num_segments: i32,
}

impl MergeInfo {
    /// Creates a new merge descriptor.
    pub fn new(
        total_max_doc: i32,
        estimated_merge_bytes: i64,
        is_external: bool,
        merge_max_num_segments: i32,
    ) -> Self {
        Self {
            total_max_doc,
            estimated_merge_bytes,
            is_external,
            merge_max_num_segments,
        }
    }
}

/// Metadata associated with a flush [`Context`].
///
/// Equivalent to `org.apache.lucene.store.FlushInfo`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlushInfo {
    /// Number of documents being flushed.
    pub num_docs: i32,
    /// Estimated segment size in bytes.
    pub estimated_segment_size: i64,
}

impl FlushInfo {
    /// Creates a new flush descriptor.
    pub fn new(num_docs: i32, estimated_segment_size: i64) -> Self {
        Self {
            num_docs,
            estimated_segment_size,
        }
    }
}

/// Additional details describing the purpose of a [`Directory`] operation.
///
/// Equivalent to `org.apache.lucene.store.IOContext`. Implementations are
/// immutable and thread-safe.
pub trait IOContext: std::fmt::Debug + Send + Sync {
    /// Returns the operation [`Context`].
    fn context(&self) -> Context;

    /// Returns merge metadata, or `None` if [`context`](Self::context) is not
    /// [`Context::Merge`], or if it is but the caller does not know how large
    /// the merge is (see [`merge_io_context_without_info`]).
    fn merge_info(&self) -> Option<MergeInfo>;

    /// Returns flush metadata if [`context`](Self::context) is [`Context::Flush`].
    fn flush_info(&self) -> Option<FlushInfo>;

    /// Returns the file-open hints attached to this context.
    fn hints(&self) -> &[Arc<dyn FileOpenHint>];

    /// Returns an [`IOContext`] with the given hints, in place of the ones this
    /// one has.
    ///
    /// The returned context has the same [`context`](Self::context),
    /// [`merge_info`](Self::merge_info) and [`flush_info`](Self::flush_info)
    /// as this context, which the call leaves unaffected.
    ///
    /// Equivalent to `IOContext.withHints(FileOpenHint...)`.
    ///
    /// # Panics
    ///
    /// Lucene's contexts raise, as an uncaught Java exception, the
    /// `IllegalArgumentException` of two hints of one type, or of one hint
    /// given twice.
    fn with_hints(&self, hints: &[Arc<dyn FileOpenHint>]) -> Box<dyn IOContext>;

    /// Returns an [`IOContext`] with the given hints added to the ones it
    /// already has. A hint it already has is added once.
    ///
    /// Equivalent to `IOContext.union(FileOpenHint...)`.
    ///
    /// # Panics
    ///
    /// As [`with_hints`](Self::with_hints), if that would give it two different
    /// hints of the same type.
    fn union(&self, hints: &[Arc<dyn FileOpenHint>]) -> Box<dyn IOContext> {
        // `Set<FileOpenHint> merged = new HashSet<>(hints());
        // Collections.addAll(merged, hints);`
        let mut merged = self.hints().to_vec();
        for hint in hints {
            if !merged.iter().any(|h| h.hint_equals(hint.as_ref())) {
                merged.push(Arc::clone(hint));
            }
        }
        self.with_hints(&merged)
    }
}

/// Returns the hints of `context` whose concrete type is `T`.
///
/// Equivalent to the default method `IOContext#hints(Class)`
/// (`lucene/core/src/java/org/apache/lucene/store/IOContext.java:163-165`,
/// tag `releases/lucene/10.6.1`), which filters `hints()` by class and casts.
/// No main code of Lucene 10.6.1 calls it — `grep -rn "hints(.*\.class"` over
/// the whole tree at that tag finds only a test, `TestVectorAccessHints` — but
/// it is part of the interface's published contract, so the port carries it.
///
/// # Divergence: a free function, not a trait method
///
/// Java can declare `<T extends FileOpenHint> Stream<T> hints(Class<T>)` on the
/// interface and still call it through an interface reference, because the type
/// argument is erased. A Rust trait method with its own type parameter is not
/// dispatchable through `dyn Trait`: it would need `where Self: Sized`, which
/// makes it uncallable on the `&dyn IOContext` that every [`Directory`] method
/// takes. The filter is therefore a free function over `&dyn IOContext`. It
/// returns a `Vec` rather than an iterator because the borrow it yields is tied
/// to `context`, which is what a `Stream` over `hints()` is in Java too.
pub fn hints_of<T: FileOpenHint>(context: &dyn IOContext) -> Vec<&T> {
    context
        .hints()
        .iter()
        // `(**hint)` reaches the hint itself. `hint.as_any()` would compile but
        // resolve to the blanket `AsAny` impl on `Arc<dyn FileOpenHint>`, which
        // answers with the `Arc`'s own type and never downcasts to a hint.
        .filter_map(|hint| (**hint).as_any().downcast_ref::<T>())
        .collect()
}

/// Default [`IOContext`] used for ordinary reads and writes.
///
/// Equivalent to `org.apache.lucene.store.DefaultIOContext`.
#[derive(Clone, Debug, Default)]
pub struct DefaultIOContext {
    hints: Vec<Arc<dyn FileOpenHint>>,
}

impl DefaultIOContext {
    /// Creates a context with the given hints.
    ///
    /// Equivalent to `DefaultIOContext(FileOpenHint...)`, which gathers the
    /// hints with `Set.of`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] if a hint is supplied twice
    /// (`Set.of`'s `duplicate element: `), or if more than one hint of the
    /// same type is supplied.
    pub fn new(hints: Vec<Arc<dyn FileOpenHint>>) -> Result<Self> {
        check_one_hint_per_type(&hints)?;
        Ok(Self { hints })
    }

    /// Creates a context from a slice of hints, copying them into the context.
    pub fn with_hints_slice(hints: &[Arc<dyn FileOpenHint>]) -> Result<Self> {
        Self::new(hints.to_vec())
    }
}

/// Rejects any hint given twice and any hint type given more than once.
///
/// Equivalent to `Set.of(hints)`, whose refusal of an equal element comes
/// first, followed by `DefaultIOContext.checkOneHintPerType(Set)`, which every
/// context of [`IOContext`]'s factories applies to its hints.
fn check_one_hint_per_type(hints: &[Arc<dyn FileOpenHint>]) -> Result<()> {
    for (i, hint) in hints.iter().enumerate() {
        if hints[..i].iter().any(|h| h.hint_equals(hint.as_ref())) {
            return Err(LuceneError::illegal_argument(format!(
                "duplicate element: {}",
                hint.java_to_string()
            )));
        }
    }
    // The hints grouped by class; the message renders the offending
    // `Map.Entry<Class, List<FileOpenHint>>` as `class <name>=[<hint>, <hint>]`.
    for (i, hint) in hints.iter().enumerate() {
        if hints[i + 1..].iter().any(|h| hint.same_type(h.as_ref())) {
            let group: Vec<String> = hints[i..]
                .iter()
                .filter(|h| hint.same_type(h.as_ref()))
                .map(|h| h.java_to_string())
                .collect();
            return Err(LuceneError::illegal_argument(format!(
                "Multiple hints of type class {}=[{}] specified",
                hint.java_class_name(),
                group.join(", ")
            )));
        }
    }
    Ok(())
}

impl IOContext for DefaultIOContext {
    fn context(&self) -> Context {
        Context::Default
    }

    fn merge_info(&self) -> Option<MergeInfo> {
        None
    }

    fn flush_info(&self) -> Option<FlushInfo> {
        None
    }

    fn hints(&self) -> &[Arc<dyn FileOpenHint>] {
        &self.hints
    }

    /// Equivalent to `DefaultIOContext.withHints(FileOpenHint...)`, which is
    /// `new DefaultIOContext(hints)`: hints with two of one type throw the
    /// constructor's `IllegalArgumentException`.
    fn with_hints(&self, hints: &[Arc<dyn FileOpenHint>]) -> Box<dyn IOContext> {
        Box::new(
            Self::with_hints_slice(hints)
                .unwrap_or_else(|e| crate::util::IOUtils::rethrow_always(e)),
        )
    }
}

/// Default context for ordinary reads and writes.
///
/// Equivalent to `IOContext.DEFAULT` in Lucene 10.6.1.
pub static DEFAULT_IO_CONTEXT: std::sync::LazyLock<DefaultIOContext> =
    std::sync::LazyLock::new(DefaultIOContext::default);

/// Default context for reads with a sequential-once access pattern.
///
/// Equivalent to `IOContext.READONCE` in Lucene 10.6.1.
pub static READONCE_IO_CONTEXT: std::sync::LazyLock<DefaultIOContext> =
    std::sync::LazyLock::new(|| {
        DefaultIOContext::new(vec![
            Arc::new(DataAccessHint::Sequential),
            Arc::new(ReadOnceHint::instance()),
        ])
        .expect("INVARIANT: the READONCE hints are of two distinct types")
    });

/// Returns an [`IOContext`] for merging with the supplied metadata.
///
/// The returned context reports [`Context::Merge`], carries `merge_info`, and
/// has no flush metadata and no hints; [`with_hints`](IOContext::with_hints)
/// gives it some.
///
/// Equivalent to `IOContext.merge(MergeInfo)`
/// (`lucene/core/src/java/org/apache/lucene/store/IOContext.java`, tag
/// `releases/lucene/10.6.1`).
///
/// # Divergence: the implementation type is named
///
/// Lucene has **no** named class for the merge context. `IOContext` is an
/// interface and this factory returns an *anonymous* implementation of it.
/// Rust has no anonymous `impl`, so a private `struct` stands for it: the only
/// way to obtain a merge context remains the factories, exactly as in Lucene.
///
/// `Objects.requireNonNull(mergeInfo)` has no counterpart because
/// [`MergeInfo`] is a value type that cannot be null.
pub fn merge_io_context(merge_info: MergeInfo) -> Box<dyn IOContext> {
    Box::new(MergeIOContext {
        info: Some(merge_info),
        hints: Vec::new(),
    })
}

/// Returns an [`IOContext`] for merging when the caller does not know how large
/// the merge is.
///
/// Unlike with [`merge_io_context`], [`merge_info`](IOContext::merge_info) on
/// the returned context is `None`.
///
/// Equivalent to `IOContext.merge()`.
pub fn merge_io_context_without_info() -> Box<dyn IOContext> {
    Box::new(MergeIOContext {
        info: None,
        hints: Vec::new(),
    })
}

/// `FileTypeHint.DATA, FileDataHint.KNN_VECTORS`, the hints every vector format
/// adds to the context of its data files.
pub(crate) fn knn_vector_data_hints() -> [Arc<dyn FileOpenHint>; 2] {
    [
        Arc::new(FileTypeHint::Data),
        Arc::new(FileDataHint::KnnVectors),
    ]
}

/// `FileTypeHint.DATA, FileDataHint.KNN_VECTORS, DataAccessHint.RANDOM`, the
/// hints of vectors a graph search or a graph build reads by ordinal.
pub(crate) fn random_knn_vector_data_hints() -> [Arc<dyn FileOpenHint>; 3] {
    [
        Arc::new(FileTypeHint::Data),
        Arc::new(FileDataHint::KnnVectors),
        Arc::new(DataAccessHint::Random),
    ]
}

/// The hints of `context` with sequential access in place of its own access
/// hint.
///
/// Equivalent to `Lucene99FlatVectorsReader.sequentialHints()` and to the same
/// stream in `Lucene90CompressingStoredFieldsReader`.
pub(crate) fn sequential_hints(context: &dyn IOContext) -> Vec<Arc<dyn FileOpenHint>> {
    let sequential: Arc<dyn FileOpenHint> = Arc::new(DataAccessHint::Sequential);
    context
        .hints()
        .iter()
        .filter(|hint| !hint.same_type(sequential.as_ref()))
        .cloned()
        .chain(std::iter::once(Arc::clone(&sequential)))
        .collect()
}

/// The anonymous `IOContext` of `IOContext.merge(MergeInfo, Set)`.
#[derive(Debug)]
struct MergeIOContext {
    info: Option<MergeInfo>,
    hints: Vec<Arc<dyn FileOpenHint>>,
}

impl IOContext for MergeIOContext {
    fn context(&self) -> Context {
        Context::Merge
    }

    fn merge_info(&self) -> Option<MergeInfo> {
        self.info
    }

    fn flush_info(&self) -> Option<FlushInfo> {
        None
    }

    fn hints(&self) -> &[Arc<dyn FileOpenHint>] {
        &self.hints
    }

    /// `merge(mergeInfo, Set.of(hints))`.
    fn with_hints(&self, hints: &[Arc<dyn FileOpenHint>]) -> Box<dyn IOContext> {
        if let Err(e) = check_one_hint_per_type(hints) {
            crate::util::IOUtils::rethrow_always(e)
        }
        Box::new(Self {
            info: self.info,
            hints: hints.to_vec(),
        })
    }
}

/// Returns an [`IOContext`] for flushing with the supplied metadata.
///
/// The returned context reports [`Context::Flush`], carries `flush_info`, and
/// has no merge metadata and no hints; [`with_hints`](IOContext::with_hints)
/// gives it some.
///
/// Equivalent to `IOContext.flush(FlushInfo)`
/// (`lucene/core/src/java/org/apache/lucene/store/IOContext.java`, tag
/// `releases/lucene/10.6.1`). As for [`merge_io_context`], a private `struct`
/// stands for Java's anonymous class.
pub fn flush_io_context(flush_info: FlushInfo) -> Box<dyn IOContext> {
    Box::new(FlushIOContext {
        info: flush_info,
        hints: Vec::new(),
    })
}

/// The anonymous `IOContext` of `IOContext.flush(FlushInfo, Set)`.
#[derive(Debug)]
struct FlushIOContext {
    info: FlushInfo,
    hints: Vec<Arc<dyn FileOpenHint>>,
}

impl IOContext for FlushIOContext {
    fn context(&self) -> Context {
        Context::Flush
    }

    fn merge_info(&self) -> Option<MergeInfo> {
        None
    }

    fn flush_info(&self) -> Option<FlushInfo> {
        Some(self.info)
    }

    fn hints(&self) -> &[Arc<dyn FileOpenHint>] {
        &self.hints
    }

    /// `flush(flushInfo, Set.of(hints))`.
    fn with_hints(&self, hints: &[Arc<dyn FileOpenHint>]) -> Box<dyn IOContext> {
        if let Err(e) = check_one_hint_per_type(hints) {
            crate::util::IOUtils::rethrow_always(e)
        }
        Box::new(Self {
            info: self.info,
            hints: hints.to_vec(),
        })
    }
}

/// Interprocess mutex lock acquired from a [`Directory`].
///
/// Equivalent to `org.apache.lucene.store.Lock`. The lock is released when
/// [`close`](Lock::close) is called.
///
/// Java's `Lock` is one object several holders reference at once: `IndexWriter`
/// keeps its `writeLock` and hands the same object to the
/// `LockValidatingDirectoryWrapper` it writes through
/// (`IndexWriter.java:958-963`); the writer closes it while the wrapper keeps
/// calling `ensureValid` on it, which then reports the released lock. Both
/// methods therefore take `&self`, so that one lock can be shared behind an
/// `Arc`, and every implementation keeps its closed state behind interior
/// mutability.
pub trait Lock: Send + Sync {
    /// Releases exclusive access.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::Io`] if the lock could not be released cleanly.
    fn close(&self) -> Result<()>;

    /// Best-effort check that this lock is still valid.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::Io`] if the lock is no longer valid.
    fn ensure_valid(&self) -> Result<()>;

    /// This lock as `&dyn Any`, for the callers that narrow a lock to its
    /// implementation as a Java cast does (`(NativeFSLock)
    /// dir.obtainLock(name)` in `TestNativeFSLockFactory`); `None` for the
    /// implementations that offer no such narrowing.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }
}

/// A lock that never rejects acquisition and performs no actual locking.
///
/// Used by in-memory directories where cross-process locking is unnecessary.
/// Equivalent to `org.apache.lucene.store.NoLockFactory.NoLock`, the private
/// nested class declared at `NoLockFactory.java:42`. There is no top-level
/// `org.apache.lucene.store.NoLock`.
#[derive(Debug, Clone, Copy)]
pub struct NoOpLock;

impl Lock for NoOpLock {
    fn close(&self) -> Result<()> {
        Ok(())
    }

    fn ensure_valid(&self) -> Result<()> {
        Ok(())
    }
}

/// Alias for [`NoOpLock`], matching the Lucene `NoLock` name.
pub type NoLock = NoOpLock;

impl Lock for Arc<NoLock> {
    fn close(&self) -> Result<()> {
        Ok(())
    }

    fn ensure_valid(&self) -> Result<()> {
        Ok(())
    }
}

/// Factory that creates [`Lock`] instances for a [`Directory`].
///
/// Equivalent to `org.apache.lucene.store.LockFactory`.
pub trait LockFactory: Send + Sync {
    /// Obtains a lock with the given name in the supplied directory.
    ///
    /// Returns a new, already-held [`Lock`] instance.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::LockObtainFailed`] if the lock cannot be acquired.
    fn obtain_lock(&self, dir: &dyn Directory, lock_name: &str) -> Result<Box<dyn Lock>>;

    /// Returns the concrete type name of this lock factory implementation.
    ///
    /// Useful for diagnostic messages; the default implementation reports
    /// `std::any::type_name::<Self>()`, matching [`Directory::directory_type_name`].
    fn directory_type_name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }

    /// Port of `Object.toString()`, which no Lucene lock factory overrides:
    /// `getClass().getName() + "@" + Integer.toHexString(hashCode())`.
    ///
    /// `BaseDirectory.toString()` appends it after ` lockFactory=`
    /// (`BaseDirectory.java:55-57`). Every lock factory of this crate is the
    /// port of an `org.apache.lucene.store` class, so the binary name is that
    /// package followed by the simple name
    /// [`directory_type_name`](Self::directory_type_name) ends with; a factory
    /// declared elsewhere overrides this method.
    ///
    /// **Divergence from Lucene 10.6.1.** Rust has no identity hash; the
    /// address of the value stands in for it, as in
    /// [`Directory::directory_to_string`]. A stateless factory is a
    /// zero-sized value, whose boxes all share one address, so every such
    /// factory prints the same digits — as every user of one of Java's
    /// singleton factories (`NativeFSLockFactory.INSTANCE`) does.
    fn lock_factory_to_string(&self) -> String {
        // PERF: sized once, as Java's concatenation is; `format!` grew it.
        [
            "org.apache.lucene.store.",
            java_simple_name(self.directory_type_name()),
            "@",
            &crate::util::java_fmt::to_hex_string(self as *const Self as *const () as usize as i32),
        ]
        .concat()
    }
}

/// Narrows `dir` to the [`FSDirectory`] it is, or refuses it.
///
/// Equivalent to the check that opens the final `FSLockFactory.obtainLock`
/// (`FSLockFactory.java:36-43`): `if (!(dir instanceof FSDirectory)) throw new
/// UnsupportedOperationException(getClass().getSimpleName() + " can only be
/// used with FSDirectory subclasses, got: " + dir)`, then the cast
/// `(FSDirectory) dir`. `dir` renders as its `toString()`; `F` is the lock
/// factory whose simple name the message carries.
///
/// # Errors
///
/// Returns [`LuceneErrorKind::UnsupportedOperation`] when `dir` is not an
/// `FSDirectory` subclass ([`Directory::as_fs_directory`] answers `None`).
fn fs_directory_of<F: ?Sized>(dir: &dyn Directory) -> Result<&FSDirectory> {
    dir.as_fs_directory().ok_or_else(|| {
        let full_name = std::any::type_name::<F>();
        let simple_name = full_name.split("::").last().unwrap_or("FSLockFactory");
        LuceneError::unsupported_operation(format!(
            "{simple_name} can only be used with FSDirectory subclasses, got: {}",
            dir.directory_to_string()
        ))
    })
}

/// Abstract base for filesystem-based lock factories.
///
/// Equivalent to `org.apache.lucene.store.FSLockFactory`. Concrete subclasses
/// implement [`obtain_fs_lock`](FSLockFactory::obtain_fs_lock); the blanket
/// [`LockFactory`] implementation validates that the directory is an
/// `FSDirectory` subclass before delegating (`FSLockFactory.java:36-43`).
pub trait FSLockFactory: LockFactory {
    /// Returns the default filesystem lock factory, which is
    /// [`NativeFSLockFactory`].
    ///
    /// Equivalent to `FSLockFactory.getDefault()` in Lucene 10.6.1.
    fn get_default() -> Box<dyn FSLockFactory>
    where
        Self: Sized,
    {
        Box::new(NativeFSLockFactory)
    }

    /// Obtains a filesystem lock for the given lock name.
    ///
    /// Equivalent to the protected abstract `FSLockFactory.obtainFSLock(
    /// FSDirectory, String)` (`FSLockFactory.java:51`). Java's parameter is
    /// typed `FSDirectory`; this one is a `&dyn Directory` that the
    /// implementations narrow themselves, so a directory that is not an
    /// `FSDirectory` subclass is refused with the
    /// [`LuceneErrorKind::UnsupportedOperation`] that
    /// [`LockFactory::obtain_lock`] raises for it. The lock directory is
    /// [`FSDirectory::get_directory`].
    fn obtain_fs_lock(&self, dir: &dyn Directory, lock_name: &str) -> Result<Box<dyn Lock>>;
}

impl<T: FSLockFactory + ?Sized> LockFactory for T {
    /// Equivalent to the final `FSLockFactory.obtainLock(Directory, String)`
    /// (`FSLockFactory.java:36-43`).
    fn obtain_lock(&self, dir: &dyn Directory, lock_name: &str) -> Result<Box<dyn Lock>> {
        fs_directory_of::<T>(dir)?;
        self.obtain_fs_lock(dir, lock_name)
    }
}

/// A lock factory that returns a shared no-op lock for every request.
///
/// Equivalent to `org.apache.lucene.store.NoLockFactory`.
#[derive(Debug, Clone, Copy)]
pub struct NoLockFactory;

impl NoLockFactory {
    /// Returns the singleton instance.
    pub fn instance() -> &'static NoLockFactory {
        static INSTANCE: std::sync::LazyLock<NoLockFactory> =
            std::sync::LazyLock::new(|| NoLockFactory);
        &INSTANCE
    }
}

impl LockFactory for NoLockFactory {
    fn obtain_lock(&self, _dir: &dyn Directory, _lock_name: &str) -> Result<Box<dyn Lock>> {
        static SHARED_NO_LOCK: std::sync::LazyLock<Arc<NoLock>> =
            std::sync::LazyLock::new(|| Arc::new(NoOpLock));
        Ok(Box::new(Arc::clone(&SHARED_NO_LOCK)))
    }
}

/// In-process lock factory that rejects double acquisition within the same
/// process.
///
/// Equivalent to `org.apache.lucene.store.SingleInstanceLockFactory`.
#[derive(Debug)]
pub struct SingleInstanceLockFactory {
    locks: Arc<Mutex<HashSet<String>>>,
}

impl Default for SingleInstanceLockFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl SingleInstanceLockFactory {
    /// Creates a new in-process lock factory.
    pub fn new() -> Self {
        Self {
            locks: Arc::new(Mutex::new(HashSet::new())),
        }
    }
}

impl LockFactory for SingleInstanceLockFactory {
    fn obtain_lock(&self, dir: &dyn Directory, lock_name: &str) -> Result<Box<dyn Lock>> {
        let mut locks = self
            .locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !locks.insert(lock_name.to_string()) {
            // `"lock instance already obtained: (dir=" + dir + ", lockName=" +
            // lockName + ")"` (`SingleInstanceLockFactory.java:39-40`): `dir`
            // is the directory's `toString()`.
            return Err(LuceneError::lock_obtain_failed(format!(
                "lock instance already obtained: (dir={}, lockName={lock_name})",
                dir.directory_to_string()
            )));
        }
        Ok(Box::new(SingleInstanceLock {
            lock_name: lock_name.to_string(),
            locks: Arc::clone(&self.locks),
            closed: AtomicBool::new(false),
            monitor: Mutex::new(()),
        }))
    }
}

/// A lock held only in-process by a [`SingleInstanceLockFactory`].
///
/// Equivalent to the private inner class
/// `SingleInstanceLockFactory.SingleInstanceLock`
/// (`SingleInstanceLockFactory.java:45-86`).
#[derive(Debug)]
struct SingleInstanceLock {
    lock_name: String,
    locks: Arc<Mutex<HashSet<String>>>,
    closed: AtomicBool,
    /// The monitor of Java's `synchronized close()`.
    monitor: Mutex<()>,
}

impl std::fmt::Display for SingleInstanceLock {
    /// Equivalent to `SingleInstanceLock.toString()`
    /// (`SingleInstanceLockFactory.java:83-85`): `super.toString() + ": " +
    /// lockName`, where `super.toString()` is `Object.toString()` of the inner
    /// class, `org.apache.lucene.store.SingleInstanceLockFactory$SingleInstanceLock@`
    /// and the identity hash in hexadecimal. The address of the lock stands in
    /// for the identity hash, as in [`Directory::directory_to_string`].
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "org.apache.lucene.store.SingleInstanceLockFactory$SingleInstanceLock@{}: {}",
            crate::util::java_fmt::to_hex_string(self as *const Self as usize as i32),
            self.lock_name
        )
    }
}

impl Lock for SingleInstanceLock {
    /// Equivalent to `SingleInstanceLock.close()`
    /// (`SingleInstanceLockFactory.java:67-79`): a closed lock returns at
    /// once; otherwise its name leaves the factory's set — failing with
    /// "Lock was already released" when it is no longer there — and the lock
    /// is marked closed in a `finally`, whatever the removal raised.
    fn close(&self) -> Result<()> {
        let _monitor = self
            .monitor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        let removed = self
            .locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.lock_name);
        self.closed.store(true, Ordering::SeqCst);
        if !removed {
            return Err(LuceneError::already_closed(format!(
                "Lock was already released: {self}"
            )));
        }
        Ok(())
    }

    /// Equivalent to `SingleInstanceLock.ensureValid()`
    /// (`SingleInstanceLockFactory.java:54-63`).
    fn ensure_valid(&self) -> Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(LuceneError::already_closed(format!(
                "Lock instance already released: {self}"
            )));
        }
        // Check we are still in the locks map (some debugger or something
        // crazy didn't remove us).
        let locks = self
            .locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !locks.contains(&self.lock_name) {
            return Err(LuceneError::already_closed(format!(
                "Lock instance was invalidated from map: {self}"
            )));
        }
        Ok(())
    }
}

/// Native OS-level filesystem lock factory.
///
/// Equivalent to `org.apache.lucene.store.NativeFSLockFactory`. The lock is
/// taken on one open handle of the lock file, as Java takes it with
/// `FileChannel.tryLock()` on the channel it keeps
/// (`try_lock_channel`).
///
/// On Unix — every Unix target but Emscripten, ESP-IDF, Fuchsia, Horizon,
/// Redox and Vita, where rustix has no `fcntl_lock` — that lock is the JDK's
/// own: `FileChannel.tryLock()` is a POSIX `fcntl(F_SETLK)` write lock over
/// the whole file (OpenJDK 25 `UnixFileDispatcherImpl.c`, `lock0`), so a
/// Lucene process and a Rucene process exclude each other on one
/// `write.lock`; an `EINTR` from it is answered, as the JDK answers it, with
/// a lock. On those six targets and off Unix the lock is the standard
/// library's `File::try_lock`, a declared divergence (the `channel_lock`
/// fallback). A POSIX record lock belongs
/// to the process, not to the descriptor: closing *any* descriptor of the
/// file in the process releases it, which is why the JDK documents that a
/// program should acquire all its locks on a file through one channel. This
/// port opens the lock file only through the handle the lock is taken on; the
/// other reads of it — its canonical path, its creation time, and the
/// `Files.createFile` that fails once it exists — go through the path and
/// open no descriptor of a file a lock is held on. Java's `LOCK_HELD` set
/// (`NATIVE_HELD_LOCKS`) refuses a second lock of one path in the process,
/// which the record lock, held per process, would grant.
#[derive(Debug, Clone, Copy)]
pub struct NativeFSLockFactory;

impl NativeFSLockFactory {
    /// Removes `path` from the set of paths this process holds.
    ///
    /// Equivalent to the private static
    /// `NativeFSLockFactory.clearLockHeld(Path)`, which refuses to clear a path
    /// that was never marked held — a sign that two locks over the same path
    /// have been released.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::AlreadyClosed`] when the path was not held.
    fn clear_lock_held(path: &str) -> Result<()> {
        let removed = NATIVE_HELD_LOCKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(path);
        if !removed {
            return Err(LuceneError::already_closed(format!(
                "Lock path was cleared but never marked as held: {path}"
            )));
        }
        Ok(())
    }

    /// Returns the singleton instance.
    pub fn instance() -> &'static NativeFSLockFactory {
        static INSTANCE: std::sync::LazyLock<NativeFSLockFactory> =
            std::sync::LazyLock::new(|| NativeFSLockFactory);
        &INSTANCE
    }
}

impl FSLockFactory for NativeFSLockFactory {
    /// Equivalent to `NativeFSLockFactory.obtainFSLock(FSDirectory, String)`
    /// (`NativeFSLockFactory.java:73-128`); every file operation goes through
    /// the provider of the directory's path.
    fn obtain_fs_lock(&self, dir: &dyn Directory, lock_name: &str) -> Result<Box<dyn Lock>> {
        let lock_dir = fs_directory_of::<Self>(dir)?.get_directory()?;

        // Ensure that lockDir exists and is a directory.
        // note: this will fail if lockDir is a symlink
        nio::Files::create_directories(lock_dir)?;
        let lock_file = lock_dir.resolve_str(lock_name);

        // `Files.createFile(lockFile)`: "we must create the file to have a
        // truly canonical path. if it's already created, we don't care. if it
        // cant be created, it will fail below." The failure is kept only to
        // attach it, suppressed, to a failing `toRealPath`
        // (`NativeFSLockFactory.java:82-100`). An existing file is not opened
        // (`CREATE_NEW`), so no descriptor of a file this process may hold
        // locked is opened and closed here.
        let creation_exception = nio::Files::create_file(&lock_file).err();

        // Fails if the lock file does not exist.
        let real_path = match lock_file.to_real_path(&[]) {
            Ok(real_path) => real_path,
            Err(e) => {
                // If we couldn't resolve the lock file, it might be because we
                // couldn't create it. So append any exception from createFile
                // as a suppressed exception, in case it's useful.
                return Err(match &creation_exception {
                    Some(creation_exception) => nio::add_suppressed(e, creation_exception),
                    None => e,
                }
                .into());
            }
        };

        // Used as a best-effort check, to see if the underlying file has
        // changed: read before the path is marked held
        // (`NativeFSLockFactory.java:104-106`).
        let creation_time = nio::Files::read_attributes(&real_path, &[])?.creation_time;

        let real_path_str = real_path.to_string();
        let added = NATIVE_HELD_LOCKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(real_path_str.clone());
        if !added {
            return Err(LuceneError::lock_obtain_failed(format!(
                "Lock held by this virtual machine: {real_path_str}"
            )));
        }

        // `channel = FileChannel.open(realPath, CREATE, WRITE); lock =
        // channel.tryLock();`. When no lock results, the `finally` closes the
        // channel and clears the held path last; an exception it raises
        // replaces the one in flight, as a Java `finally` does.
        let mut channel: Option<Arc<dyn nio::FileChannel>> = None;
        let locked = crate::util::IOUtils::try_block(|| {
            let channel = channel.insert(<dyn nio::FileChannel>::open(
                &real_path,
                &[nio::OpenOption::Create, nio::OpenOption::Write],
            )?);
            let lock = channel.try_lock_whole()?.ok_or_else(|| {
                LuceneError::lock_obtain_failed(format!(
                    "Lock held by another program: {real_path_str}"
                ))
            })?;
            Ok((lock, Arc::clone(channel)))
        });
        match locked {
            Ok((lock, channel)) => Ok(Box::new(NativeFSLock {
                lock,
                channel: Mutex::new(Some(channel)),
                path: real_path,
                path_str: real_path_str,
                creation_time,
                closed: AtomicBool::new(false),
            })),
            Err(thrown) => {
                crate::util::IOUtils::close_while_handling_exception([channel
                    .as_ref()
                    .map(|channel| || channel.close().map_err(LuceneError::from))])?;
                // clear LOCK_HELD last
                Self::clear_lock_held(&real_path_str)?;
                Err(thrown.rethrow())
            }
        }
    }
}

/// The JDK's `FileChannel` lock calls on Unix: POSIX `fcntl` record locks.
///
/// Compiled on the Unix targets where [`rustix::fs::fcntl_lock`] exists — the
/// gate of rustix 1.1.4 (`src/fs/fcntl.rs:93-101`), which leaves out
/// Emscripten, ESP-IDF, Fuchsia, Horizon, Redox, Vita and WASI; `Cargo.toml`
/// depends on rustix under the same predicate. The other targets compile the
/// fallback below.
#[cfg(all(
    unix,
    not(any(
        target_os = "emscripten",
        target_os = "espidf",
        target_os = "fuchsia",
        target_os = "horizon",
        target_os = "redox",
        target_os = "vita",
        target_os = "wasi"
    ))
))]
mod channel_lock {
    use std::io;

    use rustix::{fs::FlockOperation, io::Errno};

    /// `channel.tryLock()`: takes an exclusive lock over the whole of
    /// `channel`'s file without waiting, answering `true` when `tryLock`
    /// returns a lock and `false` when it returns `null`, because another
    /// program holds a conflicting one.
    ///
    /// This is the JDK's call: `tryLock()` is `tryLock(0, Long.MAX_VALUE,
    /// false)`, which `UnixFileDispatcherImpl.lock0` issues as `fcntl(fd,
    /// F_SETLK, {F_WRLCK, SEEK_SET, 0, 0})` — `Long.MAX_VALUE` becomes
    /// `l_len = 0`, the whole file (OpenJDK 25 `UnixFileDispatcherImpl.c:235-271`).
    /// [`rustix::fs::fcntl_lock`] with
    /// [`NonBlockingLockExclusive`](FlockOperation::NonBlockingLockExclusive)
    /// issues that same `F_SETLK`. A failure is answered by
    /// [`try_lock_failure`].
    pub(crate) fn try_lock_channel(channel: &std::fs::File) -> io::Result<bool> {
        match rustix::fs::fcntl_lock(channel, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(true),
            Err(errno) => try_lock_failure(errno),
        }
    }

    /// What `FileChannel.tryLock()` answers when `lock0`'s `fcntl(F_SETLK)`
    /// fails with `errno`.
    ///
    /// `lock0` (OpenJDK 25 `UnixFileDispatcherImpl.c:264-268`) returns
    /// `NO_LOCK` (`-1`) for `EAGAIN` and `EACCES`, returns `INTERRUPTED`
    /// (`2`) for `EINTR`, and throws `IOException` for any other `errno`.
    /// `UnixFileDispatcherImpl.lock` returns `lock0`'s value unchanged, and
    /// `FileChannelImpl.tryLock` (`FileChannelImpl.java:1746-1757`) returns
    /// `null` for `NO_LOCK`, tests `RET_EX_LOCK` (`1`), and otherwise returns
    /// the `FileLockImpl` it registered: `INTERRUPTED` is answered as a lock
    /// taken, although `fcntl` took none. This port answers the same:
    ///
    /// - `EAGAIN`, `EACCES` → `Ok(false)`, Java's `null`;
    /// - `EINTR` → `Ok(true)`, the `FileLock` Java returns;
    /// - any other → `Err`, Java's `IOException`, thrown by
    ///   `JNU_ThrowIOExceptionWithLastError(env, "Lock failed")`, whose message
    ///   is the system's text for `errno` alone (`strerror`): the error keeps
    ///   that text and the errno's kind, without the ` (os error N)` suffix
    ///   [`io::Error`] appends to an OS error.
    ///
    /// The constants are `sun.nio.ch.FileDispatcher`'s, and both `lock` and
    /// `tryLock` were read in the bytecode of OpenJDK 25.0.4.1 as well as in
    /// the sources. Linux returns `EINTR` for `F_SETLK` only when a signal
    /// arrives before the lock is checked, "most likely when locking a remote
    /// file (e.g., locking over NFS), but can sometimes happen locally"
    /// (`fcntl_locking(2)`).
    pub(super) fn try_lock_failure(errno: Errno) -> io::Result<bool> {
        if errno == Errno::AGAIN || errno == Errno::ACCESS {
            Ok(false)
        } else if errno == Errno::INTR {
            Ok(true)
        } else {
            let os_error = io::Error::from(errno);
            let code = errno.raw_os_error();
            let text = os_error.to_string();
            let message = text
                .strip_suffix(&format!(" (os error {code})"))
                .unwrap_or(&text)
                .to_string();
            Err(io::Error::new(os_error.kind(), message))
        }
    }

    /// `FileLock.release()`, which `NativeFSLock.close()` runs before it
    /// closes the channel: the JDK's `UnixFileDispatcherImpl.release0`,
    /// `fcntl(fd, F_SETLK, {F_UNLCK, SEEK_SET, 0, 0})`.
    pub(crate) fn release_channel_lock(channel: &std::fs::File) -> io::Result<()> {
        rustix::fs::fcntl_lock(channel, FlockOperation::NonBlockingUnlock).map_err(io::Error::from)
    }

    /// `channel.lock()`: `fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 0})`,
    /// waiting for the whole-file exclusive lock (`UnixFileDispatcherImpl.lock0`
    /// with `blocking`); an `EINTR` is retried, as `FileChannelImpl.lock`
    /// retries an interrupted `lock0` while the channel is open.
    pub(crate) fn lock_channel(channel: &std::fs::File) -> io::Result<()> {
        loop {
            match rustix::fs::fcntl_lock(channel, FlockOperation::LockExclusive) {
                Ok(()) => return Ok(()),
                Err(errno) if errno == Errno::INTR => continue,
                Err(errno) => return Err(io::Error::from(errno)),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// `EINTR` cannot be provoked from a non-blocking `F_SETLK` in a
        /// test, so the decision is checked on its own: `lock0` answers
        /// `EAGAIN` and `EACCES` with `NO_LOCK` (`tryLock` returns `null`),
        /// `EINTR` with `INTERRUPTED` (`tryLock` returns a lock), and throws
        /// `IOException` for the rest — here `EBADF`, one of the errors
        /// `fcntl(2)` lists for `F_SETLK`.
        #[test]
        fn try_lock_failure_answers_as_the_jdk_try_lock() {
            assert!(!try_lock_failure(Errno::AGAIN).unwrap());
            assert!(!try_lock_failure(Errno::ACCESS).unwrap());
            assert!(try_lock_failure(Errno::INTR).unwrap());
            // The message is `strerror(EBADF)` alone, as the JDK's
            // `JNU_ThrowIOExceptionWithLastError` builds it.
            let error = try_lock_failure(Errno::BADF).unwrap_err();
            let strerror = io::Error::from(Errno::BADF).to_string();
            let expected = strerror
                .strip_suffix(&format!(" (os error {})", Errno::BADF.raw_os_error()))
                .unwrap();
            assert_eq!(error.to_string(), expected);
            assert_eq!(error.kind(), io::Error::from(Errno::BADF).kind());
            assert_eq!(
                crate::error::LuceneError::from(crate::error::LuceneErrorKind::Io(error))
                    .to_string(),
                format!("I/O error: {expected}")
            );
        }
    }
}

/// The lock calls on the targets `rustix::fs::fcntl_lock` does not reach:
/// Windows and the other non-Unix targets, and the Unix targets Emscripten,
/// ESP-IDF, Fuchsia, Horizon, Redox and Vita.
///
/// **Divergence from Lucene 10.6.1.** The JDK takes `FileChannel.tryLock()`
/// with its platform's own call; this port falls back to the standard
/// library's [`File::try_lock`](std::fs::File::try_lock) and
/// [`File::unlock`](std::fs::File::unlock). In the Rust 1.99.1 standard
/// library (`library/std/src/sys/fs/unix.rs`, `try_lock`) that is, on
/// Fuchsia, `flock(LOCK_EX | LOCK_NB)`, a lock of another kind than the JDK's
/// `fcntl` record lock; on the other five Unix targets and on WASI, an
/// [`io::ErrorKind::Unsupported`] error, so no `NativeFSLock` is obtained
/// there; on Windows, the platform's exclusive file lock, which has not been
/// measured against the JDK's.
#[cfg(not(all(
    unix,
    not(any(
        target_os = "emscripten",
        target_os = "espidf",
        target_os = "fuchsia",
        target_os = "horizon",
        target_os = "redox",
        target_os = "vita",
        target_os = "wasi"
    ))
)))]
mod channel_lock {
    use std::io;

    /// `channel.tryLock()`; see the module.
    pub(crate) fn try_lock_channel(channel: &std::fs::File) -> io::Result<bool> {
        match channel.try_lock() {
            Ok(()) => Ok(true),
            Err(std::fs::TryLockError::WouldBlock) => Ok(false),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        }
    }

    /// `FileLock.release()`; see the module.
    pub(crate) fn release_channel_lock(channel: &std::fs::File) -> io::Result<()> {
        channel.unlock()
    }

    /// `channel.lock()`; see the module.
    pub(crate) fn lock_channel(channel: &std::fs::File) -> io::Result<()> {
        channel.lock()
    }
}

pub(crate) use channel_lock::{lock_channel, release_channel_lock, try_lock_channel};

/// Returns a file's `BasicFileAttributes.creationTime()`, as the two
/// filesystem lock factories read it to detect a lock file replaced behind
/// their back.
///
/// The birth time when the platform reports one, and the last-modified time
/// otherwise, as the JDK answers: on Unix, `UnixFileAttributes.creationTime()`
/// returns the birth time only when `statx` reported one, and
/// `lastModifiedTime()` otherwise (measured on OpenJDK 25 by clearing
/// `birthtime_available`: `creationTime` became the `lastModifiedTime`).
///
/// # Errors
///
/// Propagates the error of [`std::fs::Metadata::modified`] when the platform
/// reports neither time.
#[cfg(test)]
fn file_creation_time(metadata: &std::fs::Metadata) -> io::Result<SystemTime> {
    metadata.created().or_else(|_| metadata.modified())
}

/// Per-process set of canonical paths currently held by
/// [`NativeFSLockFactory`].
///
/// Equivalent to the static synchronized `HashSet` in Lucene's
/// `NativeFSLockFactory`.
static NATIVE_HELD_LOCKS: std::sync::LazyLock<Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

/// A native OS-level filesystem lock.
///
/// Equivalent to the package-private `NativeFSLock` static inner class of
/// `org.apache.lucene.store.NativeFSLockFactory`
/// (`NativeFSLockFactory.java:140-205`). A [`Lock`] obtained from a
/// [`NativeFSLockFactory`] narrows to it through [`Lock::as_any`].
pub struct NativeFSLock {
    /// `NativeFSLock.lock`, the `FileLock` `channel.tryLock()` returned.
    lock: Box<dyn nio::FileLock>,
    /// `NativeFSLock.channel`, the channel the lock is held on; `None` once
    /// [`close`](Lock::close) has closed it. The mutex also serves as the
    /// monitor of Java's `synchronized close()`.
    channel: Mutex<Option<Arc<dyn nio::FileChannel>>>,
    path: nio::Path,
    path_str: String,
    creation_time: SystemTime,
    closed: AtomicBool,
}

impl NativeFSLock {
    /// The package-private `final FileLock lock` field
    /// (`NativeFSLockFactory.java:141`), which `TestNativeFSLockFactory`
    /// releases behind the lock's back.
    pub fn lock(&self) -> &dyn nio::FileLock {
        &*self.lock
    }

    /// The package-private `final FileChannel channel` field
    /// (`NativeFSLockFactory.java:142`), which `TestNativeFSLockFactory`
    /// closes behind the lock's back; `None` once [`close`](Lock::close)
    /// has closed it.
    pub fn channel(&self) -> Option<Arc<dyn nio::FileChannel>> {
        self.channel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(Arc::clone)
    }
}

impl std::fmt::Debug for NativeFSLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeFSLock")
            .field("path", &self.path)
            .field("closed", &self.closed)
            .finish()
    }
}

impl std::fmt::Display for NativeFSLock {
    /// Equivalent to `NativeFSLock.toString()` (`NativeFSLockFactory.java:201-204`):
    /// `"NativeFSLock(path=" + path + ",impl=" + lock + ",creationTime=" +
    /// creationTime + ")"`, the lock rendered by `FileLock.toString()` and the
    /// creation time by `FileTime.toString()`. Measured against
    /// `lucene-core-10.5.0.jar` on OpenJDK 25:
    /// `impl=sun.nio.ch.FileLockImpl[0:9223372036854775807 exclusive valid]`,
    /// and `invalid` once the lock is closed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "NativeFSLock(path={},impl={},creationTime={})",
            self.path,
            self.lock.lock_to_string(),
            file_time_to_string(self.creation_time)
        )
    }
}

impl Lock for NativeFSLock {
    /// Equivalent to `NativeFSLock.close()` (`NativeFSLockFactory.java:185-199`):
    /// `try (FileChannel channel = this.channel; FileLock lock = this.lock) {}`
    /// releases the lock, then closes the channel, and — in a `finally` —
    /// marks the lock closed and clears the held path last, whose failure
    /// replaces any failure to release. "we don't validate, as unlike
    /// SimpleFSLockFactory, we can't break others locks".
    fn close(&self) -> Result<()> {
        let mut channel = self
            .channel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        // The two resources of Java's `try`, closed in reverse order.
        crate::util::IOUtils::try_finally(
            &mut *channel,
            |channel| {
                crate::util::IOUtils::try_with_resource(
                    channel,
                    |channel| {
                        crate::util::IOUtils::try_with_resource(
                            &mut (),
                            |()| {
                                debug_assert!(channel.is_some());
                                Ok(())
                            },
                            |()| self.lock.close().map_err(LuceneError::from),
                        )
                    },
                    |channel| match channel.take() {
                        Some(channel) => channel.close().map_err(LuceneError::from),
                        None => Ok(()),
                    },
                )
            },
            |_| {
                self.closed.store(true, Ordering::SeqCst);
                NativeFSLockFactory::clear_lock_held(&self.path_str)
            },
        )
    }

    /// Equivalent to `NativeFSLock.ensureValid()`
    /// (`NativeFSLockFactory.java:155-182`).
    fn ensure_valid(&self) -> Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(LuceneError::already_closed(format!(
                "Lock instance already released: {self}"
            )));
        }

        // Check we are still in the locks map (some debugger or something
        // crazy didn't remove us).
        let held = NATIVE_HELD_LOCKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !held.contains(&self.path_str) {
            return Err(LuceneError::already_closed(format!(
                "Lock path unexpectedly cleared from map: {self}"
            )));
        }
        drop(held);

        // Check our lock wasn't invalidated.
        if !self.lock.is_valid() {
            return Err(LuceneError::already_closed(format!(
                "FileLock invalidated by an external force: {self}"
            )));
        }

        // Try to validate the underlying file descriptor: `channel.size()`
        // throws if something is wrong.
        let size = {
            let channel = self
                .channel
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match channel.as_ref() {
                Some(channel) => channel.size(),
                None => Err(nio::closed_channel_exception()),
            }
        }?;
        if size != 0 {
            return Err(LuceneError::already_closed(format!(
                "Unexpected lock file size: {size}, (lock={self})"
            )));
        }

        // Try to validate the backing file name, that it still exists, and has
        // the same creation time as when we obtained the lock: Java reads it
        // through the path, `Files.readAttributes(path,
        // BasicFileAttributes.class)` (`NativeFSLockFactory.java:174-177`), so
        // that a lock file deleted or replaced behind our back is detected.
        let ctime = nio::Files::read_attributes(&self.path, &[])?.creation_time;
        if ctime != self.creation_time {
            // `"... at " + ctime + ...` renders the `FileTime`
            // (`NativeFSLockFactory.java:178-181`).
            return Err(LuceneError::already_closed(format!(
                "Underlying file changed by an external force at {}, (lock={self})",
                file_time_to_string(ctime)
            )));
        }

        Ok(())
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
}

/// Simple lock factory that relies on the atomic creation of an empty lock
/// file.
///
/// Equivalent to `org.apache.lucene.store.SimpleFSLockFactory`.
#[derive(Debug, Clone, Copy)]
pub struct SimpleFSLockFactory;

impl SimpleFSLockFactory {
    /// Returns the singleton instance.
    pub fn instance() -> &'static SimpleFSLockFactory {
        static INSTANCE: std::sync::LazyLock<SimpleFSLockFactory> =
            std::sync::LazyLock::new(|| SimpleFSLockFactory);
        &INSTANCE
    }
}

impl FSLockFactory for SimpleFSLockFactory {
    /// Equivalent to `SimpleFSLockFactory.obtainFSLock(FSDirectory, String)`
    /// (`SimpleFSLockFactory.java:60-82`).
    fn obtain_fs_lock(&self, dir: &dyn Directory, lock_name: &str) -> Result<Box<dyn Lock>> {
        let lock_dir = fs_directory_of::<Self>(dir)?.get_directory()?;

        // Ensure that lockDir exists and is a directory.
        // note: this will fail if lockDir is a symlink
        nio::Files::create_directories(lock_dir)?;
        let lock_file = lock_dir.resolve_str(lock_name);

        // create the file: this will fail if it already exists
        if let Err(e) = nio::Files::create_file(&lock_file) {
            let class = nio::java_class_of(&e);
            if class == nio::FILE_ALREADY_EXISTS_EXCEPTION || class == nio::ACCESS_DENIED_EXCEPTION
            {
                // convert optional specific exception to our optional
                // specific exception
                return Err(LuceneError::lock_obtain_failed_with_source(
                    format!("Lock held elsewhere: {lock_file}"),
                    e,
                ));
            }
            return Err(LuceneError::from(e));
        }

        // Used as a best-effort check, to see if the underlying file has
        // changed.
        let creation_time = nio::Files::read_attributes(&lock_file, &[])?.creation_time;

        Ok(Box::new(SimpleFSLock {
            path: lock_file,
            creation_time,
            closed: AtomicBool::new(false),
            monitor: Mutex::new(()),
        }))
    }
}

/// A lock represented by the existence of an empty file.
///
/// Equivalent to the private `SimpleFSLock` inner class of
/// `org.apache.lucene.store.SimpleFSLockFactory`.
#[derive(Debug)]
struct SimpleFSLock {
    path: nio::Path,
    creation_time: SystemTime,
    closed: AtomicBool,
    /// The monitor of Java's `synchronized close()`.
    monitor: Mutex<()>,
}

impl std::fmt::Display for SimpleFSLock {
    /// Equivalent to `SimpleFSLock.toString()` (`SimpleFSLockFactory.java:138-141`):
    /// `"SimpleFSLock(path=" + path + ",creationTime=" + creationTime + ")"`,
    /// the creation time rendered as Java's `FileTime`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "SimpleFSLock(path={},creationTime={})",
            self.path,
            file_time_to_string(self.creation_time)
        )
    }
}

impl Lock for SimpleFSLock {
    /// Equivalent to `SimpleFSLock.close()` (`SimpleFSLockFactory.java:110-135`).
    ///
    /// A closed lock returns at once. Otherwise the lock is validated
    /// before its file is deleted — "unlike NativeFSLockFactory, we can
    /// potentially delete someone else's lock if things have gone wrong" — and
    /// it is marked closed in a `finally`, whatever either step raised, so a
    /// failed close is not retried.
    fn close(&self) -> Result<()> {
        let _monitor = self
            .monitor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        let result = match self.ensure_valid() {
            // Notify the user they may need to intervene.
            Err(exc) => Err(LuceneError::lock_release_failed_with_source(
                "Lock file cannot be safely removed. Manual intervention is recommended.",
                std::io::Error::other(exc.to_string()),
            )),
            // We did a best effort check, now try to remove the file. If
            // something goes wrong, we need to make it clear to the user that
            // the directory may still remain locked.
            Ok(()) => nio::Files::delete(&self.path).map_err(|e| {
                LuceneError::lock_release_failed_with_source(
                    "Unable to remove lock file. Manual intervention is recommended",
                    e,
                )
            }),
        };
        self.closed.store(true, Ordering::SeqCst);
        result
    }

    /// Equivalent to `SimpleFSLock.ensureValid()` (`SimpleFSLockFactory.java:95-107`).
    fn ensure_valid(&self) -> Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(LuceneError::already_closed(format!(
                "Lock instance already released: {self}"
            )));
        }

        // Try to validate the backing file name, that it still exists, and has
        // the same creation time as when we obtained the lock. If it differs,
        // someone deleted our lock file (and we are ineffective).
        let ctime = nio::Files::read_attributes(&self.path, &[])?.creation_time;
        if ctime != self.creation_time {
            // `"... at " + ctime + ...`: the `FileTime`'s `toString()`
            // (`SimpleFSLockFactory.java:102-106`).
            return Err(LuceneError::already_closed(format!(
                "Underlying file changed by an external force at {}, (lock={self})",
                file_time_to_string(ctime)
            )));
        }

        Ok(())
    }
}

/// Size of the skip buffer used by [`ChecksumIndexInput`] forward seeks.
///
/// Equivalent to `ChecksumIndexInput.SKIP_BUFFER_SIZE` in Lucene 10.6.1.
pub const CHECKSUM_SKIP_BUFFER_SIZE: usize = 1024;

/// Wraps a CRC-32 hasher with an internal buffer to speed up checksum
/// calculations for small writes.
///
/// Equivalent to `org.apache.lucene.store.BufferedChecksum`. The wrapped
/// hasher is `crc32fast::Hasher`, which matches Java's
/// `java.util.zip.CRC32` polynomial.
pub struct BufferedChecksum {
    digest: crc32fast::Hasher,
    buffer: Vec<u8>,
    buffer_pos: usize,
}

impl BufferedChecksum {
    /// Default buffer size: 1024 bytes.
    ///
    /// Equivalent to `BufferedChecksum.DEFAULT_BUFFERSIZE`.
    pub const DEFAULT_BUFFER_SIZE: usize = 1024;

    /// Creates a new checksum with the default buffer size.
    pub fn new() -> Self {
        Self::with_buffer_size(Self::DEFAULT_BUFFER_SIZE)
    }

    /// Creates a new checksum with the specified buffer size.
    pub fn with_buffer_size(buffer_size: usize) -> Self {
        Self {
            digest: crc32fast::Hasher::new(),
            buffer: vec![0u8; buffer_size],
            buffer_pos: 0,
        }
    }

    /// Updates the checksum with a single byte.
    pub fn update(&mut self, byte: u8) {
        if self.buffer_pos == self.buffer.len() {
            self.flush();
        }
        self.buffer[self.buffer_pos] = byte;
        self.buffer_pos += 1;
    }

    /// Updates the checksum with `bytes[offset..offset + len]`.
    ///
    /// Equivalent to `BufferedChecksum#update(byte[], int, int)`
    /// (`BufferedChecksum.java:53-65`).
    ///
    /// # Errors
    ///
    /// `ArrayIndexOutOfBoundsException` when the range is not inside `bytes`:
    /// that of `CRC32.update` when `len` is at least the size of the buffer,
    /// that of `System.arraycopy` otherwise. The buffer is flushed first when
    /// the bytes would not fit, as in Lucene.
    pub fn update_bytes(&mut self, bytes: &[u8], offset: usize, len: usize) -> Result<()> {
        let in_range = offset <= bytes.len() && len <= bytes.len() - offset;
        if len >= self.buffer.len() {
            self.flush();
            if !in_range {
                return Err(LuceneError::unchecked(
                    "java.lang.ArrayIndexOutOfBoundsException",
                    format!(
                        "Range [{offset}, {offset} + {len}) out of bounds for length {}",
                        bytes.len()
                    ),
                ));
            }
            self.digest.update(&bytes[offset..offset + len]);
        } else {
            let space = self.buffer.len() - self.buffer_pos;
            if len > space {
                self.flush();
            }
            if !in_range {
                return Err(LuceneError::unchecked(
                    "java.lang.ArrayIndexOutOfBoundsException",
                    format!(
                        "arraycopy: last source index {} out of bounds for byte[{}]",
                        offset as u64 + len as u64,
                        bytes.len()
                    ),
                ));
            }
            self.buffer[self.buffer_pos..self.buffer_pos + len]
                .copy_from_slice(&bytes[offset..offset + len]);
            self.buffer_pos += len;
        }
        Ok(())
    }

    /// Updates the checksum with the two little-endian bytes of `val`.
    ///
    /// Equivalent to `BufferedChecksum#updateShort`
    /// (`BufferedChecksum.java:67-71`): the bytes go into the buffer, which is
    /// flushed first when they would not fit.
    ///
    /// # Panics
    ///
    /// Panics when the buffer is shorter than two bytes, where Java's
    /// `VarHandle` write throws `IndexOutOfBoundsException`.
    pub fn update_short(&mut self, val: i16) {
        self.update_le(&val.to_le_bytes());
    }

    /// Updates the checksum with the four little-endian bytes of `val`.
    ///
    /// Equivalent to `BufferedChecksum#updateInt`
    /// (`BufferedChecksum.java:73-77`).
    ///
    /// # Panics
    ///
    /// Panics when the buffer is shorter than four bytes, as
    /// [`update_short`](Self::update_short) does for two.
    pub fn update_int(&mut self, val: i32) {
        self.update_le(&val.to_le_bytes());
    }

    /// Updates the checksum with the eight little-endian bytes of `val`.
    ///
    /// Equivalent to `BufferedChecksum#updateLong`
    /// (`BufferedChecksum.java:79-83`).
    ///
    /// # Panics
    ///
    /// Panics when the buffer is shorter than eight bytes, as
    /// [`update_short`](Self::update_short) does for two.
    pub fn update_long(&mut self, val: i64) {
        self.update_le(&val.to_le_bytes());
    }

    /// Updates the checksum with `vals[offset..offset + len]`, each value as
    /// its eight little-endian bytes.
    ///
    /// Equivalent to `BufferedChecksum#updateLongs`
    /// (`BufferedChecksum.java:85-105`), step for step: it first tops up a
    /// partly filled buffer one long at a time, then fills whole buffers of
    /// longs, flushing before each. As in Lucene, the call never returns when
    /// the buffer is shorter than eight bytes and `len > 0`: no long fits, so
    /// the loop makes no progress (Lucene only ever builds the 1024-byte
    /// default).
    ///
    /// # Errors
    ///
    /// `ArrayIndexOutOfBoundsException` for a value of the top-up outside
    /// `vals`, and the `IndexOutOfBoundsException` of `LongBuffer.put` for a
    /// run of longs that leaves it. As in Lucene, the values that precede the
    /// failure are already checksummed.
    pub fn update_longs(&mut self, vals: &[i64], mut offset: usize, mut len: usize) -> Result<()> {
        if self.buffer_pos > 0 {
            let remaining_capacity_in_long = ((self.buffer.len() - self.buffer_pos) / 8).min(len);
            for _ in 0..remaining_capacity_in_long {
                let val = vals
                    .get(offset)
                    .ok_or_else(|| array_index_out_of_bounds(offset as i64, vals.len()))?;
                self.update_long(*val);
                offset += 1;
                len -= 1;
            }
            if len == 0 {
                return Ok(());
            }
        }

        let capacity_in_long = self.buffer.len() / 8;
        while len > 0 {
            self.flush();
            let l = capacity_in_long.min(len);
            check_from_index_size(offset, l, vals.len())?;
            for (k, val) in vals[offset..offset + l].iter().enumerate() {
                self.buffer[k * 8..k * 8 + 8].copy_from_slice(&val.to_le_bytes());
            }
            self.buffer_pos += l * 8;
            offset += l;
            len -= l;
        }
        Ok(())
    }

    /// The shared body of the fixed-width updates: flush when `bytes` would
    /// not fit, then append them.
    fn update_le(&mut self, bytes: &[u8]) {
        if self.buffer_pos + bytes.len() > self.buffer.len() {
            self.flush();
        }
        self.buffer[self.buffer_pos..self.buffer_pos + bytes.len()].copy_from_slice(bytes);
        self.buffer_pos += bytes.len();
    }

    /// Returns the current checksum value as if the internal buffer were flushed.
    ///
    /// This clones the inner hasher and feeds it the buffered bytes, so it does
    /// not require mutable access and leaves the internal state unchanged.
    pub fn get_value(&self) -> i64 {
        let mut digest = self.digest.clone();
        digest.update(&self.buffer[..self.buffer_pos]);
        digest.finalize() as i64
    }

    /// Clears the buffer and resets the inner hasher.
    pub fn reset(&mut self) {
        self.buffer_pos = 0;
        self.digest.reset();
    }

    fn flush(&mut self) {
        if self.buffer_pos > 0 {
            self.digest.update(&self.buffer[..self.buffer_pos]);
            self.buffer_pos = 0;
        }
    }
}

impl Default for BufferedChecksum {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for BufferedChecksum {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BufferedChecksum")
            .field("buffer_size", &self.buffer.len())
            .field("buffer_pos", &self.buffer_pos)
            .finish()
    }
}

/// Abstract base trait for checksum-computing inputs.
///
/// Equivalent to `org.apache.lucene.store.ChecksumIndexInput`. This trait extends
/// [`IndexInput`]; instances compute a checksum as bytes are read and reject
/// backward seeks because skipped bytes must still be fed to the digest.
pub trait ChecksumIndexInput: IndexInput {
    /// Returns the current checksum value of all bytes read so far.
    fn get_checksum(&self) -> Result<i64>;

    /// Returns the per-instance buffer used for forward-only seeks.
    ///
    /// Implementations must store a buffer of exactly
    /// [`CHECKSUM_SKIP_BUFFER_SIZE`] bytes as a field. Reusing a single static
    /// buffer across instances would allow concurrent seeks on different
    /// instances to corrupt each other's checksums (see LUCENE-5583).
    fn skip_buffer(&mut self) -> &mut [u8; CHECKSUM_SKIP_BUFFER_SIZE];

    /// Forward-only seek that updates the checksum over skipped bytes.
    ///
    /// Equivalent to `ChecksumIndexInput.seek` in Lucene 10.6.1. Backward seeks
    /// are rejected with [`LuceneErrorKind::IllegalState`]. Forward seeks advance the
    /// file pointer by reading the skipped bytes through the per-instance skip
    /// buffer, so the digest remains correct.
    fn seek(&mut self, pos: i64) -> Result<()> {
        let cur = self.file_pointer()?;
        if pos < cur {
            return Err(LuceneError::illegal_state(format!(
                "{} cannot seek backwards (pos={pos}, file_pointer={cur})",
                std::any::type_name::<Self>()
            )));
        }
        let skip = pos - cur;
        if skip == 0 {
            return Ok(());
        }
        self.skip_by_reading(skip)
    }

    /// Skips `num_bytes` bytes, reading them so the checksum stays correct.
    ///
    /// Equivalent to the private `ChecksumIndexInput.skipByReading(long)`,
    /// whose contract is that it behaves exactly as reading the same number of
    /// bytes into a buffer and discarding them. Negative counts are not
    /// supported.
    ///
    /// # Errors
    ///
    /// Propagates whatever reading the bytes raises.
    fn skip_by_reading(&mut self, num_bytes: i64) -> Result<()> {
        let mut skipped = 0i64;
        // Temporarily move the per-instance buffer out of `self` so it can be
        // passed to `read_bytes_buffered` without holding a borrow on `self`.
        // The buffer is restored before returning, even if the read fails.
        let mut buf = std::mem::replace(self.skip_buffer(), [0u8; CHECKSUM_SKIP_BUFFER_SIZE]);
        debug_assert_eq!(buf.len(), CHECKSUM_SKIP_BUFFER_SIZE);
        let result = (|| -> Result<()> {
            while skipped < num_bytes {
                let step = ((num_bytes - skipped) as usize).min(buf.len());
                self.read_bytes_buffered(Some(&mut buf), 0, step, false)?;
                skipped += step as i64;
            }
            Ok(())
        })();
        *self.skip_buffer() = buf;
        result
    }
}

/// An [`IndexInput`] that computes a CRC-32 checksum as it reads.
///
/// Equivalent to `org.apache.lucene.store.BufferedChecksumIndexInput`. The
/// checksum matches Java's `java.util.zip.CRC32` because `crc32fast` uses the
/// same polynomial.
pub struct BufferedChecksumIndexInput {
    main: Box<dyn IndexInput>,
    digest: BufferedChecksum,
    skip_buffer: [u8; CHECKSUM_SKIP_BUFFER_SIZE],
    resource_description: String,
}

impl std::fmt::Debug for BufferedChecksumIndexInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BufferedChecksumIndexInput")
            .field("resource_description", &self.resource_description)
            .field("file_pointer", &self.file_pointer())
            .field("length", &self.length())
            .finish()
    }
}

impl BufferedChecksumIndexInput {
    /// Wraps `main` so that all bytes read update an internal CRC-32.
    ///
    /// The resource description is `"BufferedChecksumIndexInput(" + main +
    /// ")"` (`BufferedChecksumIndexInput.java:31`), whose `main` is
    /// `main.toString()`: [`DataInput::to_java_string`], which differs from
    /// the resource description for an input that overrides `toString()`
    /// (`MockIndexInputWrapper`).
    pub fn new(main: Box<dyn IndexInput>) -> Self {
        // PERF: sized once, as Java's concatenation is
        // (`BufferedChecksumIndexInput.java:31`); `format!` grew it. `main`
        // lends its text, as Java's `main.toString()` returns its field.
        let resource_description =
            ["BufferedChecksumIndexInput(", &main.to_java_string(), ")"].concat();
        Self {
            main,
            digest: BufferedChecksum::new(),
            skip_buffer: [0u8; CHECKSUM_SKIP_BUFFER_SIZE],
            resource_description,
        }
    }
}

impl DataInput for BufferedChecksumIndexInput {
    /// `IndexInput.toString()` returns the resource description.
    fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(crate::store::IndexInput::resource_description(self))
    }

    fn read_byte(&mut self) -> Result<u8> {
        let b = self.main.read_byte()?;
        self.digest.update(b);
        Ok(b)
    }

    fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
        let b = crate::store::require_array(b)?;
        self.main.read_bytes(Some(b), offset, len)?;
        self.digest.update_bytes(b, offset, len)?;
        Ok(())
    }

    /// `main.readBytes(b, offset, len)`, then `digest.update(b, offset, len)`,
    /// whose `CRC32.update` range check throws
    /// `ArrayIndexOutOfBoundsException("Range [offset, offset + len) out of
    /// bounds for length n")` (`BufferedChecksumIndexInput.java:45-48`).
    fn read_bytes_out_of_range(&mut self, b: &mut [u8], offset: i32, len: i32) -> Result<()> {
        self.main.read_bytes_out_of_range(b, offset, len)?;
        Err(LuceneError::from(LuceneErrorKind::Unchecked {
            class: "java.lang.ArrayIndexOutOfBoundsException",
            message: Some(format!(
                "Range [{offset}, {offset} + {len}) out of bounds for length {}",
                b.len()
            )),
            cause: None,
        }))
    }

    /// Equivalent to `BufferedChecksumIndexInput.readShort()`
    /// (`BufferedChecksumIndexInput.java:50-54`): reads through the wrapped
    /// input's own `readShort` and checksums the value with
    /// [`BufferedChecksum::update_short`].
    fn read_short(&mut self) -> Result<i16> {
        let v = self.main.read_short()?;
        self.digest.update_short(v);
        Ok(v)
    }

    /// Equivalent to `BufferedChecksumIndexInput.readInt()`
    /// (`BufferedChecksumIndexInput.java:57-61`).
    fn read_int(&mut self) -> Result<i32> {
        let v = self.main.read_int()?;
        self.digest.update_int(v);
        Ok(v)
    }

    /// Equivalent to `BufferedChecksumIndexInput.readLong()`
    /// (`BufferedChecksumIndexInput.java:64-68`).
    fn read_long(&mut self) -> Result<i64> {
        let v = self.main.read_long()?;
        self.digest.update_long(v);
        Ok(v)
    }

    /// Equivalent to `BufferedChecksumIndexInput.readLongs(long[], int, int)`
    /// (`BufferedChecksumIndexInput.java:71-74`).
    fn read_longs(&mut self, dst: Option<&mut [i64]>, offset: usize, length: usize) -> Result<()> {
        let dst = crate::store::require_array(dst)?;
        self.main.read_longs(Some(dst), offset, length)?;
        self.digest.update_longs(dst, offset, length)
    }

    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
        if num_bytes < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "numBytes must be >= 0, got {num_bytes}"
            )));
        }
        let target = self.file_pointer()? + num_bytes;
        ChecksumIndexInput::seek(self, target)
    }
}

impl IndexInput for BufferedChecksumIndexInput {
    fn close(&mut self) -> Result<()> {
        self.main.close()
    }

    fn file_pointer(&self) -> Result<i64> {
        self.main.file_pointer()
    }

    fn length(&self) -> i64 {
        self.main.length()
    }

    fn seek(&mut self, pos: i64) -> Result<()> {
        ChecksumIndexInput::seek(self, pos)
    }

    fn slice(
        &self,
        _slice_description: &str,
        _offset: i64,
        _length: i64,
    ) -> Result<Box<dyn IndexInput>> {
        // `throw new UnsupportedOperationException()`
        // (`BufferedChecksumIndexInput.java:101-104`).
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
        // `throw new UnsupportedOperationException()`
        // (`BufferedChecksumIndexInput.java:96-99`).
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn resource_description(&self) -> &str {
        &self.resource_description
    }
}

impl ChecksumIndexInput for BufferedChecksumIndexInput {
    fn get_checksum(&self) -> Result<i64> {
        Ok(self.digest.get_value())
    }

    fn skip_buffer(&mut self) -> &mut [u8; CHECKSUM_SKIP_BUFFER_SIZE] {
        &mut self.skip_buffer
    }
}

/// An [`IndexInput`] shared by reference whose owner closes it while other
/// holders may still exist.
///
/// Java's readers keep one input object (a terms dictionary's `termsIn`, a
/// postings reader's `docIn`), hand clones of it to every enum, and close it in
/// their own `close()` whoever else still holds the reader. Rust closes an
/// input through `&mut`; this holder gives shared access for reading (cloning,
/// slicing, checksumming) and closes the input in place through `&self`, so
/// the closed input stays in its slot as Java's `final` field keeps it.
pub struct SharedIndexInput {
    input: std::sync::RwLock<Box<dyn IndexInput>>,
}

impl SharedIndexInput {
    /// Wraps `input`.
    pub fn new(input: Box<dyn IndexInput>) -> Self {
        Self {
            input: std::sync::RwLock::new(input),
        }
    }

    /// Shared access to the input.
    pub fn read(&self) -> std::sync::RwLockReadGuard<'_, Box<dyn IndexInput>> {
        self.input
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Exclusive access to the input.
    pub fn write(&self) -> std::sync::RwLockWriteGuard<'_, Box<dyn IndexInput>> {
        self.input
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `input.clone()`.
    pub fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
        self.read().clone_input()
    }

    /// `input.close()`.
    pub fn close(&self) -> Result<()> {
        self.write().close()
    }
}

impl std::fmt::Debug for SharedIndexInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SharedIndexInput")
            .field(&self.read().resource_description())
            .finish()
    }
}

/// Abstraction for a flat file store.
///
/// Equivalent to `org.apache.lucene.store.Directory`. Implementations must be
/// thread-safe for concurrent readers but, like Lucene, each open stream is
/// intended for use by a single thread.
pub trait Directory: Send + Sync {
    /// Returns the names of all files in this directory in sorted order.
    ///
    /// In Lucene the order is Java's UTF-16 `String.compareTo`; Rucene uses
    /// Rust's lexicographic `String` ordering, which is equivalent for ASCII
    /// file names.
    fn list_all(&self) -> Result<Vec<String>>;

    /// Deletes the named file.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::Io`] with `NotFound` if the file does not exist.
    fn delete_file(&self, name: &str) -> Result<()>;

    /// Returns the byte length of the named file.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::Io`] with `NotFound` if the file does not exist.
    fn file_length(&self, name: &str) -> Result<i64>;

    /// Creates a new file and returns an output stream for appending to it.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::Io`] with `AlreadyExists` if the file exists.
    fn create_output(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexOutput>>;

    /// Creates a new temporary file and returns an output stream for it.
    ///
    /// The generated file name starts with `prefix`, ends with `suffix`, and has
    /// the reserved extension `.tmp`.
    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>>;

    /// Ensures the named files are durably stored.
    ///
    /// Equivalent to `Directory.sync(Collection<String>)`: the names are
    /// borrowed, as Java passes the caller's collection itself.
    fn sync(&self, names: &[&str]) -> Result<()>;

    /// Ensures directory metadata (renames, etc.) are durably stored.
    fn sync_metadata(&self) -> Result<()>;

    /// Renames `source` to `dest`. `dest` must not already exist.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::Io`] with `AlreadyExists` if `dest` exists.
    fn rename(&self, source: &str, dest: &str) -> Result<()>;

    /// Opens an existing file for reading.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::Io`] with `NotFound` if the file does not exist.
    fn open_input(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexInput>>;

    /// Opens a checksum-computing input for an existing file.
    ///
    /// Default implementation opens the file once sequentially and wraps it in
    /// a [`BufferedChecksumIndexInput`].
    fn open_checksum_input(&self, name: &str) -> Result<Box<BufferedChecksumIndexInput>> {
        Ok(Box::new(BufferedChecksumIndexInput::new(
            self.open_input(name, &*READONCE_IO_CONTEXT)?,
        )))
    }

    /// Acquires a lock with the given name.
    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>>;

    /// Closes the directory and releases any resources.
    fn close(&self) -> Result<()>;

    /// Copies `src` from `from` into a new file `dest` in this directory.
    ///
    /// The supplied `context` is used only for opening the destination file.
    ///
    /// Equivalent to `Directory.copyFrom` (`Directory.java:177-189`): the
    /// input and the output are the resources of one `try`, closed in reverse
    /// order (output, then input) whatever happens, with the first failure
    /// winning; `dest` is deleted, ignoring failures, unless the copy itself
    /// succeeded (a failure closing a stream after a successful copy keeps
    /// the file).
    fn copy_from(
        &self,
        from: &dyn Directory,
        src: &str,
        dest: &str,
        context: &dyn IOContext,
    ) -> Result<()> {
        copy_from_through_create_output(self, from, src, dest, context)
    }

    /// Returns the set of files currently pending deletion.
    fn get_pending_deletions(&self) -> Result<HashSet<String>>;

    /// Creates a temporary file name from prefix, suffix, and counter.
    ///
    /// Equivalent to `Directory.getTempFileName` in Lucene 10.6.1.
    fn get_temp_file_name(prefix: &str, suffix: &str, counter: u64) -> String
    where
        Self: Sized,
    {
        format!("{}_{}_{}.tmp", prefix, suffix, radix_36(counter))
    }

    /// Returns the [`FSDirectory`] this directory is, when it is an
    /// `FSDirectory` subclass, and `None` otherwise.
    ///
    /// Equivalent to Java's `dir instanceof FSDirectory` and the cast
    /// `(FSDirectory) dir`, which `FSLockFactory.obtainLock` performs
    /// (`FSLockFactory.java:37-43`). Rust cannot narrow a `dyn Directory` to
    /// a concrete type, so the question is asked of the directory itself; the
    /// default answers `None`, the `false` branch of `instanceof`.
    /// [`FSDirectory`] answers itself, and its subclasses — `MMapDirectory`
    /// and [`NIOFSDirectory`], which compose one — the `FSDirectory` they
    /// compose, whose open state is theirs.
    fn as_fs_directory(&self) -> Option<&FSDirectory> {
        None
    }

    /// Returns this directory's `in` when it is a [`FilterDirectory`], and
    /// `None` otherwise.
    ///
    /// Equivalent to what `FilterDirectory.unwrap` asks of a directory
    /// (`FilterDirectory.java:39-44`): `dir instanceof FilterDirectory` and
    /// `((FilterDirectory) dir).in`. Rust cannot narrow a `dyn Directory` to
    /// a concrete type, so the question is asked of the directory itself; the
    /// default answers `None`, the `false` branch of `instanceof`. Every type
    /// whose Java class extends `FilterDirectory` — [`FilterDirectory`],
    /// [`TrackingDirectoryWrapper`], [`NRTCachingDirectory`],
    /// `LockValidatingDirectoryWrapper`, `SleepingLockWrapper`,
    /// `TrackingTmpOutputDirectoryWrapper` and the anonymous directory of
    /// `ConcurrentMergeScheduler.wrapForMerge` — answers with its `in`.
    fn as_filter_directory(&self) -> Option<&dyn Directory> {
        None
    }

    /// Returns this directory as [`std::any::Any`], for a caller that tests
    /// its class, or `None` when it does not take part in such tests.
    ///
    /// Equivalent to Java's `dir instanceof X` and the cast `(X) dir` for the
    /// classes `BaseDirectoryTestCase.testIsLoaded` tests
    /// (`BaseDirectoryTestCase.java:1636-1679`): `FileSwitchDirectory`,
    /// `MMapDirectory` and `NRTCachingDirectory`, which answer themselves.
    /// Rust cannot narrow a `dyn Directory` to a concrete type, so the
    /// question is asked of the directory itself, as
    /// [`as_fs_directory`](Self::as_fs_directory) is; the default answers
    /// `None`, the `false` branch of `instanceof`.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }

    /// Returns the concrete type name of this directory implementation.
    ///
    /// Useful for diagnostic messages; the default implementation reports
    /// `std::any::type_name::<Self>()`.
    fn directory_type_name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }

    /// Port of `toString()`, the one dynamic rendering of a directory.
    ///
    /// The default is the concrete `Directory.toString()` that every subclass
    /// which does not override it inherits: the simple class name, `@`, and
    /// the identity hash in hexadecimal (`Directory.java:191-194`), rendered by
    /// [`directory_object_to_string`].
    ///
    /// Rust cannot express "a default body for `Display::fmt`", so Java's
    /// method lives here as a provided trait method, next to
    /// [`Directory::directory_type_name`], which follows the same pattern, and
    /// is reached through `dyn Directory`. Every type whose Java class
    /// overrides `toString()`, or inherits an override from a class other than
    /// `Directory`, overrides this method with that body: `BaseDirectory`
    /// (through [`ByteBuffersDirectory`]), `FSDirectory` (through
    /// [`FSDirectory`], `MMapDirectory` and [`NIOFSDirectory`]),
    /// `FilterDirectory` (through [`FilterDirectory`],
    /// [`TrackingDirectoryWrapper`], `LockValidatingDirectoryWrapper` and the
    /// other filters), `NRTCachingDirectory`, `SleepingLockWrapper` and
    /// `Lucene90CompoundReader`. Their [`std::fmt::Display`] implementations
    /// write what this method returns.
    ///
    /// **Divergence from Lucene 10.6.1.** Rust has no identity hash; the
    /// address of the value stands in for it, the convention this port already
    /// uses for `Object.hashCode()` (see `IndexCommit`). The digits therefore
    /// differ from a JVM's, exactly as two JVM runs differ from each other.
    fn directory_to_string(&self) -> String {
        directory_object_to_string(self)
    }

    /// Default validation that this directory is still open.
    ///
    /// Concrete directories may override this to throw
    /// [`LuceneErrorKind::IllegalState`] when closed.
    fn ensure_open(&self) -> Result<()> {
        Ok(())
    }
}

/// Renders `dir` as the concrete `Directory.toString()` does:
/// `getClass().getSimpleName() + '@' + Integer.toHexString(hashCode())`
/// (`Directory.java:191-194`).
///
/// It is the default [`Directory::directory_to_string`], and the
/// `super.toString()` that `BaseDirectory.toString()` extends
/// ([`BaseDirectory::directory_to_string`]). The simple name is the last
/// segment of [`Directory::directory_type_name`]; the address of `dir` stands
/// in for the identity hash (see [`Directory::directory_to_string`]).
pub fn directory_object_to_string<D: Directory + ?Sized>(dir: &D) -> String {
    format!(
        "{}@{}",
        java_simple_name(dir.directory_type_name()),
        crate::util::java_fmt::to_hex_string(dir as *const D as *const () as usize as i32)
    )
}

/// The simple class name a Rust type path ends with, as
/// `Class.getSimpleName()` returns it.
fn java_simple_name(type_name: &str) -> &str {
    type_name.rsplit("::").next().unwrap_or(type_name)
}

/// Formats a non-negative integer in base-36, matching Java's
/// `Long.toString(value, Character.MAX_RADIX)`.
fn radix_36(value: u64) -> String {
    if value == 0 {
        "0".to_string()
    } else {
        let mut chars: Vec<char> = Vec::new();
        let mut v = value;
        while v > 0 {
            let digit = (v % 36) as u32;
            chars.push(
                std::char::from_digit(digit, 36)
                    .expect("INVARIANT: a digit below 36 is a radix-36 digit"),
            );
            v /= 36;
        }
        chars.reverse();
        chars.into_iter().collect()
    }
}

/// Base implementation for a concrete [`Directory`] that uses a
/// [`LockFactory`] for locking.
///
/// Equivalent to `org.apache.lucene.store.BaseDirectory`
/// (`BaseDirectory.java:26-58`), the abstract class that `FSDirectory` and
/// `ByteBuffersDirectory` extend (`FSDirectory.java:90`,
/// `ByteBuffersDirectory.java:50`). It holds the `isOpen` flag and the lock
/// factory, and implements `obtainLock`, `ensureOpen` and `toString` for its
/// subclasses.
///
/// Rust has no inheritance, so this struct is that state and those members:
/// every subclass — [`FSDirectory`] (and through it `MMapDirectory` and
/// [`NIOFSDirectory`]) and [`ByteBuffersDirectory`] — holds one, built by
/// [`BaseDirectory::new`] from its own constructor as Java's
/// `super(lockFactory)`, and its [`Directory`] implementation forwards those
/// members here. The members whose Java body uses `this` take the subclass
/// instance as `dir`.
pub struct BaseDirectory {
    /// `protected volatile boolean isOpen = true;`
    is_open: AtomicBool,
    /// `protected final LockFactory lockFactory;`
    lock_factory: Box<dyn LockFactory>,
}

impl BaseDirectory {
    /// Sole constructor, `BaseDirectory(LockFactory)`
    /// (`BaseDirectory.java:34-40`).
    ///
    /// Java's `NullPointerException("LockFactory must not be null, use an
    /// explicit instance!")` for a null lock factory has no counterpart: the
    /// port takes the factory by value, so there is nothing to be null.
    pub fn new(lock_factory: Box<dyn LockFactory>) -> Self {
        Self {
            is_open: AtomicBool::new(true),
            lock_factory,
        }
    }

    /// Returns the configured lock factory, the protected `lockFactory`
    /// field.
    pub fn lock_factory(&self) -> &dyn LockFactory {
        self.lock_factory.as_ref()
    }

    /// Returns `true` if this directory is still open: reads the protected
    /// `isOpen` field.
    pub fn is_open(&self) -> bool {
        self.is_open.load(Ordering::SeqCst)
    }

    /// Writes the protected `isOpen` field, as the subclasses' `close()`
    /// methods do with `isOpen = false`.
    pub fn set_open(&self, open: bool) {
        self.is_open.store(open, Ordering::SeqCst);
    }

    /// Acquires the named lock for `dir`, the subclass instance this base
    /// belongs to.
    ///
    /// Equivalent to the final `BaseDirectory.obtainLock(String)`
    /// (`BaseDirectory.java:42-45`), `lockFactory.obtainLock(this, name)`:
    /// the directory itself does not check that it is open, its lock factory
    /// decides.
    ///
    /// # Errors
    ///
    /// Returns whatever the lock factory raises.
    pub fn obtain_lock(&self, dir: &dyn Directory, name: &str) -> Result<Box<dyn Lock>> {
        self.lock_factory.obtain_lock(dir, name)
    }

    /// Fails once the directory is closed.
    ///
    /// Equivalent to the final `BaseDirectory.ensureOpen()`
    /// (`BaseDirectory.java:47-52`).
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::AlreadyClosed`] "this Directory is closed".
    pub fn ensure_open(&self) -> Result<()> {
        if !self.is_open() {
            return Err(LuceneError::already_closed(
                "this Directory is closed".to_string(),
            ));
        }
        Ok(())
    }

    /// Renders `dir`, the subclass instance this base belongs to, as
    /// `BaseDirectory.toString()` does (`BaseDirectory.java:55-57`):
    /// `super.toString() + " lockFactory=" + lockFactory`, the concrete
    /// `Directory.toString()` of `dir` followed by the lock factory's
    /// `Object.toString()`.
    pub fn directory_to_string(&self, dir: &dyn Directory) -> String {
        format!(
            "{} lockFactory={}",
            directory_object_to_string(dir),
            self.lock_factory.lock_factory_to_string()
        )
    }
}

impl std::fmt::Debug for BaseDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BaseDirectory")
            .field("is_open", &self.is_open())
            .field("lock_factory", &self.lock_factory.lock_factory_to_string())
            .finish()
    }
}

/// The body of `Directory.copyFrom` (`Directory.java:177-189`): copies `src` of
/// `from` into the file `dest` that `dir` creates through its own
/// [`Directory::create_output`].
///
/// Rust has no `super.copyFrom(...)`, so [`Directory::copy_from`] and the
/// override of [`FilterDirectory`] both call it.
fn copy_from_through_create_output<D: Directory + ?Sized>(
    dir: &D,
    from: &dyn Directory,
    src: &str,
    dest: &str,
    context: &dyn IOContext,
) -> Result<()> {
    use crate::util::IOUtils;
    // Set once the bytes are copied: a failing close leaves the file.
    let mut success = false;
    IOUtils::try_finally(
        &mut success,
        |success| {
            let mut is = from.open_input(src, &*READONCE_IO_CONTEXT)?;
            IOUtils::try_with_resource(
                &mut is,
                |is| {
                    let mut os = dir.create_output(dest, context)?;
                    IOUtils::try_with_resource(
                        &mut os,
                        |os| {
                            let len = is.length();
                            os.copy_bytes(is.as_mut(), len)?;
                            *success = true;
                            Ok(())
                        },
                        |os| os.close(),
                    )
                },
                |is| is.close(),
            )
        },
        |success| {
            if !*success {
                // IOUtils.deleteFilesIgnoringExceptions(this, dest)
                IOUtils::delete_files_ignoring_exceptions_in(dir, [dest]);
            }
            Ok(())
        },
    )
}

/// Returns whether Java would throw `error` as a `FileNotFoundException` or a
/// `NoSuchFileException` (or a subclass): what a `catch (FileNotFoundException
/// | NoSuchFileException e)` clause catches.
///
/// Those are an [`LuceneErrorKind::Io`] of kind [`io::ErrorKind::NotFound`],
/// [`LuceneErrorKind::NotFound`] and its subclass `IndexNotFoundException`.
pub(crate) fn is_missing_file(error: &LuceneError) -> bool {
    match &error.kind {
        LuceneErrorKind::Io(error) => error.kind() == io::ErrorKind::NotFound,
        LuceneErrorKind::NotFound(_) | LuceneErrorKind::IndexNotFound(_) => true,
        _ => false,
    }
}

/// A [`Directory`] implementation that delegates every call to a wrapped
/// directory.
///
/// Equivalent to `org.apache.lucene.store.FilterDirectory`. This is the standard
/// mechanism in Lucene to layer behavior (rate limiting, caching, validation) over
/// an existing directory implementation.
///
/// In Rust the wrapper owns a `Box<dyn Directory>`; concrete subclasses such as
/// `TrackingDirectoryWrapper` can hold a `FilterDirectory` internally and
/// re-implement [`Directory`] by delegating to it while overriding selected
/// methods.
pub struct FilterDirectory {
    inner: Box<dyn Directory>,
}

impl FilterDirectory {
    /// Creates a new filter directory delegating to `inner`.
    pub fn new(inner: Box<dyn Directory>) -> Self {
        Self { inner }
    }

    /// Returns the wrapped directory.
    pub fn get_delegate(&self) -> &dyn Directory {
        self.inner.as_ref()
    }

    /// Returns the wrapped directory as long as `dir` is a
    /// `FilterDirectory`: unwraps every `FilterDirectory` until the first
    /// directory that is not one.
    ///
    /// Equivalent to `org.apache.lucene.store.FilterDirectory#unwrap`
    /// (`FilterDirectory.java:39-44`): while the directory is a
    /// `FilterDirectory`, step into its `in`. Each directory reports whether it
    /// is one, and its delegate, through [`Directory::as_filter_directory`].
    pub fn unwrap(dir: &dyn Directory) -> &dyn Directory {
        let mut dir = dir;
        while let Some(delegate) = dir.as_filter_directory() {
            dir = delegate;
        }
        dir
    }
}

impl Directory for FilterDirectory {
    /// This directory, for a caller that tests its class (Java's
    /// `getClass()` and `instanceof`).
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn list_all(&self) -> Result<Vec<String>> {
        self.inner.list_all()
    }

    fn delete_file(&self, name: &str) -> Result<()> {
        self.inner.delete_file(name)
    }

    fn file_length(&self, name: &str) -> Result<i64> {
        self.inner.file_length(name)
    }

    fn create_output(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        self.inner.create_output(name, context)
    }

    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        self.inner.create_temp_output(prefix, suffix, context)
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

    fn open_input(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
        self.inner.open_input(name, context)
    }

    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
        self.inner.obtain_lock(name)
    }

    fn close(&self) -> Result<()> {
        self.inner.close()
    }

    /// Not delegated to the wrapped directory: the default algorithm goes
    /// through [`create_output`](Self::create_output), so per-file bookkeeping
    /// there covers copied files too. A subclass that does not override
    /// `create_output` and wants an optimised copy may delegate to its
    /// `in.copy_from(from, src, dest, context)`.
    ///
    /// Equivalent to `FilterDirectory.copyFrom(Directory, String, String,
    /// IOContext)`, whose body is `super.copyFrom(from, src, dest, context)`.
    fn copy_from(
        &self,
        from: &dyn Directory,
        src: &str,
        dest: &str,
        context: &dyn IOContext,
    ) -> Result<()> {
        copy_from_through_create_output(self, from, src, dest, context)
    }

    fn get_pending_deletions(&self) -> Result<HashSet<String>> {
        self.inner.get_pending_deletions()
    }

    fn ensure_open(&self) -> Result<()> {
        self.inner.ensure_open()
    }

    /// `FilterDirectory.toString()` (`FilterDirectory.java:114-117`):
    /// `getClass().getSimpleName() + "(" + in.toString() + ")"`.
    fn directory_to_string(&self) -> String {
        format!("FilterDirectory({})", self.inner.directory_to_string())
    }

    /// A `FilterDirectory`, over its `in`.
    fn as_filter_directory(&self) -> Option<&dyn Directory> {
        Some(self.inner.as_ref())
    }
}

impl std::fmt::Display for FilterDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.directory_to_string())
    }
}

impl std::fmt::Debug for FilterDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FilterDirectory")
            .field("inner", &self.inner.directory_type_name())
            .finish()
    }
}

/// Abstract base for rate-limiting I/O.
///
/// Equivalent to `org.apache.lucene.store.RateLimiter`. Implementations are
/// shared across multiple inputs/outputs (for example all inputs/outputs
/// involved in a merge) and callers invoke [`RateLimiter::pause`] whenever
/// they have read or written more than [`RateLimiter::get_min_pause_check_bytes`]
/// bytes.
pub trait RateLimiter: Send + Sync {
    /// Sets the rate limit in MB/s.
    ///
    /// Equivalent to `RateLimiter.setMBPerSec(double)`.
    ///
    /// # Errors
    ///
    /// Returns what the implementation rejects: Java's abstract method lets
    /// a subclass throw an unchecked exception, as `MergeRateLimiter` does
    /// with `IllegalArgumentException` for a negative rate
    /// (`MergeRateLimiter.java:58-62`).
    fn set_mb_per_sec(&self, mb_per_sec: f64) -> Result<()>;

    /// Returns the current rate limit in MB/s.
    fn get_mb_per_sec(&self) -> f64;

    /// Pauses, if necessary, to keep the instantaneous I/O rate at or below
    /// the target.
    ///
    /// Returns the pause time in nanoseconds.
    fn pause(&self, bytes: i64) -> Result<i64>;

    /// Returns how many bytes the caller should accumulate before invoking
    /// [`RateLimiter::pause`].
    fn get_min_pause_check_bytes(&self) -> i64;
}

/// Simple rate limiter that sleeps to cap throughput.
///
/// Equivalent to `org.apache.lucene.store.RateLimiter.SimpleRateLimiter`.
pub struct SimpleRateLimiter {
    mb_per_sec: std::sync::atomic::AtomicU64,
    min_pause_check_bytes: AtomicI64,
    last_ns: Mutex<i64>,
}

impl SimpleRateLimiter {
    /// Minimum pause check interval, in milliseconds.
    const MIN_PAUSE_CHECK_MSEC: i64 = 5;

    /// Creates a rate limiter with the given MB/s cap.
    pub fn new(mb_per_sec: f64) -> Self {
        let slf = Self {
            mb_per_sec: std::sync::atomic::AtomicU64::new(0),
            min_pause_check_bytes: AtomicI64::new(0),
            last_ns: Mutex::new(Self::now_ns()),
        };
        // `SimpleRateLimiter.setMBPerSec` accepts every rate, so this never
        // fails.
        let _ = slf.set_mb_per_sec(mb_per_sec);
        slf
    }

    /// `System.nanoTime()`: a monotonic clock read in nanoseconds from a
    /// fixed, arbitrary origin.
    fn now_ns() -> i64 {
        static ORIGIN: std::sync::LazyLock<std::time::Instant> =
            std::sync::LazyLock::new(std::time::Instant::now);
        ORIGIN.elapsed().as_nanos() as i64
    }

    /// `Thread.sleep`: waits `duration`, returning early with
    /// [`InterruptedException`](crate::util::InterruptedException) (status
    /// cleared) when the thread is interrupted.
    fn sleep(
        duration: std::time::Duration,
    ) -> std::result::Result<(), crate::util::InterruptedException> {
        let monitor = Mutex::new(());
        let condvar = Arc::new(std::sync::Condvar::new());
        let deadline = std::time::Instant::now() + duration;
        let mut guard = monitor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            let now = std::time::Instant::now();
            if now >= deadline {
                return Ok(());
            }
            let (reacquired, outcome) =
                crate::util::concurrent::wait_interruptibly(&condvar, guard, Some(deadline - now))
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = reacquired;
            outcome?;
        }
    }

    fn store_f64(atom: &std::sync::atomic::AtomicU64, value: f64) {
        atom.store(value.to_bits(), Ordering::Relaxed);
    }

    fn load_f64(atom: &std::sync::atomic::AtomicU64) -> f64 {
        f64::from_bits(atom.load(Ordering::Relaxed))
    }
}

impl RateLimiter for SimpleRateLimiter {
    /// Equivalent to `SimpleRateLimiter.setMBPerSec(double)`
    /// (`RateLimiter.java:74-77`): the rate is stored as given, and
    /// `minPauseCheckBytes = (long) ((MIN_PAUSE_CHECK_MSEC / 1000.0) *
    /// mbPerSec * 1024 * 1024)`. Rust's `f64 as i64` is Java's `(long)` cast:
    /// NaN becomes 0 and out-of-range values saturate.
    fn set_mb_per_sec(&self, mb_per_sec: f64) -> Result<()> {
        Self::store_f64(&self.mb_per_sec, mb_per_sec);
        let min_bytes = (Self::MIN_PAUSE_CHECK_MSEC as f64 / 1000.0) * mb_per_sec * 1024.0 * 1024.0;
        self.min_pause_check_bytes
            .store(min_bytes as i64, Ordering::Relaxed);
        Ok(())
    }

    fn get_mb_per_sec(&self) -> f64 {
        Self::load_f64(&self.mb_per_sec)
    }

    fn get_min_pause_check_bytes(&self) -> i64 {
        self.min_pause_check_bytes.load(Ordering::Relaxed)
    }

    /// Equivalent to `SimpleRateLimiter.pause(long)` (`RateLimiter.java:98-160`):
    /// sleeps until the instantaneous rate is back under the cap, in a loop
    /// because a sleep may end early, each sleep capped at
    /// `Integer.MAX_VALUE` milliseconds. An interrupt of the sleeping thread
    /// (see [`InterruptHandle`](crate::util::InterruptHandle)) is rethrown as
    /// `ThreadInterruptedException`.
    fn pause(&self, bytes: i64) -> Result<i64> {
        let start_ns = Self::now_ns();

        let seconds_to_pause = (bytes as f64 / 1024. / 1024.) / self.get_mb_per_sec();

        // Sync'd to read + write lastNS:
        let target_ns = {
            let mut last = self
                .last_ns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Time we should sleep until; this is purely instantaneous rate
            // (just adds seconds onto the last time we had paused to).
            let target = last.wrapping_add((1_000_000_000f64 * seconds_to_pause) as i64);
            if start_ns >= target {
                // OK, current time is already beyond the target sleep time,
                // no pausing to do. Set to startNS, not targetNS, to enforce
                // the instant rate, not the "averaged over all history" rate:
                *last = start_ns;
                return Ok(0);
            }
            *last = target;
            target
        };

        let mut cur_ns = start_ns;

        // While loop because Thread.sleep doesn't always sleep enough:
        loop {
            let pause_ns = target_ns.wrapping_sub(cur_ns);
            if pause_ns > 0 {
                let (sleep_ms, sleep_ns) = if pause_ns > 100_000i64 * i64::from(i32::MAX) {
                    // Not really practical (sleeping for 25 days) but we
                    // shouldn't overflow int:
                    (i64::from(i32::MAX), 0)
                } else {
                    (pause_ns / 1_000_000, pause_ns % 1_000_000)
                };
                // `Thread.sleep(sleepMS, sleepNS)`, whose
                // `InterruptedException` becomes `ThreadInterruptedException`.
                Self::sleep(
                    std::time::Duration::from_millis(sleep_ms as u64)
                        + std::time::Duration::from_nanos(sleep_ns as u64),
                )
                .map_err(LuceneError::thread_interrupted)?;
                cur_ns = Self::now_ns();
                continue;
            }
            break;
        }
        Ok(cur_ns.wrapping_sub(start_ns))
    }
}

impl std::fmt::Debug for SimpleRateLimiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimpleRateLimiter")
            .field("mb_per_sec", &self.get_mb_per_sec())
            .field("min_pause_check_bytes", &self.get_min_pause_check_bytes())
            .finish()
    }
}

/// A delegating [`Directory`] that records which files were written to and
/// deleted.
///
/// Equivalent to `org.apache.lucene.store.TrackingDirectoryWrapper`. This is
/// used by `IndexWriter` and merge scheduling to track the lifecycle of files
/// created during indexing.
pub struct TrackingDirectoryWrapper {
    inner: FilterDirectory,
    /// `createdFileNames`, a `java.util.HashSet` (`TrackingDirectoryWrapper.java:27`),
    /// kept in Java's iteration order because what callers build from it
    /// reaches `segments_N`.
    created_files: Arc<Mutex<JavaHashSet>>,
}

impl TrackingDirectoryWrapper {
    /// Creates a new tracking wrapper around `inner`.
    pub fn new(inner: Box<dyn Directory>) -> Self {
        Self {
            inner: FilterDirectory::new(inner),
            created_files: Arc::new(Mutex::new(JavaHashSet::new())),
        }
    }

    /// Returns the wrapped directory.
    pub fn get_delegate(&self) -> &dyn Directory {
        self.inner.get_delegate()
    }

    /// Returns a copy of the currently tracked created files.
    pub fn get_created_files(&self) -> HashSet<String> {
        let files = self
            .created_files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        files.to_std()
    }

    /// Returns a copy of the currently tracked created files, iteration order
    /// included.
    ///
    /// Equivalent to `TrackingDirectoryWrapper.getCreatedFiles()`, which
    /// returns `new HashSet<>(createdFileNames)` (`TrackingDirectoryWrapper.java:71-73`).
    pub fn get_created_files_ordered(&self) -> JavaHashSet {
        let files = self
            .created_files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        JavaHashSet::from_collection(files.clone())
    }

    /// Clears the set of tracked created files.
    pub fn clear_created_files(&self) {
        let mut files = self
            .created_files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        files.clear();
    }
}

impl Directory for TrackingDirectoryWrapper {
    /// This directory, for a caller that tests its class (Java's
    /// `getClass()` and `instanceof`).
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn list_all(&self) -> Result<Vec<String>> {
        self.inner.list_all()
    }

    fn delete_file(&self, name: &str) -> Result<()> {
        self.inner.delete_file(name)?;
        let mut files = self
            .created_files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        files.remove(name);
        Ok(())
    }

    fn file_length(&self, name: &str) -> Result<i64> {
        self.inner.file_length(name)
    }

    fn create_output(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        let out = self.inner.create_output(name, context)?;
        let mut files = self
            .created_files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        files.insert(name.to_string());
        Ok(out)
    }

    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        let out = self.inner.create_temp_output(prefix, suffix, context)?;
        let name = out.name().to_string();
        let mut files = self
            .created_files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        files.insert(name);
        Ok(out)
    }

    fn sync(&self, names: &[&str]) -> Result<()> {
        self.inner.sync(names)
    }

    fn sync_metadata(&self) -> Result<()> {
        self.inner.sync_metadata()
    }

    /// Equivalent to `TrackingDirectoryWrapper.copyFrom(Directory, String,
    /// String, IOContext)`: the delegate itself makes the copy, whatever way of
    /// its own it has, and `dest` is recorded once that succeeded.
    fn copy_from(
        &self,
        from: &dyn Directory,
        src: &str,
        dest: &str,
        context: &dyn IOContext,
    ) -> Result<()> {
        self.inner
            .get_delegate()
            .copy_from(from, src, dest, context)?;
        self.created_files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(dest.to_string());
        Ok(())
    }

    fn rename(&self, source: &str, dest: &str) -> Result<()> {
        self.inner.rename(source, dest)?;
        let mut files = self
            .created_files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // `createdFileNames.add(dest)` before `remove(source)`.
        files.insert(dest.to_string());
        files.remove(source);
        Ok(())
    }

    fn open_input(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
        self.inner.open_input(name, context)
    }

    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
        self.inner.obtain_lock(name)
    }

    fn close(&self) -> Result<()> {
        self.inner.close()
    }

    fn get_pending_deletions(&self) -> Result<HashSet<String>> {
        self.inner.get_pending_deletions()
    }

    fn ensure_open(&self) -> Result<()> {
        self.inner.ensure_open()
    }

    /// The `FilterDirectory.toString()` it inherits
    /// (`FilterDirectory.java:114-117`): its simple class name around the
    /// delegate's `toString()`.
    fn directory_to_string(&self) -> String {
        format!(
            "TrackingDirectoryWrapper({})",
            self.inner.get_delegate().directory_to_string()
        )
    }

    /// A `FilterDirectory` subclass (`TrackingDirectoryWrapper.java:25`), over
    /// its `in`.
    fn as_filter_directory(&self) -> Option<&dyn Directory> {
        Some(self.inner.get_delegate())
    }
}

impl std::fmt::Debug for TrackingDirectoryWrapper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let files = self.get_created_files();
        f.debug_struct("TrackingDirectoryWrapper")
            .field("inner", &self.inner)
            .field("created_files", &files)
            .finish()
    }
}

/// A [`Directory`] that switches files between two other directories based on
/// file extension.
///
/// Equivalent to `org.apache.lucene.store.FileSwitchDirectory`. Files whose
/// extension is in `primary_extensions` are stored in the primary directory; all
/// other files (including extensionless names) go to the secondary directory.
///
/// This is used by higher-level stacks to route hot and cold files to different
/// storage backends.
pub struct FileSwitchDirectory {
    primary_dir: Box<dyn Directory>,
    secondary_dir: Box<dyn Directory>,
    primary_extensions: HashSet<String>,
    /// Java's `doClose` field, cleared by a successful `close()`.
    do_close: AtomicBool,
}

impl FileSwitchDirectory {
    /// Creates a new file-switching directory.
    ///
    /// `do_close` controls whether the wrapped directories are closed when this
    /// directory is closed.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] if `primary_extensions` contains
    /// `"tmp"`, which is reserved for temporary files.
    pub fn new(
        primary_extensions: HashSet<String>,
        primary_dir: Box<dyn Directory>,
        secondary_dir: Box<dyn Directory>,
        do_close: bool,
    ) -> Result<Self> {
        if primary_extensions.contains("tmp") {
            return Err(LuceneError::illegal_argument(
                "tmp is a reserved extension".to_string(),
            ));
        }
        Ok(Self {
            primary_dir,
            secondary_dir,
            primary_extensions,
            do_close: AtomicBool::new(do_close),
        })
    }

    /// Returns the primary directory.
    pub fn primary_dir(&self) -> &dyn Directory {
        self.primary_dir.as_ref()
    }

    /// Returns the secondary directory.
    pub fn secondary_dir(&self) -> &dyn Directory {
        self.secondary_dir.as_ref()
    }

    /// Returns a file's extension, stripping a trailing temporary suffix if
    /// present.
    ///
    /// Equivalent to `FileSwitchDirectory.getExtension(String)`.
    pub fn get_extension(name: &str) -> String {
        let dot = name.rfind('.');
        let ext = dot.map(|i| &name[i + 1..]).unwrap_or("");
        if ext == "tmp" {
            // `EXT_PATTERN.matcher(name.substring(0, i + 1)).find()`, the
            // pattern being `\.([a-zA-Z]+)` (`FileSwitchDirectory.java:51,151`):
            // the first `.` followed by ASCII letters, and those letters.
            let head = &name.as_bytes()[..=dot.expect("ext is \"tmp\"")];
            for (i, &b) in head.iter().enumerate() {
                if b != b'.' {
                    continue;
                }
                let letters = head[i + 1..]
                    .iter()
                    .take_while(|c| c.is_ascii_alphabetic())
                    .count();
                if letters > 0 {
                    return name[i + 1..i + 1 + letters].to_string();
                }
            }
        }
        ext.to_string()
    }

    fn get_directory(&self, name: &str) -> &dyn Directory {
        let ext = Self::get_extension(name);
        if self.primary_extensions.contains(&ext) {
            self.primary_dir.as_ref()
        } else {
            self.secondary_dir.as_ref()
        }
    }

    fn is_not_found(err: &LuceneError) -> bool {
        matches!(&err.kind, LuceneErrorKind::Io(io_err) if io_err.kind() == io::ErrorKind::NotFound)
    }
}

impl Directory for FileSwitchDirectory {
    /// `instanceof` (see [`Directory::as_any`]).
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn list_all(&self) -> Result<Vec<String>> {
        let mut files = Vec::new();
        let mut primary_err: Option<LuceneError> = None;
        let mut secondary_err: Option<LuceneError> = None;

        match self.primary_dir.list_all() {
            Ok(list) => {
                for name in list {
                    if self
                        .primary_extensions
                        .contains(&Self::get_extension(&name))
                    {
                        files.push(name);
                    }
                }
            }
            Err(e) if Self::is_not_found(&e) => primary_err = Some(e),
            Err(e) => return Err(e),
        }

        match self.secondary_dir.list_all() {
            Ok(list) => {
                for name in list {
                    if !self
                        .primary_extensions
                        .contains(&Self::get_extension(&name))
                    {
                        files.push(name);
                    }
                }
            }
            Err(e) if Self::is_not_found(&e) => secondary_err = Some(e),
            Err(e) => return Err(e),
        }

        if files.is_empty() {
            if let Some(e) = primary_err {
                return Err(e);
            }
            if let Some(e) = secondary_err {
                return Err(e);
            }
        }

        files.sort();
        Ok(files)
    }

    fn delete_file(&self, name: &str) -> Result<()> {
        self.get_directory(name).delete_file(name)
    }

    fn file_length(&self, name: &str) -> Result<i64> {
        self.get_directory(name).file_length(name)
    }

    fn create_output(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        self.get_directory(name).create_output(name, context)
    }

    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        // Best-effort: use a representative temp file name to pick the right
        // directory. The real extension is recovered from the final name on
        // rename and subsequent operations.
        let tmp_name = Self::get_temp_file_name(prefix, suffix, 0);
        self.get_directory(&tmp_name)
            .create_temp_output(prefix, suffix, context)
    }

    fn sync(&self, names: &[&str]) -> Result<()> {
        let mut primary_names = Vec::new();
        let mut secondary_names = Vec::new();
        for name in names {
            if self.primary_extensions.contains(&Self::get_extension(name)) {
                primary_names.push(*name);
            } else {
                secondary_names.push(*name);
            }
        }
        self.primary_dir.sync(&primary_names)?;
        self.secondary_dir.sync(&secondary_names)?;
        Ok(())
    }

    fn sync_metadata(&self) -> Result<()> {
        self.primary_dir.sync_metadata()?;
        self.secondary_dir.sync_metadata()?;
        Ok(())
    }

    fn rename(&self, source: &str, dest: &str) -> Result<()> {
        let source_dir = self.get_directory(source);
        let dest_dir = self.get_directory(dest);
        if !std::ptr::eq(source_dir, dest_dir) {
            // `new AtomicMoveNotSupportedException(source, dest, "source and
            // dest are in different directories")` (`FileSwitchDirectory.java:222-225`).
            return Err(LuceneError::from(LuceneErrorKind::Io(
                nio::JavaIoException::file_system(
                    nio::ATOMIC_MOVE_NOT_SUPPORTED_EXCEPTION,
                    Some(source.to_string()),
                    Some(dest.to_string()),
                    Some("source and dest are in different directories".to_string()),
                )
                .into_io_error(),
            )));
        }
        source_dir.rename(source, dest)
    }

    fn open_input(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
        self.get_directory(name).open_input(name, context)
    }

    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
        self.get_directory(name).obtain_lock(name)
    }

    /// Equivalent to `FileSwitchDirectory.close()` (`FileSwitchDirectory.java:82-88`):
    /// `IOUtils.close(primaryDir, secondaryDir)` closes both, even when the
    /// first fails, and rethrows the first failure, which leaves `doClose` set.
    fn close(&self) -> Result<()> {
        if self.do_close.load(Ordering::SeqCst) {
            crate::util::IOUtils::close([
                crate::util::IOUtils::closeable(|| self.primary_dir.close()),
                crate::util::IOUtils::closeable(|| self.secondary_dir.close()),
            ])?;
            self.do_close.store(false, Ordering::SeqCst);
        }
        Ok(())
    }

    fn get_pending_deletions(&self) -> Result<HashSet<String>> {
        let mut pending = HashSet::new();
        pending.extend(self.primary_dir.get_pending_deletions()?);
        pending.extend(self.secondary_dir.get_pending_deletions()?);
        Ok(pending)
    }

    fn ensure_open(&self) -> Result<()> {
        self.primary_dir.ensure_open()?;
        self.secondary_dir.ensure_open()?;
        Ok(())
    }
}

impl std::fmt::Debug for FileSwitchDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileSwitchDirectory")
            .field("primary_extensions", &self.primary_extensions)
            .finish_non_exhaustive()
    }
}

/// A RAM-resident cache wrapper over another [`Directory`], used for
/// Near-Real-Time search.
///
/// Equivalent to `org.apache.lucene.store.NRTCachingDirectory`. Small newly
/// flushed or merged segments are kept in a [`ByteBuffersDirectory`] cache; larger
/// files and all files at `sync` time are written through to the delegate.
///
/// The total size of the cached files is kept in a counter, `cacheSize`, which
/// the cache directory raises when one of its outputs closes, and which
/// deleting, uncaching and [`ram_bytes_used`](crate::util::Accountable::ram_bytes_used)
/// read (`NRTCachingDirectory.java:67-84, 129, 243, 307-334`). The members
/// Java declares `synchronized` hold this directory's monitor, which the
/// cache directory's callback takes too, through `isCachedFile`; here the
/// monitor is a mutex the callback shares with the directory, together with
/// the counter.
pub struct NRTCachingDirectory {
    inner: FilterDirectory,
    /// `closed` (`NRTCachingDirectory.java:65`), which `close()` sets with
    /// `getAndSet` so that the cached files are moved to the delegate once.
    closed: AtomicBool,
    /// `cacheDirectory` (`NRTCachingDirectory.java:70-84`), a
    /// [`ByteBuffersDirectory`] whose output-to-input conversion updates the
    /// counter. Its callback reaches the directory weakly, so that the two do
    /// not keep each other alive.
    cache: Arc<ByteBuffersDirectory>,
    /// The monitor and the counter, shared with the cache's callback.
    shared: Arc<NrtCacheShared>,
    max_merge_size_bytes: i64,
    max_cached_bytes: i64,
    /// The override of the protected `doCacheWrite(String, IOContext)` an
    /// anonymous Java subclass declares; `None` keeps Lucene's.
    do_cache_write_override: Option<NrtDoCacheWrite>,
}

/// An override of `NRTCachingDirectory.doCacheWrite(String, IOContext)`
/// (`NRTCachingDirectory.java:230-244`), the `protected` member a Java
/// subclass overrides: called with the directory (whose
/// [`NRTCachingDirectory::super_do_cache_write`] is `super.doCacheWrite`),
/// the file name and the context.
pub type NrtDoCacheWrite =
    Arc<dyn Fn(&NRTCachingDirectory, &str, &dyn IOContext) -> bool + Send + Sync>;

/// The part of an [`NRTCachingDirectory`] its cache directory's output-close
/// callback reads and writes.
#[derive(Debug, Default)]
struct NrtCacheShared {
    /// The monitor of Java's `synchronized` members and blocks.
    monitor: Mutex<()>,
    /// `cacheSize` (`NRTCachingDirectory.java:67-68`): "Current total size of
    /// files in the cache is maintained separately for faster access."
    cache_size: AtomicI64,
}

impl NrtCacheShared {
    /// Enters the directory's monitor.
    fn enter(&self) -> std::sync::MutexGuard<'_, ()> {
        self.monitor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl NRTCachingDirectory {
    /// Creates a new NRT caching directory.
    ///
    /// `max_merge_size_mb` is the maximum estimated merge/flush size that will
    /// be cached; `max_cached_mb` is the total cache budget.
    ///
    /// Equivalent to `NRTCachingDirectory(Directory, double, double)`
    /// (`NRTCachingDirectory.java:96-100`), with the `cacheDirectory` field
    /// initializer (`NRTCachingDirectory.java:70-84`): a
    /// [`ByteBuffersDirectory`] over a [`SingleInstanceLockFactory`], whose
    /// output-to-input conversion returns no input for a file that is no
    /// longer cached — "the file has been deleted before this lambda is called
    /// when the IndexOutput is closed" — and otherwise adds the output's size
    /// to the counter and converts it as
    /// [`output_as_many_buffers`] does.
    pub fn new(inner: Box<dyn Directory>, max_merge_size_mb: f64, max_cached_mb: f64) -> Self {
        let shared = Arc::new(NrtCacheShared::default());
        let cache = Arc::new_cyclic(|cache: &std::sync::Weak<ByteBuffersDirectory>| {
            let cache = cache.clone();
            let shared = Arc::clone(&shared);
            let as_many_buffers = output_as_many_buffers();
            let output_to_input: OutputToInputFn =
                Arc::new(move |file_name: &str, content: &ByteBuffersDataOutput| {
                    // Defensive check to handle the case the file has been
                    // deleted before this lambda is called when the
                    // IndexOutput is closed. A cache directory that is gone
                    // holds no file either.
                    let Some(cache) = cache.upgrade() else {
                        return Ok(None);
                    };
                    if !Self::is_cached_file(&shared, &cache, file_name)? {
                        return Ok(None);
                    }
                    shared
                        .cache_size
                        .fetch_add(content.size() as i64, Ordering::SeqCst);
                    as_many_buffers(file_name, content)
                });
            ByteBuffersDirectory::with_config(
                Box::new(SingleInstanceLockFactory::new()),
                Arc::new(ByteBuffersDataOutput::new),
                output_to_input,
            )
        });
        Self {
            inner: FilterDirectory::new(inner),
            closed: AtomicBool::new(false),
            cache,
            shared,
            max_merge_size_bytes: (max_merge_size_mb * 1024.0 * 1024.0) as i64,
            max_cached_bytes: (max_cached_mb * 1024.0 * 1024.0) as i64,
            do_cache_write_override: None,
        }
    }

    /// Creates a new NRT caching directory whose `doCacheWrite` is
    /// `do_cache_write`: the anonymous subclass `new
    /// NRTCachingDirectory(dir, maxMergeSizeMB, maxCachedMB) { protected
    /// boolean doCacheWrite(String name, IOContext context) { ... } }`.
    pub fn with_do_cache_write(
        inner: Box<dyn Directory>,
        max_merge_size_mb: f64,
        max_cached_mb: f64,
        do_cache_write: NrtDoCacheWrite,
    ) -> Self {
        let mut dir = Self::new(inner, max_merge_size_mb, max_cached_mb);
        dir.do_cache_write_override = Some(do_cache_write);
        dir
    }

    /// Returns the wrapped directory.
    pub fn get_delegate(&self) -> &dyn Directory {
        self.inner.get_delegate()
    }

    /// Returns the names of files currently held in the cache.
    ///
    /// Equivalent to `NRTCachingDirectory.listCachedFiles()`.
    ///
    /// # Errors
    ///
    /// Propagates whatever listing the cache directory raises, which Java
    /// wraps in an `UncheckedIOException`.
    pub fn list_cached_files(&self) -> Result<Vec<String>> {
        self.cache.list_all()
    }

    /// Returns whether `file_name` is currently held in the cache.
    ///
    /// Equivalent to the private synchronized
    /// `NRTCachingDirectory.isCachedFile(String)`
    /// (`NRTCachingDirectory.java:307-309`): `cacheDirectory.fileExists`,
    /// under the directory's monitor. Its caller is the cache directory's
    /// output-close callback (`NRTCachingDirectory.java:79`).
    ///
    /// **Divergence from Lucene 10.6.1.** Java's callback is a lambda over
    /// `this`, the directory under construction. Rust cannot hand a callback
    /// the value it is being built into, so the method takes the two parts of
    /// `this` it reads — the shared monitor and the cache directory — instead
    /// of `&self`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::AlreadyClosed`] once the cache directory is
    /// closed, as `fileExists` throws `AlreadyClosedException`.
    fn is_cached_file(
        shared: &NrtCacheShared,
        cache: &ByteBuffersDirectory,
        file_name: &str,
    ) -> Result<bool> {
        let _monitor = shared.enter();
        cache.file_exists(file_name)
    }

    /// Returns whether a newly created output should be written to the cache
    /// first.
    ///
    /// Equivalent to `NRTCachingDirectory.doCacheWrite(String, IOContext)`
    /// (`NRTCachingDirectory.java:230-244`): only a merge or a flush is
    /// cached, when its estimated size is at most `maxMergeSizeBytes` and the
    /// cache, with it, stays within `maxCachedBytes`. Java's `long` addition
    /// wraps, as here.
    pub fn super_do_cache_write(&self, _name: &str, context: &dyn IOContext) -> bool {
        let bytes = if let Some(merge_info) = context.merge_info() {
            merge_info.estimated_merge_bytes
        } else if let Some(flush_info) = context.flush_info() {
            flush_info.estimated_segment_size
        } else {
            return false;
        };
        bytes <= self.max_merge_size_bytes
            && bytes.wrapping_add(self.shared.cache_size.load(Ordering::SeqCst))
                <= self.max_cached_bytes
    }

    /// The virtual `doCacheWrite(String, IOContext)`: the subclass override
    /// [`with_do_cache_write`](Self::with_do_cache_write) installed, else
    /// [`super_do_cache_write`](Self::super_do_cache_write).
    fn do_cache_write(&self, name: &str, context: &dyn IOContext) -> bool {
        match &self.do_cache_write_override {
            Some(f) => f(self, name, context),
            None => self.super_do_cache_write(name, context),
        }
    }

    /// Moves `file_name` from the cache to the delegate.
    ///
    /// Equivalent to the private `NRTCachingDirectory.unCache(String)`
    /// (`NRTCachingDirectory.java:311-329`), which runs under the directory's
    /// monitor: "other sync methods have if (cache.fileNameExists(name)) {
    /// ... } else { ... }".
    fn un_cache(&self, file_name: &str) -> Result<()> {
        Self::un_cache_with(
            &self.shared,
            &self.cache,
            self.inner.get_delegate(),
            file_name,
        )
    }

    /// [`un_cache`](Self::un_cache) over the parts of the directory it
    /// touches, so that [`close`](Directory::close) can run it while another
    /// of its closeables holds the delegate.
    fn un_cache_with(
        shared: &NrtCacheShared,
        cache: &ByteBuffersDirectory,
        delegate: &dyn Directory,
        file_name: &str,
    ) -> Result<()> {
        let _monitor = shared.enter();
        if !cache.file_exists(file_name)? {
            // Another thread beat us...
            return Ok(());
        }
        debug_assert!(
            !Self::slow_file_exists(delegate, file_name)?,
            "fileName={file_name} exists both in cache and in delegate"
        );
        delegate.copy_from(cache, file_name, file_name, &*DEFAULT_IO_CONTEXT)?;
        let length = cache.file_length(file_name)?;
        shared.cache_size.fetch_sub(length, Ordering::SeqCst);
        cache.delete_file(file_name)?;
        Ok(())
    }

    /// Returns `true` if the file exists (can be opened), `false` if it
    /// cannot be opened, and — unlike Java's `File.exists` — fails if there
    /// is some unexpected error.
    ///
    /// Equivalent to the package-private static
    /// `NRTCachingDirectory.slowFileExists(Directory, String)`
    /// (`NRTCachingDirectory.java:294-305`): `dir.fileLength(fileName)`, where
    /// only `NoSuchFileException` and `FileNotFoundException` — this port's
    /// [`LuceneErrorKind::Io`] of kind [`io::ErrorKind::NotFound`] — mean `false`.
    ///
    /// # Errors
    ///
    /// Propagates every other error `file_length` raises.
    fn slow_file_exists(dir: &dyn Directory, name: &str) -> Result<bool> {
        match dir.file_length(name) {
            Ok(_) => Ok(true),
            Err(ref __lerr)
                if let LuceneErrorKind::Io(error) = &__lerr.kind
                    && (error.kind() == io::ErrorKind::NotFound) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }
}

impl crate::util::Accountable for NRTCachingDirectory {
    /// Equivalent to `NRTCachingDirectory.ramBytesUsed()`
    /// (`NRTCachingDirectory.java:332-334`): the `cacheSize` counter.
    fn ram_bytes_used(&self) -> i64 {
        self.shared.cache_size.load(Ordering::SeqCst)
    }
}

impl Directory for NRTCachingDirectory {
    /// `instanceof` (see [`Directory::as_any`]).
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn list_all(&self) -> Result<Vec<String>> {
        let _monitor = self.shared.enter();
        let mut files: BTreeSet<String> = BTreeSet::new();
        for name in self.cache.list_all()? {
            files.insert(name);
        }
        for name in self.inner.list_all()? {
            files.insert(name);
        }
        Ok(files.into_iter().collect())
    }

    /// Equivalent to `NRTCachingDirectory.deleteFile(String)`
    /// (`NRTCachingDirectory.java:122-134`): a cached file's length leaves
    /// the counter with it.
    fn delete_file(&self, name: &str) -> Result<()> {
        let _monitor = self.shared.enter();
        if self.cache.file_exists(name)? {
            let size = self.cache.file_length(name)?;
            self.cache.delete_file(name)?;
            let new_size = self.shared.cache_size.fetch_sub(size, Ordering::SeqCst) - size;
            debug_assert!(new_size >= 0);
            Ok(())
        } else {
            self.inner.delete_file(name)
        }
    }

    fn file_length(&self, name: &str) -> Result<i64> {
        let _monitor = self.shared.enter();
        if self.cache.file_exists(name)? {
            self.cache.file_length(name)
        } else {
            self.inner.file_length(name)
        }
    }

    fn create_output(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        if self.do_cache_write(name, context) {
            self.cache.create_output(name, context)
        } else {
            self.inner.create_output(name, context)
        }
    }

    /// Equivalent to `NRTCachingDirectory.createTempOutput(String, String,
    /// IOContext)` (`NRTCachingDirectory.java:246-292`).
    ///
    /// A temporary output is created in the directory the context selects,
    /// `first`, until its name does not exist in the other one, `second`;
    /// every colliding output is closed, and its name is deleted from `first`
    /// once the search ends (`toDelete`). On success the deletion is
    /// `IOUtils.deleteFiles`, which tries every name and throws the first
    /// failure; on failure the last output is closed and the names are deleted
    /// ignoring errors, and the failure is rethrown.
    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        let (first, second) = if self.do_cache_write(prefix, context) {
            (&*self.cache as &dyn Directory, self.inner.get_delegate())
        } else {
            (self.inner.get_delegate(), &*self.cache as &dyn Directory)
        };

        // `toDelete`, a `java.util.HashSet`, whose iteration order decides
        // which of several failed deletions is rethrown.
        let mut to_delete = JavaHashSet::new();
        let mut out: Option<Box<dyn IndexOutput>> = None;
        let outcome = crate::util::IOUtils::try_block(|| loop {
            let created = out.insert(first.create_temp_output(prefix, suffix, context)?);
            let name = created.name().to_string();
            to_delete.insert(name.clone());
            if Self::slow_file_exists(second, &name)? {
                created.close()?;
            } else {
                to_delete.remove(&name);
                return Ok(());
            }
        });

        match outcome {
            Ok(()) => {
                // `IOUtils.deleteFiles(first, toDelete)`.
                to_delete
                    .iter()
                    .map(|name| first.delete_file(name))
                    .collect::<Vec<_>>()
                    .into_iter()
                    .find(Result::is_err)
                    .unwrap_or(Ok(()))?;
                Ok(out.expect("INVARIANT: the search ends with the output it created last"))
            }
            Err(error) => {
                // `IOUtils.closeWhileHandlingException(out);
                // IOUtils.deleteFilesIgnoringExceptions(first, toDelete);`
                crate::util::IOUtils::close_while_handling_exception([
                    out.map(|mut out| move || out.close())
                ])?;
                crate::util::IOUtils::delete_files_ignoring_exceptions_in(first, to_delete.iter());
                Err(error.rethrow())
            }
        }
    }

    fn sync(&self, names: &[&str]) -> Result<()> {
        for name in names {
            self.un_cache(name)?;
        }
        self.inner.sync(names)
    }

    fn sync_metadata(&self) -> Result<()> {
        self.inner.sync_metadata()
    }

    /// Equivalent to `NRTCachingDirectory.rename(String, String)`
    /// (`NRTCachingDirectory.java:180-186`).
    fn rename(&self, source: &str, dest: &str) -> Result<()> {
        self.un_cache(source)?;
        if self.cache.file_exists(dest)? {
            return Err(LuceneError::illegal_argument(format!(
                "target file {dest} already exists"
            )));
        }
        self.inner.rename(source, dest)
    }

    fn open_input(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
        let _monitor = self.shared.enter();
        if self.cache.file_exists(name)? {
            self.cache.open_input(name, context)
        } else {
            self.inner.open_input(name, context)
        }
    }

    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
        self.inner.obtain_lock(name)
    }

    /// Equivalent to `NRTCachingDirectory.close()`
    /// (`NRTCachingDirectory.java:208-224`): `IOUtils.close(lambda,
    /// cacheDirectory, in)`. The lambda moves every cached file to the
    /// delegate, the first time only (`closed.getAndSet(true)`); the cache
    /// directory and the delegate are then closed whatever it raised, and the
    /// first failure is rethrown. Closing again is therefore allowed: it
    /// closes the two directories again.
    fn close(&self) -> Result<()> {
        let closed = &self.closed;
        let cache = &self.cache;
        let shared = &self.shared;
        let inner = &self.inner;
        crate::util::IOUtils::close([
            crate::util::IOUtils::closeable(|| {
                if !closed.swap(true, Ordering::SeqCst) {
                    for file_name in cache.list_all()? {
                        Self::un_cache_with(shared, cache, inner.get_delegate(), &file_name)?;
                    }
                }
                Ok(())
            }),
            crate::util::IOUtils::closeable(|| cache.close()),
            crate::util::IOUtils::closeable(|| inner.close()),
        ])
    }

    /// The `FilterDirectory.getPendingDeletions()` it inherits
    /// (`FilterDirectory.java:131-134`): the delegate's.
    fn get_pending_deletions(&self) -> Result<HashSet<String>> {
        self.inner.get_pending_deletions()
    }

    fn ensure_open(&self) -> Result<()> {
        self.inner.ensure_open()
    }

    /// `NRTCachingDirectory.toString()` (`NRTCachingDirectory.java:103-111`).
    ///
    /// The two megabyte figures are Java `double` divisions rendered by
    /// `Double.toString`, so `48` prints as `48.0` rather than `48`.
    fn directory_to_string(&self) -> String {
        use crate::util::java_fmt::double_to_string;
        format!(
            "NRTCachingDirectory({}; maxCacheMB={} maxMergeSizeMB={})",
            self.get_delegate().directory_to_string(),
            double_to_string(self.max_cached_bytes as f64 / 1024.0 / 1024.0),
            double_to_string(self.max_merge_size_bytes as f64 / 1024.0 / 1024.0),
        )
    }

    /// A `FilterDirectory` subclass (`NRTCachingDirectory.java:64`), over its
    /// `in`.
    fn as_filter_directory(&self) -> Option<&dyn Directory> {
        Some(self.inner.get_delegate())
    }
}

impl std::fmt::Debug for NRTCachingDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NRTCachingDirectory")
            .field("max_merge_size_bytes", &self.max_merge_size_bytes)
            .field("max_cached_bytes", &self.max_cached_bytes)
            .field("cache_size", &self.shared.cache_size.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

// -----------------------------------------------------------------------------
// ByteBuffersDataInput / ByteBuffersDataOutput
// -----------------------------------------------------------------------------

/// Default minimum block size bits for [`ByteBuffersDataOutput`].
///
/// Equivalent to `ByteBuffersDataOutput.DEFAULT_MIN_BITS_PER_BLOCK`
/// (`public static final int`, `ByteBuffersDataOutput.java:82`).
pub const DEFAULT_MIN_BITS_PER_BLOCK: usize = 10; // 1024 bytes

/// Default maximum block size bits for [`ByteBuffersDataOutput`].
///
/// Equivalent to `ByteBuffersDataOutput.DEFAULT_MAX_BITS_PER_BLOCK`
/// (`public static final int`, `ByteBuffersDataOutput.java:85`).
pub const DEFAULT_MAX_BITS_PER_BLOCK: usize = 26; // 64 MiB
/// Smallest allowed `min_bits_per_block`. Equivalent to
/// `ByteBuffersDataOutput.LIMIT_MIN_BITS_PER_BLOCK`.
pub const LIMIT_MIN_BITS_PER_BLOCK: usize = 1;

/// Largest allowed `max_bits_per_block`.
///
/// Equivalent to `ByteBuffersDataOutput.LIMIT_MAX_BITS_PER_BLOCK`
/// (`public static final int`, `ByteBuffersDataOutput.java:91`).
pub const LIMIT_MAX_BITS_PER_BLOCK: usize = 31;

/// Number of blocks at the current size before expanding.
///
/// Equivalent to `ByteBuffersDataOutput.MAX_BLOCKS_BEFORE_BLOCK_EXPANSION`
/// (`public static final int`, `ByteBuffersDataOutput.java:97`).
pub const MAX_BLOCKS_BEFORE_BLOCK_EXPANSION: usize = 100;

/// A heap `java.nio.ByteBuffer` view of a byte block: the block's content is
/// shared by every view of it, and each view has its own position and limit.
///
/// Equivalent to the heap `ByteBuffer`s a [`ByteBuffersDataInput`] reads:
/// `ByteBuffer.wrap(byte[])` ([`wrap`](Self::wrap)), and the views
/// `duplicate()` and `asReadOnlyBuffer()` ([`duplicate`](Self::duplicate)),
/// which share the wrapped array and copy its position and limit. Several
/// views of one block hold it once: `TestByteBuffersDataInput.testSlicingLargeBuffers`
/// (`TestByteBuffersDataInput.java:255-265`) builds a 4 GB input from views of
/// one 4 MB page, and [`ByteBuffersDataOutput::to_data_input`] hands out views
/// of the output's own blocks (`ByteBuffersDataOutput.java:236-247`).
///
/// Only what `ByteBuffersDataInput` and its callers use is ported: absolute
/// reads index the content from its start up to the limit, as Java's
/// `get(int)` does. A view is read-only, which is the only kind
/// `ByteBuffersDataInput` keeps (`ByteBuffersDataInput.java:58-60`).
///
/// `capacity()` is Java's: the length of a wrapped array, and the allocated
/// size of a block of a [`ByteBuffersDataOutput`], whose bytes past the
/// written ones no view exposes: the limit ends at the content's length.
#[derive(Clone)]
pub struct ByteBuffer {
    content: Arc<Vec<u8>>,
    position: usize,
    limit: usize,
    capacity: usize,
}

impl ByteBuffer {
    /// Wraps `array`: position 0, limit its length.
    ///
    /// Equivalent to `ByteBuffer.wrap(byte[])`. The vector moves into the
    /// shared block; no byte is copied.
    pub fn wrap(array: Vec<u8>) -> Self {
        let limit = array.len();
        Self {
            content: Arc::new(array),
            position: 0,
            limit,
            capacity: limit,
        }
    }

    /// Wraps a block of a [`ByteBuffersDataOutput`]: the limit is the written
    /// length and the capacity the allocated size, as `flip()` leaves the
    /// block's `ByteBuffer`.
    pub(crate) fn wrap_block(block: Vec<u8>) -> Self {
        Self::of_block(Arc::new(block))
    }

    /// Wraps a block another owner already shares, as a view of its whole
    /// content.
    fn of_block(content: Arc<Vec<u8>>) -> Self {
        let limit = content.len();
        let capacity = content.capacity();
        Self {
            content,
            position: 0,
            limit,
            capacity,
        }
    }

    /// A new view of the same content, with this view's position and limit.
    ///
    /// Equivalent to `ByteBuffer.duplicate()` (and, for a view that is
    /// already read-only, `asReadOnlyBuffer()`): the content is shared, not
    /// copied.
    pub fn duplicate(&self) -> Self {
        self.clone()
    }

    /// Equivalent to `ByteBuffer.position()`.
    pub fn position(&self) -> usize {
        self.position
    }

    /// Sets the position.
    ///
    /// Equivalent to `ByteBuffer.position(int)`.
    ///
    /// # Errors
    ///
    /// `IllegalArgumentException("newPosition > limit: (<p> > <limit>)")`
    /// when `new_position` exceeds the limit, as `Buffer.createPositionException`
    /// words it.
    pub fn set_position(&mut self, new_position: usize) -> Result<()> {
        if new_position > self.limit {
            return Err(LuceneError::illegal_argument(format!(
                "newPosition > limit: ({new_position} > {})",
                self.limit
            )));
        }
        self.position = new_position;
        Ok(())
    }

    /// Equivalent to `ByteBuffer.limit()`.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Sets the limit; a position past it moves back to it.
    ///
    /// Equivalent to `ByteBuffer.limit(int)`.
    ///
    /// # Errors
    ///
    /// `IllegalArgumentException("newLimit > capacity: (<l> > <length>)")`
    /// when `new_limit` exceeds the content, as `Buffer.createLimitException`
    /// words it.
    pub fn set_limit(&mut self, new_limit: usize) -> Result<()> {
        if new_limit > self.content.len() {
            return Err(LuceneError::illegal_argument(format!(
                "newLimit > capacity: ({new_limit} > {})",
                self.content.len()
            )));
        }
        self.limit = new_limit;
        if self.position > new_limit {
            self.position = new_limit;
        }
        Ok(())
    }

    /// Equivalent to `ByteBuffer.remaining()`: `limit - position`.
    pub fn remaining(&self) -> usize {
        self.limit - self.position
    }

    /// Equivalent to `ByteBuffer.capacity()` (see the type's documentation).
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// The bytes up to the limit, indexed as Java's absolute `get(int)`:
    /// from the start of the block.
    pub fn as_slice(&self) -> &[u8] {
        &self.content[..self.limit]
    }

    /// The whole content of the block, past the limit too.
    #[inline]
    fn content(&self) -> &[u8] {
        &self.content
    }
}

impl PartialEq for ByteBuffer {
    /// Equivalent to `ByteBuffer.equals(Object)`: the same remaining bytes.
    fn eq(&self, other: &Self) -> bool {
        self.as_slice()[self.position..] == other.as_slice()[other.position..]
    }
}

impl Eq for ByteBuffer {}

impl std::hash::Hash for ByteBuffer {
    /// The remaining bytes, consistent with [`PartialEq`].
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_slice()[self.position..].hash(state);
    }
}

impl From<Vec<u8>> for ByteBuffer {
    /// [`ByteBuffer::wrap`].
    fn from(array: Vec<u8>) -> Self {
        Self::wrap(array)
    }
}

impl std::fmt::Debug for ByteBuffer {
    /// The bytes up to the limit, and the position when it is not zero.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.position == 0 {
            self.as_slice().fmt(f)
        } else {
            f.debug_struct("ByteBuffer")
                .field("position", &self.position)
                .field("bytes", &self.as_slice())
                .finish()
        }
    }
}

/// The block of a [`ByteBuffersDataOutput`] as a `Vec`, for a caller that
/// needs to own it: the block itself when no input shares it any more, or a
/// copy of the same content and capacity when one does.
///
/// Java hands its very block over (to `blockReuse`, or out of
/// `toWriteableBufferList()`) and an input still viewing it then reads
/// whatever is written there next; Rust cannot let one owner overwrite bytes
/// another reads, so a shared block is copied, which leaves the input with
/// the content its view was taken over.
fn unshare_block(block: Arc<Vec<u8>>) -> Vec<u8> {
    Arc::try_unwrap(block).unwrap_or_else(|shared| {
        let mut copy = Vec::with_capacity(shared.capacity());
        copy.extend_from_slice(&shared);
        copy
    })
}

/// A [`DataInput`] reading from a list of in-memory byte buffers.
///
/// Equivalent to `org.apache.lucene.store.ByteBuffersDataInput`. All buffers
/// except the last must share an identical power-of-two length; the last may be
/// shorter.
///
/// The blocks are held as `B`, by default an `Arc<[ByteBuffer]>` that every
/// input over them shares, as Java's inputs share their `ByteBuffer`s: the
/// constructor keeps the caller's views (`ByteBuffersDataInput.java:55-61`),
/// which may all view one block, and [`slice`](Self::slice) — and with it
/// every `ByteBuffersIndexInput` slice and clone — hands the new input views
/// over the same blocks (`ByteBuffersDataInput.java:406-418, 487-523`),
/// copying no bytes.
///
/// A Java view is a position and a limit over a shared block. This input is
/// the run of `block_count` views that starts at block `first_block` of
/// `blocks`: the first view starts at `offset` (its `position()`), the last
/// one stops at `last_limit` (its `limit()`), and the views between are whole
/// blocks. When a slice ends on a block boundary, Java appends the empty
/// `ByteBuffer.allocate(0)` as its last view; `empty_tail` stands for that
/// buffer, which belongs to no block of `blocks`.
#[derive(Clone, Debug)]
pub struct ByteBuffersDataInput<B = Arc<[ByteBuffer]>> {
    blocks: B,
    /// Index in `blocks` of this input's first view (Java's `blocks[0]`).
    first_block: usize,
    /// Java's `blocks.length`: the number of views, `empty_tail` included.
    block_count: usize,
    /// `limit()` of the last view (`0` for the `empty_tail`).
    last_limit: usize,
    /// Whether the last view is Java's `ByteBuffer.allocate(0)`
    /// (`ByteBuffersDataInput.java:515-517`) rather than a view of a block.
    empty_tail: bool,
    block_bits: usize,
    block_mask: usize,
    length: usize,
    /// Java's `offset`: `blocks[0].position()`, where the stream starts
    /// inside the first block. `pos` here is relative to it (Java's
    /// `pos - offset`); the block arithmetic adds it back.
    offset: usize,
    /// The position from the stream start. Java's `long` can be negative
    /// (`seek` checks only the end); a negative one is held as its two's
    /// complement, which every bound against `length` sends to the cold path.
    pos: usize,
}

/// Accounts for the blocks this input reads from.
///
/// Equivalent to `ByteBuffersDataInput implements Accountable`, whose
/// `ramBytesUsed()` is
/// `NUM_BYTES_OBJECT_REF * blocks.length + Sum(block.capacity())`
/// (`ByteBuffersDataInput.java:86-91`). Java charges the *capacity* of each
/// buffer, not the bytes readable through it, and adds one object reference per
/// block, so the same two terms are summed here.
///
/// Java calls this "a rough estimation for allocated blocks" and deliberately
/// leaves out the shallow size of the object itself, so nothing is added for it
/// here either.
///
/// A view's `capacity()` is that of the buffer it views (`asReadOnlyBuffer()`
/// keeps it), so a slice is charged its whole blocks, and the empty tail of a
/// slice ending on a block boundary, `ByteBuffer.allocate(0)`, nothing.
impl<B: std::ops::Deref<Target = [ByteBuffer]>> crate::util::Accountable
    for ByteBuffersDataInput<B>
{
    fn ram_bytes_used(&self) -> i64 {
        let real = self.block_count - usize::from(self.empty_tail);
        self.block_count as i64 * crate::util::RamUsageEstimator::NUM_BYTES_OBJECT_REF
            + self.blocks[self.first_block..self.first_block + real]
                .iter()
                .map(ByteBuffer::capacity)
                .sum::<usize>() as i64
    }
}

impl ByteBuffersDataInput {
    /// Creates an input over a set of contiguous byte buffers: [`ByteBuffer`]
    /// views, or `Vec<u8>` blocks, which are wrapped without a copy.
    ///
    /// Equivalent to `ByteBuffersDataInput(List<ByteBuffer>)`
    /// (`ByteBuffersDataInput.java:55-83`): the input keeps the views, which
    /// may share their blocks, and starts at the first view's `position()`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] if the buffer layout assumptions
    /// are violated.
    pub fn new<T: Into<ByteBuffer>>(buffers: Vec<T>) -> Result<Self> {
        let buffers: Arc<[ByteBuffer]> = buffers.into_iter().map(Into::into).collect();
        let first_position = buffers.first().map_or(0, ByteBuffer::position);
        Self::over_blocks(buffers, first_position)
    }

    /// Creates an input over a set of contiguous byte buffers whose first
    /// buffer is positioned at `first_position`: the stream starts there, and
    /// the bytes of the first buffer before it are not part of it.
    ///
    /// Equivalent to `buffers.get(0).position(firstPosition)` followed by
    /// `ByteBuffersDataInput(List<ByteBuffer>)` (`ByteBuffersDataInput.java:55-83`).
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] if the buffer layout
    /// assumptions are violated or `first_position` exceeds the first buffer's
    /// limit (`Buffer.position(int)`'s `newPosition > limit`).
    pub fn with_first_position<T: Into<ByteBuffer>>(
        buffers: Vec<T>,
        first_position: usize,
    ) -> Result<Self> {
        let mut buffers: Vec<ByteBuffer> = buffers.into_iter().map(Into::into).collect();
        if let Some(first) = buffers.first_mut() {
            first.set_position(first_position)?;
        }
        Self::new(buffers)
    }
}

impl<B: std::ops::Deref<Target = [ByteBuffer]>> ByteBuffersDataInput<B> {
    /// Creates an input over `buffers`, held as they are given, whose first
    /// buffer is positioned at `first_position`.
    ///
    /// [`with_first_position`](ByteBuffersDataInput::with_first_position) for
    /// any block storage: given a shared `B`, the input reads the shared
    /// blocks in place, as Java's constructor keeps the caller's views
    /// (`ByteBuffersDataInput.java:55-83`).
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] if the buffer layout
    /// assumptions are violated or `first_position` exceeds the first buffer.
    pub(crate) fn over_blocks(buffers: B, first_position: usize) -> Result<Self> {
        ensure_assumptions(&buffers)?;
        if first_position > buffers[0].limit() {
            // `Buffer.position(int)`: `newPosition > limit`.
            return Err(LuceneError::illegal_argument(format!(
                "newPosition > limit: ({first_position} > {})",
                buffers[0].limit()
            )));
        }
        // `length += block.remaining()` over every view
        // (`ByteBuffersDataInput.java:75-79`); the first view's remaining()
        // is counted from `first_position`.
        let length = buffers[1..]
            .iter()
            .map(ByteBuffer::remaining)
            .sum::<usize>()
            + (buffers[0].limit() - first_position);
        let block_count = buffers.len();
        let last_limit = buffers[block_count - 1].limit();
        let (block_bits, block_mask) = if buffers.len() == 1 {
            // Sentinel values for the single-block case; indexing is handled
            // explicitly in `block_index` / `block_offset`.
            (0, 0)
        } else {
            let block_bytes = determine_block_page(&buffers);
            let block_bits = block_bytes.trailing_zeros() as usize;
            let block_mask = block_bytes - 1;
            (block_bits, block_mask)
        };
        Ok(Self {
            blocks: buffers,
            first_block: 0,
            block_count,
            last_limit,
            empty_tail: false,
            block_bits,
            block_mask,
            length,
            offset: first_position,
            pos: 0,
        })
    }

    /// The bytes of view `index` up to its `limit()`, indexed as Java indexes
    /// the view's absolute `get(int)`: from the start of the block it views.
    #[inline]
    fn block(&self, index: usize) -> &[u8] {
        if index + 1 < self.block_count {
            self.blocks[self.first_block + index].as_slice()
        } else if self.empty_tail {
            &[]
        } else {
            &self.blocks[self.first_block + index].content()[..self.last_limit]
        }
    }

    /// The whole block view `index` reads, for a read whose bytes are all in
    /// the stream (`pos + width <= length`): such a read never reaches a
    /// view's `limit()`, so the bound [`block`](Self::block) applies is not
    /// needed, and the view is never the `empty_tail`, which holds no byte.
    // PERF: the single-value reads (`readByte`, `readInt`, …) index the block
    // directly, as before the blocks were shared, instead of through the
    // limit-bounded view.
    #[inline]
    fn stream_block(&self, index: usize) -> &[u8] {
        self.blocks[self.first_block + index].content()
    }

    /// Returns the current read position.
    ///
    /// Equivalent to `ByteBuffersDataInput.position()`; a position before the
    /// start of the stream, which a slice's input can be sought to, is the
    /// two's complement of Java's negative `long`.
    pub fn position(&self) -> usize {
        self.pos
    }

    /// Returns the total number of bytes available.
    pub fn length(&self) -> usize {
        self.length
    }

    /// Repositions the input.
    ///
    /// Equivalent to `ByteBuffersDataInput.seek(long)`
    /// (`ByteBuffersDataInput.java:389-395`): a position past the end throws
    /// `new EOFException()` and leaves the input at Java's `pos = length()`,
    /// which counts from the start of the first block: the end of the stream
    /// when the stream starts there, and `length() - offset` otherwise.
    ///
    /// # Errors
    ///
    /// Returns Java's `EOFException` (no message) if `position` exceeds the
    /// stream length.
    pub fn seek(&mut self, position: usize) -> Result<()> {
        if position > self.length {
            self.pos = self.length.wrapping_sub(self.offset);
            return Err(eof_exception());
        }
        self.pos = position;
        Ok(())
    }

    /// [`seek`](Self::seek) of any `long`: a negative position is stored
    /// unchecked, and the next read answers for it (see
    /// [`before_stream`](Self::before_stream)).
    pub(crate) fn seek_long(&mut self, position: i64) -> Result<()> {
        if position < 0 {
            self.pos = position as usize;
            return Ok(());
        }
        self.seek(position as usize)
    }

    /// Whether `pos`, which a bound against `length` rejected, is a position
    /// before the stream start whose byte the first block holds: Java reads
    /// `blocks[0].get(offset + pos)` there, the bytes before the slice.
    /// `false` is a position at or past the end.
    ///
    /// # Errors
    ///
    /// The JVM failure of `blocks[blockIndex(offset + pos)]` when `offset +
    /// pos` is negative.
    #[cold]
    fn before_stream(&self, pos: usize) -> Result<bool> {
        let pos = pos as i64;
        if pos >= 0 {
            return Ok(false);
        }
        let abs_pos = (self.offset as i64).wrapping_add(pos);
        if abs_pos < 0 {
            return Err(self.java_absolute_read_failure(abs_pos));
        }
        Ok(true)
    }

    /// [`before_stream`](Self::before_stream) of the position, for
    /// `readFloats` and `readLongs`, whose first array access at a negative
    /// `offset + pos` is `floatBuffers[blockIndex * width + alignment]`
    /// (`ByteBuffersDataInput.java:359-383`).
    #[cold]
    fn before_stream_view(&self, width: i64) -> Result<bool> {
        let abs_pos = (self.offset as i64).wrapping_add(self.pos as i64);
        if (self.pos as i64) < 0 && abs_pos < 0 {
            let bits = if self.block_count == 1 {
                32
            } else {
                self.block_bits as u32
            };
            let Ok(index) = i32::try_from(abs_pos >> bits) else {
                return Err(LuceneError::from(LuceneErrorKind::Arithmetic(
                    "integer overflow".to_string(),
                )));
            };
            let index = index
                .wrapping_mul(width as i32)
                .wrapping_add((abs_pos & (width - 1)) as i32);
            let error =
                array_index_out_of_bounds(i64::from(index), self.block_count * width as usize);
            // Inside the `try` whose `catch` turns it into an `EOFException`
            // when the stream is too short.
            return Err(self.spanning_read_failure(error, width));
        }
        Ok((self.pos as i64) < 0)
    }

    /// The JVM failure of `blocks[blockIndex(absPos)].get(blockOffset(absPos))`
    /// for an absolute position outside the stream
    /// (`ByteBuffersDataInput.java:256-259`): `Math.toIntExact`'s
    /// `ArithmeticException` (`integer overflow`), the
    /// `ArrayIndexOutOfBoundsException` of a block index outside `blocks`, or
    /// the `IndexOutOfBoundsException` (no message) of an offset past the
    /// block's limit. Java's `blockBits` is `32` for a single block.
    fn java_absolute_read_failure(&self, abs_pos: i64) -> LuceneError {
        let bits = if self.block_count == 1 {
            32
        } else {
            self.block_bits as u32
        };
        let Ok(index) = i32::try_from(abs_pos >> bits) else {
            return LuceneError::from(LuceneErrorKind::Arithmetic("integer overflow".to_string()));
        };
        if index < 0 || index as usize >= self.block_count {
            array_index_out_of_bounds(i64::from(index), self.block_count)
        } else {
            index_out_of_bounds_no_message()
        }
    }

    /// Whether Java reads `width` bytes at `abs_pos` with one getter of its
    /// block: `blockOffset + width <= blockMask`, never for a single block,
    /// whose mask is `~0`.
    fn reads_one_block(&self, abs_pos: i64, width: usize) -> bool {
        self.block_count != 1
            && i64::from((abs_pos as i32) & self.block_mask as i32) + width as i64
                <= self.block_mask as i64
    }

    /// The failure of a relative `readShort()`, `readInt()` or `readLong()` of
    /// `width` bytes that are not all in the stream, when Java reads them with
    /// one getter of the block (`ByteBuffersDataInput.java:169-202`): the
    /// getter's, with the position left alone. `None` when Java reads byte by
    /// byte, up to the `EOFException` of the first one missing.
    #[cold]
    fn one_block_read_failure(&self, width: usize) -> Option<LuceneError> {
        let abs_pos = (self.offset as i64).wrapping_add(self.pos as i64);
        ((self.pos as i64) >= 0 && self.reads_one_block(abs_pos, width))
            .then(|| self.java_absolute_read_failure(abs_pos))
    }

    /// The failure of `readInt(pos - offset)` or `readLong(pos - offset)` for a
    /// value of `width` bytes spanning two blocks, as the `catch
    /// (BufferUnderflowException | IndexOutOfBoundsException e)` of
    /// `readFloats` and `readLongs` hands it on
    /// (`ByteBuffersDataInput.java:311-318, 347-353`): `new EOFException()`
    /// past the end of the stream.
    #[cold]
    fn spanning_read_failure(&self, error: LuceneError, width: i64) -> LuceneError {
        if (self.pos as i64).wrapping_add(width) > self.length as i64 {
            eof_exception()
        } else {
            error
        }
    }

    /// `arr[off] = value` of `readFloats` and `readLongs`, for a value of
    /// `width` bytes that spans two blocks
    /// (`ByteBuffersDataInput.java:304, 336`).
    ///
    /// # Errors
    ///
    /// What [`spanning_read_failure`](Self::spanning_read_failure) makes of the
    /// `ArrayIndexOutOfBoundsException` of an index outside `arr`.
    fn store_spanning<T>(&self, arr: &mut [T], off: usize, value: T, width: i64) -> Result<()> {
        let length = arr.len();
        match arr.get_mut(off) {
            Some(slot) => {
                *slot = value;
                Ok(())
            }
            None => {
                Err(self
                    .spanning_read_failure(array_index_out_of_bounds(off as i64, length), width))
            }
        }
    }

    /// The value of Java's `readShort(long)`, `readInt(long)` or
    /// `readLong(long)` of `WIDTH` bytes at `pos` when they are not all in the
    /// stream (`ByteBuffersDataInput.java:288-337`): the bytes of the first
    /// block before a stream that starts inside it, or the JVM failure — of the
    /// block getter when `blockOffset + width <= blockMask` (never for a single
    /// block, whose mask is `~0`), else of `readByte` byte by byte, which fails
    /// on the first byte outside the stream.
    #[cold]
    fn read_outside_at<const WIDTH: usize>(&self, pos: usize) -> Result<[u8; WIDTH]> {
        if !self.before_stream(pos)? {
            // `long absPos = offset + pos`: Java's `long` addition wraps.
            let abs_pos = (self.offset as i64).wrapping_add(pos as i64);
            if self.reads_one_block(abs_pos, WIDTH) {
                return Err(self.java_absolute_read_failure(abs_pos));
            }
        }
        let mut value = [0u8; WIDTH];
        for (i, byte) in value.iter_mut().enumerate() {
            *byte = self.read_byte_at(pos.wrapping_add(i))?;
        }
        Ok(value)
    }

    /// Reads a single byte at the given absolute position without advancing.
    ///
    /// # Errors
    ///
    /// Returns the JVM failure of Java's `readByte(long)`
    /// (`ByteBuffersDataInput.java:256-259`) if `pos` is out of bounds: an
    /// `ArrayIndexOutOfBoundsException` or an `IndexOutOfBoundsException`.
    pub fn read_byte_at(&self, pos: usize) -> Result<u8> {
        if pos >= self.length && !self.before_stream(pos)? {
            // `long absPos = offset + pos`: Java's `long` addition wraps, which a
            // slice's non-zero offset can reach for a hostile `pos`.
            return Err(
                self.java_absolute_read_failure((self.offset as i64).wrapping_add(pos as i64))
            );
        }
        let idx = self.block_index(pos);
        let off = self.block_offset(pos);
        Ok(self.stream_block(idx)[off])
    }

    /// Reads a little-endian `i16` at the given absolute position without
    /// advancing.
    ///
    /// # Errors
    ///
    /// Returns the JVM failure of Java's `readShort(long)` if the read would
    /// extend past the stream length.
    pub fn read_short_at(&self, pos: usize) -> Result<i16> {
        if pos.saturating_add(2) > self.length {
            return self.read_outside_at(pos).map(i16::from_le_bytes);
        }
        let idx = self.block_index(pos);
        let off = self.block_offset(pos);
        let block = self.stream_block(idx);
        if off + 2 <= block.len() {
            Ok(BitUtil::read_le_short(block, off))
        } else {
            let b1 = self.read_byte_at(pos)? as u16;
            let b2 = self.read_byte_at(pos + 1)? as u16;
            Ok(((b2 << 8) | b1) as i16)
        }
    }

    /// Reads a little-endian `i32` at the given absolute position without
    /// advancing.
    ///
    /// # Errors
    ///
    /// Returns the JVM failure of Java's `readInt(long)` if the read would
    /// extend past the stream length.
    pub fn read_int_at(&self, pos: usize) -> Result<i32> {
        if pos.saturating_add(4) > self.length {
            return self.read_outside_at(pos).map(i32::from_le_bytes);
        }
        let idx = self.block_index(pos);
        let off = self.block_offset(pos);
        let block = self.stream_block(idx);
        if off + 4 <= block.len() {
            Ok(BitUtil::read_le_int(block, off))
        } else {
            let b1 = self.read_byte_at(pos)? as u32;
            let b2 = self.read_byte_at(pos + 1)? as u32;
            let b3 = self.read_byte_at(pos + 2)? as u32;
            let b4 = self.read_byte_at(pos + 3)? as u32;
            Ok(((b4 << 24) | (b3 << 16) | (b2 << 8) | b1) as i32)
        }
    }

    /// Reads a little-endian `i64` at the given absolute position without
    /// advancing.
    ///
    /// # Errors
    ///
    /// Returns the JVM failure of Java's `readLong(long)` if the read would
    /// extend past the stream length.
    pub fn read_long_at(&self, pos: usize) -> Result<i64> {
        if pos.saturating_add(8) > self.length {
            return self.read_outside_at(pos).map(i64::from_le_bytes);
        }
        let idx = self.block_index(pos);
        let off = self.block_offset(pos);
        let block = self.stream_block(idx);
        if off + 8 <= block.len() {
            Ok(BitUtil::read_le_long(block, off))
        } else {
            let low = self.read_int_at(pos)? as u32 as i64;
            let high = self.read_int_at(pos + 4)? as i64;
            Ok((high << 32) | low)
        }
    }

    /// Reads `len` bytes into `bytes[offset..]` starting at the given absolute
    /// position without advancing the stream position.
    ///
    /// Equivalent to `ByteBuffersDataInput.readBytes(long, byte[], int, int)`
    /// (`ByteBuffersDataInput.java:217-242`), block by block. Each chunk is
    /// bounded by the *capacity* of the block, not by the view's limit, so a
    /// read that crosses the limit inside a block fails in
    /// `block.get(blockPosition, bytes, offset, chunk)`, whose
    /// `Objects.checkFromIndexSize` compares the chunk with the limit before
    /// any byte of it is copied; the chunks before it stay copied. The end of
    /// the stream is an `EOFException` only where a block's capacity, or the
    /// list of blocks, ends.
    ///
    /// # Errors
    ///
    /// Returns Java's `EOFException` (no message) at the end of the last
    /// block's capacity, or its `IndexOutOfBoundsException` if a chunk crosses
    /// a limit or the destination range does not fit in `bytes`.
    pub fn read_bytes_at(
        &self,
        pos: usize,
        bytes: &mut [u8],
        offset: usize,
        len: usize,
    ) -> Result<()> {
        let mut abs_pos = (self.offset as i64).wrapping_add(pos as i64);
        let mut dst_pos = offset;
        let mut remaining = len;
        while remaining > 0 {
            if abs_pos < 0 {
                return Err(self.java_absolute_read_failure(abs_pos));
            }
            let (idx, off) = if self.block_count == 1 {
                // `blockBits` is 32 and `blockMask` is `~0`.
                ((abs_pos >> 32) as usize, i64::from(abs_pos as i32))
            } else {
                (
                    (abs_pos >> self.block_bits) as usize,
                    abs_pos & self.block_mask as i64,
                )
            };
            if idx >= self.block_count {
                // `blocks[blockIndex(absPos)]`: the
                // `ArrayIndexOutOfBoundsException` past the last block is
                // caught as the end of the stream; `Math.toIntExact`'s
                // `ArithmeticException` is not.
                return Err(match self.java_absolute_read_failure(abs_pos) {
                    error if matches!(error.kind, LuceneErrorKind::Arithmetic(_)) => error,
                    _ => eof_exception(),
                });
            }
            let block = self.block(idx);
            let chunk = (remaining as i64).min(self.block_capacity(idx) as i64 - off);
            if chunk == 0 {
                return Err(eof_exception());
            }
            if off < 0 || chunk < 0 || off + chunk > block.len() as i64 {
                return Err(check_from_index_size_ioobe(
                    off as i32,
                    chunk as i32,
                    block.len(),
                ));
            }
            let chunk = chunk as usize;
            copy_into_checked(bytes, dst_pos, &block[off as usize..off as usize + chunk])?;
            abs_pos += chunk as i64;
            dst_pos += chunk;
            remaining -= chunk;
        }
        Ok(())
    }

    /// `blocks[index].capacity()`: the capacity of the block view `index`
    /// reads, `0` for the `empty_tail`.
    #[inline]
    fn block_capacity(&self, index: usize) -> usize {
        if index + 1 == self.block_count && self.empty_tail {
            0
        } else {
            self.blocks[self.first_block + index].capacity()
        }
    }

    /// Returns a new input over `length` bytes starting at `offset`.
    ///
    /// Equivalent to `ByteBuffersDataInput.slice(long, long)`
    /// (`ByteBuffersDataInput.java:406-418`): `new
    /// ByteBuffersDataInput(sliceBufferList(Arrays.asList(this.blocks),
    /// offset, length))`. The new input is a run of views over this input's
    /// blocks, shared through `B` (an `Arc` clone by default), so no byte is
    /// copied, as Java's read-only views copy none; it starts at position `0`
    /// whatever this input's position is.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] if the slice is out of bounds.
    pub fn slice(&self, offset: usize, length: usize) -> Result<Self>
    where
        B: Clone,
    {
        if offset > self.length || length > self.length - offset {
            return Err(self.slice_out_of_bounds(offset as i64, length as i64));
        }
        Ok(self.slice_buffer_list(offset, length))
    }

    /// The input `new ByteBuffersDataInput(sliceBufferList(...))` builds over
    /// the views of `length` bytes starting at `offset` (`sliceBufferList`,
    /// `ByteBuffersDataInput.java:487-523`, then the constructor,
    /// `:55-83`), for an in-bounds range.
    ///
    /// Java's list holds read-only views of this input's views: the first one
    /// positioned where the slice starts, the last one limited where it ends,
    /// whole blocks between, and the empty `ByteBuffer.allocate(0)` appended
    /// when the slice ends on a block boundary. The new input records the same
    /// run — its first block, its number of views, the first view's position
    /// (Java's `offset`) and the last view's limit — over the shared `blocks`.
    ///
    /// `sliceBufferList` and the constructor both call `ensureAssumptions` on
    /// the list. Neither call can fail here: this input's views already met the
    /// assumptions, the list starts at a whole block of them (`position()` set,
    /// `position() + remaining()` = the block size), and every later view but
    /// the last is a whole block at position `0`.
    fn slice_buffer_list(&self, offset: usize, length: usize) -> Self
    where
        B: Clone,
    {
        // `(first view, number of views, offset, last limit, empty tail)`.
        let (first, count, start, last_limit, empty_tail) = if self.block_count == 1 {
            // `cloned.position(cloned.position() + offset);
            // cloned.limit(cloned.position() + length)` (`:491-495`): a view
            // of the same buffer, Java's `allocate(0)` included.
            let start = self.offset + offset;
            (0, 1, start, start + length, self.empty_tail)
        } else {
            // `long absStart = buffers.get(0).position() + offset` (`:497-504`);
            // `determineBlockPage(buffers)` is the block size, `1 <<
            // blockBits`.
            let abs_start = self.offset + offset;
            let abs_end = abs_start + length;
            let block_mask = self.block_mask;
            let end_offset = abs_end & block_mask;
            let from = abs_start >> self.block_bits;
            // `subList(absStart / blockBytes, absEnd / blockBytes + (endOffset
            // == 0 ? 0 : 1))` (`:506-513`): views of real blocks only, as a
            // range ending on a block boundary stops before this input's own
            // empty tail.
            let to = (abs_end >> self.block_bits) + usize::from(end_offset != 0);
            // `if (endOffset == 0) cloned.add(ByteBuffer.allocate(0))`
            // (`:515-517`), then the first view's position and the last view's
            // limit (`:519-520`).
            let empty_tail = end_offset == 0;
            (
                from,
                to - from + usize::from(empty_tail),
                abs_start & block_mask,
                end_offset,
                empty_tail,
            )
        };
        // The constructor (`:65-72`): one view takes the sentinel layout; more
        // views keep this input's block size, which the first view's
        // `position() + remaining()` reports.
        let (block_bits, block_mask) = if count == 1 {
            (0, 0)
        } else {
            (self.block_bits, self.block_mask)
        };
        Self {
            blocks: self.blocks.clone(),
            first_block: self.first_block + first,
            block_count: count,
            last_limit: if empty_tail { 0 } else { last_limit },
            empty_tail,
            block_bits,
            block_mask,
            length,
            offset: start,
            pos: 0,
        }
    }

    /// The `IllegalArgumentException` of `ByteBuffersDataInput.slice(long,
    /// long)` (`ByteBuffersDataInput.java:406-416`) for a range outside the
    /// stream: `slice(offset=<offset>, length=<length>) is out of bounds:
    /// <this>`.
    pub(crate) fn slice_out_of_bounds(&self, offset: i64, length: i64) -> LuceneError {
        LuceneError::illegal_argument(format!(
            "slice(offset={offset}, length={length}) is out of bounds: {self}"
        ))
    }

    /// Returns the size, in bytes, of every block but possibly the last.
    ///
    /// Equivalent to the private `ByteBuffersDataInput.blockSize()`, which is
    /// `1 << blockBits`.
    ///
    /// A single-block input answers `1`, on both sides and for closely related
    /// reasons. Java sets `blockBits = 32` for that case
    /// (`ByteBuffersDataInput.java:66`) and `1 << 32` on an `int` masks the
    /// shift distance to five bits, so it evaluates to `1 << 0`; this port
    /// stores `0` as the same sentinel, so the shift is `1 << 0` outright. The
    /// value is only ever reported — `block_index`/`block_offset` special-case
    /// the single-block layout rather than shifting by it.
    pub fn block_size(&self) -> usize {
        1usize << self.block_bits
    }

    /// `blockIndex(pos)` of the absolute position of `pos` (`pos + offset`).
    fn block_index(&self, pos: usize) -> usize {
        if self.block_count == 1 {
            0
        } else {
            pos.wrapping_add(self.offset) >> self.block_bits
        }
    }

    /// `blockOffset(pos)` of the absolute position of `pos` (`pos + offset`).
    fn block_offset(&self, pos: usize) -> usize {
        if self.block_count == 1 {
            pos.wrapping_add(self.offset)
        } else {
            pos.wrapping_add(self.offset) & self.block_mask
        }
    }

    /// Returns the bytes a `FloatBuffer` view for `pos` covers: the block that
    /// holds `pos`, from that position's four-byte alignment onwards.
    ///
    /// Divergence: Java allocates one `FloatBuffer` per observed
    /// block/alignment pair and caches it in the `floatBuffers` array
    /// (`ByteBuffersDataInput.java:359-370`), because creating a view buffer
    /// allocates on the JVM. A Rust sub-slice is a pointer and a length, so
    /// there is nothing to cache; the view is returned directly and the caller
    /// decodes the little-endian `f32` values from it, which is what a
    /// little-endian heap `FloatBuffer` does as well.
    ///
    /// Equivalent to the private
    /// `org.apache.lucene.store.ByteBuffersDataInput#getFloatBuffer`.
    fn get_float_buffer(&self, pos: usize) -> &[u8] {
        let buffer_index = self.block_index(pos);
        let alignment = pos.wrapping_add(self.offset) & 0x3;
        &self.block(buffer_index)[alignment..]
    }

    /// Returns the bytes a `LongBuffer` view for `pos` covers: the block that
    /// holds `pos`, from that position's eight-byte alignment onwards.
    ///
    /// The same divergence as [`get_float_buffer`](Self::get_float_buffer)
    /// applies: Java caches one `LongBuffer` per block/alignment pair
    /// (`ByteBuffersDataInput.java:372-383`), this port returns the sub-slice.
    ///
    /// Equivalent to the private
    /// `org.apache.lucene.store.ByteBuffersDataInput#getLongBuffer`.
    fn get_long_buffer(&self, pos: usize) -> &[u8] {
        let buffer_index = self.block_index(pos);
        let alignment = pos.wrapping_add(self.offset) & 0x7;
        &self.block(buffer_index)[alignment..]
    }
}

/// Reads a little-endian `i16` one byte at a time via the provided input.
fn read_short_byte_by_byte(input: &mut dyn DataInput) -> Result<i16> {
    let b1 = input.read_byte()? as u16;
    let b2 = input.read_byte()? as u16;
    Ok(((b2 << 8) | b1) as i16)
}

/// Reads a little-endian `i32` one byte at a time via the provided input.
fn read_int_byte_by_byte(input: &mut dyn DataInput) -> Result<i32> {
    let b1 = input.read_byte()? as u32;
    let b2 = input.read_byte()? as u32;
    let b3 = input.read_byte()? as u32;
    let b4 = input.read_byte()? as u32;
    Ok(((b4 << 24) | (b3 << 16) | (b2 << 8) | b1) as i32)
}

/// `DataInput.readLong()` (`DataInput.java:153-155`), which a subclass reaches
/// through `super`: two `readInt()` of the input itself.
fn read_long_by_ints(input: &mut dyn DataInput) -> Result<i64> {
    let low = input.read_int()? as u32 as i64;
    let high = input.read_int()? as i64;
    Ok((high << 32) | low)
}

impl<B: std::ops::Deref<Target = [ByteBuffer]>> DataInput for ByteBuffersDataInput<B> {
    /// `ByteBuffersDataInput.toString()`, ported as this type's `Display`.
    fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Owned(self.to_string())
    }

    /// Equivalent to `ByteBuffersDataInput.readByte()`
    /// (`ByteBuffersDataInput.java:93-106`): `new EOFException()` at the end
    /// of the stream.
    fn read_byte(&mut self) -> Result<u8> {
        if self.pos >= self.length && !self.before_stream(self.pos)? {
            return Err(eof_exception());
        }
        let idx = self.block_index(self.pos);
        let off = self.block_offset(self.pos);
        let b = self.stream_block(idx)[off];
        self.pos = self.pos.wrapping_add(1);
        Ok(b)
    }

    /// Equivalent to `ByteBuffersDataInput.readBytes(byte[], int, int)`
    /// (`ByteBuffersDataInput.java:142-166`): block by block, `new
    /// EOFException()` when no byte is left, the position advanced by each
    /// chunk before `block.get(arr, off, chunk)` checks the destination range
    /// (an `IndexOutOfBoundsException`).
    fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
        let b = crate::store::require_array(b)?;
        let mut dst_pos = offset;
        let mut remaining = len;
        while remaining > 0 {
            if self.pos >= self.length && !self.before_stream(self.pos)? {
                return Err(eof_exception());
            }
            let idx = self.block_index(self.pos);
            let off = self.block_offset(self.pos);
            // `Math.min(len, block.remaining())` of the view positioned at
            // `blockOffset`: up to the view's limit.
            let block = self.block(idx);
            let available = block.len() - off;
            let chunk = remaining.min(available);
            if chunk == 0 {
                return Err(eof_exception());
            }
            // "Update pos early on for EOF detection, then try to get buffer
            // content.": the position advances whether the copy fails or not.
            let copied = copy_into_checked(b, dst_pos, &block[off..off + chunk]);
            self.pos = self.pos.wrapping_add(chunk);
            copied?;
            dst_pos += chunk;
            remaining -= chunk;
        }
        Ok(())
    }

    /// The first turn of the loop of [`read_bytes`](Self::read_bytes), which a
    /// negative `len` never enters and a negative `offset` never leaves: the
    /// end of the stream comes first, and the range check of `block.get(arr,
    /// off, chunk)` names the chunk, not `len`.
    fn read_bytes_out_of_range(&mut self, b: &mut [u8], offset: i32, len: i32) -> Result<()> {
        if len <= 0 {
            return Ok(());
        }
        if self.pos >= self.length && !self.before_stream(self.pos)? {
            return Err(eof_exception());
        }
        let available = self.block(self.block_index(self.pos)).len() - self.block_offset(self.pos);
        let chunk = available.min(len as usize);
        if chunk == 0 {
            return Err(eof_exception());
        }
        self.pos = self.pos.wrapping_add(chunk);
        Err(check_from_index_size_ioobe(offset, chunk as i32, b.len()))
    }

    /// Equivalent to `ByteBuffersDataInput.skipBytes(long)`
    /// (`ByteBuffersDataInput.java:397-404`): `seek(position() + numBytes)`.
    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
        if num_bytes < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "numBytes must be >= 0, got {num_bytes}"
            )));
        }
        self.seek_long((self.pos as i64).wrapping_add(num_bytes))
    }

    fn read_short(&mut self) -> Result<i16> {
        if self.pos.saturating_add(2) > self.length {
            return match self.one_block_read_failure(2) {
                Some(error) => Err(error),
                None => read_short_byte_by_byte(self),
            };
        }
        let idx = self.block_index(self.pos);
        let off = self.block_offset(self.pos);
        let block = self.stream_block(idx);
        if off + 2 <= block.len() {
            let v = BitUtil::read_le_short(block, off);
            self.pos += 2;
            Ok(v)
        } else {
            read_short_byte_by_byte(self)
        }
    }

    fn read_int(&mut self) -> Result<i32> {
        if self.pos.saturating_add(4) > self.length {
            return match self.one_block_read_failure(4) {
                Some(error) => Err(error),
                None => read_int_byte_by_byte(self),
            };
        }
        let idx = self.block_index(self.pos);
        let off = self.block_offset(self.pos);
        let block = self.stream_block(idx);
        if off + 4 <= block.len() {
            let v = BitUtil::read_le_int(block, off);
            self.pos += 4;
            Ok(v)
        } else {
            read_int_byte_by_byte(self)
        }
    }

    fn read_long(&mut self) -> Result<i64> {
        if self.pos.saturating_add(8) > self.length {
            return match self.one_block_read_failure(8) {
                Some(error) => Err(error),
                None => read_long_by_ints(self),
            };
        }
        let idx = self.block_index(self.pos);
        let off = self.block_offset(self.pos);
        let block = self.stream_block(idx);
        if off + 8 <= block.len() {
            let v = BitUtil::read_le_long(block, off);
            self.pos += 8;
            Ok(v)
        } else {
            read_long_by_ints(self)
        }
    }

    fn read_floats(
        &mut self,
        floats: Option<&mut [f32]>,
        offset: usize,
        length: usize,
    ) -> Result<()> {
        let floats = crate::store::require_array(floats)?;
        let mut off = offset;
        let mut remaining = length;
        while remaining > 0 {
            if self.pos.saturating_add(4) > self.length && !self.before_stream_view(4)? {
                // `arr[off] = Float.intBitsToFloat(readInt(pos - offset))`,
                // which leaves the position alone when it fails.
                let bits = self
                    .read_int_at(self.pos)
                    .map_err(|e| self.spanning_read_failure(e, 4))?;
                self.store_spanning(floats, off, f32::from_bits(bits as u32), 4)?;
                off += 1;
                remaining -= 1;
                self.pos = self.pos.wrapping_add(4);
                continue;
            }
            let idx = self.block_index(self.pos);
            let block_off = self.block_offset(self.pos);
            let available_bytes = self.block(idx).len() - block_off;
            if available_bytes < 4 {
                // `arr[off] = Float.intBitsToFloat(readInt(pos - offset))`,
                // which leaves the position alone when it fails.
                let bits = self
                    .read_int_at(self.pos)
                    .map_err(|e| self.spanning_read_failure(e, 4))?;
                self.store_spanning(floats, off, f32::from_bits(bits as u32), 4)?;
                off += 1;
                remaining -= 1;
                self.pos = self.pos.wrapping_add(4);
                continue;
            }
            let available_floats = available_bytes / 4;
            let chunk = remaining.min(available_floats);
            if off > floats.len() || chunk > floats.len() - off {
                // The position moves before `get(arr, off, chunk)` checks the
                // destination.
                self.pos = self.pos.wrapping_add(chunk * 4);
                let error = check_from_index_size_ioobe(off as i32, chunk as i32, floats.len());
                return Err(self.spanning_read_failure(error, 4));
            }
            let view_off = block_off - (self.pos.wrapping_add(self.offset) & 0x3);
            let view = self.get_float_buffer(self.pos);
            for i in 0..chunk {
                let byte_off = view_off + i * 4;
                let bits = BitUtil::read_le_int(view, byte_off) as u32;
                floats[off + i] = f32::from_bits(bits);
            }
            self.pos = self.pos.wrapping_add(chunk * 4);
            off += chunk;
            remaining -= chunk;
        }
        Ok(())
    }

    fn read_longs(
        &mut self,
        longs: Option<&mut [i64]>,
        offset: usize,
        length: usize,
    ) -> Result<()> {
        let longs = crate::store::require_array(longs)?;
        let mut off = offset;
        let mut remaining = length;
        while remaining > 0 {
            if self.pos.saturating_add(8) > self.length && !self.before_stream_view(8)? {
                // `arr[off] = readLong(pos - offset)`.
                let value = self
                    .read_long_at(self.pos)
                    .map_err(|e| self.spanning_read_failure(e, 8))?;
                self.store_spanning(longs, off, value, 8)?;
                off += 1;
                remaining -= 1;
                self.pos = self.pos.wrapping_add(8);
                continue;
            }
            let idx = self.block_index(self.pos);
            let block_off = self.block_offset(self.pos);
            let available_bytes = self.block(idx).len() - block_off;
            if available_bytes < 8 {
                // `arr[off] = readLong(pos - offset)`.
                let value = self
                    .read_long_at(self.pos)
                    .map_err(|e| self.spanning_read_failure(e, 8))?;
                self.store_spanning(longs, off, value, 8)?;
                off += 1;
                remaining -= 1;
                self.pos = self.pos.wrapping_add(8);
                continue;
            }
            let available_longs = available_bytes / 8;
            let chunk = remaining.min(available_longs);
            if off > longs.len() || chunk > longs.len() - off {
                // The position moves before `get(arr, off, chunk)` checks the
                // destination.
                self.pos = self.pos.wrapping_add(chunk * 8);
                let error = check_from_index_size_ioobe(off as i32, chunk as i32, longs.len());
                return Err(self.spanning_read_failure(error, 8));
            }
            let view_off = block_off - (self.pos.wrapping_add(self.offset) & 0x7);
            let view = self.get_long_buffer(self.pos);
            for i in 0..chunk {
                let byte_off = view_off + i * 8;
                longs[off + i] = BitUtil::read_le_long(view, byte_off);
            }
            self.pos = self.pos.wrapping_add(chunk * 8);
            off += chunk;
            remaining -= chunk;
        }
        Ok(())
    }
}

/// Returns `true` when `v` is zero or a power of two.
///
/// Equivalent to the private
/// `org.apache.lucene.store.ByteBuffersDataInput#isPowerOfTwo`. Lucene keeps
/// this next to `ensureAssumptions`, which is its only caller, even though
/// `BitUtil.isZeroOrPowerOfTwo` computes the same thing.
fn is_power_of_two(v: usize) -> bool {
    (v & v.wrapping_sub(1)) == 0
}

/// Returns the block page size the buffer list implies, taken from its first
/// buffer.
///
/// Java reads it as `first.position() + first.remaining()`; a block of this
/// port is a whole `Vec<u8>` whose position is always zero, so that sum is the
/// vector's length.
///
/// Equivalent to `org.apache.lucene.store.ByteBuffersDataInput#determineBlockPage`.
fn determine_block_page(buffers: &[ByteBuffer]) -> usize {
    // `first.position() + first.remaining()`: the first view's limit.
    buffers[0].limit()
}

/// Validates the assumptions required by [`ByteBuffersDataInput`].
fn ensure_assumptions(buffers: &[ByteBuffer]) -> Result<()> {
    if buffers.is_empty() {
        return Err(LuceneError::illegal_argument(
            "Buffer list must not be empty.".to_string(),
        ));
    }
    if buffers.len() == 1 {
        return Ok(());
    }
    let block_page = determine_block_page(buffers);
    if !is_power_of_two(block_page) {
        return Err(LuceneError::illegal_argument(format!(
            "The first buffer must have power-of-two position() + remaining(): 0x{block_page:x}"
        )));
    }
    // `for (int i = 1, last = buffers.size() - 1; i < last; i++)`
    // (`ByteBuffersDataInput.java:466-478`): the intermediate views.
    for buffer in &buffers[1..buffers.len() - 1] {
        if buffer.position() != 0 {
            // `"... position() == 0: " + buffer`: a heap buffer's
            // `toString()`, `java.nio.HeapByteBuffer[pos=.. lim=.. cap=..]`.
            return Err(LuceneError::illegal_argument(format!(
                "All buffers except for the first one must have position() == 0: \
                 java.nio.HeapByteBuffer[pos={} lim={} cap={}]",
                buffer.position(),
                buffer.limit(),
                buffer.content().len()
            )));
        }
        if buffer.remaining() != block_page {
            return Err(LuceneError::illegal_argument(format!(
                "Intermediate buffers must share an identical remaining() power-of-two block \
                 size: 0x{block_page:x}"
            )));
        }
    }
    Ok(())
}

/// A block allocator of [`ByteBuffersDataOutput`]: given a size, returns an
/// empty buffer of exactly that capacity.
///
/// Equivalent to the `IntFunction<ByteBuffer> blockAllocate` argument of
/// `ByteBuffersDataOutput(int, int, IntFunction<ByteBuffer>,
/// Consumer<ByteBuffer>)` (`ByteBuffersDataOutput.java:149-153`).
pub type BlockAllocator = Arc<dyn Fn(usize) -> Vec<u8> + Send + Sync>;

/// A block reuse strategy of [`ByteBuffersDataOutput`]: receives each block
/// [`ByteBuffersDataOutput::reset`] releases.
///
/// Equivalent to the `Consumer<ByteBuffer> blockReuse` argument of
/// `ByteBuffersDataOutput(int, int, IntFunction<ByteBuffer>,
/// Consumer<ByteBuffer>)` (`ByteBuffersDataOutput.java:149-153`). It returns a
/// `Result` because a Java consumer may throw, as `NO_REUSE` does.
pub type BlockReuse = Arc<dyn Fn(Vec<u8>) -> Result<()> + Send + Sync>;

/// `ByteBuffersDataOutput.NO_REUSE` (`ByteBuffersDataOutput.java:45-48`): "A
/// singleton instance of \"no-reuse\" buffer strategy." Every call answers
/// the same instance, which [`ByteBuffersDataOutput::with_allocator`]
/// recognises by identity.
///
/// Invoking the strategy raises
/// `RuntimeException("reset() is not allowed on this buffer.")`, as Java's
/// consumer throws. [`ByteBuffersDataOutput::reset`] never invokes it: Java's
/// `reset()` skips the consumer when it is `NO_REUSE` and drops the blocks
/// (`ByteBuffersDataOutput.java:488-495`), as does `rewriteToBlockSize`
/// (`ByteBuffersDataOutput.java:543`).
pub fn no_reuse() -> BlockReuse {
    static NO_REUSE: std::sync::LazyLock<BlockReuse> = std::sync::LazyLock::new(|| {
        Arc::new(|_block: Vec<u8>| {
            Err(LuceneError::unchecked(
                "java.lang.RuntimeException",
                "reset() is not allowed on this buffer.",
            ))
        })
    });
    Arc::clone(&NO_REUSE)
}

/// `ByteBuffersDataOutput.ALLOCATE_BB_ON_HEAP` (`ByteBuffer::allocate`,
/// `ByteBuffersDataOutput.java:43`): a heap buffer of exactly `size` bytes.
pub fn allocate_bb_on_heap(size: usize) -> Vec<u8> {
    Vec::with_capacity(size)
}

/// Buffer recycler used by resettable [`ByteBuffersDataOutput`] instances.
///
/// Equivalent to the inner `ByteBufferRecycler` class in Lucene's
/// `ByteBuffersDataOutput` (`ByteBuffersDataOutput.java:55-79`): a FIFO
/// queue of released buffers in front of a delegate allocator.
#[derive(Clone)]
pub struct ByteBufferRecycler {
    reuse: std::collections::VecDeque<Vec<u8>>,
    delegate: BlockAllocator,
}

impl std::fmt::Debug for ByteBufferRecycler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ByteBufferRecycler")
            .field("reuse", &self.reuse.len())
            .finish_non_exhaustive()
    }
}

impl Default for ByteBufferRecycler {
    fn default() -> Self {
        Self::new()
    }
}

impl ByteBufferRecycler {
    /// Creates an empty recycler over [`allocate_bb_on_heap`]
    /// (`new ByteBufferRecycler(ALLOCATE_BB_ON_HEAP)`).
    pub fn new() -> Self {
        Self::with_delegate(Arc::new(allocate_bb_on_heap))
    }

    /// Creates an empty recycler that allocates through `delegate` when no
    /// released buffer fits.
    ///
    /// Equivalent to `ByteBufferRecycler(IntFunction<ByteBuffer> delegate)`.
    pub fn with_delegate(delegate: BlockAllocator) -> Self {
        Self {
            reuse: std::collections::VecDeque::new(),
            delegate,
        }
    }

    /// Allocates a buffer of exactly `size` bytes: the first released buffer
    /// of that size, discarding the ones of another size it meets first, or
    /// else a buffer of the delegate.
    ///
    /// Equivalent to `ByteBufferRecycler.allocate(int)`.
    pub fn allocate(&mut self, size: usize) -> Vec<u8> {
        while let Some(buf) = self.reuse.pop_front() {
            // If we don't have a buffer of exactly the requested size, discard it.
            if buf.capacity() == size {
                return buf;
            }
        }
        (self.delegate)(size)
    }

    /// Returns a buffer to the recycler.
    ///
    /// Equivalent to `ByteBufferRecycler.reuse(ByteBuffer)`.
    pub fn reuse(&mut self, mut buffer: Vec<u8>) {
        buffer.clear();
        self.reuse.push_back(buffer);
    }
}

/// A [`DataOutput`] storing data in a list of in-memory byte buffers.
///
/// Equivalent to `org.apache.lucene.store.ByteBuffersDataOutput`. Blocks are
/// heap-allocated and grow from a small initial size up to a configured
/// maximum.
///
/// The filled blocks are kept in shared storage, so that
/// [`to_data_input`](Self::to_data_input) hands out views of them, as Java's
/// `toBufferList()` does (`ByteBuffersDataOutput.java:236-247`), instead of
/// copies.
#[derive(Clone)]
pub struct ByteBuffersDataOutput {
    min_bits: usize,
    max_bits: usize,
    block_bits: usize,
    completed: Vec<Arc<Vec<u8>>>,
    current: Vec<u8>,
    /// The block being filled, while inputs may view it: set by
    /// [`share_current_block`](Self::share_current_block), with `current` left
    /// empty and unallocated, so that the next write finds no room in
    /// `current` and takes it back first (see [`append_block`](Self::append_block)).
    shared_current: Option<Arc<Vec<u8>>>,
    /// `blockAllocate`; `None` is `ALLOCATE_BB_ON_HEAP`.
    block_allocate: Option<BlockAllocator>,
    /// `blockReuse`; `None` is `NO_REUSE`.
    block_reuse: Option<BlockReuse>,
}

impl std::fmt::Debug for ByteBuffersDataOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ByteBuffersDataOutput")
            .field("min_bits", &self.min_bits)
            .field("max_bits", &self.max_bits)
            .field("block_bits", &self.block_bits)
            .field("completed", &self.completed)
            .field("current", self.last_block())
            .field("block_allocate", &self.block_allocate.is_some())
            .field("block_reuse", &self.block_reuse.is_some())
            .finish()
    }
}

/// Accounts for the blocks this output has allocated.
///
/// Equivalent to `ByteBuffersDataOutput implements Accountable`, whose
/// `ramBytesUsed()` is kept incrementally as `Sum(block.capacity()) +
/// blocks.size() * NUM_BYTES_OBJECT_REF`. Java's `blocks` holds every allocated
/// block, the one being filled included, and is empty until the first write;
/// here the filled blocks are `completed` and the one being filled is
/// `current`, a zero-capacity vector until the first allocation.
///
/// Measured against `lucene-core-10.5.0.jar`: 0 bytes written answers 0, and
/// 1, 100 and 1024 bytes all answer 1028 (one 1 KiB block plus its reference).
impl crate::util::Accountable for ByteBuffersDataOutput {
    fn ram_bytes_used(&self) -> i64 {
        let mut blocks = self.completed.len();
        let mut capacity: usize = self.completed.iter().map(|block| block.capacity()).sum();
        if self.last_block().capacity() > 0 {
            blocks += 1;
            capacity += self.last_block().capacity();
        }
        capacity as i64 + blocks as i64 * crate::util::RamUsageEstimator::NUM_BYTES_OBJECT_REF
    }
}

impl ByteBuffersDataOutput {
    /// Creates a new output with default parameters.
    pub fn new() -> Self {
        Self::with_config(
            DEFAULT_MIN_BITS_PER_BLOCK,
            DEFAULT_MAX_BITS_PER_BLOCK,
            false,
        )
        .expect("INVARIANT: the default block bits are within the allowed range")
    }

    /// Creates a new output, suitable for writing around `expected_size` bytes.
    ///
    /// Memory allocation is optimized based on the expected size hint.
    pub fn with_expected_size(expected_size: usize) -> Self {
        let block_bits = compute_block_size_bits_for(expected_size);
        Self::with_config(block_bits, DEFAULT_MAX_BITS_PER_BLOCK, false)
            .expect("INVARIANT: computeBlockSizeBitsFor stays within the allowed range")
    }

    /// Expert: creates a new output with custom parameters.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] if the bit parameters are
    /// inconsistent or out of range.
    pub fn with_config(min_bits: usize, max_bits: usize, reuse: bool) -> Result<Self> {
        if reuse {
            let reuser = Arc::new(Mutex::new(ByteBufferRecycler::new()));
            let allocate = Arc::clone(&reuser);
            Self::with_allocator(
                min_bits,
                max_bits,
                Some(Arc::new(move |size| {
                    allocate
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .allocate(size)
                })),
                Some(Arc::new(move |block| {
                    reuser
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .reuse(block);
                    Ok(())
                })),
            )
        } else {
            Self::with_allocator_opt(min_bits, max_bits, None, None)
        }
    }

    /// Expert: creates a new output with custom parameters, allocating its
    /// blocks through `block_allocate` and handing the blocks
    /// [`reset`](Self::reset) releases to `block_reuse` ([`no_reuse`]: the
    /// blocks are dropped).
    ///
    /// Equivalent to `ByteBuffersDataOutput(int minBitsPerBlock, int
    /// maxBitsPerBlock, IntFunction<ByteBuffer> blockAllocate,
    /// Consumer<ByteBuffer> blockReuse)` (`ByteBuffersDataOutput.java:149-183`).
    /// A Java `null` argument is `None`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] if the bit parameters are
    /// inconsistent or out of range, and a `java.lang.NullPointerException`
    /// ("Block allocator must not be null." / "Block reuse must not be
    /// null.") for a `None` argument, as `Objects.requireNonNull` throws
    /// after the bit checks (`ByteBuffersDataOutput.java:180-181`).
    pub fn with_allocator(
        min_bits: usize,
        max_bits: usize,
        block_allocate: Option<BlockAllocator>,
        block_reuse: Option<BlockReuse>,
    ) -> Result<Self> {
        Self::with_allocator_opt(min_bits, max_bits, None, None)?;
        let Some(block_allocate) = block_allocate else {
            return Err(LuceneError::unchecked(
                "java.lang.NullPointerException",
                "Block allocator must not be null.",
            ));
        };
        let Some(block_reuse) = block_reuse else {
            return Err(LuceneError::unchecked(
                "java.lang.NullPointerException",
                "Block reuse must not be null.",
            ));
        };
        let block_reuse = if Arc::ptr_eq(&block_reuse, &no_reuse()) {
            None
        } else {
            Some(block_reuse)
        };
        Self::with_allocator_opt(min_bits, max_bits, Some(block_allocate), block_reuse)
    }

    fn with_allocator_opt(
        min_bits: usize,
        max_bits: usize,
        block_allocate: Option<BlockAllocator>,
        block_reuse: Option<BlockReuse>,
    ) -> Result<Self> {
        if min_bits < LIMIT_MIN_BITS_PER_BLOCK {
            return Err(LuceneError::illegal_argument(format!(
                "minBitsPerBlock ({min_bits}) too small, must be at least {LIMIT_MIN_BITS_PER_BLOCK}"
            )));
        }
        if max_bits > LIMIT_MAX_BITS_PER_BLOCK {
            return Err(LuceneError::illegal_argument(format!(
                "maxBitsPerBlock ({max_bits}) too large, must not exceed {LIMIT_MAX_BITS_PER_BLOCK}"
            )));
        }
        if min_bits > max_bits {
            return Err(LuceneError::illegal_argument(format!(
                "minBitsPerBlock ({min_bits}) cannot exceed maxBitsPerBlock ({max_bits})"
            )));
        }
        Ok(Self {
            min_bits,
            max_bits,
            block_bits: min_bits,
            completed: Vec::new(),
            current: Vec::new(),
            shared_current: None,
            block_allocate,
            block_reuse,
        })
    }

    /// Returns a resettable instance backed by an internal recycler.
    pub fn new_resettable_instance() -> Self {
        Self::with_config(DEFAULT_MIN_BITS_PER_BLOCK, DEFAULT_MAX_BITS_PER_BLOCK, true)
            .expect("INVARIANT: the default block bits are within the allowed range")
    }

    /// Returns the number of bytes written so far.
    pub fn size(&self) -> usize {
        let completed_size: usize = self.completed.iter().map(|block| block.len()).sum();
        completed_size + self.last_block().len()
    }

    /// The block being filled (Java's `currentBlock`), wherever it is held.
    fn last_block(&self) -> &Vec<u8> {
        self.shared_current.as_deref().unwrap_or(&self.current)
    }

    /// Moves the block being filled into shared storage, so that the views
    /// [`to_data_input`](Self::to_data_input) builds share it instead of
    /// copying it. Nothing observable changes: the next write takes the
    /// block back (without a copy unless an input still views it).
    ///
    /// Java needs no such step: its `toBufferList()` views every block,
    /// the one being filled included, while the output keeps writing past
    /// the views' limits (`ByteBuffersDataOutput.java:236-247`). Rust cannot
    /// let an owner write into a block another value reads, so the block
    /// being filled is shared only where the output is not written again:
    /// [`ByteBuffersDirectory`] calls this when a file's output closes,
    /// before `outputToInput` (`ByteBuffersDirectory.java:264-267`).
    pub(crate) fn share_current_block(&mut self) {
        if self.shared_current.is_none() && !self.current.is_empty() {
            self.shared_current = Some(Arc::new(std::mem::take(&mut self.current)));
        }
    }

    /// Takes back the block [`share_current_block`](Self::share_current_block)
    /// shared, as `current`.
    fn take_back_current_block(&mut self) {
        if let Some(block) = self.shared_current.take() {
            self.current = unshare_block(block);
        }
    }

    /// Returns the current block size in bytes.
    pub fn block_size(&self) -> usize {
        1usize << self.block_bits
    }

    /// Returns a list of read-only views over the current content.
    pub fn to_buffer_list(&self) -> Vec<&[u8]> {
        let mut result: Vec<&[u8]> = self
            .completed
            .iter()
            .map(|block| block.as_slice())
            .collect();
        if !self.last_block().is_empty() {
            result.push(self.last_block());
        } else if result.is_empty() {
            result.push(&[]);
        }
        result
    }

    /// Returns a list of writeable blocks over the (source) content buffers.
    ///
    /// This hands back the raw content of the source buffers, which may change
    /// over the lifetime of this object: blocks can be recycled or discarded.
    /// Most callers should prefer [`to_buffer_list`](Self::to_buffer_list),
    /// which returns a read-only view over the same content.
    ///
    /// Java draws the distinction between the two with `asReadOnlyBuffer()`
    /// versus `duplicate()`; here it is the difference between a shared and a
    /// mutable slice, which is why this one takes `&mut self`.
    ///
    /// Consumes the output and returns its blocks, keeping each block's
    /// capacity.
    ///
    /// The owning counterpart of [`to_buffer_list`](Self::to_buffer_list), for
    /// the callers that keep the block list after the output is gone —
    /// `PrefixCodedTerms.Builder.finish()` is the one Lucene has
    /// (`PrefixCodedTerms.java:103`).
    ///
    /// **Divergence from Lucene 10.6.1.** Java's `toBufferList()` hands out
    /// read-only `ByteBuffer` views over the very blocks the output still owns,
    /// so the payload is shared rather than moved; Rust cannot hand out a view
    /// into a buffer whose owner is about to be dropped, so the blocks are moved
    /// out instead. Nothing is copied and no capacity is lost, which is what the
    /// accounting of the receiving object depends on: Java charges
    /// `ByteBuffer.capacity()`, i.e. the whole allocated block, not the bytes
    /// written into it.
    pub fn into_buffer_list(mut self) -> Vec<Vec<u8>> {
        self.take_back_current_block();
        let mut result: Vec<Vec<u8>> = std::mem::take(&mut self.completed)
            .into_iter()
            .map(unshare_block)
            .collect();
        if !self.current.is_empty() {
            result.push(std::mem::take(&mut self.current));
        } else if result.is_empty() {
            result.push(Vec::new());
        }
        result
    }

    /// Equivalent to
    /// `org.apache.lucene.store.ByteBuffersDataOutput#toWriteableBufferList`.
    ///
    /// Java's `duplicate()` views write into the very blocks an earlier
    /// [`to_data_input`](Self::to_data_input) views; a block an input still
    /// views is copied first here (see `unshare_block`), so writes through
    /// this list reach the output but not that input.
    pub fn to_writeable_buffer_list(&mut self) -> Vec<&mut [u8]> {
        self.take_back_current_block();
        let Self {
            completed, current, ..
        } = self;
        let mut result: Vec<&mut [u8]> = Vec::with_capacity(completed.len().max(1));
        for block in completed.iter_mut() {
            if Arc::get_mut(block).is_none() {
                *block = Arc::new(unshare_block(Arc::clone(block)));
            }
            let block =
                Arc::get_mut(block).expect("INVARIANT: a freshly copied block has no other owner");
            result.push(block.as_mut_slice());
        }
        if !current.is_empty() || result.is_empty() {
            result.push(current.as_mut_slice());
        }
        result
    }

    /// Returns a [`ByteBuffersDataInput`] over the current content.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] if the resulting buffer layout
    /// violates the input assumptions (should not happen for normal output).
    ///
    /// Equivalent to `ByteBuffersDataOutput.toDataInput()`
    /// (`ByteBuffersDataOutput.java:277-279`) over `toBufferList()`
    /// (`:236-247`): the input views the output's filled blocks, sharing
    /// them, as Java's read-only views do. The block being filled is viewed
    /// too once `share_current_block` shared it
    /// (a closing [`ByteBuffersDirectory`] file); otherwise its bytes so far
    /// are copied, because this output keeps writing into it (see
    /// `share_current_block`). Either way the input reads the content written
    /// up to this call, as a Java view stops at the limit `flip()` set.
    pub fn to_data_input(&self) -> Result<ByteBuffersDataInput> {
        let mut buffers: Vec<ByteBuffer> = Vec::with_capacity(self.completed.len() + 1);
        buffers.extend(self.completed.iter().cloned().map(ByteBuffer::of_block));
        if let Some(shared) = &self.shared_current {
            buffers.push(ByteBuffer::of_block(Arc::clone(shared)));
        } else if !self.current.is_empty() {
            buffers.push(ByteBuffer {
                capacity: self.current.capacity(),
                ..ByteBuffer::wrap(self.current.clone())
            });
        }
        if buffers.is_empty() {
            // `result.add(EMPTY)`.
            buffers.push(ByteBuffer::wrap(Vec::new()));
        }
        ByteBuffersDataInput::new(buffers)
    }

    /// Returns a contiguous copy of the current content.
    ///
    /// Equivalent to `ByteBuffersDataOutput.toArrayCopy()`.
    ///
    /// # Errors
    ///
    /// Java's `RuntimeException("Data exceeds maximum size of a single byte
    /// array: " + size)` when the content is larger than `Integer.MAX_VALUE`
    /// bytes, the largest Java array (`ByteBuffersDataOutput.java:288-299`).
    pub fn to_array_copy(&self) -> Result<Vec<u8>> {
        let size = self.size();
        if size as u64 > i32::MAX as u64 {
            return Err(LuceneError::unchecked(
                "java.lang.RuntimeException",
                format!("Data exceeds maximum size of a single byte array: {size}"),
            ));
        }
        let mut result = Vec::with_capacity(size);
        for block in &self.completed {
            result.extend_from_slice(block);
        }
        result.extend_from_slice(self.last_block());
        Ok(result)
    }

    /// Copies the current content of this output into another [`DataOutput`].
    ///
    /// Equivalent to `ByteBuffersDataOutput.copyTo` in Lucene 10.6.1.
    pub fn copy_to(&self, output: &mut dyn DataOutput) -> Result<()> {
        for block in &self.completed {
            output.write_bytes(block, 0, block.len())?;
        }
        let last = self.last_block();
        if !last.is_empty() {
            output.write_bytes(last, 0, last.len())?;
        }
        Ok(())
    }

    /// Resets this output to a clean (zero-size) state, publishing buffers to
    /// the recycler if one was configured.
    ///
    /// Equivalent to `ByteBuffersDataOutput.reset()`
    /// (`ByteBuffersDataOutput.java:488-495`): every allocated block (Java's
    /// `blocks`, here `completed` and an allocated `current`) goes to the
    /// recycler, `ramBytesUsed` drops to zero and `currentBlock` becomes
    /// `EMPTY`. The block size (`blockBits`) is kept.
    ///
    /// # Errors
    ///
    /// Whatever a custom block reuse strategy raises. [`no_reuse`] is never
    /// invoked here: Java's `if (blockReuse != NO_REUSE)` drops the blocks
    /// instead (`ByteBuffersDataOutput.java:489-492`), so this output, like
    /// Java's default one, resets without error.
    pub fn reset(&mut self) -> Result<()> {
        self.take_back_current_block();
        let current = std::mem::take(&mut self.current);
        if let Some(reuse) = &self.block_reuse {
            for block in self.completed.drain(..) {
                reuse(unshare_block(block))?;
            }
            if current.capacity() > 0 {
                reuse(current)?;
            }
        } else {
            self.completed.clear();
        }
        Ok(())
    }

    fn allocate(&mut self, size: usize) -> Vec<u8> {
        match &self.block_allocate {
            Some(allocate) => allocate(size),
            None => allocate_bb_on_heap(size),
        }
    }

    fn append_block(&mut self) -> Result<()> {
        if self.shared_current.is_some() {
            // The block being filled was shared by `share_current_block`:
            // take it back, and write on into it while it has room.
            self.take_back_current_block();
            if self.current.len() < self.current.capacity() {
                return Ok(());
            }
        }
        if !self.current.is_empty() {
            let full = std::mem::take(&mut self.current);
            self.completed.push(Arc::new(full));
        }

        if self.completed.len() >= MAX_BLOCKS_BEFORE_BLOCK_EXPANSION
            && self.block_bits < self.max_bits
        {
            self.rewrite_to_block_size(self.block_bits + 1)?;
            if self.current.capacity() > self.current.len() {
                return Ok(());
            }
            if !self.current.is_empty() && self.current.len() == self.current.capacity() {
                let full = std::mem::take(&mut self.current);
                self.completed.push(Arc::new(full));
            }
        }

        let required_size = 1usize << self.block_bits;
        self.current = self.allocate(required_size);
        debug_assert!(self.current.capacity() == required_size);
        Ok(())
    }

    /// Equivalent to `ByteBuffersDataOutput.rewriteToBlockSize(int)`
    /// (`ByteBuffersDataOutput.java:531-552`): every block is polled in order,
    /// copied to an output of the target block size and then handed to the
    /// reuse callback, whose failure propagates with the remaining blocks
    /// still held and the block size unchanged, as in Java.
    fn rewrite_to_block_size(&mut self, target_bits: usize) -> Result<()> {
        debug_assert!(target_bits <= self.max_bits);
        // `new ByteBuffersDataOutput(targetBlockBits, targetBlockBits,
        // blockAllocate, NO_REUSE)`.
        let mut cloned =
            Self::with_allocator_opt(target_bits, target_bits, self.block_allocate.clone(), None)?;
        // Java's `blocks` deque ends with the current block.
        if !self.current.is_empty() {
            let current = std::mem::take(&mut self.current);
            self.completed.push(Arc::new(current));
        }
        while !self.completed.is_empty() {
            let block = self.completed.remove(0);
            cloned.write_bytes(&block, 0, block.len())?;
            if let Some(reuse) = &self.block_reuse {
                reuse(unshare_block(block))?;
            }
        }
        debug_assert!(self.completed.is_empty());
        self.block_bits = target_bits;
        self.completed = cloned.completed;
        self.current = cloned.current;
        Ok(())
    }

    /// Writes a long string in chunks.
    ///
    /// `byte_len` is the number of UTF-8 bytes `s` encodes to, which the
    /// caller has already written as a VInt. As in Lucene, the only caller is
    /// the [`write_string`](DataOutput::write_string) override, which reaches
    /// here when the string does not fit in what is left of the current block.
    ///
    /// Lucene converts the string a window at a time so that the whole UTF-8
    /// form is never held at once, which is why it splits this out of
    /// `writeString`; a Rust `str` is already UTF-8, so its bytes are written
    /// directly, with the same result.
    ///
    /// Equivalent to the private
    /// `org.apache.lucene.store.ByteBuffersDataOutput#writeLongString`.
    ///
    /// # Errors
    ///
    /// Returns any error raised while writing.
    fn write_long_string(&mut self, byte_len: usize, s: &str) -> Result<()> {
        // PERF: Java converts the string a window of `MAX_CHARS_PER_WINDOW`
        // (1024) UTF-16 units at a time, each window kept whole on a surrogate pair,
        // so the concatenated windows are the string's UTF-8 form. A Rust
        // `str` already is that form: its bytes are written as they are,
        // instead of through a UTF-16 copy of the whole string and a window
        // buffer.
        self.write_bytes(s.as_bytes(), 0, byte_len)
    }
}

/// `DataOutput.writeVLong`'s `IllegalArgumentException("cannot write
/// negative vLong (got: " + i + ")")`, the trait default's message.
#[cold]
#[inline(never)]
fn negative_v_long(i: i64) -> LuceneError {
    LuceneError::illegal_argument(format!("cannot write negative vLong (got: {i})"))
}

impl Default for ByteBuffersDataOutput {
    fn default() -> Self {
        Self::new()
    }
}

impl DataOutput for ByteBuffersDataOutput {
    /// `ByteBuffersDataOutput.toString()` (`ByteBuffersDataOutput.java:360-364`),
    /// the [`Display`](std::fmt::Display) rendering.
    fn to_java_string(&self) -> String {
        self.to_string()
    }

    fn write_byte(&mut self, b: u8) -> Result<()> {
        if self.current.len() == self.current.capacity() {
            self.append_block()?;
        }
        self.current.push(b);
        Ok(())
    }

    /// The inherited final `DataOutput.writeVInt(int)` (`DataOutput.java:198-204`),
    /// the trait's default body.
    ///
    /// PERF (rmp #691, F22-5-10): restated here only to be inlined into the
    /// block-tree writer's and the postings writer's per-term encoding, as
    /// the JIT inlines the inherited method; the bytes written are the same.
    #[inline]
    fn write_v_int(&mut self, mut i: i32) -> Result<()> {
        while (i & !0x7F) != 0 {
            self.write_byte((0x80 | (i & 0x7F)) as u8)?;
            i = ((i as u32) >> 7) as i32;
        }
        self.write_byte(i as u8)
    }

    /// The inherited final `DataOutput.writeVLong(long)`
    /// (`DataOutput.java:236-241`), the trait's default body, its failure
    /// built out of line; see [`write_v_int`](Self::write_v_int).
    #[inline]
    fn write_v_long(&mut self, i: i64) -> Result<()> {
        if i < 0 {
            return Err(negative_v_long(i));
        }
        self.write_signed_v_long(i)
    }

    /// The inherited private `DataOutput.writeSignedVLong(long)`
    /// (`DataOutput.java:244-250`), the trait's default body; see
    /// [`write_v_int`](Self::write_v_int).
    #[inline]
    fn write_signed_v_long(&mut self, mut i: i64) -> Result<()> {
        while (i & !0x7F_i64) != 0 {
            self.write_byte((0x80 | (i & 0x7F_i64)) as u8)?;
            i = (i as u64 >> 7) as i64;
        }
        self.write_byte(i as u8)
    }

    /// Equivalent to `ByteBuffersDataOutput.writeBytes(byte[], int, int)`
    /// (`ByteBuffersDataOutput.java:193-205`): block by block, each
    /// `currentBlock.put(src, offset, chunk)` checking the source range (an
    /// `IndexOutOfBoundsException` after the earlier chunks were written).
    fn write_bytes(&mut self, b: &[u8], offset: usize, len: usize) -> Result<()> {
        let mut src_pos = offset;
        let mut remaining = len;
        while remaining > 0 {
            if self.current.len() == self.current.capacity() {
                self.append_block()?;
            }
            let space = self.current.capacity() - self.current.len();
            let chunk = remaining.min(space);
            if src_pos > b.len() || chunk > b.len() - src_pos {
                return Err(check_from_index_size_ioobe(
                    src_pos as i32,
                    chunk as i32,
                    b.len(),
                ));
            }
            self.current.extend_from_slice(&b[src_pos..src_pos + chunk]);
            src_pos += chunk;
            remaining -= chunk;
        }
        Ok(())
    }

    fn write_short(&mut self, i: i16) -> Result<()> {
        if self.current.capacity() - self.current.len() >= 2 {
            self.current.extend_from_slice(&i.to_le_bytes());
            Ok(())
        } else {
            self.write_byte(i as u8)?;
            self.write_byte((i >> 8) as u8)?;
            Ok(())
        }
    }

    fn write_int(&mut self, i: i32) -> Result<()> {
        if self.current.capacity() - self.current.len() >= 4 {
            self.current.extend_from_slice(&i.to_le_bytes());
            Ok(())
        } else {
            self.write_byte(i as u8)?;
            self.write_byte((i >> 8) as u8)?;
            self.write_byte((i >> 16) as u8)?;
            self.write_byte((i >> 24) as u8)?;
            Ok(())
        }
    }

    fn write_long(&mut self, i: i64) -> Result<()> {
        if self.current.capacity() - self.current.len() >= 8 {
            self.current.extend_from_slice(&i.to_le_bytes());
            Ok(())
        } else {
            self.write_int(i as i32)?;
            self.write_int((i >> 32) as i32)?;
            Ok(())
        }
    }

    /// Writes a string as a VInt length followed by UTF-8 bytes, copying it
    /// straight into the current block when it fits there.
    ///
    /// Java works the byte length out with `UnicodeUtil.calcUTF16toUTF8Length`
    /// because a Java string is UTF-16; a Rust `&str` is already UTF-8, so its
    /// `len()` is that same count and no conversion is needed on the fast path
    /// either. The bytes written are the ones
    /// [`DataOutput::write_string`] writes.
    ///
    /// Equivalent to
    /// `org.apache.lucene.store.ByteBuffersDataOutput#writeString`.
    fn write_string(&mut self, v: &str) -> Result<()> {
        let byte_len = v.len();
        // Fast path for short strings: the VInt length prefix is guaranteed to
        // be 1 byte. Java bounds the unknown byte count by `charCount * 3` and
        // backfills the length; here the byte count is known, and it is never
        // below the char count the limit applies to.
        if byte_len <= crate::util::unicode_util::MAX_CHARS_FOR_1_BYTE_VINT
            && self.current.capacity() - self.current.len() > byte_len
        {
            self.current.push(byte_len as u8);
            self.current.extend_from_slice(v.as_bytes());
            return Ok(());
        }
        self.write_v_int(byte_len as i32)?;
        if self.current.capacity() - self.current.len() >= byte_len {
            self.current.extend_from_slice(v.as_bytes());
            Ok(())
        } else {
            self.write_long_string(byte_len, v)
        }
    }

    fn copy_bytes(&mut self, input: &mut dyn DataInput, mut num_bytes: i64) -> Result<()> {
        // `assert numBytes >= 0 : "numBytes=" + numBytes`; a negative count
        // copies nothing, as Java's loop does.
        debug_assert!(num_bytes >= 0, "numBytes={}", num_bytes);
        while num_bytes > 0 {
            if self.current.len() == self.current.capacity() {
                self.append_block()?;
            }
            let space = self.current.capacity() - self.current.len();
            let chunk = (num_bytes as usize).min(space);
            let off = self.current.len();
            self.current.resize(off + chunk, 0);
            input.read_bytes(Some(&mut self.current), off, chunk)?;
            num_bytes -= chunk as i64;
        }
        Ok(())
    }
}

fn compute_block_size_bits_for(bytes: usize) -> usize {
    let threshold = bytes / MAX_BLOCKS_BEFORE_BLOCK_EXPANSION;
    let power_of_two = if threshold == 0 {
        0
    } else {
        BitUtil::next_highest_power_of_two_long(threshold as i64) as usize
    };
    if power_of_two == 0 {
        return DEFAULT_MIN_BITS_PER_BLOCK;
    }
    let block_bits = power_of_two.trailing_zeros() as usize;
    block_bits.clamp(DEFAULT_MIN_BITS_PER_BLOCK, DEFAULT_MAX_BITS_PER_BLOCK)
}

// -----------------------------------------------------------------------------
// ByteBuffersDirectory, ByteBuffersIndexInput, ByteBuffersIndexOutput
// -----------------------------------------------------------------------------

/// A function that converts a [`ByteBuffersDataOutput`] into an [`IndexInput`]
/// for a given file name.
///
/// This is the Rust equivalent of Lucene's
/// `BiFunction<String, ByteBuffersDataOutput, IndexInput>` output-to-input
/// strategy used by [`ByteBuffersDirectory`]. `None` is Java's `null`: the
/// file keeps no content, and opening it fails as if it were still being
/// written (`ByteBuffersDirectory.java:241-248`), which is what
/// `NRTCachingDirectory`'s strategy returns for a file deleted before its
/// output closed (`NRTCachingDirectory.java:79-81`). An error is whatever the
/// function raises, which the closing output propagates.
pub type OutputToInputFn = Arc<
    dyn Fn(&str, &ByteBuffersDataOutput) -> Result<Option<Box<dyn IndexInput + Send>>>
        + Send
        + Sync,
>;

/// A function that supplies fresh [`ByteBuffersDataOutput`] instances.
///
/// Equivalent to `Supplier<ByteBuffersDataOutput>` in Lucene's
/// `ByteBuffersDirectory`.
pub type BbOutputSupplierFn = Arc<dyn Fn() -> ByteBuffersDataOutput + Send + Sync>;

/// In-memory heap directory that stores files as lists of byte buffers.
///
/// Equivalent to `org.apache.lucene.store.ByteBuffersDirectory`. Files are
/// written through [`ByteBuffersIndexOutput`] and read back through
/// [`ByteBuffersIndexInput`].
pub struct ByteBuffersDirectory {
    /// The `BaseDirectory` state this class extends
    /// (`ByteBuffersDirectory.java:50`).
    base: BaseDirectory,
    files: Mutex<HashMap<String, Arc<FileEntry>>>,
    temp_counter: AtomicU64,
    output_to_input: OutputToInputFn,
    bb_output_supplier: BbOutputSupplierFn,
}

/// An entry describing a single file stored in a [`ByteBuffersDirectory`].
struct FileEntry {
    file_name: String,
    content: Mutex<Option<Box<dyn IndexInput + Send>>>,
    cached_length: AtomicI64,
}

impl FileEntry {
    fn new(file_name: String) -> Self {
        Self {
            file_name,
            content: Mutex::new(None),
            cached_length: AtomicI64::new(0),
        }
    }

    fn create_output(
        self_arc: Arc<Self>,
        output_to_input: &OutputToInputFn,
        bb_output_supplier: &BbOutputSupplierFn,
    ) -> Result<ByteBuffersIndexOutput> {
        let delegate = bb_output_supplier();
        let resource_description =
            format!("ByteBuffersDirectory output (file={})", self_arc.file_name);
        let file_name = self_arc.file_name.clone();
        let output_to_input = Arc::clone(output_to_input);
        let entry_for_close = Arc::clone(&self_arc);
        // `content = outputToInput.apply(fileName, output); cachedLength =
        // output.size();` (`ByteBuffersDirectory.java:264-267`): a failure of
        // the conversion leaves both unset and reaches the output's `close()`.
        let on_close: Option<ByteBuffersOnClose> =
            Some(Box::new(move |mut output: ByteBuffersDataOutput| {
                // PERF: the closed output is not written again, so its last
                // block can be viewed rather than copied by the strategy's
                // `to_data_input` (`ByteBuffersDataOutput.java:236-247`).
                output.share_current_block();
                let input = output_to_input(&file_name, &output)?;
                let mut content = entry_for_close
                    .content
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *content = input;
                entry_for_close
                    .cached_length
                    .store(output.size() as i64, Ordering::Release);
                Ok(())
            }));
        Ok(ByteBuffersIndexOutput::with_checksum(
            delegate,
            resource_description,
            self_arc.file_name.clone(),
            Some(crc32fast::Hasher::new()),
            on_close,
        ))
    }

    fn length(&self) -> i64 {
        self.cached_length.load(Ordering::Acquire)
    }

    fn open_input(&self) -> Result<Box<dyn IndexInput>> {
        let content = self
            .content
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let input = content.as_ref().ok_or_else(|| {
            // `new AccessDeniedException("Can't open a file still open for
            // writing: " + fileName)` (`ByteBuffersDirectory.java:244`).
            LuceneError::from(LuceneErrorKind::Io(nio::access_denied_exception(format!(
                "Can't open a file still open for writing: {}",
                self.file_name
            ))))
        })?;
        input.clone_input()
    }
}

impl ByteBuffersDirectory {
    /// Creates a new directory using a [`SingleInstanceLockFactory`].
    ///
    /// Equivalent to `ByteBuffersDirectory()` (`ByteBuffersDirectory.java:106-108`).
    pub fn new() -> Self {
        Self::with_lock_factory(Box::new(SingleInstanceLockFactory::new()))
    }

    /// Creates a new directory using the given lock factory and the default
    /// many-buffer output-to-input strategy.
    pub fn with_lock_factory(lock_factory: Box<dyn LockFactory>) -> Self {
        Self::with_config(
            lock_factory,
            Arc::new(ByteBuffersDataOutput::new),
            output_as_many_buffers(),
        )
    }

    /// Creates a new directory with full control over output buffering and the
    /// output-to-input conversion strategy.
    ///
    /// Equivalent to `ByteBuffersDirectory(LockFactory, Supplier, BiFunction)`
    /// (`ByteBuffersDirectory.java:114-121`), which passes the lock factory to
    /// `super(factory)`.
    pub fn with_config(
        lock_factory: Box<dyn LockFactory>,
        bb_output_supplier: BbOutputSupplierFn,
        output_to_input: OutputToInputFn,
    ) -> Self {
        Self {
            base: BaseDirectory::new(lock_factory),
            files: Mutex::new(HashMap::new()),
            temp_counter: AtomicU64::new(0),
            output_to_input,
            bb_output_supplier,
        }
    }

    /// Returns `true` if the named file exists in this directory.
    pub fn file_exists(&self, name: &str) -> Result<bool> {
        self.ensure_open()?;
        let files = self
            .files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(files.contains_key(name))
    }

    /// Returns the lock factory configured for this directory, the
    /// `lockFactory` it inherits from `BaseDirectory`.
    pub fn lock_factory(&self) -> &dyn LockFactory {
        self.base.lock_factory()
    }
}

impl Default for ByteBuffersDirectory {
    fn default() -> Self {
        Self::new()
    }
}

impl Directory for ByteBuffersDirectory {
    /// This directory, for a caller that tests its class (Java's
    /// `getClass()` and `instanceof`).
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn list_all(&self) -> Result<Vec<String>> {
        self.ensure_open()?;
        let files = self
            .files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names: Vec<String> = files.keys().cloned().collect();
        names.sort();
        Ok(names)
    }

    fn delete_file(&self, name: &str) -> Result<()> {
        self.ensure_open()?;
        let mut files = self
            .files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if files.remove(name).is_none() {
            // `new NoSuchFileException(name)` (`ByteBuffersDirectory.java:134`).
            return Err(LuceneError::from(LuceneErrorKind::Io(
                nio::no_such_file_exception(name),
            )));
        }
        Ok(())
    }

    fn file_length(&self, name: &str) -> Result<i64> {
        self.ensure_open()?;
        let files = self
            .files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // `new NoSuchFileException(name)` (`ByteBuffersDirectory.java:143`).
        let entry = files.get(name).ok_or_else(|| {
            LuceneError::from(LuceneErrorKind::Io(nio::no_such_file_exception(name)))
        })?;
        Ok(entry.length())
    }

    fn create_output(&self, name: &str, _context: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        self.ensure_open()?;
        let entry = Arc::new(FileEntry::new(name.to_string()));
        {
            let mut files = self
                .files
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if files.contains_key(name) {
                // `new FileAlreadyExistsException("File already exists: " +
                // name)` (`ByteBuffersDirectory.java:159`).
                return Err(LuceneError::from(LuceneErrorKind::Io(
                    nio::file_already_exists_exception(format!("File already exists: {name}")),
                )));
            }
            files.insert(name.to_string(), Arc::clone(&entry));
        }
        Ok(Box::new(FileEntry::create_output(
            entry,
            &self.output_to_input,
            &self.bb_output_supplier,
        )?))
    }

    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        _context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        self.ensure_open()?;
        loop {
            let counter = self.temp_counter.fetch_add(1, Ordering::SeqCst);
            let name = Self::get_temp_file_name(prefix, suffix, counter);
            let entry = Arc::new(FileEntry::new(name.clone()));
            let mut files = self
                .files
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if files.insert(name.clone(), Arc::clone(&entry)).is_none() {
                return Ok(Box::new(FileEntry::create_output(
                    entry,
                    &self.output_to_input,
                    &self.bb_output_supplier,
                )?));
            }
        }
    }

    fn sync(&self, _names: &[&str]) -> Result<()> {
        self.ensure_open()?;
        Ok(())
    }

    fn sync_metadata(&self) -> Result<()> {
        self.ensure_open()?;
        Ok(())
    }

    fn rename(&self, source: &str, dest: &str) -> Result<()> {
        self.ensure_open()?;
        let mut files = self
            .files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // `new NoSuchFileException(source)` and `new
        // FileAlreadyExistsException(dest)` (`ByteBuffersDirectory.java:183-186`).
        let source_entry = files.get(source).cloned().ok_or_else(|| {
            LuceneError::from(LuceneErrorKind::Io(nio::no_such_file_exception(source)))
        })?;
        if files.contains_key(dest) {
            return Err(LuceneError::from(LuceneErrorKind::Io(
                nio::file_already_exists_exception(dest),
            )));
        }
        files.insert(dest.to_string(), source_entry);
        if files.remove(source).is_none() {
            return Err(LuceneError::illegal_state(format!(
                "File was unexpectedly replaced: {source}"
            )));
        }
        Ok(())
    }

    fn open_input(&self, name: &str, _context: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
        self.ensure_open()?;
        let files = self
            .files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // `new NoSuchFileException(name)` (`ByteBuffersDirectory.java:209`).
        let entry = files.get(name).ok_or_else(|| {
            LuceneError::from(LuceneErrorKind::Io(nio::no_such_file_exception(name)))
        })?;
        entry.open_input()
    }

    /// The final `BaseDirectory.obtainLock(String)` this class inherits
    /// (`BaseDirectory.java:42-45`).
    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
        self.base.obtain_lock(self, name)
    }

    /// Equivalent to `ByteBuffersDirectory.close()`
    /// (`ByteBuffersDirectory.java:216-219`): `isOpen = false;
    /// files.clear();`.
    fn close(&self) -> Result<()> {
        self.base.set_open(false);
        self.files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        Ok(())
    }

    /// Equivalent to `ByteBuffersDirectory.getPendingDeletions()`
    /// (`ByteBuffersDirectory.java:221-224`): `Collections.emptySet()`, with
    /// no `ensureOpen`, so a closed directory answers it too.
    fn get_pending_deletions(&self) -> Result<HashSet<String>> {
        Ok(HashSet::new())
    }

    /// The final `BaseDirectory.ensureOpen()` this class inherits
    /// (`BaseDirectory.java:47-52`).
    fn ensure_open(&self) -> Result<()> {
        self.base.ensure_open()
    }

    /// The `BaseDirectory.toString()` this class inherits
    /// (`BaseDirectory.java:55-57`).
    fn directory_to_string(&self) -> String {
        self.base.directory_to_string(self)
    }
}

impl std::fmt::Debug for ByteBuffersDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ByteBuffersDirectory")
            .field("is_open", &self.base.is_open())
            .finish()
    }
}

impl std::fmt::Display for ByteBuffersDirectory {
    /// Port of the `toString()` it inherits from `BaseDirectory`, which
    /// [`Directory::directory_to_string`] renders.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.directory_to_string())
    }
}

/// Default output-to-input strategy that keeps the multi-buffer layout produced
/// by [`ByteBuffersDataOutput::to_data_input`].
///
/// Equivalent to `ByteBuffersDirectory.OUTPUT_AS_MANY_BUFFERS`.
pub fn output_as_many_buffers() -> OutputToInputFn {
    Arc::new(|file_name: &str, output: &ByteBuffersDataOutput| {
        let data_input = output.to_data_input()?;
        // `String.format("%s (file=%s, buffers=%s)", ..., dataInput.toString())`
        // (`ByteBuffersDirectory.java:54-60`): the input's `toString()`, which
        // its `Display` ports.
        let desc = format!(
            "ByteBuffersIndexInput (file={}, buffers={})",
            file_name, data_input
        );
        Ok(Some(
            Box::new(ByteBuffersIndexInput::new(data_input, desc)) as Box<dyn IndexInput + Send>
        ))
    })
}

/// Output-to-input strategy that copies the output into one contiguous buffer.
///
/// Equivalent to `ByteBuffersDirectory.OUTPUT_AS_ONE_BUFFER`.
pub fn output_as_one_buffer() -> OutputToInputFn {
    Arc::new(|file_name: &str, output: &ByteBuffersDataOutput| {
        let bytes = output.to_array_copy()?;
        let data_input = ByteBuffersDataInput::new(vec![bytes])?;
        // `dataInput.toString()` (`ByteBuffersDirectory.java:70-76`), as above.
        let desc = format!(
            "ByteBuffersIndexInput (file={}, buffers={})",
            file_name, data_input
        );
        Ok(Some(
            Box::new(ByteBuffersIndexInput::new(data_input, desc)) as Box<dyn IndexInput + Send>
        ))
    })
}

/// Alias for [`output_as_one_buffer`], matching Lucene's
/// `OUTPUT_AS_BYTE_ARRAY` name.
pub fn output_as_byte_array() -> OutputToInputFn {
    output_as_one_buffer()
}

/// An [`IndexInput`] (and [`RandomAccessInput`]) backed by a
/// [`ByteBuffersDataInput`].
///
/// Equivalent to `org.apache.lucene.store.ByteBuffersIndexInput`.
pub struct ByteBuffersIndexInput {
    input: Option<ByteBuffersDataInput>,
    resource_description: String,
}

impl ByteBuffersIndexInput {
    /// Creates a new input wrapping `input` with the given resource description.
    pub fn new(input: ByteBuffersDataInput, resource_description: impl Into<String>) -> Self {
        Self {
            input: Some(input),
            resource_description: resource_description.into(),
        }
    }

    fn ensure_open(&self) -> Result<()> {
        if self.input.is_none() {
            return Err(LuceneError::already_closed("Already closed.".to_string()));
        }
        Ok(())
    }

    fn input(&self) -> Result<&ByteBuffersDataInput> {
        self.ensure_open()?;
        Ok(self
            .input
            .as_ref()
            .expect("INVARIANT: ensure_open checked the input is present"))
    }

    fn input_mut(&mut self) -> Result<&mut ByteBuffersDataInput> {
        self.ensure_open()?;
        Ok(self
            .input
            .as_mut()
            .expect("INVARIANT: ensure_open checked the input is present"))
    }
}

impl DataInput for ByteBuffersIndexInput {
    fn try_read_group_vint(&mut self, dst: &mut [i32], offset: usize) -> Result<bool> {
        crate::util::GroupVIntUtil::read_group_vint_random_access(self, dst, offset)
    }

    /// `IndexInput.toString()` returns the resource description.
    fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(crate::store::IndexInput::resource_description(self))
    }

    fn read_byte(&mut self) -> Result<u8> {
        self.input_mut()?.read_byte()
    }

    fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
        self.input_mut()?.read_bytes(b, offset, len)
    }

    fn read_bytes_out_of_range(&mut self, b: &mut [u8], offset: i32, len: i32) -> Result<()> {
        self.input_mut()?.read_bytes_out_of_range(b, offset, len)
    }

    fn read_bytes_buffered(
        &mut self,
        b: Option<&mut [u8]>,
        offset: usize,
        len: usize,
        use_buffer: bool,
    ) -> Result<()> {
        self.input_mut()?
            .read_bytes_buffered(b, offset, len, use_buffer)
    }

    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
        self.input_mut()?.skip_bytes(num_bytes)
    }

    fn read_short(&mut self) -> Result<i16> {
        self.input_mut()?.read_short()
    }

    fn read_int(&mut self) -> Result<i32> {
        self.input_mut()?.read_int()
    }

    fn read_v_int(&mut self) -> Result<i32> {
        self.input_mut()?.read_v_int()
    }

    fn read_z_int(&mut self) -> Result<i32> {
        self.input_mut()?.read_z_int()
    }

    fn read_long(&mut self) -> Result<i64> {
        self.input_mut()?.read_long()
    }

    fn read_v_long(&mut self) -> Result<i64> {
        self.input_mut()?.read_v_long()
    }

    fn read_z_long(&mut self) -> Result<i64> {
        self.input_mut()?.read_z_long()
    }

    fn read_string(&mut self) -> Result<String> {
        self.input_mut()?.read_string()
    }

    fn read_map_of_strings(&mut self) -> Result<JavaStringMap> {
        self.input_mut()?.read_map_of_strings()
    }

    fn read_set_of_strings(&mut self) -> Result<JavaStringSet> {
        self.input_mut()?.read_set_of_strings()
    }

    /// `ByteBuffersIndexInput` inherits `DataInput.readInts`, which checks the
    /// range before the first `readInt` finds the input closed.
    fn read_ints(&mut self, dst: Option<&mut [i32]>, offset: usize, length: usize) -> Result<()> {
        let dst = require_array(dst)?;
        check_from_index_size(offset, length, dst.len())?;
        if length == 0 {
            return Ok(());
        }
        self.input_mut()?.read_ints(Some(dst), offset, length)
    }

    fn read_longs(&mut self, dst: Option<&mut [i64]>, offset: usize, length: usize) -> Result<()> {
        self.input_mut()?.read_longs(dst, offset, length)
    }

    fn read_floats(&mut self, dst: Option<&mut [f32]>, offset: usize, length: usize) -> Result<()> {
        self.input_mut()?.read_floats(dst, offset, length)
    }

    fn read_doubles(&mut self, dst: &mut [f64], offset: usize, length: usize) -> Result<()> {
        self.input_mut()?.read_doubles(dst, offset, length)
    }
}

impl IndexInput for ByteBuffersIndexInput {
    fn close(&mut self) -> Result<()> {
        self.input = None;
        Ok(())
    }

    /// Equivalent to `ByteBuffersIndexInput.getFilePointer()`:
    /// `ensureOpen()`, then `in.position()`.
    fn file_pointer(&self) -> Result<i64> {
        Ok(self.input()?.position() as i64)
    }

    /// Equivalent to `ByteBuffersIndexInput.length()`: `ensureOpen()`, then
    /// `in.length()`.
    ///
    /// # Panics
    ///
    /// Throws `AlreadyClosedException("Already closed.")` on a closed input,
    /// unchecked in Java and raised here as a panic of that class.
    fn length(&self) -> i64 {
        match &self.input {
            Some(input) => input.length() as i64,
            None => java_nio_file::throw_unchecked(
                "org.apache.lucene.store.AlreadyClosedException",
                Some("Already closed."),
            ),
        }
    }

    /// Equivalent to `ByteBuffersIndexInput.seek(long)`: `ensureOpen()`, then
    /// `in.seek(pos)`, which stores a negative position for the next read to
    /// answer for.
    fn seek(&mut self, pos: i64) -> Result<()> {
        self.input_mut()?.seek_long(pos)
    }

    fn slice(
        &self,
        slice_description: &str,
        offset: i64,
        length: i64,
    ) -> Result<Box<dyn IndexInput>> {
        let input = self.input()?;
        // `in.slice(offset, length)`: `(length | offset) < 0` is the same
        // out-of-bounds `IllegalArgumentException` as a range past the end.
        if (length | offset) < 0 {
            return Err(input.slice_out_of_bounds(offset, length));
        }
        let sliced = input.slice(offset as usize, length as usize)?;
        let desc = format!(
            "(sliced) offset={}, length={} {} [slice={}]",
            offset, length, self.resource_description, slice_description
        );
        Ok(Box::new(ByteBuffersIndexInput::new(sliced, desc)))
    }

    fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
        let input = self.input()?;
        let cloned_input = input.slice(0, input.length())?;
        let mut cloned = ByteBuffersIndexInput::new(
            cloned_input,
            format!("(clone of) {}", self.resource_description),
        );
        cloned.seek(self.file_pointer()?)?;
        Ok(Box::new(cloned))
    }

    fn resource_description(&self) -> &str {
        &self.resource_description
    }

    fn random_access_slice(&self, offset: i64, length: i64) -> Result<Box<dyn RandomAccessInput>> {
        let input = self.input()?;
        // `in.slice(offset, length)`: `(length | offset) < 0` is the same
        // out-of-bounds `IllegalArgumentException` as a range past the end.
        if (length | offset) < 0 {
            return Err(input.slice_out_of_bounds(offset, length));
        }
        let sliced = input.slice(offset as usize, length as usize)?;
        let desc = format!(
            "(sliced) offset={}, length={} {} [slice={}]",
            offset, length, self.resource_description, ""
        );
        Ok(Box::new(ByteBuffersIndexInput::new(sliced, desc)))
    }
}

impl RandomAccessInput for ByteBuffersIndexInput {
    fn read_byte_at(&mut self, pos: i64) -> Result<u8> {
        self.input()?.read_byte_at(pos as usize)
    }

    fn read_bytes_at(
        &mut self,
        pos: i64,
        bytes: &mut [u8],
        offset: usize,
        len: usize,
    ) -> Result<()> {
        self.input()?
            .read_bytes_at(pos as usize, bytes, offset, len)
    }

    fn read_short_at(&mut self, pos: i64) -> Result<i16> {
        self.input()?.read_short_at(pos as usize)
    }

    fn read_int_at(&mut self, pos: i64) -> Result<i32> {
        self.input()?.read_int_at(pos as usize)
    }

    fn read_long_at(&mut self, pos: i64) -> Result<i64> {
        self.input()?.read_long_at(pos as usize)
    }
}

impl std::fmt::Debug for ByteBuffersIndexInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ByteBuffersIndexInput")
            .field("resource_description", &self.resource_description)
            .field("closed", &self.input.is_none())
            .finish()
    }
}

/// An [`IndexOutput`] writing to a [`ByteBuffersDataOutput`].
///
/// Equivalent to `org.apache.lucene.store.ByteBuffersIndexOutput`.
pub struct ByteBuffersIndexOutput {
    delegate: Option<ByteBuffersDataOutput>,
    checksum: Option<crc32fast::Hasher>,
    last_checksum_position: AtomicI64,
    last_checksum: AtomicI64,
    on_close: Option<ByteBuffersOnClose>,
    resource_description: String,
    name: String,
}

/// The callback a [`ByteBuffersIndexOutput`] hands its buffered content to
/// when it closes.
///
/// Equivalent to the `Consumer<ByteBuffersDataOutput> onClose` of
/// `ByteBuffersIndexOutput`; an error it returns is what the Java consumer
/// throws, which `close()` propagates (`ByteBuffersIndexOutput.java:55-63`).
pub type ByteBuffersOnClose = Box<dyn FnOnce(ByteBuffersDataOutput) -> Result<()> + Send + Sync>;

impl ByteBuffersIndexOutput {
    /// Creates a new output with the default CRC-32 checksum and no close callback.
    pub fn new(
        delegate: ByteBuffersDataOutput,
        resource_description: impl Into<String>,
        name: impl Into<String>,
    ) -> Self {
        Self::with_checksum(
            delegate,
            resource_description,
            name,
            Some(crc32fast::Hasher::new()),
            None,
        )
    }

    /// Creates a new output with an optional checksum and close callback.
    pub fn with_checksum(
        delegate: ByteBuffersDataOutput,
        resource_description: impl Into<String>,
        name: impl Into<String>,
        checksum: Option<crc32fast::Hasher>,
        on_close: Option<ByteBuffersOnClose>,
    ) -> Self {
        Self {
            delegate: Some(delegate),
            checksum,
            last_checksum_position: AtomicI64::new(0),
            last_checksum: AtomicI64::new(0),
            on_close,
            resource_description: resource_description.into(),
            name: name.into(),
        }
    }

    fn ensure_open(&self) -> Result<()> {
        if self.delegate.is_none() {
            return Err(LuceneError::already_closed("Already closed.".to_string()));
        }
        Ok(())
    }

    fn delegate(&self) -> Result<&ByteBuffersDataOutput> {
        self.ensure_open()?;
        Ok(self
            .delegate
            .as_ref()
            .expect("INVARIANT: ensure_open checked the delegate is present"))
    }

    fn delegate_mut(&mut self) -> Result<&mut ByteBuffersDataOutput> {
        self.ensure_open()?;
        Ok(self
            .delegate
            .as_mut()
            .expect("INVARIANT: ensure_open checked the delegate is present"))
    }

    /// Returns a contiguous copy of the bytes written so far.
    pub fn to_array_copy(&self) -> Result<Vec<u8>> {
        self.delegate()?.to_array_copy()
    }
}

impl DataOutput for ByteBuffersIndexOutput {
    /// `IndexOutput.toString()`: the resource description
    /// (`IndexOutput.java:73-75`).
    fn to_java_string(&self) -> String {
        self.resource_description().to_string()
    }

    fn write_byte(&mut self, b: u8) -> Result<()> {
        self.delegate_mut()?.write_byte(b)
    }

    fn write_bytes(&mut self, b: &[u8], offset: usize, len: usize) -> Result<()> {
        self.delegate_mut()?.write_bytes(b, offset, len)
    }

    fn write_short(&mut self, i: i16) -> Result<()> {
        self.delegate_mut()?.write_short(i)
    }

    fn write_int(&mut self, i: i32) -> Result<()> {
        self.delegate_mut()?.write_int(i)
    }

    fn write_v_int(&mut self, i: i32) -> Result<()> {
        self.delegate_mut()?.write_v_int(i)
    }

    fn write_z_int(&mut self, i: i32) -> Result<()> {
        self.delegate_mut()?.write_z_int(i)
    }

    fn write_long(&mut self, i: i64) -> Result<()> {
        self.delegate_mut()?.write_long(i)
    }

    fn write_v_long(&mut self, i: i64) -> Result<()> {
        self.delegate_mut()?.write_v_long(i)
    }

    fn write_z_long(&mut self, i: i64) -> Result<()> {
        self.delegate_mut()?.write_z_long(i)
    }

    fn write_float(&mut self, v: f32) -> Result<()> {
        self.delegate_mut()?.write_float(v)
    }

    fn write_double(&mut self, v: f64) -> Result<()> {
        self.delegate_mut()?.write_double(v)
    }

    fn write_string(&mut self, s: &str) -> Result<()> {
        self.delegate_mut()?.write_string(s)
    }

    fn write_map_of_strings(&mut self, map: &dyn JavaOrderedMap) -> Result<()> {
        self.delegate_mut()?.write_map_of_strings(map)
    }

    fn write_set_of_strings(&mut self, set: &dyn JavaOrderedSet) -> Result<()> {
        self.delegate_mut()?.write_set_of_strings(set)
    }

    fn write_ints(&mut self, src: &[i32], offset: usize, length: usize) -> Result<()> {
        self.delegate_mut()?.write_ints(src, offset, length)
    }

    fn write_longs(&mut self, src: &[i64], offset: usize, length: usize) -> Result<()> {
        self.delegate_mut()?.write_longs(src, offset, length)
    }

    fn write_floats(&mut self, src: &[f32], offset: usize, length: usize) -> Result<()> {
        self.delegate_mut()?.write_floats(src, offset, length)
    }

    fn write_doubles(&mut self, src: &[f64], offset: usize, length: usize) -> Result<()> {
        self.delegate_mut()?.write_doubles(src, offset, length)
    }

    fn copy_bytes(&mut self, input: &mut dyn DataInput, num_bytes: i64) -> Result<()> {
        self.delegate_mut()?.copy_bytes(input, num_bytes)
    }
}

impl IndexOutput for ByteBuffersIndexOutput {
    fn close(&mut self) -> Result<()> {
        let delegate = self.delegate.take();
        if let (Some(local), Some(on_close)) = (delegate, self.on_close.take()) {
            on_close(local)?;
        }
        Ok(())
    }

    /// # Panics
    ///
    /// With Java's `AlreadyClosedException` ("Already closed.") once the
    /// output is closed: `getFilePointer()` declares no checked exception.
    fn file_pointer(&self) -> i64 {
        match &self.delegate {
            Some(delegate) => delegate.size() as i64,
            None => crate::store::java_nio_file::throw_unchecked(
                "org.apache.lucene.store.AlreadyClosedException",
                Some("Already closed."),
            ),
        }
    }

    fn checksum(&self) -> Result<i64> {
        let delegate = self.delegate()?;
        let hasher = self.checksum.as_ref().ok_or_else(|| {
            LuceneError::from(LuceneErrorKind::Io(io::Error::other(format!(
                "This index output has no checksum computing ability: {}",
                self.resource_description
            ))))
        })?;
        let current_size = delegate.size() as i64;
        let last_pos = self.last_checksum_position.load(Ordering::Relaxed);
        if last_pos != current_size {
            let mut digest = hasher.clone();
            digest.reset();
            for block in delegate.to_buffer_list() {
                digest.update(block);
            }
            let checksum = digest.finalize() as i64;
            self.last_checksum_position
                .store(current_size, Ordering::Relaxed);
            self.last_checksum.store(checksum, Ordering::Relaxed);
        }
        Ok(self.last_checksum.load(Ordering::Relaxed))
    }

    fn resource_description(&self) -> &str {
        &self.resource_description
    }

    fn name(&self) -> &str {
        &self.name
    }
}

impl std::fmt::Debug for ByteBuffersIndexOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ByteBuffersIndexOutput")
            .field("resource_description", &self.resource_description)
            .field("closed", &self.delegate.is_none())
            .finish()
    }
}

// -----------------------------------------------------------------------------
// OutputStreamIndexOutput and FSIndexOutput
// -----------------------------------------------------------------------------

/// Maximum chunk size for [`FSIndexOutput`].
///
/// Equivalent to `org.apache.lucene.store.FSIndexOutput.CHUNK_SIZE` in Lucene
/// 10.6.1. Writes to the underlying file are broken into chunks of this size.
const FS_INDEX_OUTPUT_CHUNK_SIZE: usize = 8192;

/// Minimum buffer size for [`OutputStreamIndexOutput`].
///
/// Equivalent to `org.apache.lucene.store.OutputStreamIndexOutput`'s constructor
/// validation (`bufferSize >= Long.BYTES`).
const OUTPUT_STREAM_MIN_BUFFER_SIZE: usize = 8;

/// A [`Write`] adapter that breaks every write into chunks of at most
/// `chunk_size` bytes.
///
/// Equivalent to the anonymous `FilterOutputStream` used by
/// `org.apache.lucene.store.FSIndexOutput` in Lucene 10.6.1. This avoids
/// issues with very large single writes on some platforms/filesystems.
struct ChunkedOutput<W: Write> {
    inner: W,
    chunk_size: usize,
}

impl<W: Write> ChunkedOutput<W> {
    /// Creates a chunked writer over `inner` using the given chunk size.
    fn new(inner: W, chunk_size: usize) -> Self {
        Self { inner, chunk_size }
    }
}

impl<W: Write> Write for ChunkedOutput<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let end = buf.len().min(self.chunk_size);
        self.inner.write(&buf[..end])
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        for chunk in buf.chunks(self.chunk_size) {
            self.inner.write_all(chunk)?;
        }
        Ok(())
    }
}

/// Buffered [`IndexOutput`] that writes to any [`Write`] stream.
///
/// Equivalent to `org.apache.lucene.store.OutputStreamIndexOutput`. Writes are
/// buffered and a CRC-32 checksum is computed over all bytes written.
pub struct OutputStreamIndexOutput<W: Write + Send + Sync> {
    name: String,
    resource_description: String,
    /// `os`: Java's `XBufferedOutputStream` over a `CheckedOutputStream(out,
    /// crc)` (`OutputStreamIndexOutput.java:44-50`). The checksum is taken
    /// below the buffer, on the bytes the buffer passes down, as in Java.
    ///
    /// PERF (rmp #679): a write is one buffer copy; the CRC runs over whole
    /// buffered chunks instead of a second per-write copy into a
    /// [`BufferedChecksum`].
    out: io::BufWriter<CheckedWriter<W>>,
    bytes_written: i64,
    flushed_on_close: bool,
    /// `DataOutput.copyBuffer`.
    copy_buffer: CopyBuffer,
}

impl<W: Write + Send + Sync> OutputStreamIndexOutput<W> {
    /// Creates a new output over `out` with the given buffer size.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] if `buffer_size` is smaller than
    /// `OUTPUT_STREAM_MIN_BUFFER_SIZE`.
    pub fn new(
        resource_description: impl Into<String>,
        name: impl Into<String>,
        out: W,
        buffer_size: usize,
    ) -> Result<Self> {
        if buffer_size < OUTPUT_STREAM_MIN_BUFFER_SIZE {
            return Err(LuceneError::illegal_argument(format!(
                "Buffer size too small, need: {OUTPUT_STREAM_MIN_BUFFER_SIZE}"
            )));
        }
        Ok(Self {
            name: name.into(),
            resource_description: resource_description.into(),
            out: io::BufWriter::with_capacity(
                buffer_size,
                CheckedWriter {
                    inner: out,
                    crc: crc32fast::Hasher::new(),
                },
            ),
            bytes_written: 0,
            flushed_on_close: false,
            copy_buffer: CopyBuffer::default(),
        })
    }
}

impl<W: Write + Send + Sync> DataOutput for OutputStreamIndexOutput<W> {
    /// `IndexOutput.toString()`: the resource description
    /// (`IndexOutput.java:73-75`).
    fn to_java_string(&self) -> String {
        self.resource_description().to_string()
    }

    /// `DataOutput.copyBytes(DataInput, long)` through this output's own
    /// `copyBuffer` (`DataOutput.java:281-293`).
    fn copy_bytes(&mut self, input: &mut dyn DataInput, num_bytes: i64) -> Result<()> {
        // PERF: one buffer per output, as Java's, not one per call.
        let mut buffer = self.copy_buffer.take();
        let result = copy_bytes_through(self, &mut buffer, input, num_bytes);
        self.copy_buffer.restore(buffer);
        result
    }

    fn write_byte(&mut self, b: u8) -> Result<()> {
        self.out.write_all(&[b]).map_err(LuceneError::from)?;
        self.bytes_written += 1;
        Ok(())
    }

    /// Equivalent to `OutputStreamIndexOutput.writeBytes(byte[], int, int)`:
    /// `os.write(b, offset, length)` through the `CheckedOutputStream` over a
    /// `BufferedOutputStream`, whose `System.arraycopy` into its buffer throws
    /// `ArrayIndexOutOfBoundsException` for a source range that does not fit
    /// (a length at least the buffer size goes to the underlying stream,
    /// whose range check throws `IndexOutOfBoundsException`).
    fn write_bytes(&mut self, b: &[u8], offset: usize, len: usize) -> Result<()> {
        if offset > b.len() || len > b.len() - offset {
            if len >= self.out.capacity() {
                return Err(index_out_of_bounds_no_message());
            }
            return Err(LuceneError::unchecked(
                "java.lang.ArrayIndexOutOfBoundsException",
                format!(
                    "arraycopy: last source index {} out of bounds for byte[{}]",
                    offset as u64 + len as u64,
                    b.len()
                ),
            ));
        }
        let end = offset + len;
        self.out
            .write_all(&b[offset..end])
            .map_err(LuceneError::from)?;
        self.bytes_written += len as i64;
        Ok(())
    }

    fn write_short(&mut self, i: i16) -> Result<()> {
        let mut buf = [0u8; 2];
        buf[0] = i as u8;
        buf[1] = (i >> 8) as u8;
        self.out.write_all(&buf).map_err(LuceneError::from)?;
        self.bytes_written += 2;
        Ok(())
    }

    fn write_int(&mut self, i: i32) -> Result<()> {
        let mut buf = [0u8; 4];
        buf[0] = i as u8;
        buf[1] = (i >> 8) as u8;
        buf[2] = (i >> 16) as u8;
        buf[3] = (i >> 24) as u8;
        self.out.write_all(&buf).map_err(LuceneError::from)?;
        self.bytes_written += 4;
        Ok(())
    }

    fn write_long(&mut self, i: i64) -> Result<()> {
        let mut buf = [0u8; 8];
        buf[0] = i as u8;
        buf[1] = (i >> 8) as u8;
        buf[2] = (i >> 16) as u8;
        buf[3] = (i >> 24) as u8;
        buf[4] = (i >> 32) as u8;
        buf[5] = (i >> 40) as u8;
        buf[6] = (i >> 48) as u8;
        buf[7] = (i >> 56) as u8;
        self.out.write_all(&buf).map_err(LuceneError::from)?;
        self.bytes_written += 8;
        Ok(())
    }
}

impl<W: Write + Send + Sync> IndexOutput for OutputStreamIndexOutput<W> {
    fn close(&mut self) -> Result<()> {
        if !self.flushed_on_close {
            self.flushed_on_close = true;
            self.out.flush().map_err(LuceneError::from)?;
        }
        Ok(())
    }

    fn file_pointer(&self) -> i64 {
        self.bytes_written
    }

    /// Java flushes the buffer and reads the CRC (`os.flush(); return
    /// crc.getValue()`). The same value without the flush, which keeps this
    /// method `&self`: the CRC of the bytes already passed down, continued
    /// over the bytes still in the buffer.
    fn checksum(&self) -> Result<i64> {
        let mut crc = self.out.get_ref().crc.clone();
        crc.update(self.out.buffer());
        Ok(i64::from(crc.finalize()))
    }

    fn resource_description(&self) -> &str {
        &self.resource_description
    }

    fn name(&self) -> &str {
        &self.name
    }
}

/// `java.util.zip.CheckedOutputStream` over a `CRC32`: forwards every write
/// to `inner` and checksums exactly the bytes `inner` accepted.
#[derive(Debug)]
pub struct CheckedWriter<W> {
    inner: W,
    crc: crc32fast::Hasher,
}

impl<W: Write> Write for CheckedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.crc.update(&buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<W: Write + Send + Sync> std::fmt::Debug for OutputStreamIndexOutput<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutputStreamIndexOutput")
            .field("resource_description", &self.resource_description)
            .field("bytes_written", &self.bytes_written)
            .field("flushed_on_close", &self.flushed_on_close)
            .finish()
    }
}

/// File-based [`IndexOutput`] used by [`FSDirectory`].
///
/// Equivalent to the `FSIndexOutput` inner class of
/// `org.apache.lucene.store.FSDirectory` (`FSDirectory.java:375-407`): an
/// `OutputStreamIndexOutput` over `Files.newOutputStream(path, options)` —
/// the provider of the directory's path opens the stream — whose writes are
/// broken into 8192-byte chunks, buffered, and checksummed.
pub struct FSIndexOutput(OutputStreamIndexOutput<ChunkedOutput<nio::OutputStreamWriter>>);

impl FSIndexOutput {
    /// Maximum chunk size for file writes.
    ///
    /// Equivalent to `org.apache.lucene.store.FSIndexOutput.CHUNK_SIZE`.
    pub const CHUNK_SIZE: usize = FS_INDEX_OUTPUT_CHUNK_SIZE;

    /// Creates a new output for `name` inside `directory`, opened with
    /// `WRITE` and `CREATE_NEW`.
    ///
    /// Equivalent to `FSIndexOutput(String name)` (`FSDirectory.java:385-387`).
    ///
    /// # Errors
    ///
    /// `FileAlreadyExistsException` when the file exists, and the other
    /// failures of the provider.
    pub fn new(name: impl Into<String>, directory: &nio::Path) -> Result<Self> {
        Self::with_options(
            name,
            directory,
            &[nio::OpenOption::Write, nio::OpenOption::CreateNew],
        )
    }

    /// Equivalent to `FSIndexOutput(String name, OpenOption... options)`
    /// (`FSDirectory.java:389-406`).
    fn with_options(
        name: impl Into<String>,
        directory: &nio::Path,
        options: &[nio::OpenOption],
    ) -> Result<Self> {
        let name = name.into();
        let resource_description =
            format!("FSIndexOutput(path=\"{}\")", directory.resolve_str(&name));
        let stream = nio::Files::new_output_stream(&directory.resolve_str(&name), options)?;
        let chunked = ChunkedOutput::new(nio::OutputStreamWriter(stream), Self::CHUNK_SIZE);
        Ok(Self(OutputStreamIndexOutput::new(
            resource_description,
            name,
            chunked,
            Self::CHUNK_SIZE,
        )?))
    }
}

impl DataOutput for FSIndexOutput {
    /// `IndexOutput.toString()`: the resource description
    /// (`IndexOutput.java:73-75`).
    fn to_java_string(&self) -> String {
        self.resource_description().to_string()
    }

    fn write_byte(&mut self, b: u8) -> Result<()> {
        self.0.write_byte(b)
    }

    fn write_bytes(&mut self, b: &[u8], offset: usize, len: usize) -> Result<()> {
        self.0.write_bytes(b, offset, len)
    }

    fn write_short(&mut self, i: i16) -> Result<()> {
        self.0.write_short(i)
    }

    fn write_int(&mut self, i: i32) -> Result<()> {
        self.0.write_int(i)
    }

    fn write_long(&mut self, i: i64) -> Result<()> {
        self.0.write_long(i)
    }

    /// The `copyBytes` of the `OutputStreamIndexOutput` Java's `FSIndexOutput`
    /// extends, whose `copyBuffer` it is.
    fn copy_bytes(&mut self, input: &mut dyn DataInput, num_bytes: i64) -> Result<()> {
        self.0.copy_bytes(input, num_bytes)
    }
}

impl IndexOutput for FSIndexOutput {
    /// `OutputStreamIndexOutput.close()`: `try (OutputStream o = os) { if
    /// (!flushedOnClose) { flushedOnClose = true; o.flush(); } }` — the stream
    /// is flushed once and closed on every call, and a failure to close is
    /// suppressed by a failure to flush.
    fn close(&mut self) -> Result<()> {
        crate::util::IOUtils::try_with_resource(
            &mut self.0,
            |output| output.close(),
            |output| {
                let stream = &mut output.out.get_mut().inner.inner.0;
                stream.close().map_err(LuceneError::from)
            },
        )
    }

    fn file_pointer(&self) -> i64 {
        self.0.file_pointer()
    }

    fn checksum(&self) -> Result<i64> {
        self.0.checksum()
    }

    fn resource_description(&self) -> &str {
        self.0.resource_description()
    }

    fn name(&self) -> &str {
        self.0.name()
    }
}

// -----------------------------------------------------------------------------
// FSDirectory
// -----------------------------------------------------------------------------

/// Filesystem-based [`Directory`] implementation.
///
/// Equivalent to `org.apache.lucene.store.FSDirectory`: the state and the
/// write, delete, sync and lock paths that `MMapDirectory` and
/// `NIOFSDirectory` share. It extends `BaseDirectory` (`FSDirectory.java:90`),
/// whose state it holds as a [`BaseDirectory`].
///
/// **Divergence from Lucene 10.6.1.** Java's `FSDirectory` is abstract, and its
/// subclasses supply `openInput`. Rust has no abstract classes and a
/// [`Directory`] implementation must provide every method, so this struct is
/// concrete: the two subclasses compose it and delegate everything but
/// `open_input` to it, and its own `open_input` reads the file through a plain
/// buffered [`IndexInput`] that has no Java counterpart. Nothing in the crate
/// reads through that path: `CommandLineUtil` refuses to instantiate an
/// `FSDirectory`, as Java does, and [`FSDirectory::open`] returns the subclass
/// Java would.
pub struct FSDirectory {
    /// The `BaseDirectory` state this class extends.
    base: BaseDirectory,
    /// `FSDirectory.directory`: the real path of the directory, a path of the
    /// filesystem the directory was opened on, through whose provider every
    /// file operation goes.
    directory: nio::Path,
    pending_deletes: Mutex<HashSet<String>>,
    ops_since_last_delete: AtomicU64,
    next_temp_file_counter: AtomicU64,
}

impl std::fmt::Debug for FSDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FSDirectory")
            .field("directory", &self.directory)
            .field("is_open", &self.base.is_open())
            .finish()
    }
}

/// The [`Directory`] implementation [`FSDirectory::open`] picks for this
/// platform: [`MMapDirectory`](mmap::MMapDirectory) on 64-bit targets, and
/// [`NIOFSDirectory`] otherwise.
///
/// **Divergence from Lucene 10.6.1.** Java's `FSDirectory.open` returns the
/// abstract `FSDirectory`, of which both are subclasses. Rust cannot return an
/// abstract base class by value, and this port's `FSDirectory` is the concrete
/// state the two compose, so the return type is the one implementation the
/// target selects at compile time — the same choice
/// `Constants.JRE_IS_64BIT` makes at run time (`FSDirectory.java:156-162`).
/// Without the `mmap` feature there is no `MMapDirectory`, so
/// `NIOFSDirectory` is selected.
#[cfg(all(feature = "mmap", target_pointer_width = "64"))]
pub type FSDirectoryImpl = mmap::MMapDirectory;

/// See the 64-bit definition.
#[cfg(not(all(feature = "mmap", target_pointer_width = "64")))]
pub type FSDirectoryImpl = NIOFSDirectory;

impl FSDirectory {
    /// Creates an FSDirectory for the named location, picking the best
    /// implementation for the platform, with the default lock factory.
    ///
    /// Equivalent to `FSDirectory.open(Path)` (`FSDirectory.java:151-153`);
    /// see [`FSDirectoryImpl`] for the selection. `path` is a
    /// [`nio::Path`], whose filesystem the directory works on, or a
    /// standard-library path, a path of the default filesystem.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error creating or canonicalizing the directory.
    pub fn open(path: impl nio::IntoNioPath) -> Result<FSDirectoryImpl> {
        // `open(path, FSLockFactory.getDefault())`
        Self::open_with_lock_factory(path, Box::new(NativeFSLockFactory))
    }

    /// Just like [`open`](Self::open), but with the supplied lock factory.
    ///
    /// Equivalent to `FSDirectory.open(Path, LockFactory)`
    /// (`FSDirectory.java:155-162`).
    ///
    /// # Errors
    ///
    /// Propagates any I/O error creating or canonicalizing the directory.
    pub fn open_with_lock_factory(
        path: impl nio::IntoNioPath,
        lock_factory: Box<dyn LockFactory>,
    ) -> Result<FSDirectoryImpl> {
        FSDirectoryImpl::with_lock_factory(path, lock_factory)
    }

    /// Creates the state shared by the filesystem directories at `path`.
    ///
    /// Equivalent to the protected `FSDirectory(Path, LockFactory)`
    /// constructor that `MMapDirectory` and `NIOFSDirectory` call
    /// (`FSDirectory.java:119-127`), which starts with `super(lockFactory)`:
    /// "If only read access is permitted, createDirectories fails even if the
    /// directory already exists", so it is created only when
    /// `Files.isDirectory` is false; the directory is `path.toRealPath()`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error creating or canonicalizing the directory.
    pub fn with_lock_factory(
        path: impl nio::IntoNioPath,
        lock_factory: Box<dyn LockFactory>,
    ) -> Result<Self> {
        let base = BaseDirectory::new(lock_factory);
        let path = path.into_nio_path();
        if !nio::Files::is_directory(&path, &[]) {
            // create directory, if it doesn't exist
            nio::Files::create_directories(&path)?;
        }
        let directory = path.to_real_path(&[])?;
        Ok(Self {
            base,
            directory,
            pending_deletes: Mutex::new(HashSet::new()),
            ops_since_last_delete: AtomicU64::new(0),
            next_temp_file_counter: AtomicU64::new(0),
        })
    }

    /// Lists all files (including subdirectories) in the directory, sorted.
    ///
    /// Equivalent to the static `FSDirectory.listAll(Path)`
    /// (`FSDirectory.java:169-171`).
    ///
    /// # Errors
    ///
    /// The failures of the provider.
    pub fn list_all_in(dir: &nio::Path) -> Result<Vec<String>> {
        Self::list_all_skipping(dir, None)
    }

    /// Equivalent to the private `FSDirectory.listAll(Path, Set<String>)`
    /// (`FSDirectory.java:169-189`): the names of the entries of
    /// `Files.newDirectoryStream(dir)` not in `skip_names`, sorted "so we don't
    /// let filesystem specifics leak out of this abstraction".
    fn list_all_skipping(
        dir: &nio::Path,
        skip_names: Option<&HashSet<String>>,
    ) -> Result<Vec<String>> {
        let mut entries = Vec::new();
        let mut stream = nio::Files::new_directory_stream(dir)?;
        crate::util::IOUtils::try_with_resource(
            &mut stream,
            |stream| {
                for path in stream.iterator() {
                    let path = path?;
                    let name = path
                        .get_file_name()
                        .map(|name| name.to_string())
                        .unwrap_or_default();
                    if skip_names.is_none_or(|skip| !skip.contains(&name)) {
                        entries.push(name);
                    }
                }
                Ok(())
            },
            |stream| stream.close().map_err(LuceneError::from),
        )?;
        // `Arrays.sort(String[])`: UTF-16 order.
        // PERF: `java_compare_to` gives that order from the UTF-8 bytes,
        // without transcoding both names to UTF-16 per comparison.
        entries.sort_by(|a, b| crate::util::java_collections::java_compare_to(a, b));
        Ok(entries)
    }

    /// Returns the underlying filesystem directory.
    ///
    /// Equivalent to `FSDirectory.getDirectory()` (`FSDirectory.java:288-291`):
    /// `ensureOpen()`, then the real path the constructor resolved.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::AlreadyClosed`] "this Directory is closed" once
    /// the directory is closed.
    pub fn get_directory(&self) -> Result<&nio::Path> {
        self.base.ensure_open()?;
        Ok(&self.directory)
    }

    /// The protected `directory` field (`FSDirectory.java:92`), which the
    /// subclasses and this class read without `ensureOpen`. The public reader
    /// is [`get_directory`](Self::get_directory).
    pub(crate) fn directory_path(&self) -> &nio::Path {
        &self.directory
    }

    /// Returns the `BaseDirectory` state this directory extends.
    pub fn base(&self) -> &BaseDirectory {
        &self.base
    }

    /// Renders `dir`, the subclass instance this state belongs to, as
    /// `FSDirectory.toString()` does (`FSDirectory.java:293-295`):
    /// `this.getClass().getSimpleName() + "@" + directory + " lockFactory=" +
    /// lockFactory`.
    pub fn directory_to_string_of(&self, dir: &dyn Directory) -> String {
        // PERF: sized once, as Java's concatenation is (`FSDirectory.java:294-296`);
        // `format!` grew it four times. The path is its `Display` text.
        [
            java_simple_name(dir.directory_type_name()),
            "@",
            &self.directory.as_std_path().to_string_lossy(),
            " lockFactory=",
            &self.base.lock_factory().lock_factory_to_string(),
        ]
        .concat()
    }

    fn check_open(&self) -> Result<()> {
        self.base.ensure_open()
    }

    fn is_pending(&self, name: &str) -> bool {
        self.pending_deletes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(name)
    }

    fn remove_pending(&self, name: &str) -> bool {
        self.pending_deletes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(name)
    }

    /// Equivalent to `FSDirectory.ensureCanRead(String)` (`FSDirectory.java:239-244`).
    fn ensure_can_read(&self, name: &str) -> Result<()> {
        if self.is_pending(name) {
            return Err(LuceneError::from(LuceneErrorKind::Io(
                nio::no_such_file_exception(format!(
                    "file \"{name}\" is pending delete and cannot be opened for read"
                )),
            )));
        }
        Ok(())
    }

    /// `directory.resolve(name)`.
    fn file_path(&self, name: &str) -> nio::Path {
        self.directory.resolve_str(name)
    }

    /// Equivalent to `FSDirectory.fsync(String)` (`FSDirectory.java:298-300`).
    fn fsync_file(&self, name: &str) -> Result<()> {
        crate::util::IOUtils::fsync(self.file_path(name), false)
    }

    /// The fsync of `FSDirectory.syncMetaData()`, `IOUtils.fsync(directory,
    /// true)` (`FSDirectory.java:275`).
    fn fsync_directory(&self) -> Result<()> {
        crate::util::IOUtils::fsync(&self.directory, true)
    }

    /// Equivalent to `FSDirectory.privateDeleteFile(String, boolean)`
    /// (`FSDirectory.java:349-373`).
    fn private_delete_file(&self, name: &str, is_pending_delete: bool) -> Result<()> {
        let path = self.file_path(name);
        match nio::Files::delete(&path) {
            Ok(()) => {
                self.remove_pending(name);
                Ok(())
            }
            // `catch (NoSuchFileException | FileNotFoundException e)`.
            Err(e)
                if nio::java_class_of(&e) == nio::NO_SUCH_FILE_EXCEPTION
                    || e.kind() == io::ErrorKind::NotFound =>
            {
                // We were asked to delete a non-existent file:
                self.remove_pending(name);
                if is_pending_delete && crate::util::Constants::windows() {
                    // LUCENE-6684: we suppress this check for Windows.
                    Ok(())
                } else {
                    Err(LuceneError::from(LuceneErrorKind::Io(e)))
                }
            }
            // `catch (IOException ioe) { pendingDeletes.add(name); }`
            // (`FSDirectory.java:358-372`): the file is retried later and the
            // failure is not raised.
            Err(_) => {
                self.pending_deletes
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(name.to_string());
                Ok(())
            }
        }
    }

    /// Equivalent to `FSDirectory.deletePendingFiles()` (`FSDirectory.java:314-325`).
    ///
    /// # Errors
    ///
    /// The I/O error of a pending delete that fails again.
    pub fn delete_pending_files(&self) -> Result<()> {
        let pending = {
            let pending = self
                .pending_deletes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if pending.is_empty() {
                return Ok(());
            }
            pending.clone()
        };
        // Clone the set since we mutate it in privateDeleteFile:
        for name in pending {
            self.private_delete_file(&name, true)?;
        }
        Ok(())
    }

    /// Equivalent to `FSDirectory.maybeDeletePendingFiles()`
    /// (`FSDirectory.java:328-338`).
    fn maybe_delete_pending_files(&self) -> Result<()> {
        let should_delete = {
            let pending = self
                .pending_deletes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if pending.is_empty() {
                false
            } else {
                let count = self.ops_since_last_delete.fetch_add(1, Ordering::Relaxed) + 1;
                if count >= pending.len() as u64 {
                    self.ops_since_last_delete
                        .fetch_sub(count, Ordering::Relaxed);
                    true
                } else {
                    false
                }
            }
        };
        if should_delete {
            self.delete_pending_files()?;
        }
        Ok(())
    }
}

impl Directory for FSDirectory {
    /// This directory, for a caller that tests its class (Java's
    /// `getClass()` and `instanceof`).
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    /// Equivalent to `FSDirectory.listAll()` (`FSDirectory.java:192-195`):
    /// the entries of the directory but those pending delete.
    fn list_all(&self) -> Result<Vec<String>> {
        self.check_open()?;
        let pending = self
            .pending_deletes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        Self::list_all_skipping(&self.directory, Some(&pending))
    }

    /// Equivalent to `FSDirectory.deleteFile(String)` (`FSDirectory.java:304-311`).
    /// As in Java, it does not require the directory to be open.
    fn delete_file(&self, name: &str) -> Result<()> {
        if self.is_pending(name) {
            return Err(LuceneError::from(LuceneErrorKind::Io(
                nio::no_such_file_exception(format!("file \"{name}\" is already pending delete")),
            )));
        }
        self.private_delete_file(name, false)?;
        self.maybe_delete_pending_files()?;
        Ok(())
    }

    /// Equivalent to `FSDirectory.fileLength(String)` (`FSDirectory.java:198-204`):
    /// `Files.size(directory.resolve(name))`.
    fn file_length(&self, name: &str) -> Result<i64> {
        self.check_open()?;
        if self.is_pending(name) {
            return Err(LuceneError::from(LuceneErrorKind::Io(
                nio::no_such_file_exception(format!("file \"{name}\" is pending delete")),
            )));
        }
        Ok(nio::Files::size(&self.file_path(name))?)
    }

    /// Equivalent to `FSDirectory.createOutput(String, IOContext)`
    /// (`FSDirectory.java:207-216`).
    fn create_output(&self, name: &str, _context: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        self.check_open()?;
        self.maybe_delete_pending_files()?;
        // If this file was pending delete, we are now bringing it back to life:
        if self.remove_pending(name) {
            // try again to delete it - this is the best effort
            self.private_delete_file(name, true)?;
            // watch out - if the delete fails it put
            self.remove_pending(name);
        }
        Ok(Box::new(FSIndexOutput::new(name, &self.directory)?))
    }

    /// Equivalent to `FSDirectory.createTempOutput(String, String, IOContext)`
    /// (`FSDirectory.java:219-236`).
    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        _context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        self.check_open()?;
        self.maybe_delete_pending_files()?;
        loop {
            let counter = self.next_temp_file_counter.fetch_add(1, Ordering::Relaxed);
            let name = Self::get_temp_file_name(prefix, suffix, counter);
            if self.is_pending(&name) {
                continue;
            }
            match FSIndexOutput::with_options(
                &name,
                &self.directory,
                &[nio::OpenOption::Write, nio::OpenOption::CreateNew],
            ) {
                Ok(out) => return Ok(Box::new(out)),
                // Retry with next incremented name
                Err(ref __lerr)
                    if let LuceneErrorKind::Io(e) = &__lerr.kind
                        && (nio::java_class_of(e) == nio::FILE_ALREADY_EXISTS_EXCEPTION
                            || e.kind() == io::ErrorKind::AlreadyExists) =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Equivalent to `FSDirectory.sync(Collection)` (`FSDirectory.java:247-254`).
    fn sync(&self, names: &[&str]) -> Result<()> {
        self.check_open()?;
        for name in names {
            self.fsync_file(name)?;
        }
        self.maybe_delete_pending_files()?;
        Ok(())
    }

    /// Equivalent to `FSDirectory.syncMetaData()` (`FSDirectory.java:271-277`).
    fn sync_metadata(&self) -> Result<()> {
        self.check_open()?;
        self.fsync_directory()?;
        self.maybe_delete_pending_files()?;
        Ok(())
    }

    /// Equivalent to `FSDirectory.rename(String, String)`
    /// (`FSDirectory.java:256-269`): `Files.move(source, dest, ATOMIC_MOVE)`.
    fn rename(&self, source: &str, dest: &str) -> Result<()> {
        self.check_open()?;
        if self.is_pending(source) {
            return Err(LuceneError::from(LuceneErrorKind::Io(
                nio::no_such_file_exception(format!(
                    "file \"{source}\" is pending delete and cannot be moved"
                )),
            )));
        }
        self.maybe_delete_pending_files()?;
        if self.remove_pending(dest) {
            // try again to delete it - this is the best effort
            self.private_delete_file(dest, true)?;
            // watch out if the delete fails, it's back in here
            self.remove_pending(dest);
        }
        nio::Files::r#move(
            &self.file_path(source),
            &self.file_path(dest),
            &[nio::CopyOption::AtomicMove],
        )?;
        Ok(())
    }

    fn open_input(&self, name: &str, _context: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
        self.check_open()?;
        self.ensure_can_read(name)?;
        let path = self.file_path(name);
        let channel = <dyn nio::FileChannel>::open(&path, &[nio::OpenOption::Read])?;
        let input = crate::util::IOUtils::try_or_close(
            &mut (),
            |()| FileIndexInput::new(Arc::clone(&channel), path, channel.size()?),
            |()| channel.close().map_err(LuceneError::from),
        )?;
        Ok(Box::new(BufferedIndexInput::with_default_size(Box::new(
            input,
        ))?))
    }

    /// The final `BaseDirectory.obtainLock(String)` this class inherits
    /// (`BaseDirectory.java:42-45`); a filesystem lock factory checks that
    /// the directory is open, through `getDirectory()`.
    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
        self.base.obtain_lock(self, name)
    }

    /// Equivalent to `FSDirectory.close()` (`FSDirectory.java:279-283`).
    fn close(&self) -> Result<()> {
        self.base.set_open(false);
        self.delete_pending_files()?;
        Ok(())
    }

    /// Equivalent to `FSDirectory.getPendingDeletions()` (`FSDirectory.java:409-417`).
    /// As in Java, it does not require the directory to be open.
    fn get_pending_deletions(&self) -> Result<HashSet<String>> {
        self.delete_pending_files()?;
        let pending = self
            .pending_deletes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(pending.clone())
    }

    /// An `FSDirectory`.
    fn as_fs_directory(&self) -> Option<&FSDirectory> {
        Some(self)
    }

    fn directory_type_name(&self) -> &'static str {
        "FSDirectory"
    }

    fn ensure_open(&self) -> Result<()> {
        self.check_open()
    }

    /// `FSDirectory.toString()` (`FSDirectory.java:293-295`).
    fn directory_to_string(&self) -> String {
        self.directory_to_string_of(self)
    }
}

impl std::fmt::Display for FSDirectory {
    /// Port of `FSDirectory.toString()`, which
    /// [`Directory::directory_to_string`] renders.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.directory_to_string())
    }
}

/// File-based [`IndexInput`] used by [`FSDirectory`]'s own `open_input`.
///
/// No Java counterpart: Java's abstract `FSDirectory` opens no inputs (see the
/// divergence on [`FSDirectory`]). It reads the channel the provider opened at
/// its own position; a clone reopens the file by path.
struct FileIndexInput {
    channel: Arc<dyn nio::FileChannel>,
    path: nio::Path,
    pos: u64,
    len: i64,
    resource_description: String,
}

impl FileIndexInput {
    fn new(channel: Arc<dyn nio::FileChannel>, path: nio::Path, len: i64) -> Result<Self> {
        let resource_description = format!("FileIndexInput(path=\"{path}\")");
        Ok(Self {
            channel,
            path,
            pos: 0,
            len,
            resource_description,
        })
    }

    fn read_fully(&mut self, buf: &mut [u8]) -> Result<()> {
        let mut done = 0usize;
        while done < buf.len() {
            let n = self
                .channel
                .read_at(&mut buf[done..], self.pos as i64 + done as i64)?;
            if n < 0 {
                return Err(LuceneError::from(LuceneErrorKind::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "failed to fill whole buffer",
                ))));
            }
            done += n as usize;
        }
        self.pos += buf.len() as u64;
        Ok(())
    }
}

impl DataInput for FileIndexInput {
    /// `IndexInput.toString()` returns the resource description.
    fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(crate::store::IndexInput::resource_description(self))
    }

    fn read_byte(&mut self) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.read_fully(&mut buf)?;
        Ok(buf[0])
    }

    fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
        let b = crate::store::require_array(b)?;
        let end = offset
            .checked_add(len)
            .ok_or_else(|| LuceneError::illegal_argument("offset + len overflowed".to_string()))?;
        if end > b.len() {
            return Err(LuceneError::illegal_argument(format!(
                "destination buffer too small: offset={offset}, len={len}, buf.len={}",
                b.len()
            )));
        }
        self.read_fully(&mut b[offset..end])
    }

    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
        if num_bytes < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "numBytes must be >= 0, got {num_bytes}"
            )));
        }
        let target = self.pos as i64 + num_bytes;
        if target > self.len {
            return Err(LuceneError::from(LuceneErrorKind::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "skip past EOF",
            ))));
        }
        self.pos = target as u64;
        Ok(())
    }
}

impl IndexInput for FileIndexInput {
    fn close(&mut self) -> Result<()> {
        self.channel.close()?;
        Ok(())
    }

    fn file_pointer(&self) -> Result<i64> {
        Ok(self.pos as i64)
    }

    fn length(&self) -> i64 {
        self.len
    }

    fn seek(&mut self, pos: i64) -> Result<()> {
        if pos < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "position must be non-negative (got: {pos})"
            )));
        }
        if pos > self.len {
            return Err(LuceneError::from(LuceneErrorKind::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "seek past EOF",
            ))));
        }
        self.pos = pos as u64;
        Ok(())
    }

    fn slice(
        &self,
        slice_description: &str,
        offset: i64,
        length: i64,
    ) -> Result<Box<dyn IndexInput>> {
        if offset < 0 || length < 0 || length > self.len - offset {
            return Err(LuceneError::illegal_argument(format!(
                "slice({slice_description}) out of bounds"
            )));
        }
        let clone = self.clone_input()?;
        Ok(Box::new(SlicedIndexInput::new(
            slice_description,
            clone,
            offset,
            length,
        )?))
    }

    fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
        let channel = <dyn nio::FileChannel>::open(&self.path, &[nio::OpenOption::Read])?;
        let mut clone = FileIndexInput::new(channel, self.path.clone(), self.len)?;
        clone.seek(self.pos as i64)?;
        Ok(Box::new(clone))
    }

    fn resource_description(&self) -> &str {
        &self.resource_description
    }
}

/// Filesystem-backed [`Directory`] that opens files with independent read
/// descriptors and uses positioned reads.
///
/// Equivalent to `org.apache.lucene.store.NIOFSDirectory`. Writing reuses
/// [`FSIndexOutput`]; only the read path is specialized.
pub struct NIOFSDirectory {
    inner: FSDirectory,
}

impl NIOFSDirectory {
    /// Opens a new `NIOFSDirectory` at `path` using the default lock factory.
    ///
    /// Equivalent to `NIOFSDirectory(Path)` in Lucene 10.6.1.
    pub fn open(path: impl nio::IntoNioPath) -> Result<Self> {
        // `this(path, FSLockFactory.getDefault())`
        Self::with_lock_factory(path, Box::new(NativeFSLockFactory))
    }

    /// Opens a new `NIOFSDirectory` at `path` with the supplied lock factory.
    ///
    /// Equivalent to `NIOFSDirectory(Path, LockFactory)` in Lucene 10.6.1.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error creating or canonicalizing the directory.
    pub fn with_lock_factory(
        path: impl nio::IntoNioPath,
        lock_factory: Box<dyn LockFactory>,
    ) -> Result<Self> {
        let inner = FSDirectory::with_lock_factory(path, lock_factory)?;
        Ok(Self { inner })
    }

    /// The `FSDirectory.getDirectory()` it inherits (`FSDirectory.java:288-291`):
    /// see [`FSDirectory::get_directory`].
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::AlreadyClosed`] once the directory is closed.
    pub fn get_directory(&self) -> Result<&nio::Path> {
        self.inner.get_directory()
    }

    /// `deletePendingFiles()`, inherited from `FSDirectory`
    /// (`FSDirectory.java:314-325`): tries again to delete the files whose
    /// deletion failed.
    ///
    /// # Errors
    ///
    /// The I/O error of a pending delete that fails again.
    pub fn delete_pending_files(&self) -> Result<()> {
        self.inner.delete_pending_files()
    }
}

impl Directory for NIOFSDirectory {
    /// This directory, for a caller that tests its class (Java's
    /// `getClass()` and `instanceof`).
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn list_all(&self) -> Result<Vec<String>> {
        self.inner.list_all()
    }

    fn delete_file(&self, name: &str) -> Result<()> {
        self.inner.delete_file(name)
    }

    fn file_length(&self, name: &str) -> Result<i64> {
        self.inner.file_length(name)
    }

    fn create_output(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        self.inner.create_output(name, context)
    }

    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        self.inner.create_temp_output(prefix, suffix, context)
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

    /// Equivalent to `NIOFSDirectory.openInput(String, IOContext)`
    /// (`NIOFSDirectory.java:73-89`).
    fn open_input(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
        self.inner.ensure_open()?;
        self.inner.ensure_can_read(name)?;
        let path = self.inner.get_directory()?.resolve_str(name);
        // `FileChannel fc = FileChannel.open(path, StandardOpenOption.READ)`.
        let fc: NioChannel = <dyn nio::FileChannel>::open(&path, &[nio::OpenOption::Read])?;
        // `try { new NIOFSIndexInput("NIOFSIndexInput(path=\"" + path + "\")",
        // fc, context) } finally { if (success == false)
        // IOUtils.closeWhileHandlingException(fc); }` (`NIOFSDirectory.java:79-89`).
        let input = crate::util::IOUtils::try_or_close(
            &mut (),
            |()| {
                NIOFSIndexInput::with_file_channel(
                    format!("NIOFSIndexInput(path=\"{path}\")"),
                    Arc::clone(&fc),
                    context,
                )
            },
            |()| fc.close().map_err(LuceneError::from),
        )?;
        Ok(Box::new(input))
    }

    /// The final `BaseDirectory.obtainLock(String)` it inherits
    /// (`BaseDirectory.java:42-45`), with this directory as the lock
    /// factory's `dir`.
    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
        self.inner.base().obtain_lock(self, name)
    }

    fn close(&self) -> Result<()> {
        self.inner.close()
    }

    fn get_pending_deletions(&self) -> Result<HashSet<String>> {
        self.inner.get_pending_deletions()
    }

    /// An `FSDirectory` subclass: the `FSDirectory` it composes.
    fn as_fs_directory(&self) -> Option<&FSDirectory> {
        Some(&self.inner)
    }

    fn directory_type_name(&self) -> &'static str {
        "NIOFSDirectory"
    }

    fn ensure_open(&self) -> Result<()> {
        self.inner.ensure_open()
    }

    /// The `FSDirectory.toString()` it inherits (`FSDirectory.java:293-295`).
    fn directory_to_string(&self) -> String {
        self.inner.directory_to_string_of(self)
    }
}

impl std::fmt::Display for NIOFSDirectory {
    /// Port of the `toString()` it inherits from `FSDirectory`, which
    /// [`Directory::directory_to_string`] renders.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.directory_to_string())
    }
}

impl std::fmt::Debug for NIOFSDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NIOFSDirectory")
            .field("directory", &self.inner.directory_path())
            .finish()
    }
}

/// The file one [`NIOFSDirectory`] input and all its clones and slices read.
///
/// Equivalent to the `FileChannel` that `NIOFSIndexInput` shares with every
/// clone and slice (`NIOFSDirectory.java:95-123`): reads are positional, so
/// the inputs never disturb each other, and closing the input that opened the
/// file closes it for all of them.
type NioChannel = Arc<dyn nio::FileChannel>;

/// `NIOFSIndexInput.CHUNK_SIZE`: "The maximum chunk size for reads of 16384
/// bytes" (`NIOFSDirectory.java:93-94`).
const NIOFS_CHUNK_SIZE: usize = 16384;

/// Reads `buf.len()` bytes of `channel` at `position`, without moving any
/// position.
///
/// Equivalent to the `channel.read(ByteBuffer, long)` loop of
/// `NIOFSIndexInput.readInternal` (`NIOFSDirectory.java:182-210`): at most
/// [`NIOFS_CHUNK_SIZE`] bytes per read, and an [`io::ErrorKind::UnexpectedEof`]
/// error when the channel reports the end of the file.
fn read_channel_at(
    channel: &dyn nio::FileChannel,
    buf: &mut [u8],
    position: u64,
) -> io::Result<()> {
    let mut done = 0usize;
    while done < buf.len() {
        let to_read = (buf.len() - done).min(NIOFS_CHUNK_SIZE);
        let i = channel.read_at(
            &mut buf[done..done + to_read],
            (position + done as u64) as i64,
        )?;
        if i < 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "failed to fill whole buffer",
            ));
        }
        debug_assert!(
            i > 0,
            "FileChannel.read with non zero-length bb.remaining() must always read at least \
             one byte (FileChannel is in blocking mode, see spec of ReadableByteChannel)"
        );
        done += i as usize;
    }
    debug_assert!(done == buf.len());
    Ok(())
}

/// Raw unbuffered file input used by [`NIOFSDirectory`]: the
/// `readInternal`/`seekInternal` half of `NIOFSIndexInput`, below its
/// `BufferedIndexInput` buffer.
struct RawNioFsIndexInput {
    channel: NioChannel,
    /// Equivalent to `NIOFSIndexInput.isClone`: only the input that opened
    /// the file closes it.
    is_clone: bool,
    /// Equivalent to `NIOFSIndexInput.off`: the start offset in the file,
    /// non-zero for a slice. `pos` is relative to it.
    off: u64,
    /// Java's `long` file pointer: a negative seek is stored as is, and fails
    /// at the channel read.
    pos: i64,
    /// Equivalent to `NIOFSIndexInput.end - off`.
    len: i64,
    resource_description: String,
}

impl RawNioFsIndexInput {
    fn new(
        channel: NioChannel,
        is_clone: bool,
        off: i64,
        len: i64,
        resource_description: String,
    ) -> Self {
        Self {
            channel,
            is_clone,
            off: off as u64,
            pos: 0,
            len,
            resource_description,
        }
    }

    /// Reads into `buf` at the current position, failing past `end` as
    /// `NIOFSIndexInput.readInternal` does.
    fn read_internal(&mut self, buf: &mut [u8]) -> Result<()> {
        // `if (pos + b.remaining() > end) throw new EOFException("read past EOF: " + this)`
        if self.pos.wrapping_add(buf.len() as i64) > self.len {
            return Err(LuceneError::from(LuceneErrorKind::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("read past EOF: {}", self.resource_description),
            ))));
        }
        read_channel_at(&*self.channel, buf, self.off.wrapping_add(self.pos as u64)).map_err(
            |e| {
                if nio::java_class_of(&e) == nio::CLOSED_CHANNEL_EXCEPTION {
                    LuceneError::already_closed(format!(
                        "Already closed: {}",
                        self.resource_description
                    ))
                } else if e.kind() == io::ErrorKind::UnexpectedEof {
                    LuceneError::from(LuceneErrorKind::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("read past EOF: {}", self.resource_description),
                    )))
                } else {
                    // Java propagates the channel's own `IOException`.
                    LuceneError::from(e)
                }
            },
        )?;
        self.pos += buf.len() as i64;
        Ok(())
    }
}

impl DataInput for RawNioFsIndexInput {
    /// `IndexInput.toString()` returns the resource description.
    fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(crate::store::IndexInput::resource_description(self))
    }

    fn read_byte(&mut self) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.read_internal(&mut buf)?;
        Ok(buf[0])
    }

    /// `readInternal(ByteBuffer.wrap(b, offset, len))`: `ByteBuffer.wrap`'s
    /// `Objects.checkFromIndexSize` range check throws
    /// `IndexOutOfBoundsException`.
    fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
        let b = crate::store::require_array(b)?;
        if offset > b.len() || len > b.len() - offset {
            return Err(check_from_index_size_ioobe(
                offset as i32,
                len as i32,
                b.len(),
            ));
        }
        self.read_internal(&mut b[offset..offset + len])
    }

    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
        if num_bytes < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "numBytes must be >= 0, got {num_bytes}"
            )));
        }
        // `IndexInput.skipBytes` (`IndexInput.java:86-92`): a seek.
        let target = self.pos.wrapping_add(num_bytes);
        IndexInput::seek(self, target)
    }
}

impl IndexInput for RawNioFsIndexInput {
    /// Equivalent to `NIOFSIndexInput.close()`: `if (!isClone) channel.close()`.
    fn close(&mut self) -> Result<()> {
        if !self.is_clone {
            self.channel.close()?;
        }
        Ok(())
    }

    fn file_pointer(&self) -> Result<i64> {
        Ok(self.pos)
    }

    fn length(&self) -> i64 {
        self.len
    }

    /// Equivalent to `NIOFSIndexInput.seekInternal(long)`
    /// (`NIOFSDirectory.java:207-213`): only a position past the end throws,
    /// `EOFException("read past EOF: pos=<pos> vs length=<length>: <this>")`;
    /// a negative one fails at the channel read.
    fn seek(&mut self, pos: i64) -> Result<()> {
        if pos > self.len {
            return Err(LuceneError::from(LuceneErrorKind::Io(
                crate::store::java_nio_file::JavaIoException::new(
                    crate::store::java_nio_file::EOF_EXCEPTION,
                    Some(format!(
                        "read past EOF: pos={pos} vs length={}: {}",
                        self.len, self.resource_description
                    )),
                )
                .into_io_error(),
            )));
        }
        self.pos = pos;
        Ok(())
    }

    fn slice(
        &self,
        slice_description: &str,
        offset: i64,
        length: i64,
    ) -> Result<Box<dyn IndexInput>> {
        // `NIOFSIndexInput.slice` (`NIOFSDirectory.java:141-154`).
        if (length | offset) < 0 || length > self.len - offset {
            return Err(LuceneError::illegal_argument(format!(
                "slice() {slice_description} out of bounds: offset={offset},length={length},\
                 fileLength={}: {}",
                self.len, self.resource_description
            )));
        }
        Ok(Box::new(RawNioFsIndexInput::new(
            Arc::clone(&self.channel),
            true,
            self.off as i64 + offset,
            length,
            self.full_slice_description(slice_description),
        )))
    }

    /// A clone shares the channel and never closes it, as
    /// `NIOFSIndexInput.clone()` sets `isClone`.
    fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
        let mut clone = RawNioFsIndexInput::new(
            Arc::clone(&self.channel),
            true,
            self.off as i64,
            self.len,
            self.resource_description.clone(),
        );
        clone.pos = self.pos;
        Ok(Box::new(clone))
    }

    fn resource_description(&self) -> &str {
        &self.resource_description
    }
}

/// Buffered [`IndexInput`] returned by [`NIOFSDirectory::open_input`].
///
/// Equivalent to the inner `NIOFSIndexInput` class of
/// `org.apache.lucene.store.NIOFSDirectory`. It wraps a
/// [`BufferedIndexInput`] over a raw file descriptor.
pub struct NIOFSIndexInput {
    inner: BufferedIndexInput,
    /// Equivalent to `NIOFSIndexInput.channel`, shared with every clone and
    /// slice.
    channel: NioChannel,
    /// Equivalent to `NIOFSIndexInput.off`.
    off: i64,
}

impl NIOFSIndexInput {
    /// Opens `path` as a whole-file input buffered for `context`.
    ///
    /// Equivalent to `NIOFSIndexInput(String, FileChannel, IOContext)`
    /// (`NIOFSDirectory.java:109-114`), whose buffer size is
    /// `BufferedIndexInput.bufferSize(context)`; the channel is opened here,
    /// as `NIOFSDirectory.openInput` opens it for the constructor.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error opening the file.
    pub fn new(
        resource_desc: String,
        path: impl nio::IntoNioPath,
        context: &dyn IOContext,
    ) -> Result<Self> {
        let path = path.into_nio_path();
        let fc = <dyn nio::FileChannel>::open(&path, &[nio::OpenOption::Read])?;
        Self::with_file_channel(resource_desc, fc, context)
    }

    /// Equivalent to `NIOFSIndexInput(String, FileChannel, IOContext)`
    /// (`NIOFSDirectory.java:109-114`): the whole file the open channel
    /// reads, `end = fc.size()`.
    fn with_file_channel(
        resource_desc: String,
        fc: NioChannel,
        context: &dyn IOContext,
    ) -> Result<Self> {
        let len = fc.size()?;
        Self::with_channel(
            resource_desc,
            fc,
            false,
            0,
            len,
            BufferedIndexInput::buffer_size_for_context(context),
        )
    }

    /// Equivalent to both constructors of `NIOFSIndexInput`: the whole-file
    /// one when `is_clone` is `false`, and the slice one
    /// (`NIOFSIndexInput(String, FileChannel, long, long, int)`,
    /// `NIOFSDirectory.java:117-123`), which marks the input a clone.
    fn with_channel(
        resource_desc: String,
        channel: NioChannel,
        is_clone: bool,
        off: i64,
        length: i64,
        buffer_size: usize,
    ) -> Result<Self> {
        let raw =
            RawNioFsIndexInput::new(Arc::clone(&channel), is_clone, off, length, resource_desc);
        Ok(Self {
            inner: BufferedIndexInput::new(Box::new(raw), buffer_size)?,
            channel,
            off,
        })
    }

    /// Equivalent to `NIOFSIndexInput.slice(String, long, long)`
    /// (`NIOFSDirectory.java:140-160`): a new input over the same channel,
    /// starting at `off + offset`, buffered with `getBufferSize()`.
    fn slice_nio(&self, slice_description: &str, offset: i64, length: i64) -> Result<Self> {
        if (length | offset) < 0 || length > self.length() - offset {
            return Err(LuceneError::illegal_argument(format!(
                "slice() {slice_description} out of bounds: offset={offset},length={length},fileLength={}: {}",
                self.length(),
                self.resource_description()
            )));
        }
        Self::with_channel(
            self.full_slice_description(slice_description),
            Arc::clone(&self.channel),
            true,
            self.off + offset,
            length,
            self.inner.buffer_size(),
        )
    }
}

impl DataInput for NIOFSIndexInput {
    fn try_read_group_vint(&mut self, dst: &mut [i32], offset: usize) -> Result<bool> {
        self.inner.try_read_group_vint(dst, offset)
    }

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

    fn read_bytes_buffered(
        &mut self,
        b: Option<&mut [u8]>,
        offset: usize,
        len: usize,
        use_buffer: bool,
    ) -> Result<()> {
        self.inner.read_bytes_buffered(b, offset, len, use_buffer)
    }

    fn read_short(&mut self) -> Result<i16> {
        self.inner.read_short()
    }

    fn read_int(&mut self) -> Result<i32> {
        self.inner.read_int()
    }

    fn read_long(&mut self) -> Result<i64> {
        self.inner.read_long()
    }

    fn read_floats(&mut self, dst: Option<&mut [f32]>, offset: usize, length: usize) -> Result<()> {
        self.inner.read_floats(dst, offset, length)
    }

    fn read_longs(&mut self, dst: Option<&mut [i64]>, offset: usize, length: usize) -> Result<()> {
        self.inner.read_longs(dst, offset, length)
    }

    fn read_ints(&mut self, dst: Option<&mut [i32]>, offset: usize, length: usize) -> Result<()> {
        self.inner.read_ints(dst, offset, length)
    }

    fn read_ints_out_of_range(&mut self, dst: &mut [i32], offset: i32, length: i32) -> Result<()> {
        self.inner.read_ints_out_of_range(dst, offset, length)
    }

    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
        self.inner.skip_bytes(num_bytes)
    }
}

impl IndexInput for NIOFSIndexInput {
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
        Ok(Box::new(self.slice_nio(
            slice_description,
            offset,
            length,
        )?))
    }

    /// Equivalent to `NIOFSIndexInput.clone()`, a `NIOFSIndexInput` too.
    fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
        Ok(Box::new(Self {
            inner: self.inner.clone_buffered()?,
            channel: Arc::clone(&self.channel),
            off: self.off,
        }))
    }

    fn resource_description(&self) -> &str {
        self.inner.resource_description()
    }

    fn prefetch(&self, offset: i64, length: i64) -> Result<()> {
        self.inner.prefetch(offset, length)
    }

    fn is_loaded(&self) -> Option<bool> {
        self.inner.is_loaded()
    }

    fn random_access_slice(&self, offset: i64, length: i64) -> Result<Box<dyn RandomAccessInput>> {
        self.inner.random_access_slice(offset, length)
    }
}

impl std::fmt::Debug for NIOFSIndexInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NIOFSIndexInput")
            .field("inner", &self.inner.resource_description())
            .finish()
    }
}

// -----------------------------------------------------------------------------
// TestSecrets registration
// -----------------------------------------------------------------------------

/// The test-only filtering input types `FilterIndexInput.unwrapOnlyTest`
/// peels off.
///
/// Equivalent to `FilterIndexInput.TEST_FILTER_INPUTS`, a
/// `CopyOnWriteArrayList<Class<?>>` the test framework fills through
/// `TestSecrets` (`FilterIndexInput.java:34`).
static TEST_FILTER_INPUTS: std::sync::RwLock<Vec<std::any::TypeId>> =
    std::sync::RwLock::new(Vec::new());

/// The [`FilterIndexInputAccess`](crate::internal::tests_hooks::FilterIndexInputAccess)
/// `FilterIndexInput` registers with
/// [`TestSecrets`](crate::internal::tests_hooks::TestSecrets): the method
/// reference `TEST_FILTER_INPUTS::add`.
#[derive(Debug)]
struct FilterIndexInputAccessImpl;

impl crate::internal::tests_hooks::FilterIndexInputAccess for FilterIndexInputAccessImpl {
    fn add_test_filter_type(&self, type_id: std::any::TypeId) {
        TEST_FILTER_INPUTS
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(type_id);
    }
}

/// Returns whether `type_id` was registered as a test filtering input.
///
/// Equivalent to `TEST_FILTER_INPUTS.contains(in.getClass())` in
/// `FilterIndexInput.unwrapOnlyTest`.
pub fn is_test_filter_input(type_id: std::any::TypeId) -> bool {
    TEST_FILTER_INPUTS
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(&type_id)
}

/// A test filtering-input type registered for the life of a test.
///
/// Registers through the accessor `FilterIndexInput` hands the test framework
/// (`TEST_FILTER_INPUTS::add`) and removes the registration again on drop, so
/// that a test leaves the process-wide list as it found it.
#[cfg(test)]
pub(crate) struct TestFilterInputRegistration(std::any::TypeId);

#[cfg(test)]
impl TestFilterInputRegistration {
    /// Registers `type_id` as a test filtering input.
    pub(crate) fn register(type_id: std::any::TypeId) -> Self {
        use crate::internal::tests_hooks::FilterIndexInputAccess as _;
        FilterIndexInputAccessImpl.add_test_filter_type(type_id);
        Self(type_id)
    }
}

#[cfg(test)]
impl Drop for TestFilterInputRegistration {
    fn drop(&mut self) {
        let mut inputs = TEST_FILTER_INPUTS
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(index) = inputs.iter().position(|id| *id == self.0) {
            inputs.remove(index);
        }
    }
}

/// Registers `FilterIndexInput`'s accessor with
/// [`TestSecrets`](crate::internal::tests_hooks::TestSecrets), once.
///
/// Equivalent to `FilterIndexInput`'s `static {}` block
/// (`FilterIndexInput.java:36-38`), which
/// `TestSecrets.ensureInitialized(FilterIndexInput.class)` triggers.
pub(crate) fn register_test_secrets() {
    static INITIALIZED: std::sync::Once = std::sync::Once::new();
    INITIALIZED.call_once(|| {
        crate::internal::tests_hooks::TestSecrets::set_filter_input_index_access(Some(
            std::sync::Arc::new(FilterIndexInputAccessImpl),
        ))
        .expect("INVARIANT: FilterIndexInput's static initializer runs once, from this file");
    });
}

#[cfg(test)]
/// Whether `actual` is `pattern` with each `{hash}` standing for a Java
/// identity hash: one or more lowercase hexadecimal digits.
pub(crate) fn matches_java_text(actual: &str, pattern: &str) -> bool {
    let mut rest = actual;
    for (i, part) in pattern.split("{hash}").enumerate() {
        if i > 0 {
            let digits = rest
                .find(|c: char| !c.is_ascii_hexdigit() || c.is_ascii_uppercase())
                .unwrap_or(rest.len());
            if digits == 0 {
                return false;
            }
            rest = &rest[digits..];
        }
        match rest.strip_prefix(part) {
            Some(after) => rest = after,
            None => return false,
        }
    }
    rest.is_empty()
}

// ---------------------------------------------------------------------------
// Object contracts: the `toString()` bodies of this module's store types
// ---------------------------------------------------------------------------

impl<B: std::ops::Deref<Target = [ByteBuffer]>> std::fmt::Display for ByteBuffersDataInput<B> {
    /// Port of `ByteBuffersDataInput.toString()`, which is
    /// `String.format(Locale.ROOT, "%,d bytes, block size: %,d, blocks: %,d,
    /// position: %,d%s", length(), blockSize(), blocks.length, position(),
    /// offset == 0 ? "" : ...)`.
    ///
    /// Two details of Java's arithmetic survive here:
    ///
    /// * the block size comes from [`ByteBuffersDataInput::block_size`], which
    ///   reports `1` for a one-block input exactly as Java's `blockSize()`
    ///   does.
    /// * `%,d` groups the digits in threes under `Locale.ROOT`.
    /// * `blocks.length` counts the input's views, the empty
    ///   `ByteBuffer.allocate(0)` a slice ending on a block boundary appends
    ///   included, and `offset` is the first view's position, which is not
    ///   zero for most slices.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::util::java_fmt::format_grouped;
        let block_size = self.block_size() as i64;
        write!(
            f,
            "{} bytes, block size: {}, blocks: {}, position: {}",
            format_grouped(self.length as i64),
            format_grouped(block_size),
            format_grouped(self.block_count as i64),
            format_grouped(self.pos as i64),
        )?;
        // `offset == 0 ? "" : String.format(Locale.ROOT, " [offset: %,d]",
        // offset)`.
        if self.offset != 0 {
            write!(f, " [offset: {}]", format_grouped(self.offset as i64))?;
        }
        Ok(())
    }
}

impl std::fmt::Display for ByteBuffersDataOutput {
    /// Port of `ByteBuffersDataOutput.toString()`, which is
    /// `String.format(Locale.ROOT, "%,d bytes, block size: %,d, blocks: %,d",
    /// size(), blockSize(), blocks.size())`.
    ///
    /// Java's `blocks` deque holds every allocated block, the one being filled
    /// included, and is empty until the first write; here the filled blocks are
    /// `completed` and the one being filled is `current`, a zero-capacity vector
    /// until the first allocation — the same accounting
    /// [`ByteBuffersDataOutput::ram_bytes_used`] uses.
    ///
    /// [`ByteBuffersDataOutput::ram_bytes_used`]: crate::util::Accountable::ram_bytes_used
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::util::java_fmt::format_grouped;
        let mut blocks = self.completed.len();
        if self.last_block().capacity() > 0 {
            blocks += 1;
        }
        write!(
            f,
            "{} bytes, block size: {}, blocks: {}",
            format_grouped(self.size() as i64),
            format_grouped(self.block_size() as i64),
            format_grouped(blocks as i64),
        )
    }
}

impl std::fmt::Display for NRTCachingDirectory {
    /// Port of `NRTCachingDirectory.toString()`, which
    /// [`Directory::directory_to_string`] renders.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.directory_to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::java_collections::JavaHashMap;
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    /// `concat_shared` is Java's `a + b + c`: the same text, whether it fits
    /// the stack buffer or not.
    #[test]
    fn concat_shared_joins_the_parts() {
        assert_eq!(&*concat_shared(&[]), "");
        assert_eq!(
            &*concat_shared(&["a(", "\u{e9}\u{1f600}", ")"]),
            "a(\u{e9}\u{1f600})"
        );
        let long = "x".repeat(600);
        assert_eq!(&*concat_shared(&["<", &long, ">"]), format!("<{long}>"));
        let exact = "y".repeat(510);
        assert_eq!(&*concat_shared(&["<", &exact, ">"]), format!("<{exact}>"));
    }

    /// `ByteBuffersDataOutput.toArrayCopy()` refuses content larger than a
    /// Java array with `RuntimeException("Data exceeds maximum size of a
    /// single byte array: " + size)` (`ByteBuffersDataOutput.java:288-299`).
    /// The two zero-filled 1 GiB blocks are never touched, so the kernel maps
    /// no memory for them.
    #[test]
    fn to_array_copy_refuses_content_past_a_java_array() {
        let mut output = ByteBuffersDataOutput::new();
        output.completed = vec![Arc::new(vec![0u8; 1 << 30]), Arc::new(vec![0u8; 1 << 30])];
        assert!(
            matches!(output.to_array_copy(), Err(ref __lerr) if matches!(&__lerr.kind, LuceneErrorKind::Unchecked { class: "java.lang.RuntimeException", message: Some(message), .. } if message == "Data exceeds maximum size of a single byte array: 2147483648"))
        );
    }

    /// Writes all primitive encodings to a [`VecDataOutput`] and reads
    /// them back from a [`ByteArrayDataInput`], asserting exact round-trip.
    #[test]
    fn byte_array_round_trip_primitives() {
        let mut out = VecDataOutput::new();

        out.write_byte(0x42).unwrap();
        out.write_short(i16::MIN).unwrap();
        out.write_short(-1).unwrap();
        out.write_short(0).unwrap();
        out.write_short(1).unwrap();
        out.write_short(i16::MAX).unwrap();
        out.write_int(i32::MIN).unwrap();
        out.write_int(-1).unwrap();
        out.write_int(0).unwrap();
        out.write_int(1).unwrap();
        out.write_int(i32::MAX).unwrap();
        out.write_long(i64::MIN).unwrap();
        out.write_long(-1).unwrap();
        out.write_long(0).unwrap();
        out.write_long(1).unwrap();
        out.write_long(i64::MAX).unwrap();
        out.write_float(f32::MIN).unwrap();
        out.write_float(-1.0).unwrap();
        out.write_float(-0.0).unwrap();
        out.write_float(0.0).unwrap();
        out.write_float(1.0).unwrap();
        out.write_float(f32::MAX).unwrap();
        out.write_float(f32::NAN).unwrap();
        out.write_float(f32::INFINITY).unwrap();
        out.write_float(f32::NEG_INFINITY).unwrap();
        out.write_double(f64::MIN).unwrap();
        out.write_double(-1.0).unwrap();
        out.write_double(-0.0).unwrap();
        out.write_double(0.0).unwrap();
        out.write_double(1.0).unwrap();
        out.write_double(f64::MAX).unwrap();
        out.write_double(f64::NAN).unwrap();
        out.write_double(f64::INFINITY).unwrap();
        out.write_double(f64::NEG_INFINITY).unwrap();

        let input_src = out.into_inner();
        let mut input = ByteArrayDataInput::new(&input_src);

        assert_eq!(input.read_byte().unwrap(), 0x42);
        assert_eq!(input.read_short().unwrap(), i16::MIN);
        assert_eq!(input.read_short().unwrap(), -1);
        assert_eq!(input.read_short().unwrap(), 0);
        assert_eq!(input.read_short().unwrap(), 1);
        assert_eq!(input.read_short().unwrap(), i16::MAX);
        assert_eq!(input.read_int().unwrap(), i32::MIN);
        assert_eq!(input.read_int().unwrap(), -1);
        assert_eq!(input.read_int().unwrap(), 0);
        assert_eq!(input.read_int().unwrap(), 1);
        assert_eq!(input.read_int().unwrap(), i32::MAX);
        assert_eq!(input.read_long().unwrap(), i64::MIN);
        assert_eq!(input.read_long().unwrap(), -1);
        assert_eq!(input.read_long().unwrap(), 0);
        assert_eq!(input.read_long().unwrap(), 1);
        assert_eq!(input.read_long().unwrap(), i64::MAX);
        assert_eq!(input.read_float().unwrap(), f32::MIN);
        assert_eq!(input.read_float().unwrap(), -1.0);
        assert_eq!(input.read_float().unwrap().to_bits(), (-0.0f32).to_bits());
        assert_eq!(input.read_float().unwrap(), 0.0);
        assert_eq!(input.read_float().unwrap(), 1.0);
        assert_eq!(input.read_float().unwrap(), f32::MAX);
        assert!(input.read_float().unwrap().is_nan());
        assert_eq!(input.read_float().unwrap(), f32::INFINITY);
        assert_eq!(input.read_float().unwrap(), f32::NEG_INFINITY);
        assert_eq!(input.read_double().unwrap(), f64::MIN);
        assert_eq!(input.read_double().unwrap(), -1.0);
        assert_eq!(input.read_double().unwrap().to_bits(), (-0.0f64).to_bits());
        assert_eq!(input.read_double().unwrap(), 0.0);
        assert_eq!(input.read_double().unwrap(), 1.0);
        assert_eq!(input.read_double().unwrap(), f64::MAX);
        assert!(input.read_double().unwrap().is_nan());
        assert_eq!(input.read_double().unwrap(), f64::INFINITY);
        assert_eq!(input.read_double().unwrap(), f64::NEG_INFINITY);
    }

    #[test]
    fn variable_length_integers_round_trip() {
        let values = [
            0i32,
            1,
            -1,
            127,
            128,
            -128,
            16383,
            16384,
            -16384,
            i32::MAX,
            i32::MIN,
            123456789,
            -123456789,
        ];

        let mut out = VecDataOutput::new();
        for &v in &values {
            out.write_v_int(v).unwrap();
        }
        for &v in &values {
            out.write_z_int(v).unwrap();
        }

        let input_src = out.into_inner();
        let mut input = ByteArrayDataInput::new(&input_src);
        for &v in &values {
            assert_eq!(
                input.read_v_int().unwrap(),
                v,
                "VInt round-trip failed for {v}"
            );
        }
        for &v in &values {
            assert_eq!(
                input.read_z_int().unwrap(),
                v,
                "ZInt round-trip failed for {v}"
            );
        }
    }

    #[test]
    fn variable_length_longs_round_trip() {
        let values = [
            0i64,
            1,
            127,
            128,
            16383,
            16384,
            i64::MAX,
            1234567890123456789,
        ];
        let signed = [
            0i64,
            1,
            -1,
            127,
            128,
            -128,
            16383,
            16384,
            -16384,
            i64::MAX,
            i64::MIN,
            1234567890123456789,
            -1234567890123456789,
        ];

        let mut out = VecDataOutput::new();
        for &v in &values {
            out.write_v_long(v).unwrap();
        }
        for &v in &signed {
            out.write_z_long(v).unwrap();
        }

        let input_src = out.into_inner();
        let mut input = ByteArrayDataInput::new(&input_src);
        for &v in &values {
            assert_eq!(
                input.read_v_long().unwrap(),
                v,
                "VLong round-trip failed for {v}"
            );
        }
        for &v in &signed {
            assert_eq!(
                input.read_z_long().unwrap(),
                v,
                "ZLong round-trip failed for {v}"
            );
        }
    }

    #[test]
    fn v_long_rejects_negative() {
        let mut out = VecDataOutput::new();
        assert!(out.write_v_long(-1).is_err());
    }

    #[test]
    fn strings_round_trip() {
        let strings = ["", "hello", "Hello, 世界!", "\u{0000}\u{00FF}", "αβγδε"];
        let mut out = VecDataOutput::new();
        for &s in &strings {
            out.write_string(s).unwrap();
        }

        let input_src = out.into_inner();
        let mut input = ByteArrayDataInput::new(&input_src);
        for &s in &strings {
            assert_eq!(input.read_string().unwrap(), s);
        }
    }

    #[test]
    fn map_of_strings_round_trip() {
        let mut map: JavaHashMap<String> = JavaHashMap::new();
        map.insert("key1".to_string(), "value1".to_string());
        map.insert("key2".to_string(), "value2".to_string());
        map.insert("empty".to_string(), "".to_string());

        let mut out = VecDataOutput::new();
        out.write_map_of_strings(&map).unwrap();

        let input_src = out.into_inner();
        let mut input = ByteArrayDataInput::new(&input_src);
        let decoded = input.read_map_of_strings().unwrap();
        assert_eq!(decoded.to_std(), map.to_std());
    }

    #[test]
    fn set_of_strings_round_trip() {
        let mut set = JavaHashSet::new();
        set.insert("alpha".to_string());
        set.insert("beta".to_string());
        set.insert("gamma".to_string());

        let mut out = VecDataOutput::new();
        out.write_set_of_strings(&set).unwrap();

        let input_src = out.into_inner();
        let mut input = ByteArrayDataInput::new(&input_src);
        let decoded = input.read_set_of_strings().unwrap();
        assert_eq!(decoded.to_std(), set.to_std());
    }

    #[test]
    fn bulk_byte_array_round_trip() {
        let data: Vec<u8> = (0..=255).collect();
        let mut out = VecDataOutput::new();
        out.write_bytes(&data, 0, data.len()).unwrap();

        let input_src = out.into_inner();
        let mut input = ByteArrayDataInput::new(&input_src);
        let mut decoded = vec![0u8; data.len()];
        let len = decoded.len();
        input.read_bytes(Some(&mut decoded), 0, len).unwrap();
        assert_eq!(decoded, data);
    }

    #[test]
    fn bulk_numeric_arrays_round_trip() {
        let ints: Vec<i32> = (-100..100).collect();
        let longs: Vec<i64> = (-100..100).map(|i| i as i64 * 1_000_000).collect();
        let floats: Vec<f32> = (0..100).map(|i| i as f32 * 0.5).collect();
        let doubles: Vec<f64> = (0..100).map(|i| i as f64 * 0.25).collect();

        let mut out = VecDataOutput::new();
        out.write_ints(&ints, 0, ints.len()).unwrap();
        out.write_longs(&longs, 0, longs.len()).unwrap();
        out.write_floats(&floats, 0, floats.len()).unwrap();
        out.write_doubles(&doubles, 0, doubles.len()).unwrap();

        let input_src = out.into_inner();
        let mut input = ByteArrayDataInput::new(&input_src);
        let mut decoded_ints = vec![0i32; ints.len()];
        let mut decoded_longs = vec![0i64; longs.len()];
        let mut decoded_floats = vec![0f32; floats.len()];
        let mut decoded_doubles = vec![0f64; doubles.len()];
        input
            .read_ints(Some(&mut decoded_ints), 0, ints.len())
            .unwrap();
        input
            .read_longs(Some(&mut decoded_longs), 0, longs.len())
            .unwrap();
        input
            .read_floats(Some(&mut decoded_floats), 0, floats.len())
            .unwrap();
        input
            .read_doubles(&mut decoded_doubles, 0, doubles.len())
            .unwrap();

        assert_eq!(decoded_ints, ints);
        assert_eq!(decoded_longs, longs);
        assert_eq!(decoded_floats, floats);
        assert_eq!(decoded_doubles, doubles);
    }

    #[test]
    fn skip_bytes_advances_position() {
        let mut out = VecDataOutput::new();
        out.write_int(0x11111111).unwrap();
        out.write_int(0x22222222).unwrap();
        out.write_int(0x33333333).unwrap();

        let input_src = out.into_inner();
        let mut input = ByteArrayDataInput::new(&input_src);
        assert_eq!(input.read_int().unwrap(), 0x11111111);
        input.skip_bytes(4).unwrap();
        assert_eq!(input.read_int().unwrap(), 0x33333333);
    }

    #[test]
    fn copy_bytes_transfers_data() {
        let mut out = VecDataOutput::new();
        out.write_int(0xAABBCCDDu32 as i32).unwrap();
        out.write_long(0x1122334455667788u64 as i64).unwrap();
        out.write_string("copied").unwrap();

        let source_bytes = out.into_inner();
        let mut source = ByteArrayDataInput::new(&source_bytes);
        let mut destination = VecDataOutput::new();
        destination
            .copy_bytes(&mut source, source_bytes.len() as i64)
            .unwrap();

        assert_eq!(destination.into_inner(), source_bytes);
    }

    #[test]
    // `DataOutput.copyBytes` asserts `numBytes >= 0`: a debug build, like Java
    // under `-ea`, stops there.
    #[cfg_attr(debug_assertions, should_panic(expected = "numBytes=-1"))]
    fn copy_bytes_of_a_negative_count_copies_nothing() {
        let mut out = VecDataOutput::new();
        let mut input = ByteArrayDataInput::new(&[1, 2, 3]);
        out.copy_bytes(&mut input, -1).unwrap();
        assert_eq!(input.position(), 0);
        assert!(out.into_inner().is_empty());
    }

    /// `ByteBuffersIndexInput.readBytes(byte[], int, int)` is `ensureOpen()`,
    /// then `ByteBuffersDataInput.readBytes` (`ByteBuffersIndexInput.java:
    /// 83-86`, `ByteBuffersDataInput.java:143-167`), whose loop runs while
    /// `len > 0`: a negative length reads nothing on an open input. A negative
    /// destination offset ends at the end of the stream first, and otherwise
    /// fails the range check of the first chunk, past which the position is.
    #[test]
    fn byte_buffers_input_reads_out_of_range_arguments_as_lucene_does() {
        let mut out = ByteBuffersDataOutput::new();
        out.write_bytes(&[1, 2, 3], 0, 3).unwrap();
        let mut input = ByteBuffersIndexInput::new(out.to_data_input().unwrap(), "test");
        let mut dst = [9u8; 4];

        read_bytes_java(&mut input, &mut dst, 0, -1).unwrap();
        read_bytes_java(&mut input, &mut dst, -5, -1).unwrap();
        assert_eq!((input.file_pointer().unwrap(), dst), (0, [9; 4]));

        let error = read_bytes_java(&mut input, &mut dst, -1, 10).unwrap_err();
        assert_eq!(
            error.to_string(),
            "java.lang.IndexOutOfBoundsException: Range [-1, -1 + 3) out of bounds for length 4"
        );
        assert_eq!((input.file_pointer().unwrap(), dst), (3, [9; 4]));

        let error = read_bytes_java(&mut input, &mut dst, -1, 1).unwrap_err();
        assert!(
            matches!(&error.kind, LuceneErrorKind::Io(e) if e.kind() == io::ErrorKind::UnexpectedEof),
            "{error:?}"
        );

        input.close().unwrap();
        let error = read_bytes_java(&mut input, &mut dst, 0, -1).unwrap_err();
        assert!(
            matches!(&error.kind, LuceneErrorKind::AlreadyClosed { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn read_bytes_buffered_ignores_use_buffer_hint() {
        let data = vec![1u8, 2, 3, 4, 5];
        let mut input = ByteArrayDataInput::new(&data);
        let mut buf = vec![0u8; 5];
        input
            .read_bytes_buffered(Some(&mut buf), 0, 5, false)
            .unwrap();
        assert_eq!(buf, data);

        let mut input2 = ByteArrayDataInput::new(&data);
        let mut buf2 = vec![0u8; 5];
        input2
            .read_bytes_buffered(Some(&mut buf2), 0, 5, true)
            .unwrap();
        assert_eq!(buf2, data);
    }

    #[test]
    fn unexpected_eof_errors() {
        let input_src = vec![0x80; 2];
        let mut input = ByteArrayDataInput::new(&input_src);
        assert!(input.read_v_int().is_err());
        assert!(input.read_string().is_err());
        // `ByteArrayDataInput.skipBytes` is `pos += count` with no check
        // (`ByteArrayDataInput.java:79-82`): the skip succeeds and the next
        // read past the buffer fails.
        input.skip_bytes(10).unwrap();
        assert!(input.read_byte().is_err());
    }

    #[test]
    fn write_bytes_full_helper() {
        let data = vec![0xABu8, 0xCD, 0xEF];
        let mut out = VecDataOutput::new();
        out.write_bytes_full(&data, 2).unwrap();
        assert_eq!(out.into_inner(), vec![0xAB, 0xCD]);
    }

    #[test]
    fn byte_order_is_little_endian() {
        let mut out = VecDataOutput::new();
        out.write_short(0x1234).unwrap();
        out.write_int(0x12345678).unwrap();
        out.write_long(0x123456789ABCDEF0i64).unwrap();

        assert_eq!(
            out.as_inner(),
            &[
                0x34, 0x12, // short LE
                0x78, 0x56, 0x34, 0x12, // int LE
                0xF0, 0xDE, 0xBC, 0x9A, 0x78, 0x56, 0x34, 0x12, // long LE
            ]
        );
    }

    #[test]
    fn v_int_encoding_matches_reference_values() {
        let cases: &[(i32, &[u8])] = &[
            (0, &[0x00]),
            (1, &[0x01]),
            (127, &[0x7F]),
            (128, &[0x80, 0x01]),
            (129, &[0x81, 0x01]),
            (16383, &[0xFF, 0x7F]),
            (16384, &[0x80, 0x80, 0x01]),
        ];

        for &(value, expected) in cases {
            let mut out = VecDataOutput::new();
            out.write_v_int(value).unwrap();
            assert_eq!(
                out.into_inner(),
                expected,
                "VInt encoding mismatch for {value}"
            );
        }
    }

    #[test]
    fn z_int_encoding_matches_reference_values() {
        let cases: &[(i32, &[u8])] = &[
            (0, &[0x00]),
            (-1, &[0x01]),
            (1, &[0x02]),
            (-2, &[0x03]),
            (2, &[0x04]),
        ];

        for &(value, expected) in cases {
            let mut out = VecDataOutput::new();
            out.write_z_int(value).unwrap();
            assert_eq!(
                out.into_inner(),
                expected,
                "ZInt encoding mismatch for {value}"
            );
        }
    }

    // -------------------------------------------------------------------------
    // ByteBuffersDataInput / ByteBuffersDataOutput tests
    // -------------------------------------------------------------------------

    /// Writes all primitive encodings to a [`ByteBuffersDataOutput`] and reads
    /// them back via a [`ByteBuffersDataInput`], asserting exact round-trip.
    #[test]
    fn byte_buffers_round_trip_primitives() {
        let mut out = ByteBuffersDataOutput::new();

        out.write_byte(0x42).unwrap();
        out.write_short(i16::MIN).unwrap();
        out.write_short(-1).unwrap();
        out.write_short(0).unwrap();
        out.write_short(1).unwrap();
        out.write_short(i16::MAX).unwrap();
        out.write_int(i32::MIN).unwrap();
        out.write_int(-1).unwrap();
        out.write_int(0).unwrap();
        out.write_int(1).unwrap();
        out.write_int(i32::MAX).unwrap();
        out.write_long(i64::MIN).unwrap();
        out.write_long(-1).unwrap();
        out.write_long(0).unwrap();
        out.write_long(1).unwrap();
        out.write_long(i64::MAX).unwrap();
        out.write_float(f32::MIN).unwrap();
        out.write_float(-1.0).unwrap();
        out.write_float(-0.0).unwrap();
        out.write_float(0.0).unwrap();
        out.write_float(1.0).unwrap();
        out.write_float(f32::MAX).unwrap();
        out.write_float(f32::NAN).unwrap();
        out.write_float(f32::INFINITY).unwrap();
        out.write_float(f32::NEG_INFINITY).unwrap();
        out.write_double(f64::MIN).unwrap();
        out.write_double(-1.0).unwrap();
        out.write_double(-0.0).unwrap();
        out.write_double(0.0).unwrap();
        out.write_double(1.0).unwrap();
        out.write_double(f64::MAX).unwrap();
        out.write_double(f64::NAN).unwrap();
        out.write_double(f64::INFINITY).unwrap();
        out.write_double(f64::NEG_INFINITY).unwrap();

        let mut input = out.to_data_input().unwrap();

        assert_eq!(input.read_byte().unwrap(), 0x42);
        assert_eq!(input.read_short().unwrap(), i16::MIN);
        assert_eq!(input.read_short().unwrap(), -1);
        assert_eq!(input.read_short().unwrap(), 0);
        assert_eq!(input.read_short().unwrap(), 1);
        assert_eq!(input.read_short().unwrap(), i16::MAX);
        assert_eq!(input.read_int().unwrap(), i32::MIN);
        assert_eq!(input.read_int().unwrap(), -1);
        assert_eq!(input.read_int().unwrap(), 0);
        assert_eq!(input.read_int().unwrap(), 1);
        assert_eq!(input.read_int().unwrap(), i32::MAX);
        assert_eq!(input.read_long().unwrap(), i64::MIN);
        assert_eq!(input.read_long().unwrap(), -1);
        assert_eq!(input.read_long().unwrap(), 0);
        assert_eq!(input.read_long().unwrap(), 1);
        assert_eq!(input.read_long().unwrap(), i64::MAX);
        assert_eq!(input.read_float().unwrap(), f32::MIN);
        assert_eq!(input.read_float().unwrap(), -1.0);
        assert_eq!(input.read_float().unwrap().to_bits(), (-0.0f32).to_bits());
        assert_eq!(input.read_float().unwrap(), 0.0);
        assert_eq!(input.read_float().unwrap(), 1.0);
        assert_eq!(input.read_float().unwrap(), f32::MAX);
        assert!(input.read_float().unwrap().is_nan());
        assert_eq!(input.read_float().unwrap(), f32::INFINITY);
        assert_eq!(input.read_float().unwrap(), f32::NEG_INFINITY);
        assert_eq!(input.read_double().unwrap(), f64::MIN);
        assert_eq!(input.read_double().unwrap(), -1.0);
        assert_eq!(input.read_double().unwrap().to_bits(), (-0.0f64).to_bits());
        assert_eq!(input.read_double().unwrap(), 0.0);
        assert_eq!(input.read_double().unwrap(), 1.0);
        assert_eq!(input.read_double().unwrap(), f64::MAX);
        assert!(input.read_double().unwrap().is_nan());
        assert_eq!(input.read_double().unwrap(), f64::INFINITY);
        assert_eq!(input.read_double().unwrap(), f64::NEG_INFINITY);
    }

    #[test]
    fn byte_buffers_variable_length_integers_round_trip() {
        let values = [
            0i32,
            1,
            -1,
            127,
            128,
            -128,
            16383,
            16384,
            -16384,
            i32::MAX,
            i32::MIN,
            123456789,
            -123456789,
        ];

        let mut out = ByteBuffersDataOutput::new();
        for &v in &values {
            out.write_v_int(v).unwrap();
        }
        for &v in &values {
            out.write_z_int(v).unwrap();
        }

        let mut input = out.to_data_input().unwrap();
        for &v in &values {
            assert_eq!(
                input.read_v_int().unwrap(),
                v,
                "VInt round-trip failed for {v}"
            );
        }
        for &v in &values {
            assert_eq!(
                input.read_z_int().unwrap(),
                v,
                "ZInt round-trip failed for {v}"
            );
        }
    }

    #[test]
    fn byte_buffers_variable_length_longs_round_trip() {
        let values = [
            0i64,
            1,
            127,
            128,
            16383,
            16384,
            i64::MAX,
            1234567890123456789,
        ];
        let signed = [
            0i64,
            1,
            -1,
            127,
            128,
            -128,
            16383,
            16384,
            -16384,
            i64::MAX,
            i64::MIN,
            1234567890123456789,
            -1234567890123456789,
        ];

        let mut out = ByteBuffersDataOutput::new();
        for &v in &values {
            out.write_v_long(v).unwrap();
        }
        for &v in &signed {
            out.write_z_long(v).unwrap();
        }

        let mut input = out.to_data_input().unwrap();
        for &v in &values {
            assert_eq!(
                input.read_v_long().unwrap(),
                v,
                "VLong round-trip failed for {v}"
            );
        }
        for &v in &signed {
            assert_eq!(
                input.read_z_long().unwrap(),
                v,
                "ZLong round-trip failed for {v}"
            );
        }
    }

    #[test]
    fn byte_buffers_strings_round_trip() {
        let strings = ["", "hello", "Hello, 世界!", "\u{0000}\u{00FF}", "αβγδε"];
        let mut out = ByteBuffersDataOutput::new();
        for &s in &strings {
            out.write_string(s).unwrap();
        }

        let mut input = out.to_data_input().unwrap();
        for &s in &strings {
            assert_eq!(input.read_string().unwrap(), s);
        }
    }

    #[test]
    fn byte_buffers_map_and_set_of_strings_round_trip() {
        let mut map: JavaHashMap<String> = JavaHashMap::new();
        map.insert("key1".to_string(), "value1".to_string());
        map.insert("key2".to_string(), "value2".to_string());
        map.insert("empty".to_string(), "".to_string());

        let mut set = JavaHashSet::new();
        set.insert("alpha".to_string());
        set.insert("beta".to_string());
        set.insert("gamma".to_string());

        let mut out = ByteBuffersDataOutput::new();
        out.write_map_of_strings(&map).unwrap();
        out.write_set_of_strings(&set).unwrap();

        let mut input = out.to_data_input().unwrap();
        assert_eq!(input.read_map_of_strings().unwrap().to_std(), map.to_std());
        assert_eq!(input.read_set_of_strings().unwrap().to_std(), set.to_std());
    }

    #[test]
    fn byte_buffers_bulk_byte_array_round_trip() {
        let data: Vec<u8> = (0..=255).collect();
        let mut out = ByteBuffersDataOutput::new();
        out.write_bytes(&data, 0, data.len()).unwrap();

        let mut input = out.to_data_input().unwrap();
        let mut decoded = vec![0u8; data.len()];
        let len = decoded.len();
        input.read_bytes(Some(&mut decoded), 0, len).unwrap();
        assert_eq!(decoded, data);
    }

    #[test]
    fn byte_buffers_bulk_numeric_arrays_round_trip() {
        let ints: Vec<i32> = (-100..100).collect();
        let longs: Vec<i64> = (-100..100).map(|i| i as i64 * 1_000_000).collect();
        let floats: Vec<f32> = (0..100).map(|i| i as f32 * 0.5).collect();
        let doubles: Vec<f64> = (0..100).map(|i| i as f64 * 0.25).collect();

        let mut out = ByteBuffersDataOutput::new();
        out.write_ints(&ints, 0, ints.len()).unwrap();
        out.write_longs(&longs, 0, longs.len()).unwrap();
        out.write_floats(&floats, 0, floats.len()).unwrap();
        out.write_doubles(&doubles, 0, doubles.len()).unwrap();

        let mut input = out.to_data_input().unwrap();
        let mut decoded_ints = vec![0i32; ints.len()];
        let mut decoded_longs = vec![0i64; longs.len()];
        let mut decoded_floats = vec![0f32; floats.len()];
        let mut decoded_doubles = vec![0f64; doubles.len()];
        input
            .read_ints(Some(&mut decoded_ints), 0, ints.len())
            .unwrap();
        input
            .read_longs(Some(&mut decoded_longs), 0, longs.len())
            .unwrap();
        input
            .read_floats(Some(&mut decoded_floats), 0, floats.len())
            .unwrap();
        input
            .read_doubles(&mut decoded_doubles, 0, doubles.len())
            .unwrap();

        assert_eq!(decoded_ints, ints);
        assert_eq!(decoded_longs, longs);
        assert_eq!(decoded_floats, floats);
        assert_eq!(decoded_doubles, doubles);
    }

    #[test]
    fn byte_buffers_skip_bytes_and_seek() {
        let mut out = ByteBuffersDataOutput::new();
        out.write_int(0x11111111).unwrap();
        out.write_int(0x22222222).unwrap();
        out.write_int(0x33333333).unwrap();

        let mut input = out.to_data_input().unwrap();
        assert_eq!(input.read_int().unwrap(), 0x11111111);
        input.skip_bytes(4).unwrap();
        assert_eq!(input.read_int().unwrap(), 0x33333333);

        input.seek(0).unwrap();
        assert_eq!(input.position(), 0);
        assert_eq!(input.read_int().unwrap(), 0x11111111);

        input.seek(8).unwrap();
        assert_eq!(input.read_int().unwrap(), 0x33333333);
    }

    #[test]
    fn byte_buffers_random_access_reads() {
        let mut out = ByteBuffersDataOutput::new();
        out.write_short(0x1234).unwrap();
        out.write_int(0x12345678).unwrap();
        out.write_long(0x123456789ABCDEF0i64).unwrap();

        let input = out.to_data_input().unwrap();
        assert_eq!(input.read_short_at(0).unwrap(), 0x1234);
        assert_eq!(input.read_int_at(2).unwrap(), 0x12345678);
        assert_eq!(input.read_long_at(6).unwrap(), 0x123456789ABCDEF0i64);
        assert_eq!(input.read_byte_at(6).unwrap(), 0xF0);

        let mut buf = [0u8; 6];
        input.read_bytes_at(2, &mut buf, 0, 6).unwrap();
        assert_eq!(buf, [0x78, 0x56, 0x34, 0x12, 0xF0, 0xDE]);
    }

    #[test]
    fn byte_buffers_slice_round_trip() {
        let mut out = ByteBuffersDataOutput::new();
        out.write_int(0x11111111).unwrap();
        out.write_int(0x22222222).unwrap();
        out.write_int(0x33333333).unwrap();
        out.write_int(0x44444444).unwrap();

        let input = out.to_data_input().unwrap();
        let sliced = input.slice(4, 8).unwrap();
        let mut sub = vec![0u8; 8];
        let mut reader = sliced;
        reader.read_bytes(Some(&mut sub), 0, 8).unwrap();
        assert_eq!(
            sub,
            0x22222222u32
                .to_le_bytes()
                .into_iter()
                .chain(0x33333333u32.to_le_bytes())
                .collect::<Vec<_>>()
        );
    }

    /// `ByteBuffersDataInput.slice` (`ByteBuffersDataInput.java:406-418,
    /// 487-523`) hands out read-only views of the same blocks: a slice, a
    /// slice of a slice and an index input's clone read the source's bytes in
    /// place (rmp #575: the port joined the views into a new block, a copy of
    /// every sliced byte on each `slice`/`clone`).
    #[test]
    fn byte_buffers_slices_and_clones_share_the_blocks() {
        let blocks: Vec<Vec<u8>> = (0..3u8)
            .map(|b| (0..1024).map(|i| (i as u8) ^ b).collect())
            .collect();
        let expected: Vec<u8> = blocks.concat();
        let input = ByteBuffersDataInput::with_first_position(blocks, 10).unwrap();
        let first = input.blocks[0].as_slice().as_ptr();

        let slice = input.slice(100, 2000).unwrap();
        assert!(
            Arc::ptr_eq(&slice.blocks, &input.blocks),
            "no new block list"
        );
        assert_eq!(
            slice.blocks[0].as_slice().as_ptr(),
            first,
            "no copied block"
        );
        let nested = slice.slice(1, 1500).unwrap();
        assert!(Arc::ptr_eq(&nested.blocks, &input.blocks));
        let mut read = vec![0u8; 1500];
        nested.read_bytes_at(0, &mut read, 0, 1500).unwrap();
        assert_eq!(read, expected[111..1611]);

        let index_input = ByteBuffersIndexInput::new(input, "shared");
        let mut clone = index_input.clone_input().unwrap();
        clone.seek(5).unwrap();
        assert_eq!(clone.read_byte().unwrap(), expected[15]);
        let shared = index_input.input().unwrap();
        assert!(Arc::ptr_eq(
            &shared.slice(0, 5).unwrap().blocks,
            &shared.blocks
        ));
    }

    /// The view run of a slice reproduces Java's view list
    /// (`ByteBuffersDataInput.java:487-523` and the constructor, `:55-83`):
    /// `blocks.length` counts the empty `ByteBuffer.allocate(0)` a slice
    /// ending on a block boundary appends, `offset` is the first view's
    /// position (printed by `toString()`), the bytes past the last view's
    /// limit are out of the stream, and `ramBytesUsed()` charges each view's
    /// whole block.
    #[test]
    fn byte_buffers_slice_views_follow_java_layout() {
        let blocks: Vec<Vec<u8>> = (0..3u8).map(|b| vec![b + 1; 1024]).collect();
        let input = ByteBuffersDataInput::new(blocks).unwrap();
        let ref_bytes = crate::util::RamUsageEstimator::NUM_BYTES_OBJECT_REF;

        // Ends inside block 2: views [b0 @ 1000, b1, b2 up to 1000].
        let whole = input.slice(1000, 2048).unwrap();
        assert_eq!(
            whole.to_string(),
            "2,048 bytes, block size: 1,024, blocks: 3, position: 0 [offset: 1,000]"
        );
        assert_eq!(
            crate::util::Accountable::ram_bytes_used(&whole),
            3 * ref_bytes + 3 * 1024
        );
        let mut all = vec![0u8; 2048];
        whole.read_bytes_at(0, &mut all, 0, 2048).unwrap();
        assert_eq!(all, [vec![1u8; 24], vec![2; 1024], vec![3; 1000]].concat());

        // Ends on the boundary of block 1: [b0 @ 1000, b1, allocate(0)].
        let tail = input.slice(1000, 1048).unwrap();
        assert_eq!(
            tail.to_string(),
            "1,048 bytes, block size: 1,024, blocks: 3, position: 0 [offset: 1,000]"
        );
        assert_eq!(
            crate::util::Accountable::ram_bytes_used(&tail),
            3 * ref_bytes + 2 * 1024
        );
        assert_eq!(tail.read_byte_at(23).unwrap(), 1);
        assert_eq!(tail.read_byte_at(24).unwrap(), 2);
        assert_eq!(tail.read_int_at(1044).unwrap(), 0x0202_0202);
        assert!(tail.read_byte_at(1048).is_err());
        // A hostile absolute position: `offset + pos` wraps as Java's `long`
        // does (an error, not an overflow panic; `fuzz_doc_values` found it).
        assert!(tail.read_byte_at(i64::MAX as usize).is_err());
        assert!(tail.read_long_at(i64::MAX as usize - 3).is_err());

        // Inside one block: one view, Java's single-block layout.
        let mut inner = input.slice(1030, 5).unwrap();
        assert_eq!(
            inner.to_string(),
            "5 bytes, block size: 1, blocks: 1, position: 0 [offset: 6]"
        );
        let mut five = [0u8; 6];
        assert!(inner.read_bytes(Some(&mut five), 0, 6).is_err(), "limit");
        inner.seek(0).unwrap();
        inner.read_bytes(Some(&mut five), 0, 5).unwrap();
        assert_eq!(five, [2, 2, 2, 2, 2, 0]);
        assert_eq!(
            inner.slice(1, 3).unwrap().to_string(),
            "3 bytes, block size: 1, blocks: 1, position: 0 [offset: 7]"
        );

        // Empty at a boundary: the lone allocate(0) view, charged nothing.
        let empty = input.slice(1024, 0).unwrap();
        assert_eq!(
            empty.to_string(),
            "0 bytes, block size: 1, blocks: 1, position: 0"
        );
        assert_eq!(crate::util::Accountable::ram_bytes_used(&empty), ref_bytes);
        assert_eq!(input.slice(3072, 0).unwrap().length(), 0);

        // Out of bounds: Java's message, with the source's `toString()`.
        let error = whole.slice(1, 2048).unwrap_err();
        assert!(error.to_string().contains(
            "slice(offset=1, length=2048) is out of bounds: 2,048 bytes, block size: 1,024, \
             blocks: 3, position: 0 [offset: 1,000]"
        ));
    }

    #[test]
    fn byte_buffers_to_array_copy_matches_content() {
        let mut out = ByteBuffersDataOutput::new();
        out.write_int(0xAABBCCDDu32 as i32).unwrap();
        out.write_long(0x1122334455667788u64 as i64).unwrap();
        out.write_string("copied").unwrap();

        let bytes = out.to_array_copy().unwrap();
        let mut input = ByteArrayDataInput::new(&bytes);
        assert_eq!(input.read_int().unwrap(), 0xAABBCCDDu32 as i32);
        assert_eq!(input.read_long().unwrap(), 0x1122334455667788u64 as i64);
        assert_eq!(input.read_string().unwrap(), "copied");
    }

    #[test]
    fn byte_buffers_copy_bytes_transfers_data() {
        let mut out = ByteBuffersDataOutput::new();
        out.write_int(0xAABBCCDDu32 as i32).unwrap();
        out.write_long(0x1122334455667788u64 as i64).unwrap();
        out.write_string("copied").unwrap();

        let source_bytes = out.to_array_copy().unwrap();
        let mut source = ByteArrayDataInput::new(&source_bytes);
        let mut destination = ByteBuffersDataOutput::new();
        destination
            .copy_bytes(&mut source, source_bytes.len() as i64)
            .unwrap();

        assert_eq!(destination.to_array_copy().unwrap(), source_bytes);
    }

    #[test]
    // `DataOutput.copyBytes` asserts `numBytes >= 0`: a debug build, like Java
    // under `-ea`, stops there.
    #[cfg_attr(debug_assertions, should_panic(expected = "numBytes=-1"))]
    fn byte_buffers_copy_bytes_rejects_negative() {
        let mut out = ByteBuffersDataOutput::new();
        let mut input = ByteBuffersDataInput::new(vec![Vec::new()]).unwrap();
        assert!(out.copy_bytes(&mut input, -1).is_err());
    }

    /// The message of an `IllegalArgumentException`.
    fn illegal_argument_message(error: LuceneError) -> String {
        match error.into_kind() {
            LuceneErrorKind::IllegalArgument { message, .. } => message,
            other => panic!("not an IllegalArgumentException: {other:?}"),
        }
    }

    /// `ByteBuffer` views share their block and carry Java's position and
    /// limit (`java.nio.Buffer.position(int)`, `limit(int)`), and an input
    /// over views of one page — `TestByteBuffersDataInput.testSlicingLargeBuffers`
    /// (`TestByteBuffersDataInput.java:243-265`) — holds the page once.
    #[test]
    fn byte_buffer_views_of_one_page_share_it() {
        let page = ByteBuffer::wrap((0..1024u32).map(|i| i as u8).collect());
        let mut views: Vec<ByteBuffer> = (0..4).map(|_| page.duplicate()).collect();
        views[3].set_limit(100).unwrap();
        views[0].set_position(10).unwrap();
        assert!(views.iter().all(|v| Arc::ptr_eq(&v.content, &page.content)));
        let input = ByteBuffersDataInput::new(views).unwrap();
        assert!(input
            .blocks
            .iter()
            .all(|v| Arc::ptr_eq(&v.content, &page.content)));
        assert_eq!(input.length(), 3 * 1024 - 10 + 100);
        assert_eq!(input.read_byte_at(0).unwrap(), 10);
        assert_eq!(input.read_byte_at(1024 - 10).unwrap(), 0);
        assert_eq!(input.read_byte_at(3 * 1024 - 10 + 99).unwrap(), 99);
        assert!(input.read_byte_at(3 * 1024 - 10 + 100).is_err());

        let mut view = page.duplicate();
        assert_eq!(
            illegal_argument_message(view.set_limit(1025).unwrap_err()),
            "newLimit > capacity: (1025 > 1024)"
        );
        view.set_position(8).unwrap();
        view.set_limit(5).unwrap();
        assert_eq!((view.position(), view.limit(), view.remaining()), (5, 5, 0));
        assert_eq!(
            illegal_argument_message(view.set_position(6).unwrap_err()),
            "newPosition > limit: (6 > 5)"
        );
    }

    /// `ensureAssumptions` refuses an intermediate view with a position
    /// (`ByteBuffersDataInput.java:466-471`), naming the buffer by its
    /// `toString()`.
    #[test]
    fn byte_buffers_input_refuses_a_positioned_intermediate_view() {
        let page = ByteBuffer::wrap(vec![0u8; 1024]);
        let mut middle = page.duplicate();
        middle.set_position(1).unwrap();
        let error = ByteBuffersDataInput::new(vec![page.duplicate(), middle, page.duplicate()])
            .unwrap_err();
        assert_eq!(
            illegal_argument_message(error),
            "All buffers except for the first one must have position() == 0: \
             java.nio.HeapByteBuffer[pos=1 lim=1024 cap=1024]"
        );
    }

    /// `toDataInput()` views the output's blocks (`ByteBuffersDataOutput.java:236-247,
    /// 277-279`): the filled blocks are shared, not copied; the block being
    /// filled is shared once `share_current_block` moved it, and writing on
    /// takes it back, copied only while an input still views it, so the input
    /// keeps the content it was taken over.
    #[test]
    fn byte_buffers_to_data_input_shares_the_blocks() {
        use crate::util::Accountable;
        let bytes: Vec<u8> = (0..2500u32).map(|i| (i % 251) as u8).collect();
        let mut out = ByteBuffersDataOutput::new();
        out.write_bytes(&bytes, 0, bytes.len()).unwrap();
        let ram = out.ram_bytes_used();

        let input = out.to_data_input().unwrap();
        assert_eq!(input.blocks.len(), 3);
        assert!(Arc::ptr_eq(&input.blocks[0].content, &out.completed[0]));
        assert!(Arc::ptr_eq(&input.blocks[1].content, &out.completed[1]));

        out.share_current_block();
        assert_eq!((out.size(), out.ram_bytes_used()), (2500, ram));
        assert_eq!(out.to_string(), "2,500 bytes, block size: 1,024, blocks: 3");
        let mut shared = out.to_data_input().unwrap();
        let last = out
            .shared_current
            .clone()
            .expect("the last block is shared");
        assert!(Arc::ptr_eq(&shared.blocks[2].content, &last));
        drop(last);

        out.write_bytes(&bytes, 0, 100).unwrap();
        assert!(out.shared_current.is_none());
        let mut read = vec![0u8; 2500];
        shared.read_bytes(Some(&mut read), 0, 2500).unwrap();
        assert_eq!(read, bytes, "the input keeps the content it viewed");
        let mut expected = bytes.clone();
        expected.extend_from_slice(&bytes[..100]);
        assert_eq!(out.to_array_copy().unwrap(), expected);
        assert_eq!(out.ram_bytes_used(), ram);

        drop((input, shared));
        out.share_current_block();
        let block = out.shared_current.as_ref().unwrap().as_ptr();
        out.write_byte(7).unwrap();
        assert_eq!(out.current.as_ptr(), block, "taken back without a copy");
        expected.push(7);
        assert_eq!(out.to_array_copy().unwrap(), expected);
    }

    #[test]
    fn byte_buffers_empty_output_to_input() {
        let out = ByteBuffersDataOutput::new();
        assert_eq!(out.size(), 0);
        let mut input = out.to_data_input().unwrap();
        assert_eq!(input.length(), 0);
        assert!(input.read_byte().is_err());
    }

    #[test]
    fn byte_buffers_size_and_reset() {
        let mut out = ByteBuffersDataOutput::new();
        out.write_int(0x12345678).unwrap();
        assert_eq!(out.size(), 4);
        out.write_int(0x9ABCDEF0u32 as i32).unwrap();
        assert_eq!(out.size(), 8);

        out.reset().unwrap();
        assert_eq!(out.size(), 0);

        out.write_byte(0x42).unwrap();
        assert_eq!(out.size(), 1);
    }

    #[test]
    fn byte_buffers_resettable_instance_recycles() {
        let mut out = ByteBuffersDataOutput::new_resettable_instance();
        // Write enough to force allocation.
        for _ in 0..2048 {
            out.write_byte(0xAA).unwrap();
        }
        assert!(out.size() >= 2048);

        out.reset().unwrap();
        assert_eq!(out.size(), 0);

        // Re-writing should reuse buffers without issue.
        for _ in 0..2048 {
            out.write_byte(0xBB).unwrap();
        }
        assert_eq!(out.size(), 2048);
    }

    #[test]
    fn byte_buffers_block_boundary_values() {
        // Default block size starts at 1024 bytes. Write data that straddles
        // block boundaries to exercise the slow path in read/write primitives.
        let mut out = ByteBuffersDataOutput::new();
        out.write_byte(0xAA).unwrap();
        out.write_bytes(&[0u8; 1021], 0, 1021).unwrap();
        out.write_short(0x1234).unwrap(); // spans offsets 1022 and 1023
        out.write_int(0x12345678).unwrap();

        let mut input = out.to_data_input().unwrap();
        assert_eq!(input.read_byte().unwrap(), 0xAA);
        let mut prefix = vec![0u8; 1021];
        let len = prefix.len();
        input.read_bytes(Some(&mut prefix), 0, len).unwrap();
        assert!(prefix.iter().all(|&b| b == 0));
        assert_eq!(input.read_short().unwrap(), 0x1234);
        assert_eq!(input.read_int().unwrap(), 0x12345678);
    }

    #[test]
    fn byte_buffers_input_validation_rejects_invalid_layout() {
        // Empty buffer list rejected.
        assert!(ByteBuffersDataInput::new(Vec::<Vec<u8>>::new()).is_err());
        // Non-power-of-two first buffer rejected when multiple blocks.
        assert!(ByteBuffersDataInput::new(vec![vec![0u8; 100], vec![0u8; 100]]).is_err());
        // Mismatched intermediate block rejected.
        assert!(
            ByteBuffersDataInput::new(vec![vec![0u8; 1024], vec![0u8; 512], vec![0u8; 1024]])
                .is_err()
        );
    }

    #[test]
    fn byte_buffers_expected_size_uses_larger_initial_block() {
        let out = ByteBuffersDataOutput::with_expected_size(1024 * 1024);
        assert!(out.block_size() > 1024);
    }

    #[test]
    fn byte_buffers_config_validation() {
        assert!(ByteBuffersDataOutput::with_config(0, 10, false).is_err());
        assert!(ByteBuffersDataOutput::with_config(10, 32, false).is_err());
        assert!(ByteBuffersDataOutput::with_config(20, 10, false).is_err());
        assert!(ByteBuffersDataOutput::with_config(10, 20, false).is_ok());
    }

    // -------------------------------------------------------------------------
    // MockIndexInput / MockIndexOutput tests
    // -------------------------------------------------------------------------

    /// Builds a `MockIndexInput` over the bytes written by `VecDataOutput`.
    fn input_from_output(out: VecDataOutput, desc: &str) -> MockIndexInput {
        MockIndexInput::new(out.into_inner(), desc)
    }

    #[test]
    fn mock_index_input_round_trips_bytes() {
        let mut out = VecDataOutput::new();
        out.write_int(0xDEAD_BEEFu32 as i32).unwrap();
        out.write_string("Rucene").unwrap();
        out.write_v_long(123456789).unwrap();

        let mut input = input_from_output(out, "round-trip");
        assert_eq!(input.resource_description(), "round-trip");
        assert_eq!(input.length(), 15);
        assert_eq!(input.file_pointer().unwrap(), 0);

        assert_eq!(input.read_int().unwrap(), 0xDEAD_BEEFu32 as i32);
        assert_eq!(input.file_pointer().unwrap(), 4);

        input.seek(4).unwrap();
        assert_eq!(input.read_string().unwrap(), "Rucene");
        assert_eq!(input.read_v_long().unwrap(), 123456789);
        assert_eq!(input.file_pointer().unwrap(), input.length());
    }

    #[test]
    fn mock_index_input_seek_and_skip() {
        let mut out = VecDataOutput::new();
        out.write_int(0x11111111).unwrap();
        out.write_int(0x22222222).unwrap();
        out.write_int(0x33333333).unwrap();

        let mut input = input_from_output(out, "seek-skip");
        assert_eq!(input.read_int().unwrap(), 0x11111111);
        input.seek(8).unwrap();
        assert_eq!(input.read_int().unwrap(), 0x33333333);

        input.seek(0).unwrap();
        input.skip_bytes(4).unwrap();
        assert_eq!(input.read_int().unwrap(), 0x22222222);

        assert!(input.seek(-1).is_err());
        assert!(input.seek(input.length() + 1).is_err());
        assert!(input.skip_bytes(10).is_err());
    }

    #[test]
    fn mock_index_input_slice_is_independent() {
        let mut out = VecDataOutput::new();
        out.write_int(0xAABB_CCDDu32 as i32).unwrap();
        out.write_int(0x1122_3344u32 as i32).unwrap();
        out.write_int(0x5566_7788u32 as i32).unwrap();

        let input = input_from_output(out, "slice-source");
        let mut slice = input.slice("middle", 4, 8).unwrap();
        assert_eq!(slice.resource_description(), "slice-source [slice=middle]");
        assert_eq!(slice.length(), 8);
        assert_eq!(slice.file_pointer().unwrap(), 0);
        assert_eq!(slice.read_int().unwrap(), 0x1122_3344u32 as i32);
        assert_eq!(slice.read_int().unwrap(), 0x5566_7788u32 as i32);

        // Original input is untouched.
        assert_eq!(input.file_pointer().unwrap(), 0);
        assert_eq!(input.length(), 12);

        // Out-of-bounds slice is rejected.
        assert!(input.slice("bad", 0, 13).is_err());
        assert!(input.slice("bad", -1, 4).is_err());
    }

    #[test]
    fn mock_index_input_clone_is_independent() {
        let mut out = VecDataOutput::new();
        out.write_int(0x0102_0304u32 as i32).unwrap();
        out.write_int(0x0506_0708u32 as i32).unwrap();

        let mut input = input_from_output(out, "clone-source");
        let mut clone = input.clone_input().unwrap();

        // Both start at the same position.
        assert_eq!(clone.file_pointer().unwrap(), input.file_pointer().unwrap());
        assert_eq!(clone.read_int().unwrap(), input.read_int().unwrap());

        // Advancing the original does not affect the clone.
        input.read_int().unwrap();
        assert_eq!(input.file_pointer().unwrap(), 8);
        assert_eq!(clone.file_pointer().unwrap(), 4);
        assert_eq!(clone.read_int().unwrap(), 0x0506_0708u32 as i32);
    }

    #[test]
    fn mock_index_input_close_rejects_reads() {
        let mut input = MockIndexInput::new(vec![0xAB, 0xCD, 0xEF], "closed-input");
        assert_eq!(input.read_byte().unwrap(), 0xAB);

        input.close().unwrap();
        assert!(input.is_closed());
        assert!(input.read_byte().is_err());
        assert!(input.read_int().is_err());
        assert!(input.seek(0).is_err());
    }

    #[test]
    fn mock_index_output_round_trips_bytes_and_checksum() {
        let mut out = MockIndexOutput::new("mock output", "test.bin");
        assert_eq!(out.resource_description(), "mock output");
        assert_eq!(out.name(), "test.bin");
        assert!(out.is_empty());

        out.write_int(0xCAFE_BABEu32 as i32).unwrap();
        out.write_string("Rucene").unwrap();
        out.write_v_long(987654321).unwrap();

        let expected_bytes = out.as_inner().to_vec();
        let expected_checksum = crc32fast::hash(&expected_bytes) as i64;
        assert_eq!(out.file_pointer(), expected_bytes.len() as i64);
        assert_eq!(out.checksum().unwrap(), expected_checksum);

        // Re-reading the checksum gives the same value before close.
        assert_eq!(out.checksum().unwrap(), expected_checksum);

        // Close and confirm further writes are rejected.
        out.close().unwrap();
        assert!(out.is_closed());
        assert!(out.write_byte(0).is_err());
        assert!(out.checksum().is_err());

        // Verify the bytes round-trip through an independent input.
        let input_src = out.into_inner();
        let mut input = ByteArrayDataInput::new(&input_src);
        assert_eq!(input.read_int().unwrap(), 0xCAFE_BABEu32 as i32);
        assert_eq!(input.read_string().unwrap(), "Rucene");
        assert_eq!(input.read_v_long().unwrap(), 987654321);
    }

    #[test]
    fn mock_index_output_primitives_update_checksum() {
        let mut out = MockIndexOutput::new("primitives", "primitives.bin");
        out.write_short(0x1234).unwrap();
        out.write_int(0xDEAD_BEEFu32 as i32).unwrap();
        out.write_long(0x0102_0304_0506_0708u64 as i64).unwrap();
        out.write_double(std::f64::consts::PI).unwrap();

        let bytes = out.as_inner().to_vec();
        assert_eq!(out.checksum().unwrap(), crc32fast::hash(&bytes) as i64);
    }

    #[test]
    fn mock_index_output_copy_bytes_from_data_input() {
        let mut source = VecDataOutput::new();
        source.write_int(0xAABB_CCDDu32 as i32).unwrap();
        source.write_string("copied").unwrap();
        let source_bytes = source.into_inner();

        let mut input = ByteArrayDataInput::new(&source_bytes);
        let mut out = MockIndexOutput::new("copy target", "copy.bin");
        out.copy_bytes(&mut input, source_bytes.len() as i64)
            .unwrap();

        assert_eq!(out.as_inner(), source_bytes.as_slice());
        assert_eq!(
            out.checksum().unwrap(),
            crc32fast::hash(&source_bytes) as i64
        );
    }

    // -------------------------------------------------------------------------
    // BufferedIndexInput / SlicedIndexInput / RandomAccessInput tests
    // -------------------------------------------------------------------------

    fn build_test_bytes() -> Vec<u8> {
        let mut out = VecDataOutput::new();
        for i in 0i32..=255 {
            out.write_int(i).unwrap();
        }
        out.into_inner()
    }

    #[test]
    fn buffered_index_input_basic_reads() {
        let data = build_test_bytes();
        let mut input = BufferedIndexInput::with_default_size(Box::new(MockIndexInput::new(
            data,
            "buffered-basic",
        )))
        .unwrap();

        assert_eq!(input.resource_description(), "buffered-basic");
        assert_eq!(input.length(), 1024);
        assert_eq!(input.file_pointer().unwrap(), 0);

        for i in 0i32..=255 {
            assert_eq!(input.read_int().unwrap(), i);
        }
        assert_eq!(input.file_pointer().unwrap(), input.length());
    }

    #[test]
    fn buffered_index_input_buffered_short_int_long() {
        let mut out = VecDataOutput::new();
        out.write_short(0x1234).unwrap();
        out.write_int(0x12345678).unwrap();
        out.write_long(0x123456789ABCDEF0i64).unwrap();

        let mut input = BufferedIndexInput::with_default_size(Box::new(MockIndexInput::new(
            out.into_inner(),
            "buffered-primitives",
        )))
        .unwrap();

        assert_eq!(input.read_short().unwrap(), 0x1234);
        assert_eq!(input.read_int().unwrap(), 0x12345678);
        assert_eq!(input.read_long().unwrap(), 0x123456789ABCDEF0i64);
    }

    #[test]
    fn buffered_index_input_seek_and_skip() {
        let data = build_test_bytes();
        let mut input = BufferedIndexInput::with_default_size(Box::new(MockIndexInput::new(
            data,
            "buffered-seek",
        )))
        .unwrap();

        input.seek(512).unwrap(); // 128 ints in
        assert_eq!(input.read_int().unwrap(), 128);
        input.skip_bytes(4).unwrap();
        assert_eq!(input.read_int().unwrap(), 130);

        input.seek(0).unwrap();
        assert_eq!(input.read_int().unwrap(), 0);

        // `BufferedIndexInput.seek` hands a position outside the buffer to
        // `seekInternal` (`BufferedIndexInput.java:326-334`): the source's
        // seek, which refuses both.
        assert!(input.seek(-1).is_err());
        assert!(input.seek(input.length() + 1).is_err());
    }

    #[test]
    fn buffered_index_input_slice_is_independent() {
        let data = build_test_bytes();
        let input = BufferedIndexInput::with_default_size(Box::new(MockIndexInput::new(
            data,
            "buffered-slice-source",
        )))
        .unwrap();

        let mut slice = input.slice("middle", 256, 512).unwrap();
        assert_eq!(
            slice.resource_description(),
            "buffered-slice-source [slice=middle]"
        );
        assert_eq!(slice.length(), 512);
        assert_eq!(slice.file_pointer().unwrap(), 0);

        // Slice starts at int 64.
        assert_eq!(slice.read_int().unwrap(), 64);
        assert_eq!(slice.file_pointer().unwrap(), 4);

        // Original is untouched.
        assert_eq!(input.file_pointer().unwrap(), 0);

        assert!(input.slice("bad", 0, 2000).is_err());
    }

    #[test]
    fn buffered_index_input_random_access() {
        let data = build_test_bytes();
        let mut input = BufferedIndexInput::with_default_size(Box::new(MockIndexInput::new(
            data,
            "buffered-random",
        )))
        .unwrap();

        // Read backwards to exercise resolve_position_in_buffer.
        for i in (0i32..=255).rev() {
            assert_eq!(input.read_int_at(i as i64 * 4).unwrap(), i);
        }

        let mut buf = [0u8; 8];
        input.read_bytes_at(16, &mut buf, 0, 8).unwrap();
        assert_eq!(BitUtil::read_le_int(&buf, 0), 4);
        assert_eq!(BitUtil::read_le_int(&buf, 4), 5);

        assert!(input.read_int_at(1024).is_err());
    }

    #[test]
    fn buffered_index_input_random_access_slice_view() {
        let data = build_test_bytes();
        let input = BufferedIndexInput::with_default_size(Box::new(MockIndexInput::new(
            data,
            "buffered-ra-slice",
        )))
        .unwrap();

        let mut ra = input.random_access_slice(128, 64).unwrap();
        assert_eq!(ra.length(), 64);
        assert_eq!(ra.read_int_at(0).unwrap(), 32);
        assert_eq!(ra.read_int_at(60).unwrap(), 47);

        // Original is untouched.
        assert_eq!(input.file_pointer().unwrap(), 0);
    }

    #[test]
    fn buffered_index_input_crosses_buffer_boundary() {
        // Use a tiny buffer so every few reads trigger refill.
        let data: Vec<u8> = (0u8..=255).collect();
        let mut input = BufferedIndexInput::new(
            Box::new(MockIndexInput::new(data.clone(), "buffered-boundary")),
            MIN_BUFFER_SIZE,
        )
        .unwrap();

        let mut all = vec![0u8; 256];
        input.read_bytes(Some(&mut all), 0, 256).unwrap();
        assert_eq!(all, data);

        // Reset and read via small chunks that straddle refill boundaries.
        input.seek(0).unwrap();
        let mut piece = [0u8; 3];
        input.read_bytes(Some(&mut piece), 0, 3).unwrap(); // bytes 0..2
        assert_eq!(piece, [0, 1, 2]);
        input.seek(6).unwrap();
        input.read_bytes(Some(&mut piece), 0, 3).unwrap(); // bytes 6..8
        assert_eq!(piece, [6, 7, 8]);
    }

    #[test]
    fn buffered_index_input_clone_is_independent() {
        let data = build_test_bytes();
        let mut input = BufferedIndexInput::with_default_size(Box::new(MockIndexInput::new(
            data,
            "buffered-clone-source",
        )))
        .unwrap();

        input.read_int().unwrap(); // position 4
        let mut clone = input.clone_input().unwrap();
        assert_eq!(clone.file_pointer().unwrap(), 4);

        input.read_int().unwrap(); // position 8
        assert_eq!(input.file_pointer().unwrap(), 8);
        assert_eq!(clone.file_pointer().unwrap(), 4);

        assert_eq!(clone.read_int().unwrap(), 1);
        assert_eq!(clone.file_pointer().unwrap(), 8);
    }

    #[test]
    fn buffered_index_input_close_delegates() {
        let mut input = BufferedIndexInput::with_default_size(Box::new(MockIndexInput::new(
            vec![0xAB, 0xCD, 0xEF],
            "buffered-close",
        )))
        .unwrap();

        assert_eq!(input.read_byte().unwrap(), 0xAB);
        input.close().unwrap();
        // Once the local buffer is exhausted, further reads hit the closed source.
        assert_eq!(input.read_byte().unwrap(), 0xCD);
        assert_eq!(input.read_byte().unwrap(), 0xEF);
        assert!(input.read_byte().is_err());
    }

    #[test]
    fn sliced_index_input_bounds() {
        let data = build_test_bytes();
        let base = Box::new(MockIndexInput::new(data, "sliced-bounds"));
        assert!(SlicedIndexInput::new("ok", base.clone_input().unwrap(), 0, 1024).is_ok());
        assert!(SlicedIndexInput::new("bad-offset", base.clone_input().unwrap(), -1, 4).is_err());
        assert!(SlicedIndexInput::new("bad-len", base.clone_input().unwrap(), 0, 1025).is_err());
        assert!(SlicedIndexInput::new("bad-both", base.clone_input().unwrap(), 512, 1024).is_err());
    }

    #[test]
    fn sliced_index_input_reads_and_seeks() {
        let data = build_test_bytes();
        let base = Box::new(MockIndexInput::new(data, "sliced-reads"));
        let mut slice = SlicedIndexInput::new("sub", base, 256, 512).unwrap();

        assert_eq!(slice.length(), 512);
        assert_eq!(slice.read_int().unwrap(), 64);
        slice.seek(256).unwrap();
        assert_eq!(slice.read_int().unwrap(), 128);
        assert_eq!(slice.file_pointer().unwrap(), 260);

        // Random access within slice.
        assert_eq!(slice.read_int_at(128).unwrap(), 96);
    }

    #[test]
    fn sliced_index_input_nested_slice() {
        let data = build_test_bytes();
        let input = BufferedIndexInput::with_default_size(Box::new(MockIndexInput::new(
            data,
            "nested-slice-source",
        )))
        .unwrap();

        let slice1 = input.slice("first", 128, 512).unwrap();
        let mut slice2 = slice1.slice("second", 64, 128).unwrap();

        assert_eq!(slice2.length(), 128);
        assert_eq!(slice2.read_int().unwrap(), 48); // (128+64)/4
    }

    #[test]
    fn random_access_input_default_adapter() {
        let data = build_test_bytes();
        let input = MockIndexInput::new(data, "ra-adapter-source");
        let mut ra = input.random_access_slice(256, 16).unwrap();

        assert_eq!(ra.length(), 16);
        assert_eq!(ra.read_int_at(0).unwrap(), 64);
        assert_eq!(ra.read_int_at(12).unwrap(), 67);
    }

    // -------------------------------------------------------------------------
    // Directory and IOContext tests
    // -------------------------------------------------------------------------

    /// Verifies that a concrete [`Directory`] implementation supports the full
    /// lifecycle of create, open, read, write, rename, delete, list and close.
    #[test]
    fn directory_basic_operations() {
        let dir = ByteBuffersDirectory::new();
        let ctx: &dyn IOContext = &*DEFAULT_IO_CONTEXT;

        // Empty directory.
        assert!(dir.list_all().unwrap().is_empty());
        assert!(dir.file_length("missing").is_err());
        assert!(dir.delete_file("missing").is_err());

        // Create and write a file.
        {
            let mut out = dir.create_output("test.bin", ctx).unwrap();
            out.write_int(0x12345678).unwrap();
            out.write_string("hello").unwrap();
            out.close().unwrap();
        }
        assert_eq!(dir.file_length("test.bin").unwrap(), 10);
        assert_eq!(dir.list_all().unwrap(), vec!["test.bin"]);

        // Read it back.
        {
            let mut input = dir.open_input("test.bin", ctx).unwrap();
            assert_eq!(input.read_int().unwrap(), 0x12345678);
            assert_eq!(input.read_string().unwrap(), "hello");
        }

        // Duplicate creation is rejected.
        assert!(dir.create_output("test.bin", ctx).is_err());

        // Rename preserves content.
        dir.rename("test.bin", "renamed.bin").unwrap();
        assert!(dir.file_length("test.bin").is_err());
        assert_eq!(dir.file_length("renamed.bin").unwrap(), 10);
        assert_eq!(dir.list_all().unwrap(), vec!["renamed.bin"]);

        // Rename to an existing name is rejected.
        {
            let mut out = dir.create_output("other.bin", ctx).unwrap();
            out.write_byte(0x42).unwrap();
            out.close().unwrap();
        }
        assert!(dir.rename("renamed.bin", "other.bin").is_err());

        // Temporary file naming follows the expected pattern.
        let mut out = dir.create_temp_output("seg", "gen", ctx).unwrap();
        let name = out.name().to_string();
        assert!(name.starts_with("seg_gen_") && name.ends_with(".tmp"));
        out.write_int(0xAABBCCDDu32 as i32).unwrap();
        out.close().unwrap();
        assert!(dir.file_length(&name).unwrap() > 0);

        // Lock acquisition succeeds for in-memory directory.
        let lock = dir.obtain_lock("test.lock").unwrap();
        lock.ensure_valid().unwrap();
        drop(lock);

        // Pending deletions are empty.
        assert!(dir.get_pending_deletions().unwrap().is_empty());

        // Sync and syncMetadata are no-ops for in-memory store.
        dir.sync(&["renamed.bin"]).unwrap();
        dir.sync_metadata().unwrap();

        // Close makes the directory unusable.
        dir.close().unwrap();
        assert!(dir.list_all().is_err());
    }

    /// Verifies that [`Directory::copy_from`] copies bytes between directories.
    #[test]
    fn directory_copy_from() {
        let src = ByteBuffersDirectory::new();
        let dst = ByteBuffersDirectory::new();
        let ctx: &dyn IOContext = &*DEFAULT_IO_CONTEXT;

        {
            let mut out = src.create_output("source.bin", ctx).unwrap();
            out.write_int(0xDEADBEEFu32 as i32).unwrap();
            out.write_bytes(&[1, 2, 3, 4, 5], 0, 5).unwrap();
            out.close().unwrap();
        }

        dst.copy_from(&src, "source.bin", "dest.bin", ctx).unwrap();
        assert_eq!(dst.file_length("dest.bin").unwrap(), 9);

        let mut input = dst.open_input("dest.bin", ctx).unwrap();
        assert_eq!(input.read_int().unwrap(), 0xDEADBEEFu32 as i32);
        let mut buf = [0u8; 5];
        input.read_bytes(Some(&mut buf), 0, 5).unwrap();
        assert_eq!(buf, [1, 2, 3, 4, 5]);
    }

    /// `Directory.copyFrom` closes the source input and the destination
    /// output as the resources of one `try` (`Directory.java:177-189`): the
    /// input is closed on success and when `createOutput` fails, and `dest`
    /// is deleted only when the copy did not succeed. Regression test for the
    /// port dropping the input without closing it, which left a
    /// `MockDirectoryWrapper` input tracked as open.
    #[test]
    fn directory_copy_from_closes_its_input() {
        use std::sync::atomic::AtomicUsize;

        struct Tracked {
            inner: FilterIndexInput,
            closes: Arc<AtomicUsize>,
        }
        impl DataInput for Tracked {
            fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
                self.inner.to_java_string()
            }
            fn read_byte(&mut self) -> Result<u8> {
                self.inner.read_byte()
            }
            fn read_bytes(
                &mut self,
                b: Option<&mut [u8]>,
                offset: usize,
                len: usize,
            ) -> Result<()> {
                self.inner.read_bytes(b, offset, len)
            }
            fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
                self.inner.skip_bytes(num_bytes)
            }
        }
        impl IndexInput for Tracked {
            fn close(&mut self) -> Result<()> {
                self.closes.fetch_add(1, Ordering::SeqCst);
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
            fn slice(&self, d: &str, offset: i64, length: i64) -> Result<Box<dyn IndexInput>> {
                self.inner.slice(d, offset, length)
            }
            fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
                self.inner.clone_input()
            }
            fn resource_description(&self) -> &str {
                self.inner.resource_description()
            }
        }
        struct TrackingSource {
            dir: ByteBuffersDirectory,
            closes: Arc<AtomicUsize>,
        }
        impl Directory for TrackingSource {
            fn list_all(&self) -> Result<Vec<String>> {
                self.dir.list_all()
            }
            fn delete_file(&self, name: &str) -> Result<()> {
                self.dir.delete_file(name)
            }
            fn file_length(&self, name: &str) -> Result<i64> {
                self.dir.file_length(name)
            }
            fn create_output(&self, name: &str, c: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
                self.dir.create_output(name, c)
            }
            fn create_temp_output(
                &self,
                p: &str,
                s: &str,
                c: &dyn IOContext,
            ) -> Result<Box<dyn IndexOutput>> {
                self.dir.create_temp_output(p, s, c)
            }
            fn sync(&self, names: &[&str]) -> Result<()> {
                self.dir.sync(names)
            }
            fn sync_metadata(&self) -> Result<()> {
                self.dir.sync_metadata()
            }
            fn rename(&self, source: &str, dest: &str) -> Result<()> {
                self.dir.rename(source, dest)
            }
            fn open_input(&self, name: &str, c: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
                Ok(Box::new(Tracked {
                    inner: FilterIndexInput::new("tracked", self.dir.open_input(name, c)?),
                    closes: Arc::clone(&self.closes),
                }))
            }
            fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
                self.dir.obtain_lock(name)
            }
            fn close(&self) -> Result<()> {
                self.dir.close()
            }
            fn get_pending_deletions(&self) -> Result<HashSet<String>> {
                self.dir.get_pending_deletions()
            }
        }

        let ctx: &dyn IOContext = &*DEFAULT_IO_CONTEXT;
        let src = TrackingSource {
            dir: ByteBuffersDirectory::new(),
            closes: Arc::new(AtomicUsize::new(0)),
        };
        let mut out = src.dir.create_output("a.bin", ctx).unwrap();
        out.write_bytes(&[7, 8, 9], 0, 3).unwrap();
        out.close().unwrap();

        let dst = ByteBuffersDirectory::new();
        dst.copy_from(&src, "a.bin", "b.bin", ctx).unwrap();
        assert_eq!(
            src.closes.load(Ordering::SeqCst),
            1,
            "copy closes its input"
        );
        assert_eq!(dst.file_length("b.bin").unwrap(), 3);

        // `createOutput` fails: the input is still closed, and `dest` is
        // deleted (here, the file that was already there).
        let err = dst.copy_from(&src, "a.bin", "b.bin", ctx).unwrap_err();
        assert!(
            matches!(&err.kind, LuceneErrorKind::Io(e) if e.kind() == io::ErrorKind::AlreadyExists),
            "{err}"
        );
        assert_eq!(
            src.closes.load(Ordering::SeqCst),
            2,
            "a failed copy closes its input"
        );
        assert!(dst.file_length("b.bin").is_err());
    }

    /// `ByteBuffersDirectory` throws the `java.nio.file` exceptions Lucene
    /// throws (`ByteBuffersDirectory.java:134-244`): `NoSuchFileException`,
    /// `FileAlreadyExistsException` and `AccessDeniedException`, each with
    /// its message and the `io::ErrorKind` that stands for its class.
    /// Regression test for the plain `io::Error`s the port raised, whose
    /// class read back as `java.io.IOException`.
    #[test]
    fn byte_buffers_directory_throws_lucenes_exception_classes() {
        let dir = ByteBuffersDirectory::new();
        let ctx: &dyn IOContext = &*DEFAULT_IO_CONTEXT;
        let class_and_message = |e: LuceneError| match e {
            ref __lerr if let LuceneErrorKind::Io(io) = &__lerr.kind => (
                nio::java_class_of(io).to_string(),
                nio::java_message_of(io).unwrap(),
                io.kind(),
            ),
            other => panic!("not an IOException: {other}"),
        };
        let not_found = |m: &str| {
            (
                nio::NO_SUCH_FILE_EXCEPTION.to_string(),
                m.to_string(),
                io::ErrorKind::NotFound,
            )
        };
        assert_eq!(
            class_and_message(dir.delete_file("a").unwrap_err()),
            not_found("a")
        );
        assert_eq!(
            class_and_message(dir.file_length("b").unwrap_err()),
            not_found("b")
        );
        assert_eq!(
            class_and_message(dir.open_input("c", ctx).err().unwrap()),
            not_found("c")
        );
        assert_eq!(
            class_and_message(dir.rename("d", "e").unwrap_err()),
            not_found("d")
        );

        let mut out = dir.create_output("f", ctx).unwrap();
        assert_eq!(
            class_and_message(dir.open_input("f", ctx).err().unwrap()),
            (
                nio::ACCESS_DENIED_EXCEPTION.to_string(),
                "Can't open a file still open for writing: f".to_string(),
                io::ErrorKind::PermissionDenied
            )
        );
        out.close().unwrap();
        let exists = |m: &str| {
            (
                nio::FILE_ALREADY_EXISTS_EXCEPTION.to_string(),
                m.to_string(),
                io::ErrorKind::AlreadyExists,
            )
        };
        assert_eq!(
            class_and_message(dir.create_output("f", ctx).err().unwrap()),
            exists("File already exists: f")
        );
        dir.create_output("g", ctx).unwrap().close().unwrap();
        assert_eq!(
            class_and_message(dir.rename("f", "g").unwrap_err()),
            exists("g")
        );
    }

    /// `BufferedChecksumIndexInput`'s resource description quotes
    /// `main.toString()` (`BufferedChecksumIndexInput.java:31`), not the
    /// resource description of `main`; they differ for an input that
    /// overrides `toString()`.
    #[test]
    fn buffered_checksum_index_input_quotes_main_to_string() {
        struct Renamed(FilterIndexInput);
        impl DataInput for Renamed {
            fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
                std::borrow::Cow::Borrowed("Renamed(toString)")
            }
            fn read_byte(&mut self) -> Result<u8> {
                self.0.read_byte()
            }
            fn read_bytes(
                &mut self,
                b: Option<&mut [u8]>,
                offset: usize,
                len: usize,
            ) -> Result<()> {
                self.0.read_bytes(b, offset, len)
            }
            fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
                self.0.skip_bytes(num_bytes)
            }
        }
        impl IndexInput for Renamed {
            fn close(&mut self) -> Result<()> {
                self.0.close()
            }
            fn file_pointer(&self) -> Result<i64> {
                self.0.file_pointer()
            }
            fn length(&self) -> i64 {
                self.0.length()
            }
            fn seek(&mut self, pos: i64) -> Result<()> {
                self.0.seek(pos)
            }
            fn slice(&self, d: &str, offset: i64, length: i64) -> Result<Box<dyn IndexInput>> {
                self.0.slice(d, offset, length)
            }
            fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
                self.0.clone_input()
            }
            fn resource_description(&self) -> &str {
                "Renamed(resourceDescription)"
            }
        }
        let dir = ByteBuffersDirectory::new();
        dir.create_output("a", &*DEFAULT_IO_CONTEXT)
            .unwrap()
            .close()
            .unwrap();
        let main = dir.open_input("a", &*DEFAULT_IO_CONTEXT).unwrap();
        let input =
            BufferedChecksumIndexInput::new(Box::new(Renamed(FilterIndexInput::new("x", main))));
        assert_eq!(
            input.resource_description(),
            "BufferedChecksumIndexInput(Renamed(toString))"
        );
    }

    /// Verifies the IOContext factory functions and hint semantics.
    #[test]
    fn io_context_factories() {
        let default: &dyn IOContext = &*DEFAULT_IO_CONTEXT;
        assert_eq!(default.context(), Context::Default);
        assert!(default.merge_info().is_none());
        assert!(default.flush_info().is_none());
        assert!(default.hints().is_empty());

        let read_once: &dyn IOContext = &*READONCE_IO_CONTEXT;
        assert_eq!(read_once.context(), Context::Default);
        assert_eq!(read_once.hints().len(), 2);

        let merge = merge_io_context(MergeInfo::new(100, 1024, false, 1));
        assert_eq!(merge.context(), Context::Merge);
        assert_eq!(merge.merge_info().unwrap().total_max_doc, 100);
        assert!(merge.flush_info().is_none());
        assert!(merge.hints().is_empty());
        // A merge context keeps its info and takes the hints (Lucene 10.6.1).
        let merge_with_hint = merge.with_hints(&[Arc::new(DataAccessHint::Random)]);
        assert_eq!(merge_with_hint.context(), Context::Merge);
        assert_eq!(merge_with_hint.merge_info().unwrap().total_max_doc, 100);
        assert_eq!(
            hints_of::<DataAccessHint>(merge_with_hint.as_ref()),
            [&DataAccessHint::Random]
        );
        assert!(merge.hints().is_empty());

        let flush = flush_io_context(FlushInfo::new(10, 512));
        assert_eq!(flush.context(), Context::Flush);
        assert_eq!(flush.flush_info().unwrap().num_docs, 10);
        assert!(flush.merge_info().is_none());
        // So does a flush context.
        let flush_with_hint = flush.with_hints(&[Arc::new(DataAccessHint::Sequential)]);
        assert_eq!(flush_with_hint.context(), Context::Flush);
        assert_eq!(flush_with_hint.flush_info().unwrap().num_docs, 10);
        assert_eq!(
            hints_of::<DataAccessHint>(flush_with_hint.as_ref()),
            [&DataAccessHint::Sequential]
        );
    }

    /// `IOContext.union(FileOpenHint...)` of Lucene 10.6.1 adds to the hints a
    /// context has, keeps an equal one once, and refuses two different hints
    /// of one type.
    #[test]
    fn io_context_union_adds_hints() {
        let sequential = DEFAULT_IO_CONTEXT.with_hints(&[DataAccessHint::Sequential.shared()]);
        let both = sequential.union(&[
            FileTypeHint::Data.shared(),
            DataAccessHint::Sequential.shared(),
        ]);
        assert_eq!(both.hints().len(), 2);
        assert_eq!(
            hints_of::<FileTypeHint>(both.as_ref()),
            [&FileTypeHint::Data]
        );
        assert_eq!(sequential.hints().len(), 1);
        let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            sequential.union(&[DataAccessHint::Random.shared()])
        }))
        .map(|_| ())
        .unwrap_err();
        let error = crate::util::concurrent::panic_to_error(&*refused);
        assert!(
            error.to_string().contains("Multiple hints of type class"),
            "{error}"
        );
    }

    /// Verifies that [`DefaultIOContext`] rejects duplicate hints.
    #[test]
    fn default_io_context_rejects_duplicate_hints() {
        let hints: Vec<Arc<dyn FileOpenHint>> = vec![
            Arc::new(DataAccessHint::Random),
            Arc::new(DataAccessHint::Random),
        ];
        assert!(DefaultIOContext::new(hints).is_err());

        // `RANDOM` and `SEQUENTIAL` are two constants of the same hint enum, so
        // Lucene's `getClass()` grouping rejects them together as well.
        let both: Vec<Arc<dyn FileOpenHint>> = vec![
            Arc::new(DataAccessHint::Random),
            Arc::new(DataAccessHint::Sequential),
        ];
        assert!(DefaultIOContext::new(both).is_err());

        let ok = DefaultIOContext::new(vec![
            Arc::new(DataAccessHint::Random),
            Arc::new(ReadOnceHint::instance()) as Arc<dyn FileOpenHint>,
        ])
        .unwrap();
        assert_eq!(ok.hints().len(), 2);
    }

    /// A hint enum constant is one object, as in Java: every
    /// [`FileTypeHint::shared`] (and `FileDataHint`, `DataAccessHint`) call
    /// hands out the same allocation, a different one per constant, and a
    /// context built from it carries exactly that constant.
    #[test]
    fn shared_hints_are_one_object_per_constant() {
        let constants: Vec<(Arc<dyn FileOpenHint>, Arc<dyn FileOpenHint>)> = vec![
            (FileTypeHint::Index.shared(), FileTypeHint::Index.shared()),
            (FileTypeHint::Data.shared(), FileTypeHint::Data.shared()),
            (
                FileDataHint::Postings.shared(),
                FileDataHint::Postings.shared(),
            ),
            (
                FileDataHint::KnnVectors.shared(),
                FileDataHint::KnnVectors.shared(),
            ),
            (
                DataAccessHint::Random.shared(),
                DataAccessHint::Random.shared(),
            ),
            (
                DataAccessHint::Sequential.shared(),
                DataAccessHint::Sequential.shared(),
            ),
        ];
        for (i, (a, b)) in constants.iter().enumerate() {
            assert!(Arc::ptr_eq(a, b), "constant {i} is not shared");
            for (j, (c, _)) in constants.iter().enumerate() {
                assert_eq!(Arc::ptr_eq(a, c), i == j, "constants {i} and {j}");
            }
        }
        assert_eq!(FileTypeHint::Data.shared().java_to_string(), "DATA");
        assert_eq!(FileDataHint::Postings.shared().java_to_string(), "POSTINGS");
        assert_eq!(DataAccessHint::Random.shared().java_to_string(), "RANDOM");

        let context = DEFAULT_IO_CONTEXT
            .with_hints(&[FileTypeHint::Data.shared(), DataAccessHint::Random.shared()]);
        let types: Vec<FileTypeHint> = hints_of::<FileTypeHint>(context.as_ref())
            .into_iter()
            .copied()
            .collect();
        assert_eq!(types, [FileTypeHint::Data]);
        let access: Vec<DataAccessHint> = hints_of::<DataAccessHint>(context.as_ref())
            .into_iter()
            .copied()
            .collect();
        assert_eq!(access, [DataAccessHint::Random]);
        // Two constants of one enum are still rejected, shared or not.
        assert!(DefaultIOContext::with_hints_slice(&[
            FileTypeHint::Data.shared(),
            FileTypeHint::Index.shared(),
        ])
        .is_err());
    }

    // -------------------------------------------------------------------------
    // BaseDirectory tests
    // -------------------------------------------------------------------------

    /// `ByteBuffersDirectory` inherits `BaseDirectory`'s final members: its
    /// `ensureOpen` refuses a closed directory, while `obtainLock` asks only
    /// the lock factory, so a closed directory still hands out a lock; its
    /// `SingleInstanceLockFactory` refuses a second lock of one name, naming
    /// the directory by its `toString()`. Java oracle (`Probe23 locks`):
    /// "bb relock: LockObtainFailedException: lock instance already obtained:
    /// (dir=ByteBuffersDirectory@3d8bbcdc
    /// lockFactory=org.apache.lucene.store.SingleInstanceLockFactory@52500920,
    /// lockName=x)", "bb closed obtainLock: ok".
    #[test]
    fn byte_buffers_directory_inherits_base_directory_members() {
        let dir = ByteBuffersDirectory::new();
        let lock = dir.obtain_lock("x").unwrap();
        match dir.obtain_lock("x") {
            Err(ref __lerr)
                if let LuceneErrorKind::LockObtainFailed { message, .. } = &__lerr.kind =>
            {
                assert_eq!(
                    *message,
                    format!(
                        "lock instance already obtained: (dir={}, lockName=x)",
                        dir.directory_to_string()
                    )
                );
                assert!(
                    matches_java_text(
                        message,
                        "lock instance already obtained: (dir=ByteBuffersDirectory@{hash} \
                         lockFactory=org.apache.lucene.store.SingleInstanceLockFactory@{hash}, \
                         lockName=x)"
                    ),
                    "{message}"
                );
            }
            other => panic!("expected LockObtainFailedException, got {:?}", other.err()),
        }
        lock.close().unwrap();

        dir.close().unwrap();
        match dir.ensure_open() {
            Err(ref __lerr)
                if let LuceneErrorKind::AlreadyClosed { message, .. } = &__lerr.kind =>
            {
                assert_eq!(message, "this Directory is closed")
            }
            other => panic!("expected AlreadyClosedException, got {other:?}"),
        }
        let after_close = dir
            .obtain_lock("y")
            .expect("obtainLock does not check that the directory is open");
        after_close.close().unwrap();
    }

    /// A filesystem directory inherits the same final `obtainLock`: a
    /// filesystem lock factory refuses a closed directory through
    /// `getDirectory()`'s `ensureOpen()`, any other factory does not. Java
    /// oracle (`Probe23 locks`): "mmap closed obtainLock:
    /// AlreadyClosedException: this Directory is closed", "mmap single closed
    /// obtainLock: ok", "mmap nolock closed obtainLock: ok NoLock".
    #[test]
    fn a_closed_fs_directory_hands_out_only_non_fs_locks() {
        let tmp = tempfile::tempdir().unwrap();
        let native = NIOFSDirectory::open(tmp.path().join("closed")).unwrap();
        native.close().unwrap();
        match native.obtain_lock("y") {
            Err(ref __lerr)
                if let LuceneErrorKind::AlreadyClosed { message, .. } = &__lerr.kind =>
            {
                assert_eq!(message, "this Directory is closed")
            }
            other => panic!("expected AlreadyClosedException, got {:?}", other.err()),
        }
        let single = NIOFSDirectory::with_lock_factory(
            tmp.path().join("closed2"),
            Box::new(SingleInstanceLockFactory::new()),
        )
        .unwrap();
        single.close().unwrap();
        single.obtain_lock("y").unwrap().close().unwrap();
        let none =
            NIOFSDirectory::with_lock_factory(tmp.path().join("closed3"), Box::new(NoLockFactory))
                .unwrap();
        none.close().unwrap();
        none.obtain_lock("y").unwrap().close().unwrap();
    }

    /// The lock factory a filesystem directory hands its lock to is the
    /// directory itself, not the `FSDirectory` state it composes: a
    /// `SingleInstanceLockFactory` names it `NIOFSDirectory@...` in its
    /// refusal, as Java's `lockFactory.obtainLock(this, name)` does.
    #[test]
    fn a_fs_directory_passes_itself_to_its_lock_factory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = NIOFSDirectory::with_lock_factory(
            tmp.path(),
            Box::new(SingleInstanceLockFactory::new()),
        )
        .unwrap();
        let lock = dir.obtain_lock("x").unwrap();
        match dir.obtain_lock("x") {
            Err(ref __lerr)
                if let LuceneErrorKind::LockObtainFailed { message, .. } = &__lerr.kind =>
            {
                assert!(
                    matches_java_text(
                        message,
                        &format!(
                            "lock instance already obtained: (dir=NIOFSDirectory@{} \
                         lockFactory=org.apache.lucene.store.SingleInstanceLockFactory@{{hash}}, \
                         lockName=x)",
                            dir.get_directory().unwrap()
                        )
                    ),
                    "{message}"
                )
            }
            other => panic!("expected LockObtainFailedException, got {:?}", other.err()),
        }
        lock.close().unwrap();
    }

    /// Every directory's `toString()` is Java's, reached through
    /// [`Directory::directory_to_string`] and printed by `Display`. Java
    /// oracle (`Probe23 tostring`, identity hashes elided):
    ///
    /// ```text
    /// nio: NIOFSDirectory@<path> lockFactory=org.apache.lucene.store.NativeFSLockFactory@655f7ea
    /// bb: ByteBuffersDirectory@320de594 lockFactory=org.apache.lucene.store.SingleInstanceLockFactory@3dd1dc90
    /// bb nolock: ByteBuffersDirectory@686449f9 lockFactory=org.apache.lucene.store.NoLockFactory@665df3c6
    /// tracking: TrackingDirectoryWrapper(ByteBuffersDirectory@... lockFactory=...)
    /// nrt: NRTCachingDirectory(ByteBuffersDirectory@... lockFactory=...; maxCacheMB=60.0 maxMergeSizeMB=5.0)
    /// sleeping: SleepingLockWrapper(ByteBuffersDirectory@... lockFactory=...)
    /// fileswitch: FileSwitchDirectory@29df4d43
    /// nativefs on bb: UnsupportedOperationException: NativeFSLockFactory can only be used with FSDirectory subclasses, got: ByteBuffersDirectory@... lockFactory=...
    /// ```
    #[test]
    fn directories_render_as_java_to_string() {
        let tmp = tempfile::tempdir().unwrap();
        let nio = NIOFSDirectory::open(tmp.path().join("nio")).unwrap();
        let nio_text = format!(
            "NIOFSDirectory@{} lockFactory=org.apache.lucene.store.NativeFSLockFactory@{{hash}}",
            nio.get_directory().unwrap()
        );
        assert!(
            matches_java_text(&nio.directory_to_string(), &nio_text),
            "{}",
            nio.directory_to_string()
        );
        assert_eq!(nio.to_string(), nio.directory_to_string());
        let simple = NIOFSDirectory::with_lock_factory(
            tmp.path().join("simple"),
            Box::new(SimpleFSLockFactory),
        )
        .unwrap();
        assert!(matches_java_text(
            &simple.directory_to_string(),
            &format!(
                "NIOFSDirectory@{} lockFactory=org.apache.lucene.store.SimpleFSLockFactory@{{hash}}",
                simple.get_directory().unwrap()
            )
        ));
        let fs =
            FSDirectory::with_lock_factory(tmp.path().join("fs"), Box::new(NativeFSLockFactory))
                .unwrap();
        assert!(matches_java_text(
            &fs.directory_to_string(),
            &format!(
                "FSDirectory@{} lockFactory=org.apache.lucene.store.NativeFSLockFactory@{{hash}}",
                fs.get_directory().unwrap()
            )
        ));

        let bb_text = "ByteBuffersDirectory@{hash} \
                       lockFactory=org.apache.lucene.store.SingleInstanceLockFactory@{hash}";
        let bb = ByteBuffersDirectory::new();
        assert!(
            matches_java_text(&bb.directory_to_string(), bb_text),
            "{}",
            bb.directory_to_string()
        );
        assert_eq!(bb.to_string(), bb.directory_to_string());
        let no_lock = ByteBuffersDirectory::with_lock_factory(Box::new(NoLockFactory));
        assert!(matches_java_text(
            &no_lock.directory_to_string(),
            "ByteBuffersDirectory@{hash} lockFactory=org.apache.lucene.store.NoLockFactory@{hash}"
        ));

        let tracking = TrackingDirectoryWrapper::new(Box::new(ByteBuffersDirectory::new()));
        assert!(matches_java_text(
            &tracking.directory_to_string(),
            &format!("TrackingDirectoryWrapper({bb_text})")
        ));
        let filter = FilterDirectory::new(Box::new(ByteBuffersDirectory::new()));
        assert!(matches_java_text(
            &filter.directory_to_string(),
            &format!("FilterDirectory({bb_text})")
        ));
        assert_eq!(filter.to_string(), filter.directory_to_string());
        let nrt = NRTCachingDirectory::new(Box::new(ByteBuffersDirectory::new()), 5.0, 60.0);
        assert!(matches_java_text(
            &nrt.directory_to_string(),
            &format!("NRTCachingDirectory({bb_text}; maxCacheMB=60.0 maxMergeSizeMB=5.0)")
        ));
        assert_eq!(nrt.to_string(), nrt.directory_to_string());
        let sleeping = SleepingLockWrapper::new(Box::new(ByteBuffersDirectory::new()), 10).unwrap();
        assert!(matches_java_text(
            &sleeping.directory_to_string(),
            &format!("SleepingLockWrapper({bb_text})")
        ));
        assert_eq!(sleeping.to_string(), sleeping.directory_to_string());
        let switch = FileSwitchDirectory::new(
            HashSet::from(["x".to_string()]),
            Box::new(ByteBuffersDirectory::new()),
            Box::new(ByteBuffersDirectory::new()),
            false,
        )
        .unwrap();
        assert!(matches_java_text(
            &switch.directory_to_string(),
            "FileSwitchDirectory@{hash}"
        ));

        match NativeFSLockFactory.obtain_lock(&bb, "x") {
            Err(ref __lerr)
                if let LuceneErrorKind::UnsupportedOperation { message, .. } = &__lerr.kind =>
            {
                assert_eq!(
                    *message,
                    format!(
                        "NativeFSLockFactory can only be used with FSDirectory subclasses, got: {}",
                        bb.directory_to_string()
                    )
                )
            }
            other => panic!(
                "expected UnsupportedOperationException, got {:?}",
                other.err()
            ),
        }
    }

    // -------------------------------------------------------------------------
    // Lock factory tests
    // -------------------------------------------------------------------------

    /// A file is registered when its output is created, as
    /// `ByteBuffersDirectory.createOutput` puts its `FileEntry`
    /// (`ByteBuffersDirectory.java:154-162`): listed at once, zero-length and
    /// unopenable until the output closes, and a rename before the close
    /// carries the content the close writes.
    #[test]
    fn ram_directory_lists_a_file_from_create_output() {
        let dir = ByteBuffersDirectory::new();
        let mut out = dir.create_output("a", &*DEFAULT_IO_CONTEXT).unwrap();
        assert_eq!(dir.list_all().unwrap(), vec!["a".to_string()]);
        assert_eq!(dir.file_length("a").unwrap(), 0);
        assert!(dir.open_input("a", &*DEFAULT_IO_CONTEXT).is_err());
        assert!(dir.create_output("a", &*DEFAULT_IO_CONTEXT).is_err());
        out.write_bytes(&[1, 2, 3], 0, 3).unwrap();
        dir.rename("a", "b").unwrap();
        out.close().unwrap();
        assert_eq!(dir.list_all().unwrap(), vec!["b".to_string()]);
        assert_eq!(dir.file_length("b").unwrap(), 3);
        let mut input = dir.open_input("b", &*DEFAULT_IO_CONTEXT).unwrap();
        assert_eq!(input.read_byte().unwrap(), 1);
    }

    /// Verifies that [`NoLockFactory`] returns a shared no-op lock that never
    /// fails validation or release.
    #[test]
    fn no_lock_factory_returns_shared_no_op_lock() {
        let factory = NoLockFactory::instance();
        let dir = ByteBuffersDirectory::new();
        let lock1 = factory.obtain_lock(&dir, "any.lock").unwrap();
        let lock2 = factory.obtain_lock(&dir, "any.lock").unwrap();
        lock1.ensure_valid().unwrap();
        lock2.ensure_valid().unwrap();
        lock1.close().unwrap();
        lock2.close().unwrap();
    }

    /// Verifies that [`SingleInstanceLockFactory`] rejects double acquisition
    /// and allows re-acquisition after release.
    #[test]
    fn single_instance_lock_factory_rejects_double_acquisition() {
        let factory = SingleInstanceLockFactory::new();
        let dir = ByteBuffersDirectory::new();

        let lock = factory.obtain_lock(&dir, "test.lock").unwrap();
        lock.ensure_valid().unwrap();

        let err = match factory.obtain_lock(&dir, "test.lock") {
            Err(e) => e,
            Ok(_) => panic!("expected double acquisition to fail"),
        };
        assert!(err.to_string().contains("lock instance already obtained"));

        lock.close().unwrap();

        // After release, the same lock name can be acquired again.
        let lock2 = factory.obtain_lock(&dir, "test.lock").unwrap();
        lock2.ensure_valid().unwrap();
        lock2.close().unwrap();
    }

    /// `FSDirectory.rename` refuses a source that is pending delete with its
    /// own `NoSuchFileException`, `file "<source>" is pending delete and
    /// cannot be moved` (`FSDirectory.java:256-261`), not the one `openInput`
    /// raises. A non-empty directory under the file's name cannot be deleted,
    /// which leaves the name pending.
    #[test]
    fn rename_refuses_a_source_pending_delete_with_lucenes_message() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = NIOFSDirectory::open(tmp.path()).unwrap();
        std::fs::create_dir(tmp.path().join("pending")).unwrap();
        std::fs::write(tmp.path().join("pending").join("inner"), b"x").unwrap();
        // The delete fails, which leaves the name pending without raising.
        dir.delete_file("pending").unwrap();
        assert!(dir.get_pending_deletions().unwrap().contains("pending"));
        match dir.rename("pending", "moved") {
            Err(ref __lerr) if let LuceneErrorKind::Io(error) = &__lerr.kind => {
                assert_eq!(error.kind(), io::ErrorKind::NotFound);
                assert_eq!(
                    error.to_string(),
                    "file \"pending\" is pending delete and cannot be moved"
                );
            }
            other => panic!("expected the pending-delete NoSuchFileException, got {other:?}"),
        }
    }

    /// Verifies that [`NativeFSLockFactory`] acquires and releases native locks,
    /// rejects in-process double acquisition, and validates the lock.
    #[test]
    fn native_fs_lock_factory_acquires_and_releases() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = NIOFSDirectory::open(tmp.path()).unwrap();
        let factory = NativeFSLockFactory::instance();

        let lock = factory.obtain_lock(&dir, "test.lock").unwrap();
        lock.ensure_valid().unwrap();

        // Double acquisition from the same process fails cleanly.
        let err = match factory.obtain_lock(&dir, "test.lock") {
            Err(e) => e,
            Ok(_) => panic!("expected double acquisition to fail"),
        };
        assert!(err
            .to_string()
            .contains("Lock held by this virtual machine"));

        lock.close().unwrap();

        // After release, the lock can be re-acquired.
        let lock2 = factory.obtain_lock(&dir, "test.lock").unwrap();
        lock2.ensure_valid().unwrap();
        lock2.close().unwrap();
    }

    /// `FileTime.toString()`, measured against OpenJDK 25 (`Probe10`).
    #[test]
    fn file_time_renders_as_java_file_time() {
        use std::time::Duration;
        let at = |secs: i64, nanos: u32| {
            if secs >= 0 {
                SystemTime::UNIX_EPOCH + Duration::new(secs as u64, nanos)
            } else {
                SystemTime::UNIX_EPOCH - Duration::from_secs(secs.unsigned_abs())
                    + Duration::from_nanos(u64::from(nanos))
            }
        };
        assert_eq!(file_time_to_string(at(0, 0)), "1970-01-01T00:00:00Z");
        assert_eq!(
            file_time_to_string(at(1, 120_000_000)),
            "1970-01-01T00:00:01.12Z"
        );
        assert_eq!(
            file_time_to_string(at(-62_167_219_200 - 1, 0)),
            "-0002-12-31T23:59:59Z"
        );
        assert_eq!(
            file_time_to_string(at(253_402_300_800, 5)),
            "10000-01-01T00:00:00.000000005Z"
        );
    }

    /// `NativeFSLock.toString()` is `"NativeFSLock(path=" + path + ",impl=" +
    /// lock + ",creationTime=" + creationTime + ")"`
    /// (`NativeFSLockFactory.java:201-204`), and the lock is `invalid` once
    /// released. Measured against `lucene-core-10.5.0.jar` on OpenJDK 25
    /// (`Probe10`): `impl=sun.nio.ch.FileLockImpl[0:9223372036854775807
    /// exclusive valid]`, then `invalid` after `close()`.
    #[test]
    fn native_fs_lock_renders_as_lucene() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = NIOFSDirectory::open(tmp.path()).unwrap();
        let lock = NativeFSLockFactory::instance()
            .obtain_lock(&dir, "write.lock")
            .unwrap();
        let path = tmp.path().join("write.lock").canonicalize().unwrap();
        let creation_time =
            file_time_to_string(file_creation_time(&std::fs::metadata(&path).unwrap()).unwrap());
        let rendered = |validity: &str| {
            format!(
                "NativeFSLock(path={},impl=sun.nio.ch.FileLockImpl[0:9223372036854775807 \
                 exclusive {validity}],creationTime={creation_time})",
                path.display()
            )
        };

        // `ensureValid` renders the lock in its "Unexpected lock file size"
        // message (`NativeFSLockFactory.java:169-173`).
        {
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            file.write_all(b"x").unwrap();
        }
        match lock.ensure_valid() {
            Err(ref __lerr)
                if let LuceneErrorKind::AlreadyClosed { message, .. } = &__lerr.kind =>
            {
                assert_eq!(
                    *message,
                    format!("Unexpected lock file size: 1, (lock={})", rendered("valid"))
                )
            }
            other => {
                lock.close().unwrap();
                panic!("an AlreadyClosedException, got {other:?}");
            }
        }

        lock.close().unwrap();
        match lock.ensure_valid() {
            Err(ref __lerr)
                if let LuceneErrorKind::AlreadyClosed { message, .. } = &__lerr.kind =>
            {
                assert_eq!(
                    *message,
                    format!("Lock instance already released: {}", rendered("invalid"))
                )
            }
            other => panic!("an AlreadyClosedException, got {other:?}"),
        }
    }

    /// A lock file deleted and created again under the lock fails
    /// `NativeFSLock.ensureValid`'s creation-time check with
    /// `AlreadyClosedException("Underlying file changed by an external force
    /// at " + ctime + ", (lock=" + this + ")")`, `ctime` the new file's
    /// `FileTime` (`NativeFSLockFactory.java:177-181`). Measured against
    /// `lucene-core-10.5.0.jar` on OpenJDK 25 (`oracle6/Probe13.java`, case B):
    /// `... external force at 2026-10-31T09:39:47.440034294Z, (lock=...)`.
    #[test]
    fn a_recreated_lock_file_is_reported_with_its_file_time() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = NIOFSDirectory::open(tmp.path()).unwrap();
        let lock = NativeFSLockFactory::instance()
            .obtain_lock(&dir, "write.lock")
            .unwrap();
        let path = tmp.path().join("write.lock");
        let created = |path: &std::path::Path| {
            std::fs::metadata(path)
                .unwrap()
                .created()
                .expect("the file system records creation times")
        };
        let original = created(&path);
        // Create the file again until its creation time differs, which the
        // file system's timestamp granularity may delay.
        let mut ctime = original;
        for _ in 0..100 {
            std::fs::remove_file(&path).unwrap();
            std::fs::File::create(&path).unwrap();
            ctime = created(&path);
            if ctime != original {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_ne!(ctime, original, "the recreated file kept its creation time");

        let result = lock.ensure_valid();
        lock.close().unwrap();
        let expected = format!(
            "Underlying file changed by an external force at {}, (lock=NativeFSLock(path={},\
             impl=sun.nio.ch.FileLockImpl[0:9223372036854775807 exclusive valid],\
             creationTime={}))",
            file_time_to_string(ctime),
            path.canonicalize().unwrap().display(),
            file_time_to_string(original)
        );
        match result {
            Err(ref __lerr)
                if let LuceneErrorKind::AlreadyClosed { message, .. } = &__lerr.kind =>
            {
                assert_eq!(*message, expected)
            }
            other => panic!("an AlreadyClosedException, got {other:?}"),
        }
    }

    /// A `SimpleFSLock` whose file was deleted and created again fails
    /// `ensureValid` with `AlreadyClosedException("Underlying file changed by
    /// an external force at " + ctime + ", (lock=" + this + ")")`, `ctime` the
    /// new file's `FileTime` and the lock rendered as `"SimpleFSLock(path=" +
    /// path + ",creationTime=" + creationTime + ")"`
    /// (`SimpleFSLockFactory.java:102-106, 138-141`). Measured against
    /// `lucene-core-10.5.0.jar` on OpenJDK 25 (`oracle7/Probe16.java`, case
    /// G): `... external force at 2026-11-01T13:50:39.93536018Z,
    /// (lock=SimpleFSLock(path=.../write.lock,creationTime=2026-11-01T13:50:39.907335303Z))`.
    #[test]
    fn a_recreated_simple_fs_lock_file_is_reported_with_its_file_time() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = NIOFSDirectory::open(tmp.path()).unwrap();
        let lock = SimpleFSLockFactory::instance()
            .obtain_lock(&dir, "write.lock")
            .unwrap();
        let path = dir
            .get_directory()
            .unwrap()
            .as_std_path()
            .join("write.lock");
        let created = |path: &std::path::Path| {
            std::fs::metadata(path)
                .unwrap()
                .created()
                .expect("the file system records creation times")
        };
        let original = created(&path);
        // Create the file again until its creation time differs, which the
        // file system's timestamp granularity may delay.
        let mut ctime = original;
        for _ in 0..100 {
            std::fs::remove_file(&path).unwrap();
            std::fs::File::create(&path).unwrap();
            ctime = created(&path);
            if ctime != original {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_ne!(ctime, original, "the recreated file kept its creation time");

        let expected = format!(
            "Underlying file changed by an external force at {}, (lock=SimpleFSLock(path={},\
             creationTime={}))",
            file_time_to_string(ctime),
            path.display(),
            file_time_to_string(original)
        );
        match lock.ensure_valid() {
            Err(ref __lerr)
                if let LuceneErrorKind::AlreadyClosed { message, .. } = &__lerr.kind =>
            {
                assert_eq!(*message, expected)
            }
            other => panic!("an AlreadyClosedException, got {other:?}"),
        }
    }

    /// Verifies that [`SimpleFSLockFactory`] acquires and releases locks by
    /// creating an empty lock file, rejects double acquisition, and validates.
    #[test]
    fn simple_fs_lock_factory_acquires_and_releases() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = NIOFSDirectory::open(tmp.path()).unwrap();
        let factory = SimpleFSLockFactory::instance();

        let lock = factory.obtain_lock(&dir, "test.lock").unwrap();
        lock.ensure_valid().unwrap();

        let err = match factory.obtain_lock(&dir, "test.lock") {
            Err(e) => e,
            Ok(_) => panic!("expected double acquisition to fail"),
        };
        assert!(err.to_string().contains("Lock held elsewhere"));

        lock.close().unwrap();

        // After release, the lock can be re-acquired.
        let lock2 = factory.obtain_lock(&dir, "test.lock").unwrap();
        lock2.ensure_valid().unwrap();
        lock2.close().unwrap();
    }

    /// `SimpleFSLock.close()` returns at once on a closed lock, validates
    /// before deleting, and marks the lock closed in a `finally`, so a close
    /// that failed is not retried; `ensureValid` on a closed lock reports
    /// "Lock instance already released". Java oracle (`oracle9/Probe23.java
    /// simple`): "close twice: ok closed", "ensureValid after close:
    /// AlreadyClosedException: Lock instance already released:
    /// SimpleFSLock(path=...,creationTime=...)", "close deleted:
    /// LockReleaseFailedException: Lock file cannot be safely removed. Manual
    /// intervention is recommended.", "close deleted again: ok closed",
    /// "ensureValid after failed close: AlreadyClosedException: Lock instance
    /// already released: ...".
    #[test]
    fn simple_fs_lock_closes_once_as_lucene() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = NIOFSDirectory::with_lock_factory(
            tmp.path().join("simple"),
            Box::new(SimpleFSLockFactory),
        )
        .unwrap();
        let released = |lock: &dyn Lock, path: &Path, creation_time: &str| {
            match lock.ensure_valid() {
            Err(ref __lerr) if let LuceneErrorKind::AlreadyClosed { message, .. } = &__lerr.kind => assert_eq!(
                *message,
                format!(
                    "Lock instance already released: SimpleFSLock(path={},creationTime={creation_time})",
                    path.display()
                )
            ),
            other => panic!("expected AlreadyClosedException, got {other:?}"),
        }
        };
        let creation_time = |path: &Path| {
            file_time_to_string(file_creation_time(&std::fs::metadata(path).unwrap()).unwrap())
        };

        let a_path = dir.get_directory().unwrap().as_std_path().join("a.lock");
        let a = dir.obtain_lock("a.lock").unwrap();
        let a_created = creation_time(&a_path);
        a.close().unwrap();
        a.close().expect("a second close is a no-op");
        released(a.as_ref(), &a_path, &a_created);

        let b_path = dir.get_directory().unwrap().as_std_path().join("b.lock");
        let b = dir.obtain_lock("b.lock").unwrap();
        let b_created = creation_time(&b_path);
        std::fs::remove_file(&b_path).unwrap();
        match b.close() {
            Err(ref __lerr)
                if let LuceneErrorKind::LockReleaseFailed { message, .. } = &__lerr.kind =>
            {
                assert_eq!(
                    message,
                    "Lock file cannot be safely removed. Manual intervention is recommended."
                )
            }
            other => panic!("expected LockReleaseFailedException, got {other:?}"),
        }
        b.close()
            .expect("the failed close marked the lock closed, in its finally");
        released(b.as_ref(), &b_path, &b_created);
    }

    /// The environment variable that turns
    /// [`native_fs_lock_excludes_another_process`] into its own child: it
    /// names the directory whose `a.lock` the child tries to lock.
    #[cfg(all(
        unix,
        not(any(
            target_os = "emscripten",
            target_os = "espidf",
            target_os = "fuchsia",
            target_os = "horizon",
            target_os = "redox",
            target_os = "vita",
            target_os = "wasi"
        ))
    ))]
    const NATIVE_LOCK_CHILD_DIR: &str = "RUCENE_NATIVE_LOCK_CHILD_DIR";

    /// The child half of [`native_fs_lock_excludes_another_process`]: tries
    /// `a.lock` once as the JDK's `FileChannel.tryLock()` does — `fcntl(F_SETLK,
    /// F_WRLCK)` over the whole file on its own descriptor — and once through
    /// Rucene's `NativeFSLockFactory`, and prints what each answered.
    #[cfg(all(
        unix,
        not(any(
            target_os = "emscripten",
            target_os = "espidf",
            target_os = "fuchsia",
            target_os = "horizon",
            target_os = "redox",
            target_os = "vita",
            target_os = "wasi"
        ))
    ))]
    fn native_lock_child(dir: &Path) {
        use rustix::fs::FlockOperation;
        let lock_file = dir.join("a.lock");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&lock_file)
            .unwrap();
        match rustix::fs::fcntl_lock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {
                println!("child fcntl: acquired");
                rustix::fs::fcntl_lock(&file, FlockOperation::NonBlockingUnlock).unwrap();
            }
            Err(errno) => println!("child fcntl: refused ({errno:?})"),
        }
        drop(file);
        let dir = NIOFSDirectory::open(dir).unwrap();
        match dir.obtain_lock("a.lock") {
            Ok(lock) => {
                println!("child obtain: ok");
                lock.close().unwrap();
            }
            Err(ref __lerr)
                if let LuceneErrorKind::LockObtainFailed { message, .. } = &__lerr.kind =>
            {
                println!("child obtain: LockObtainFailedException: {message}")
            }
            Err(other) => println!("child obtain: {other:?}"),
        }
    }

    /// A `NativeFSLock` excludes another process, which takes the lock as the
    /// JDK does: `FileChannel.tryLock()` is a POSIX `fcntl(F_SETLK)` write
    /// lock over the whole file (OpenJDK 25 `UnixFileDispatcherImpl.c`,
    /// `lock0`), so while this process holds `a.lock` the child's own
    /// `fcntl` is refused and its `NativeFSLockFactory` reports "Lock held by
    /// another program: " + realPath (`NativeFSLockFactory.java:117`); once
    /// `close()` releases it, both succeed. The child is this test binary run
    /// again on this one test, with [`NATIVE_LOCK_CHILD_DIR`] set. The
    /// exclusion between Rucene and a Lucene process is
    /// `tests/native_fs_lock_interop.rs`.
    #[cfg(all(
        unix,
        not(any(
            target_os = "emscripten",
            target_os = "espidf",
            target_os = "fuchsia",
            target_os = "horizon",
            target_os = "redox",
            target_os = "vita",
            target_os = "wasi"
        ))
    ))]
    #[test]
    fn native_fs_lock_excludes_another_process() {
        if let Some(dir) = std::env::var_os(NATIVE_LOCK_CHILD_DIR) {
            native_lock_child(Path::new(&dir));
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = NIOFSDirectory::open(tmp.path().join("native")).unwrap();
        let a_path = dir.get_directory().unwrap().as_std_path().join("a.lock");
        let test_name = concat!(module_path!(), "::native_fs_lock_excludes_another_process")
            .split_once("::")
            .expect("INVARIANT: module_path! starts with the crate name")
            .1;
        let child = || -> Vec<String> {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([test_name, "--exact", "--nocapture", "--test-threads=1"])
                .env(
                    NATIVE_LOCK_CHILD_DIR,
                    dir.get_directory().unwrap().as_std_path(),
                )
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            // With `--nocapture` the harness writes `test <name> ... ` before
            // the test's own output, on the same line.
            String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .filter_map(|line| line.find("child ").map(|at| line[at..].to_string()))
                .collect()
        };

        let a = dir.obtain_lock("a.lock").unwrap();
        let held = child();
        assert_eq!(held.len(), 2, "{held:?}");
        assert!(
            held[0].starts_with("child fcntl: refused"),
            "the JDK's lock is refused while the NativeFSLock is held: {held:?}"
        );
        assert_eq!(
            held[1],
            format!(
                "child obtain: LockObtainFailedException: Lock held by another program: {}",
                a_path.display()
            )
        );
        a.close().unwrap();
        assert_eq!(
            child(),
            ["child fcntl: acquired", "child obtain: ok"],
            "close() released the lock"
        );
    }

    /// `NativeFSLock` keeps the lock on its one handle and validates through
    /// it and through the path: a second lock of the path in this process is
    /// refused by `LOCK_HELD`, a second close is a no-op, `ensureValid` reads
    /// the size through the handle, `channel.size()`
    /// (`NativeFSLockFactory.java:169`) — the size of the file the lock was
    /// taken on — but the creation time through the path
    /// (`NativeFSLockFactory.java:177`). A deleted lock file is reported with
    /// `NoSuchFileException(path)`, and one replaced by a non-empty file for
    /// its creation time, not its size, as Java reports it. Java oracle
    /// (`oracle9/Probe23.java native`): "relock: LockObtainFailedException:
    /// Lock held by this virtual machine: ...", "close twice: ok closed",
    /// "ensureValid deleted: NoSuchFileException: <path>", "relock after
    /// delete+close: ok".
    #[test]
    fn native_fs_lock_validates_through_its_handle_and_path() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = NIOFSDirectory::open(tmp.path().join("native")).unwrap();
        let a = dir.obtain_lock("a.lock").unwrap();
        let a_path = dir.get_directory().unwrap().as_std_path().join("a.lock");
        match dir.obtain_lock("a.lock") {
            Err(ref __lerr)
                if let LuceneErrorKind::LockObtainFailed { message, .. } = &__lerr.kind =>
            {
                assert_eq!(
                    *message,
                    format!("Lock held by this virtual machine: {}", a_path.display())
                )
            }
            other => panic!("expected LockObtainFailedException, got {:?}", other.err()),
        }
        a.close().unwrap();
        a.close().expect("a second close is a no-op");
        dir.obtain_lock("a.lock")
            .expect("close() cleared the held path")
            .close()
            .unwrap();

        let b = dir.obtain_lock("b.lock").unwrap();
        let b_path = dir.get_directory().unwrap().as_std_path().join("b.lock");
        std::fs::remove_file(&b_path).unwrap();
        match b.ensure_valid() {
            Err(ref __lerr) if let LuceneErrorKind::Io(error) = &__lerr.kind => {
                assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
                assert_eq!(error.to_string(), b_path.display().to_string());
            }
            other => panic!("expected NoSuchFileException, got {other:?}"),
        }
        b.close().unwrap();
        dir.obtain_lock("b.lock")
            .expect("the path is no longer held")
            .close()
            .unwrap();

        // A lock file replaced by a non-empty one: the handle still sees the
        // empty file the lock was taken on, the path sees the new file.
        let c = dir.obtain_lock("c.lock").unwrap();
        let c_path = dir.get_directory().unwrap().as_std_path().join("c.lock");
        let created = |path: &Path| file_creation_time(&std::fs::metadata(path).unwrap()).unwrap();
        let original = created(&c_path);
        let mut ctime = original;
        for _ in 0..100 {
            std::fs::remove_file(&c_path).unwrap();
            std::fs::write(&c_path, [1u8, 2, 3]).unwrap();
            ctime = created(&c_path);
            if ctime != original {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_ne!(ctime, original, "the recreated file kept its creation time");
        let result = c.ensure_valid();
        c.close().unwrap();
        match result {
            Err(ref __lerr)
                if let LuceneErrorKind::AlreadyClosed { message, .. } = &__lerr.kind =>
            {
                assert!(
                    message.starts_with(&format!(
                        "Underlying file changed by an external force at {}, (lock=NativeFSLock(",
                        file_time_to_string(ctime)
                    )),
                    "{message}"
                )
            }
            other => panic!("expected AlreadyClosedException, got {other:?}"),
        }
    }

    /// Verifies that [`FSLockFactory::get_default`] returns the native
    /// filesystem lock factory.
    #[test]
    fn fs_lock_factory_get_default_returns_native() {
        let factory = <NativeFSLockFactory as FSLockFactory>::get_default();
        let tmp = tempfile::tempdir().unwrap();
        let dir = NIOFSDirectory::open(tmp.path()).unwrap();

        let lock = factory.obtain_lock(&dir, "default.lock").unwrap();
        lock.ensure_valid().unwrap();

        // The default factory behaves like NativeFSLockFactory: a second
        // acquisition in the same process is rejected by the held-set check.
        let native = NativeFSLockFactory::instance();
        let err = match native.obtain_lock(&dir, "default.lock") {
            Err(e) => e,
            Ok(_) => panic!("expected double acquisition to fail"),
        };
        assert!(err
            .to_string()
            .contains("Lock held by this virtual machine"));

        lock.close().unwrap();
    }

    /// Verifies that using an [`FSLockFactory`] with a non-FSDirectory returns
    /// an error with the expected message.
    #[test]
    fn fs_lock_factory_rejects_non_fs_directory() {
        let factory = NativeFSLockFactory::instance();
        let dir = ByteBuffersDirectory::new();
        let err = match factory.obtain_lock(&dir, "test.lock") {
            Err(e) => e,
            Ok(_) => panic!("expected non-FSDirectory to be rejected"),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("NativeFSLockFactory can only be used with FSDirectory subclasses, got:")
        );
    }

    /// `obtain_fs_lock`, called directly with a directory that is not an
    /// `FSDirectory` subclass, refuses it with the
    /// `UnsupportedOperationException` `FSLockFactory.obtainLock` raises
    /// (`FSLockFactory.java:37-42`) — Java's `obtainFSLock` takes an
    /// `FSDirectory`, so no other directory reaches it — and does not panic.
    #[test]
    fn obtain_fs_lock_refuses_a_non_fs_directory_as_obtain_lock() {
        let dir = ByteBuffersDirectory::new();
        let expected = |factory: &str| {
            format!(
                "{factory} can only be used with FSDirectory subclasses, got: {}",
                dir.directory_to_string()
            )
        };
        let refused = |result: Result<Box<dyn Lock>>| match result {
            Err(ref __lerr)
                if let LuceneErrorKind::UnsupportedOperation { message, .. } = &__lerr.kind =>
            {
                message.clone()
            }
            other => panic!(
                "expected UnsupportedOperationException, got {:?}",
                other.err()
            ),
        };
        assert_eq!(
            refused(NativeFSLockFactory.obtain_fs_lock(&dir, "x")),
            expected("NativeFSLockFactory")
        );
        assert_eq!(
            refused(NativeFSLockFactory.obtain_lock(&dir, "x")),
            expected("NativeFSLockFactory")
        );
        assert_eq!(
            refused(SimpleFSLockFactory.obtain_fs_lock(&dir, "x")),
            expected("SimpleFSLockFactory")
        );
        assert_eq!(
            refused(SimpleFSLockFactory.obtain_lock(&dir, "x")),
            expected("SimpleFSLockFactory")
        );
    }

    /// `FSDirectory.getDirectory()` runs `ensureOpen()` before it returns the
    /// path (`FSDirectory.java:288-291`); the subclasses inherit it.
    #[test]
    fn get_directory_refuses_a_closed_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let closed = |result: Result<&nio::Path>| match result {
            Err(ref __lerr)
                if let LuceneErrorKind::AlreadyClosed { message, .. } = &__lerr.kind =>
            {
                assert_eq!(message, "this Directory is closed")
            }
            other => panic!("expected AlreadyClosedException, got {other:?}"),
        };
        let canonical = tmp.path().canonicalize().unwrap();

        let fs = FSDirectory::with_lock_factory(tmp.path(), Box::new(NoLockFactory)).unwrap();
        assert_eq!(fs.get_directory().unwrap().as_std_path(), canonical);
        fs.close().unwrap();
        closed(fs.get_directory());

        let nio = NIOFSDirectory::open(tmp.path()).unwrap();
        assert_eq!(nio.get_directory().unwrap().as_std_path(), canonical);
        nio.close().unwrap();
        closed(nio.get_directory());

        #[cfg(feature = "mmap")]
        {
            let mmap = mmap::MMapDirectory::open(tmp.path()).unwrap();
            assert_eq!(mmap.get_directory().unwrap().as_std_path(), canonical);
            mmap.close().unwrap();
            closed(mmap.get_directory());
        }
    }

    /// Without a birth time, `BasicFileAttributes.creationTime()` is the
    /// last-modified time on the JDK (`UnixFileAttributes.creationTime()`;
    /// measured on OpenJDK 25 by clearing `birthtime_available`:
    /// "no btime: creationTime=2026-11-01T20:50:22.849278103Z
    /// lastModified=2026-11-01T20:50:22.849278103Z"). Linux reports no birth
    /// time for a `procfs` file.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_missing_birth_time_falls_back_to_the_modification_time() {
        let metadata = std::fs::metadata("/proc/self/status").unwrap();
        assert!(
            metadata.created().is_err(),
            "procfs reports no birth time, which this test relies on"
        );
        assert_eq!(
            file_creation_time(&metadata).unwrap(),
            metadata.modified().unwrap()
        );
    }

    /// `SingleInstanceLock` renders as `Object.toString() + ": " + lockName`
    /// (`SingleInstanceLockFactory.java:83-85`); a lock whose name left the
    /// factory's set fails `ensureValid` with "Lock instance was invalidated
    /// from map" and `close` with "Lock was already released", which still
    /// marks it closed, so a second close is a no-op and `ensureValid` then
    /// reports "Lock instance already released". Java oracle
    /// (`fp/FixOracle.java`, the set cleared by reflection):
    ///
    /// ```text
    /// single toString: org.apache.lucene.store.SingleInstanceLockFactory$SingleInstanceLock@298a5e20: x
    /// single invalidated ensureValid: AlreadyClosedException: Lock instance was invalidated from map: <lock>
    /// single invalidated close: AlreadyClosedException: Lock was already released: <lock>
    /// single invalidated close again: ok
    /// single closed ensureValid: AlreadyClosedException: Lock instance already released: <lock>
    /// ```
    #[test]
    fn single_instance_lock_reports_as_lucene() {
        let factory = SingleInstanceLockFactory::new();
        let dir = ByteBuffersDirectory::new();
        let lock = factory.obtain_lock(&dir, "x").unwrap();
        let rendered =
            "org.apache.lucene.store.SingleInstanceLockFactory$SingleInstanceLock@{hash}: x";
        let message = |result: Result<()>| match result {
            Err(ref __lerr)
                if let LuceneErrorKind::AlreadyClosed { message, .. } = &__lerr.kind =>
            {
                message.clone()
            }
            other => panic!("expected AlreadyClosedException, got {other:?}"),
        };
        factory.locks.lock().unwrap().clear();
        let invalidated = message(lock.ensure_valid());
        assert!(
            matches_java_text(
                &invalidated,
                &format!("Lock instance was invalidated from map: {rendered}")
            ),
            "{invalidated}"
        );
        let released = message(lock.close());
        assert!(
            matches_java_text(&released, &format!("Lock was already released: {rendered}")),
            "{released}"
        );
        lock.close()
            .expect("the failed close marked the lock closed");
        let closed = message(lock.ensure_valid());
        assert!(
            matches_java_text(
                &closed,
                &format!("Lock instance already released: {rendered}")
            ),
            "{closed}"
        );
        assert_eq!(
            invalidated.trim_start_matches("Lock instance was invalidated from map: "),
            closed.trim_start_matches("Lock instance already released: "),
            "one lock renders the same identity in every message"
        );
    }

    /// `FilterDirectory.unwrap`, `FilterIndexOutput.unwrap` and
    /// `FilterIndexInput.unwrap` step through every filter to the first
    /// object that is not one (`FilterDirectory.java:39-44`,
    /// `FilterIndexOutput.java:38-43`, `FilterIndexInput.java:44-49`). Java
    /// oracle (`fp/FixOracle.java`): "unwrap dir is inner: true" for a
    /// `TrackingDirectoryWrapper` over an `NRTCachingDirectory` over an
    /// anonymous `FilterDirectory`.
    #[test]
    fn unwrap_steps_through_every_filter() {
        let inner = Box::new(ByteBuffersDirectory::new());
        let inner_address = &*inner as *const ByteBuffersDirectory as *const ();
        let wrapped = SleepingLockWrapper::new(
            Box::new(LockValidatingDirectoryWrapper::new(
                Box::new(TrackingDirectoryWrapper::new(Box::new(
                    NRTCachingDirectory::new(Box::new(FilterDirectory::new(inner)), 5.0, 60.0),
                ))),
                Arc::new(NoOpLock),
            )),
            0,
        )
        .unwrap();
        let unwrapped = FilterDirectory::unwrap(&wrapped);
        assert!(
            std::ptr::eq(
                unwrapped as *const dyn Directory as *const (),
                inner_address
            ),
            "unwrapped to {}",
            unwrapped.directory_to_string()
        );
        let plain = ByteBuffersDirectory::new();
        assert!(std::ptr::eq(
            FilterDirectory::unwrap(&plain) as *const dyn Directory as *const (),
            &plain as *const ByteBuffersDirectory as *const ()
        ));

        let bb = ByteBuffersDirectory::new();
        let out = bb.create_output("o", &*DEFAULT_IO_CONTEXT).unwrap();
        let out_address = &*out as *const dyn IndexOutput as *const ();
        let wrapped_out = FilterIndexOutput::new(
            "outer",
            "o",
            Box::new(RateLimitedIndexOutput::new(
                Arc::new(SimpleRateLimiter::new(1.0)),
                Box::new(FilterIndexOutput::new("inner", "o", out)),
            )),
        );
        assert!(std::ptr::eq(
            FilterIndexOutput::unwrap(&wrapped_out) as *const dyn IndexOutput as *const (),
            out_address
        ));

        let mut written = bb.create_output("i", &*DEFAULT_IO_CONTEXT).unwrap();
        written.write_byte(1).unwrap();
        written.close().unwrap();
        let input = bb.open_input("i", &*DEFAULT_IO_CONTEXT).unwrap();
        let input_address = &*input as *const dyn IndexInput as *const ();
        let wrapped_in =
            FilterIndexInput::new("outer", Box::new(FilterIndexInput::new("inner", input)));
        assert!(std::ptr::eq(
            FilterIndexInput::unwrap(&wrapped_in) as *const dyn IndexInput as *const (),
            input_address
        ));
    }

    /// A delegate whose `fileLength` or `createOutput` fails with a plain
    /// `IOException`, as `Faulty` in `fp/FixOracle.java` does: a
    /// `FilterDirectory` over a `ByteBuffersDirectory`.
    struct FaultyDirectory {
        inner: FilterDirectory,
        fault: &'static str,
    }

    impl FaultyDirectory {
        fn new(fault: &'static str) -> Self {
            Self {
                inner: FilterDirectory::new(Box::new(ByteBuffersDirectory::new())),
                fault,
            }
        }
    }

    impl Directory for FaultyDirectory {
        fn list_all(&self) -> Result<Vec<String>> {
            self.inner.list_all()
        }

        fn delete_file(&self, name: &str) -> Result<()> {
            self.inner.delete_file(name)
        }

        fn file_length(&self, name: &str) -> Result<i64> {
            if self.fault == "length" {
                return Err(LuceneError::from(LuceneErrorKind::Io(io::Error::other(
                    format!("fileLength refused: {name}"),
                ))));
            }
            self.inner.file_length(name)
        }

        fn create_output(
            &self,
            name: &str,
            context: &dyn IOContext,
        ) -> Result<Box<dyn IndexOutput>> {
            if self.fault == "create" {
                return Err(LuceneError::from(LuceneErrorKind::Io(io::Error::other(
                    format!("createOutput refused: {name}"),
                ))));
            }
            self.inner.create_output(name, context)
        }

        fn create_temp_output(
            &self,
            prefix: &str,
            suffix: &str,
            context: &dyn IOContext,
        ) -> Result<Box<dyn IndexOutput>> {
            self.inner.create_temp_output(prefix, suffix, context)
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

        fn open_input(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
            self.inner.open_input(name, context)
        }

        fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
            self.inner.obtain_lock(name)
        }

        fn close(&self) -> Result<()> {
            if self.fault == "close" {
                return Err(LuceneError::from(LuceneErrorKind::Io(io::Error::other(
                    "close refused",
                ))));
            }
            self.inner.close()
        }

        fn get_pending_deletions(&self) -> Result<HashSet<String>> {
            self.inner.get_pending_deletions()
        }

        fn ensure_open(&self) -> Result<()> {
            self.inner.ensure_open()
        }

        fn as_filter_directory(&self) -> Option<&dyn Directory> {
            Some(self.inner.get_delegate())
        }
    }

    /// `NRTCachingDirectory` as Lucene closes it, picks temporary names and
    /// reports pending deletions, and `ByteBuffersDirectory` answers its
    /// pending deletions once closed. Java oracles (`aud/i6/Item6.java`,
    /// `fp/FixOracle.java`):
    ///
    /// ```text
    /// bb pending after close: ok []
    /// nrt close twice: ok
    /// nrt pending after close: ok []
    /// collision temp name: t_x_1.tmp
    /// collision cached: [t_x_1.tmp]
    /// collision ram: 0
    /// close cached: [c]
    /// close failing unCache: IOException: createOutput refused: c
    /// close cache listed after: AlreadyClosedException: this Directory is closed
    /// close delegate listed after: AlreadyClosedException: this Directory is closed
    /// close again: ok
    /// temp output, delegate length fails: IOException: fileLength refused: t_x_0.tmp
    /// temp output cached after: []
    /// ```
    #[test]
    fn nrt_caching_directory_closes_and_names_temp_files_as_lucene() {
        let closed_dir = |result: Result<Vec<String>>| match result {
            Err(ref __lerr)
                if let LuceneErrorKind::AlreadyClosed { message, .. } = &__lerr.kind =>
            {
                assert_eq!(message, "this Directory is closed")
            }
            other => panic!("expected AlreadyClosedException, got {other:?}"),
        };
        let io_message = |error: LuceneError| match error {
            ref __lerr
                if let LuceneErrorKind::Io(error) = &__lerr.kind
                    && (error.kind() == io::ErrorKind::Other) =>
            {
                error.to_string()
            }
            other => panic!("expected an IOException, got {other:?}"),
        };
        let flush = flush_io_context(FlushInfo::new(1, 10));

        // `ByteBuffersDirectory.getPendingDeletions()` has no `ensureOpen`
        // (`ByteBuffersDirectory.java:221-224`).
        let bb = ByteBuffersDirectory::new();
        bb.close().unwrap();
        assert!(bb.get_pending_deletions().unwrap().is_empty());

        // `close()` twice: the second only closes the directories again; the
        // pending deletions are the delegate's (`FilterDirectory.java:131-134`).
        let nrt = NRTCachingDirectory::new(Box::new(ByteBuffersDirectory::new()), 5.0, 60.0);
        nrt.close().unwrap();
        nrt.close().expect("nrt close twice: ok");
        assert!(nrt.get_pending_deletions().unwrap().is_empty());

        // A temporary name that exists in the other directory is skipped and
        // deleted from the one it was created in (`NRTCachingDirectory.java:284`).
        let del = ByteBuffersDirectory::new();
        del.create_output("t_x_0.tmp", &*DEFAULT_IO_CONTEXT)
            .unwrap()
            .close()
            .unwrap();
        let collision = NRTCachingDirectory::new(Box::new(del), 5.0, 60.0);
        let mut out = collision
            .create_temp_output("t", "x", flush.as_ref())
            .unwrap();
        assert_eq!(out.name(), "t_x_1.tmp");
        out.close().unwrap();
        assert_eq!(collision.list_cached_files().unwrap(), ["t_x_1.tmp"]);
        assert_eq!(crate::util::Accountable::ram_bytes_used(&collision), 0);

        // `IOUtils.close(lambda, cacheDirectory, in)`: a failing `unCache`
        // does not stop the two directories from closing, and its failure is
        // the one rethrown; a second close skips the lambda.
        let failing = NRTCachingDirectory::new(Box::new(FaultyDirectory::new("create")), 5.0, 60.0);
        let mut cached = failing.create_output("c", flush.as_ref()).unwrap();
        cached.write_byte(7).unwrap();
        cached.close().unwrap();
        assert_eq!(failing.list_cached_files().unwrap(), ["c"]);
        assert_eq!(
            io_message(failing.close().unwrap_err()),
            "createOutput refused: c"
        );
        closed_dir(failing.list_cached_files());
        closed_dir(failing.get_delegate().list_all());
        failing.close().expect("close again: ok");

        // `slowFileExists` propagates a failure other than a missing file
        // (`NRTCachingDirectory.java:298-305`); the output created first is
        // closed and its name deleted from the cache.
        let length = NRTCachingDirectory::new(Box::new(FaultyDirectory::new("length")), 5.0, 60.0);
        let error = match length.create_temp_output("t", "x", flush.as_ref()) {
            Err(error) => error,
            Ok(out) => panic!("expected an IOException, got {}", out.name()),
        };
        assert_eq!(io_message(error), "fileLength refused: t_x_0.tmp");
        assert!(length.list_cached_files().unwrap().is_empty());
    }

    // -------------------------------------------------------------------------
    // BufferedChecksum and BufferedChecksumIndexInput tests
    // -------------------------------------------------------------------------

    /// Verifies that `BufferedChecksum` exposes the default 1024-byte buffer
    /// size and that a fresh instance has a zero checksum.
    #[test]
    fn buffered_checksum_default_size_and_initial_value() {
        assert_eq!(BufferedChecksum::DEFAULT_BUFFER_SIZE, 1024);
        let checksum = BufferedChecksum::new();
        assert_eq!(checksum.get_value(), 0);
    }

    /// Verifies that `BufferedChecksum` matches the reference `crc32fast::hash`
    /// for a mix of single-byte and slice updates, including a chunk larger than
    /// the internal buffer.
    #[test]
    fn buffered_checksum_matches_crc32fast_hash() {
        let payload: Vec<u8> = (0u8..=255).cycle().take(3000).collect();
        let mut checksum = BufferedChecksum::new();

        // Small slice buffered, single byte, large slice flushed directly, tail.
        checksum.update_bytes(&payload, 0, 100).unwrap();
        checksum.update(payload[100]);
        checksum.update_bytes(&payload, 101, 1500).unwrap();
        checksum.update_bytes(&payload, 1601, 1399).unwrap();

        assert_eq!(checksum.get_value(), crc32fast::hash(&payload) as i64);
    }

    /// Verifies that `BufferedChecksum` flushes when the buffer fills and that
    /// `reset` clears both the buffer and the inner digest.
    #[test]
    fn buffered_checksum_buffering_and_reset() {
        let mut checksum = BufferedChecksum::with_buffer_size(8);

        // Fill the buffer exactly.
        checksum
            .update_bytes(&[0, 1, 2, 3, 4, 5, 6, 7], 0, 8)
            .unwrap();
        let expected_after_full = crc32fast::hash(&[0, 1, 2, 3, 4, 5, 6, 7]) as i64;
        assert_eq!(checksum.get_value(), expected_after_full);

        // One more byte triggers a flush and leaves one byte buffered.
        checksum.update(8);
        let expected_after_one_more = crc32fast::hash(&[0, 1, 2, 3, 4, 5, 6, 7, 8]) as i64;
        assert_eq!(checksum.get_value(), expected_after_one_more);

        // Reset clears the digest.
        checksum.reset();
        assert_eq!(checksum.get_value(), 0);
    }

    /// Verifies that `BufferedChecksumIndexInput` implements `ChecksumIndexInput`
    /// and produces the same checksum as `crc32fast::hash` over the full payload.
    #[test]
    fn buffered_checksum_index_input_matches_full_payload_crc32() {
        let payload: Vec<u8> = (0u8..=255).collect();
        let mut input = BufferedChecksumIndexInput::new(Box::new(MockIndexInput::new(
            payload.clone(),
            "checksum-input",
        )));

        let mut buf = vec![0u8; payload.len()];
        input.read_bytes(Some(&mut buf), 0, payload.len()).unwrap();
        assert_eq!(buf, payload);

        assert_eq!(
            ChecksumIndexInput::get_checksum(&input).unwrap(),
            crc32fast::hash(&payload) as i64
        );
    }

    /// Verifies that forward seeks on a `BufferedChecksumIndexInput` read the
    /// skipped bytes through the per-instance skip buffer so the checksum remains
    /// correct, even when the skip spans multiple buffer iterations.
    #[test]
    fn buffered_checksum_index_input_forward_seek_keeps_checksum() {
        let payload: Vec<u8> = (0..4096u16).map(|v| v as u8).collect();
        let mut input = BufferedChecksumIndexInput::new(Box::new(MockIndexInput::new(
            payload.clone(),
            "checksum-seek-input",
        )));

        // Read the first 16 bytes.
        let mut head = [0u8; 16];
        input.read_bytes(Some(&mut head), 0, 16).unwrap();
        assert_eq!(head, payload[..16]);

        // Seek forward far enough to require multiple skip-buffer iterations.
        IndexInput::seek(&mut input, 3000).unwrap();
        assert_eq!(input.file_pointer().unwrap(), 3000);

        // Read the rest.
        let remaining = payload.len() - 3000;
        let mut tail = vec![0u8; remaining];
        input.read_bytes(Some(&mut tail), 0, remaining).unwrap();
        assert_eq!(tail, payload[3000..]);

        // The checksum must match the full payload, including skipped bytes.
        assert_eq!(
            ChecksumIndexInput::get_checksum(&input).unwrap(),
            crc32fast::hash(&payload) as i64
        );
    }

    /// Verifies that `BufferedChecksumIndexInput` rejects backward seeks with
    /// the Lucene-compatible message format.
    #[test]
    fn buffered_checksum_index_input_rejects_backward_seek() {
        let payload: Vec<u8> = (0u8..=255).collect();
        let mut input = BufferedChecksumIndexInput::new(Box::new(MockIndexInput::new(
            payload,
            "checksum-backward-input",
        )));

        IndexInput::seek(&mut input, 16).unwrap();
        let err = IndexInput::seek(&mut input, 8).unwrap_err();
        assert!(matches!(&err.kind, LuceneErrorKind::IllegalState { .. }));
        assert!(err.to_string().contains("cannot seek backwards"));
        assert!(err.to_string().contains("BufferedChecksumIndexInput"));
    }

    /// Verifies that `BufferedChecksumIndexInput` does not support cloning.
    #[test]
    fn buffered_checksum_index_input_clone_unsupported() {
        let input = BufferedChecksumIndexInput::new(Box::new(MockIndexInput::new(
            vec![1, 2, 3],
            "checksum-clone-input",
        )));
        let err = match input.clone_input() {
            Err(e) => e,
            Ok(_) => panic!("expected clone to be unsupported"),
        };
        assert!(matches!(
            &err.kind,
            LuceneErrorKind::UnsupportedOperation { .. }
        ));
    }

    /// Verifies that `BufferedChecksumIndexInput` does not support slicing.
    #[test]
    fn buffered_checksum_index_input_slice_unsupported() {
        let input = BufferedChecksumIndexInput::new(Box::new(MockIndexInput::new(
            vec![1, 2, 3],
            "checksum-slice-input",
        )));
        let err = match input.slice("sub", 0, 2) {
            Err(e) => e,
            Ok(_) => panic!("expected slice to be unsupported"),
        };
        assert!(matches!(
            &err.kind,
            LuceneErrorKind::UnsupportedOperation { .. }
        ));
    }

    // -------------------------------------------------------------------------
    // ByteBuffersDirectory / ByteBuffersIndexInput / ByteBuffersIndexOutput
    // -------------------------------------------------------------------------

    /// Creates a file, writes primitives, closes, opens, and reads everything
    /// back.
    #[test]
    fn byte_buffers_directory_round_trip() {
        let dir = ByteBuffersDirectory::new();
        let context = &*DEFAULT_IO_CONTEXT;
        {
            let mut out = dir.create_output("test.bin", context).unwrap();
            out.write_int(0xDEAD_BEEFu32 as i32).unwrap();
            out.write_string("Rucene").unwrap();
            out.write_v_long(123_456_789).unwrap();
            out.close().unwrap();
        }
        assert_eq!(dir.file_length("test.bin").unwrap(), 15);
        let mut input = dir.open_input("test.bin", context).unwrap();
        assert_eq!(input.read_int().unwrap(), 0xDEAD_BEEFu32 as i32);
        assert_eq!(input.read_string().unwrap(), "Rucene");
        assert_eq!(input.read_v_long().unwrap(), 123_456_789);
        assert_eq!(input.file_pointer().unwrap(), input.length());
    }

    /// Exercises file listing, existence, length, rename, and delete.
    #[test]
    fn byte_buffers_directory_file_ops() {
        let dir = ByteBuffersDirectory::new();
        let context = &*DEFAULT_IO_CONTEXT;
        for (name, byte) in [("a.bin", 1u8), ("b.bin", 2u8)] {
            let mut out = dir.create_output(name, context).unwrap();
            out.write_byte(byte).unwrap();
            out.close().unwrap();
        }

        assert!(dir.file_exists("a.bin").unwrap());
        assert!(!dir.file_exists("missing.bin").unwrap());
        assert_eq!(dir.list_all().unwrap(), vec!["a.bin", "b.bin"]);
        assert_eq!(dir.file_length("a.bin").unwrap(), 1);

        dir.rename("a.bin", "c.bin").unwrap();
        assert_eq!(dir.list_all().unwrap(), vec!["b.bin", "c.bin"]);
        assert!(dir.file_exists("c.bin").unwrap());
        assert!(!dir.file_exists("a.bin").unwrap());

        assert!(dir.rename("c.bin", "b.bin").is_err());
        assert!(dir.rename("missing.bin", "d.bin").is_err());

        dir.delete_file("b.bin").unwrap();
        assert_eq!(dir.list_all().unwrap(), vec!["c.bin"]);
        assert!(dir.delete_file("b.bin").is_err());
    }

    /// Verifies that `create_temp_output` generates unique file names.
    #[test]
    fn byte_buffers_directory_create_temp_output_unique() {
        let dir = ByteBuffersDirectory::new();
        let context = &*DEFAULT_IO_CONTEXT;
        let mut names = HashSet::new();
        for _ in 0..10 {
            let mut out = dir.create_temp_output("prefix", "suffix", context).unwrap();
            names.insert(out.name().to_string());
            out.write_byte(0).unwrap();
            out.close().unwrap();
        }
        assert_eq!(names.len(), 10);
        assert!(names
            .iter()
            .all(|n| n.starts_with("prefix_suffix_") && n.ends_with(".tmp")));
    }

    /// `file_length` reports 0 while a file is still open for writing and the
    /// real length after close.
    #[test]
    fn byte_buffers_directory_file_length_while_writing() {
        let dir = ByteBuffersDirectory::new();
        let context = &*DEFAULT_IO_CONTEXT;
        let mut out = dir.create_output("write.bin", context).unwrap();
        out.write_byte(1).unwrap();
        assert_eq!(dir.file_length("write.bin").unwrap(), 0);
        out.close().unwrap();
        assert_eq!(dir.file_length("write.bin").unwrap(), 1);
    }

    /// Opening an output while it is still being written is rejected.
    #[test]
    fn byte_buffers_directory_open_while_writing_rejected() {
        let dir = ByteBuffersDirectory::new();
        let context = &*DEFAULT_IO_CONTEXT;
        let mut out = dir.create_output("write.bin", context).unwrap();
        out.write_byte(1).unwrap();
        assert!(dir.open_input("write.bin", context).is_err());
        out.close().unwrap();
        assert!(dir.open_input("write.bin", context).is_ok());
    }

    /// Verifies seek, slice, clone independence, and random-access reads on
    /// [`ByteBuffersIndexInput`].
    #[test]
    fn byte_buffers_index_input_seek_slice_clone() {
        let mut out = ByteBuffersDataOutput::new();
        out.write_int(0x0102_0304u32 as i32).unwrap();
        out.write_int(0x0506_0708u32 as i32).unwrap();
        out.write_int(0x090A_0B0Cu32 as i32).unwrap();
        let mut input = ByteBuffersIndexInput::new(out.to_data_input().unwrap(), "source");

        // Seek to an offset and read a middle value.
        let mut seeker = input.clone_input().unwrap();
        seeker.seek(4).unwrap();
        assert_eq!(seeker.read_int().unwrap(), 0x0506_0708u32 as i32);

        // Slice reads a sub-range without affecting the original input.
        let mut slice = input.slice("middle", 4, 8).unwrap();
        assert_eq!(slice.length(), 8);
        assert_eq!(slice.read_int().unwrap(), 0x0506_0708u32 as i32);
        assert_eq!(slice.read_int().unwrap(), 0x090A_0B0Cu32 as i32);
        assert_eq!(input.file_pointer().unwrap(), 0);

        // Clone is independent of the original.
        let mut clone = input.clone_input().unwrap();
        input.seek(8).unwrap();
        assert_eq!(clone.file_pointer().unwrap(), 0);
        assert_eq!(clone.read_int().unwrap(), 0x0102_0304u32 as i32);
        assert_eq!(input.file_pointer().unwrap(), 8);

        // Random-access view over the last 8 bytes.
        let mut random = input.random_access_slice(4, 8).unwrap();
        assert_eq!(random.read_int_at(0).unwrap(), 0x0506_0708u32 as i32);
        assert_eq!(random.read_int_at(4).unwrap(), 0x090A_0B0Cu32 as i32);
    }

    /// Verifies that the CRC-32 checksum tracks the delegate content and is
    /// recomputed when the output grows.
    #[test]
    fn byte_buffers_index_output_checksum() {
        let mut out =
            ByteBuffersIndexOutput::new(ByteBuffersDataOutput::new(), "output", "test.bin");
        let payload = b"hello world";
        out.write_bytes(payload, 0, payload.len()).unwrap();
        let checksum = out.checksum().unwrap();
        assert_eq!(checksum, crc32fast::hash(payload) as i64);

        out.write_byte(b'!').unwrap();
        let checksum2 = out.checksum().unwrap();
        assert_eq!(checksum2, crc32fast::hash(b"hello world!") as i64);
        assert_ne!(checksum, checksum2);

        out.close().unwrap();
        assert!(out.checksum().is_err());
        assert!(out.write_byte(0).is_err());
    }

    /// Creating a file that already exists is rejected.
    #[test]
    fn byte_buffers_directory_duplicate_create_output_rejected() {
        let dir = ByteBuffersDirectory::new();
        let context = &*DEFAULT_IO_CONTEXT;
        let mut out = dir.create_output("dup.bin", context).unwrap();
        out.write_byte(1).unwrap();
        out.close().unwrap();
        assert!(dir.create_output("dup.bin", context).is_err());
    }

    /// Closing the directory renders it unusable.
    #[test]
    fn byte_buffers_directory_close_unusable() {
        let dir = ByteBuffersDirectory::new();
        let context = &*DEFAULT_IO_CONTEXT;
        {
            let mut out = dir.create_output("x.bin", context).unwrap();
            out.write_byte(1).unwrap();
            out.close().unwrap();
        }
        dir.close().unwrap();
        assert!(dir.list_all().is_err());
        assert!(dir.open_input("x.bin", context).is_err());
        assert!(dir.create_output("y.bin", context).is_err());
    }

    /// The one-buffer output-to-input strategy works end-to-end.
    #[test]
    fn byte_buffers_directory_one_buffer_strategy() {
        let dir = ByteBuffersDirectory::with_config(
            Box::new(SingleInstanceLockFactory::new()),
            Arc::new(ByteBuffersDataOutput::new),
            output_as_one_buffer(),
        );
        let context = &*DEFAULT_IO_CONTEXT;
        {
            let mut out = dir.create_output("one.bin", context).unwrap();
            out.write_int(42).unwrap();
            out.close().unwrap();
        }
        let mut input = dir.open_input("one.bin", context).unwrap();
        assert_eq!(input.read_int().unwrap(), 42);
    }

    // -------------------------------------------------------------------------
    // FSDirectory tests
    // -------------------------------------------------------------------------

    /// `FSDirectory::open` creates the directory and returns a usable instance.
    #[test]
    fn fs_directory_open_creates_directory() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("index");
        let dir = FSDirectory::open(&path).unwrap();
        assert!(path.is_dir());
        assert_eq!(
            dir.get_directory().unwrap().as_std_path(),
            path.canonicalize().unwrap()
        );
    }

    /// Writing through `create_output` and reading back with `open_input` round-trips
    /// Lucene primitive encodings.
    #[test]
    fn fs_directory_write_read_round_trip() {
        let temp = TempDir::new().unwrap();
        let dir = FSDirectory::open(&temp).unwrap();
        let context = &*DEFAULT_IO_CONTEXT;
        {
            let mut out = dir.create_output("test.bin", context).unwrap();
            out.write_int(42).unwrap();
            out.write_long(i64::MAX).unwrap();
            out.write_string("hello").unwrap();
            out.close().unwrap();
        }
        let mut input = dir.open_input("test.bin", context).unwrap();
        assert_eq!(input.read_int().unwrap(), 42);
        assert_eq!(input.read_long().unwrap(), i64::MAX);
        assert_eq!(input.read_string().unwrap(), "hello");
    }

    /// `file_length`, `list_all`, `delete_file`, and `rename` behave as expected.
    #[test]
    fn fs_directory_file_length_list_delete_rename() {
        let temp = TempDir::new().unwrap();
        let dir = FSDirectory::open(&temp).unwrap();
        let context = &*DEFAULT_IO_CONTEXT;
        {
            let mut out = dir.create_output("a.bin", context).unwrap();
            out.write_bytes_full(&[1, 2, 3, 4, 5], 5).unwrap();
            out.close().unwrap();
        }
        assert_eq!(dir.file_length("a.bin").unwrap(), 5);
        let list = dir.list_all().unwrap();
        assert!(list.contains(&"a.bin".to_string()));

        dir.rename("a.bin", "b.bin").unwrap();
        assert_eq!(dir.file_length("b.bin").unwrap(), 5);
        assert!(dir.open_input("a.bin", context).is_err());

        dir.delete_file("b.bin").unwrap();
        assert!(dir.open_input("b.bin", context).is_err());
        assert!(dir.list_all().unwrap().is_empty());
    }

    /// `create_temp_output` produces unique names for the same prefix/suffix.
    #[test]
    fn fs_directory_create_temp_output_unique() {
        let temp = TempDir::new().unwrap();
        let dir = FSDirectory::open(&temp).unwrap();
        let context = &*DEFAULT_IO_CONTEXT;
        let mut out1 = dir.create_temp_output("pre", "suf", context).unwrap();
        let mut out2 = dir.create_temp_output("pre", "suf", context).unwrap();
        let name1 = out1.name().to_string();
        let name2 = out2.name().to_string();
        out1.close().unwrap();
        out2.close().unwrap();
        assert_ne!(name1, name2);
        assert!(name1.starts_with("pre_"));
        assert!(name1.contains("_suf_"));
        assert!(name1.ends_with(".tmp"));
        assert!(name2.starts_with("pre_"));
        assert!(name2.contains("_suf_"));
        assert!(name2.ends_with(".tmp"));
    }

    /// `sync` and `sync_metadata` complete without error and the file remains
    /// present and consistent.
    #[test]
    fn fs_directory_sync_and_sync_metadata() {
        let temp = TempDir::new().unwrap();
        let dir = FSDirectory::open(&temp).unwrap();
        let context = &*DEFAULT_IO_CONTEXT;
        {
            let mut out = dir.create_output("x.bin", context).unwrap();
            out.write_byte(1).unwrap();
            out.close().unwrap();
        }
        dir.sync(&["x.bin"]).unwrap();
        assert_eq!(dir.file_length("x.bin").unwrap(), 1);
        dir.sync_metadata().unwrap();
    }

    /// Creating a file that already exists is rejected.
    #[test]
    fn fs_directory_duplicate_create_output_rejected() {
        let temp = TempDir::new().unwrap();
        let dir = FSDirectory::open(&temp).unwrap();
        let context = &*DEFAULT_IO_CONTEXT;
        let mut out = dir.create_output("dup.bin", context).unwrap();
        out.write_byte(1).unwrap();
        out.close().unwrap();
        assert!(dir.create_output("dup.bin", context).is_err());
    }

    /// Closing the directory renders it unusable.
    #[test]
    fn fs_directory_close_unusable() {
        let temp = TempDir::new().unwrap();
        let dir = FSDirectory::open(&temp).unwrap();
        let context = &*DEFAULT_IO_CONTEXT;
        {
            let mut out = dir.create_output("x.bin", context).unwrap();
            out.write_byte(1).unwrap();
            out.close().unwrap();
        }
        dir.close().unwrap();
        assert!(dir.list_all().is_err());
        assert!(dir.open_input("x.bin", context).is_err());
        assert!(dir.create_output("y.bin", context).is_err());
    }

    /// `OutputStreamIndexOutput` checksum matches the CRC-32 of the bytes it wrote.
    #[test]
    fn output_stream_index_output_checksum_matches_crc32() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("out.bin");
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let mut out = OutputStreamIndexOutput::new("test", "out.bin", file, 16).unwrap();
        out.write_int(12345).unwrap();
        out.write_string("hello world").unwrap();
        let checksum = out.checksum().unwrap();
        out.close().unwrap();

        let bytes = fs::read(&path).unwrap();
        let expected = crc32fast::hash(&bytes) as i64;
        assert_eq!(checksum, expected);
    }

    /// `FilterDirectory` delegates all operations to its inner directory.
    #[test]
    fn filter_directory_delegates_directory_operations() {
        let inner = ByteBuffersDirectory::new();
        let context = &*DEFAULT_IO_CONTEXT;

        {
            let mut out = inner.create_output("a.bin", context).unwrap();
            out.write_byte(1).unwrap();
            out.close().unwrap();
        }

        let filter = FilterDirectory::new(Box::new(inner));
        assert_eq!(filter.list_all().unwrap(), vec!["a.bin".to_string()]);
        assert_eq!(filter.file_length("a.bin").unwrap(), 1);

        {
            let mut input = filter.open_input("a.bin", context).unwrap();
            assert_eq!(input.read_byte().unwrap(), 1);
        }

        filter.delete_file("a.bin").unwrap();
        assert!(filter.list_all().unwrap().is_empty());
    }

    /// `FilterIndexInput` delegates reads, seeks and slices to the wrapped input.
    #[test]
    fn filter_index_input_delegates_reads() {
        let data = vec![0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        let inner = MockIndexInput::new(data, "inner");
        let mut filter = FilterIndexInput::new("filter", Box::new(inner));

        assert_eq!(filter.file_pointer().unwrap(), 0);
        assert_eq!(filter.length(), 8);
        assert_eq!(filter.read_int().unwrap(), 0x0403_0201_i32);
        filter.seek(0).unwrap();
        let mut slice = filter.slice("slice", 2, 4).unwrap();
        assert_eq!(slice.length(), 4);
        assert_eq!(slice.read_short().unwrap(), 0x0403);
    }

    /// `FilterIndexOutput` delegates writes and checksums to the wrapped output.
    #[test]
    fn filter_index_output_delegates_writes() {
        let inner = MockIndexOutput::new("inner", "inner.bin");
        let mut filter = FilterIndexOutput::new("filter", "test.bin", Box::new(inner));
        filter.write_int(0x12345678).unwrap();
        filter.write_string("hi").unwrap();
        let checksum = filter.checksum().unwrap();
        filter.close().unwrap();

        assert_eq!(filter.name(), "test.bin");
        assert_eq!(filter.resource_description(), "filter");
        assert_eq!(filter.file_pointer(), 7);

        // Verify the checksum matches the Java-compatible CRC-32 of the bytes.
        let expected = {
            let mut out = MockIndexOutput::new("expected", "expected.bin");
            out.write_int(0x12345678).unwrap();
            out.write_string("hi").unwrap();
            out.checksum().unwrap()
        };
        assert_eq!(checksum, expected);
    }

    /// `FilterDirectory::get_delegate` returns the wrapped directory.
    #[test]
    fn filter_directory_exposes_delegate() {
        let inner = ByteBuffersDirectory::new();
        let filter = FilterDirectory::new(Box::new(inner));
        assert!(
            filter
                .get_delegate()
                .directory_type_name()
                .contains("ByteBuffersDirectory"),
            "delegate type name should identify ByteBuffersDirectory"
        );
    }

    /// `NIOFSDirectory` reads and writes files through the filesystem.
    #[test]
    fn niofs_directory_round_trip() {
        let temp = TempDir::new().unwrap();
        let dir = NIOFSDirectory::open(&temp).unwrap();
        let context = &*DEFAULT_IO_CONTEXT;

        {
            let mut out = dir.create_output("data.bin", context).unwrap();
            out.write_int(0x12345678).unwrap();
            out.write_string("NIOFS round-trip").unwrap();
            out.close().unwrap();
        }

        {
            let mut input = dir.open_input("data.bin", context).unwrap();
            assert_eq!(input.length(), 21);
            assert_eq!(input.read_int().unwrap(), 0x12345678_i32);
            assert_eq!(input.read_string().unwrap(), "NIOFS round-trip");
        }

        assert_eq!(dir.list_all().unwrap(), vec!["data.bin".to_string()]);
        assert_eq!(dir.directory_type_name(), "NIOFSDirectory");
    }

    /// `NIOFSDirectory::open_input` supports slicing and cloning.
    #[test]
    fn niofs_index_input_slices_and_clones() {
        let temp = TempDir::new().unwrap();
        let dir = NIOFSDirectory::open(&temp).unwrap();
        let context = &*DEFAULT_IO_CONTEXT;

        {
            let mut out = dir.create_output("data.bin", context).unwrap();
            out.write_long(0x1111_2222_3333_4444).unwrap();
            out.write_long(0x5555_6666_7777_8888).unwrap();
            out.close().unwrap();
        }

        let input = dir.open_input("data.bin", context).unwrap();
        let mut slice = input.slice("slice", 8, 8).unwrap();
        assert_eq!(slice.length(), 8);
        assert_eq!(slice.read_long().unwrap(), 0x5555_6666_7777_8888_i64);

        let mut clone = input.clone_input().unwrap();
        assert_eq!(clone.length(), 16);
        assert_eq!(clone.read_long().unwrap(), 0x1111_2222_3333_4444_i64);
    }

    /// `NIOFSIndexInput.slice` builds a new `NIOFSIndexInput` over the same
    /// file at `off + offset` with `getBufferSize()`
    /// (`NIOFSDirectory.java:140-160`), and the whole-file input takes
    /// `BufferedIndexInput.bufferSize(context)`, `MERGE_BUFFER_SIZE` for a
    /// merge (`BufferedIndexInput.java:359-369`); a slice of a slice keeps
    /// both.
    #[test]
    fn niofs_slice_is_a_niofs_input_with_the_parent_buffer_size() {
        let temp = TempDir::new().unwrap();
        let dir = NIOFSDirectory::open(&temp).unwrap();
        {
            let mut out = dir.create_output("data.bin", &*DEFAULT_IO_CONTEXT).unwrap();
            for i in 0..64i64 {
                out.write_long(i).unwrap();
            }
            out.close().unwrap();
        }
        let path = dir.get_directory().unwrap().as_std_path().join("data.bin");
        let merge = merge_io_context(MergeInfo::new(100, 1024, false, 1));
        let input = NIOFSIndexInput::new(
            format!("NIOFSIndexInput(path=\"{}\")", path.display()),
            path.clone(),
            merge.as_ref(),
        )
        .unwrap();
        assert_eq!(input.inner.buffer_size(), MERGE_BUFFER_SIZE);

        let mut slice = input.slice_nio("s", 80, 400).unwrap();
        assert_eq!(slice.inner.buffer_size(), MERGE_BUFFER_SIZE);
        assert_eq!(slice.off, 80);
        assert_eq!(
            slice.resource_description(),
            format!("NIOFSIndexInput(path=\"{}\") [slice=s]", path.display())
        );
        assert_eq!(slice.length(), 400);
        assert_eq!(slice.read_long().unwrap(), 10);

        let mut nested = slice.slice_nio("t", 8, 16).unwrap();
        assert_eq!(nested.off, 88);
        assert_eq!(nested.inner.buffer_size(), MERGE_BUFFER_SIZE);
        assert_eq!(nested.read_long().unwrap(), 11);
        assert_eq!(nested.read_long().unwrap(), 12);
        assert!(nested.read_byte().is_err(), "a slice ends at off + length");

        let default = dir.open_input("data.bin", &*DEFAULT_IO_CONTEXT).unwrap();
        assert!(
            matches!(default.slice("u", 500, 100), Err(ref __lerr) if matches!(&__lerr.kind, LuceneErrorKind::IllegalArgument { .. }))
        );
    }

    /// `FSDirectory.open` picks `MMapDirectory` on a 64-bit platform
    /// (`FSDirectory.java:155-162`).
    #[cfg(all(feature = "mmap", target_pointer_width = "64"))]
    #[test]
    fn fs_directory_open_picks_mmap_directory_on_64_bit() {
        let temp = TempDir::new().unwrap();
        let dir = FSDirectory::open(&temp).unwrap();
        assert_eq!(dir.directory_type_name(), "MMapDirectory");
        {
            let mut out = dir.create_output("data.bin", &*DEFAULT_IO_CONTEXT).unwrap();
            out.write_long(0x0102_0304_0506_0708).unwrap();
            out.close().unwrap();
        }
        let mut input = dir.open_input("data.bin", &*DEFAULT_IO_CONTEXT).unwrap();
        assert!(
            input.as_memory_segment_access_input().is_some(),
            "the input is read through MMapDirectory's provider"
        );
        assert_eq!(input.read_long().unwrap(), 0x0102_0304_0506_0708);
        let dir =
            FSDirectory::open_with_lock_factory(&temp, Box::new(SimpleFSLockFactory)).unwrap();
        assert_eq!(dir.directory_type_name(), "MMapDirectory");
    }

    /// `SimpleRateLimiter` computes a positive pause time when the requested
    /// bytes exceed the configured rate.
    #[test]
    fn simple_rate_limiter_pauses_when_over_rate() {
        let limiter = SimpleRateLimiter::new(1.0); // 1 MB/s
        let min_check = limiter.get_min_pause_check_bytes();
        assert!(min_check > 0);

        // Pause for a chunk larger than the minimum check threshold.
        let bytes = min_check * 2;
        let pause = limiter.pause(bytes).unwrap();
        assert!(pause >= 0);
    }

    /// `SimpleRateLimiter.setMBPerSec` stores the rate as given and casts the
    /// minimum pause check bytes with Java's `(long)`. The expected values were
    /// measured against `lucene-core-10.5.0.jar`
    /// (`new RateLimiter.SimpleRateLimiter(d)`, then the two getters).
    #[test]
    fn simple_rate_limiter_stores_the_rate_as_lucene_does() {
        let cases: [(f64, i64); 7] = [
            (f64::NAN, 0),
            (f64::INFINITY, i64::MAX),
            (f64::NEG_INFINITY, i64::MIN),
            (-1.0, -5242),
            (0.0, 0),
            (1.0, 5242),
            (2.5, 13107),
        ];
        for (rate, min_pause_check_bytes) in cases {
            let limiter = SimpleRateLimiter::new(rate);
            let stored = limiter.get_mb_per_sec();
            assert!(
                stored.to_bits() == rate.to_bits(),
                "rate {rate} stored as {stored}"
            );
            assert_eq!(
                limiter.get_min_pause_check_bytes(),
                min_pause_check_bytes,
                "rate {rate}"
            );
        }
    }

    /// A very high rate limit produces only a negligible pause (less than 1 ms).
    #[test]
    fn simple_rate_limiter_high_rate_negligible_pause() {
        let limiter = SimpleRateLimiter::new(1_000_000.0); // 1 TB/s
        let pause = limiter.pause(1024 * 1024).unwrap();
        assert!(
            pause < 1_000_000,
            "expected negligible pause, got {pause} ns"
        );
    }

    /// `InputStreamDataInput` and `OutputStreamDataOutput` round-trip all
    /// primitive types over a `Cursor`/`BufWriter` pair.
    #[test]
    fn stream_data_input_output_round_trip_primitives() {
        let mut buf = Vec::new();
        {
            let mut out = OutputStreamDataOutput::new(io::BufWriter::new(&mut buf));
            out.write_byte(0x42).unwrap();
            out.write_short(0x1234).unwrap();
            out.write_int(0xDEADBEEF_u32 as i32).unwrap();
            out.write_long(0x1234567890ABCDEF_i64).unwrap();
            out.write_v_int(16384).unwrap();
            out.write_v_long(1_000_000_000_000).unwrap();
            out.write_string("stream test").unwrap();
            out.write_bytes(&[0x0A, 0x0B, 0x0C, 0x0D], 0, 4).unwrap();
        }

        let mut input = InputStreamDataInput::new(io::Cursor::new(&buf));
        assert_eq!(input.read_byte().unwrap(), 0x42);
        assert_eq!(input.read_short().unwrap(), 0x1234);
        assert_eq!(input.read_int().unwrap(), 0xDEADBEEF_u32 as i32);
        assert_eq!(input.read_long().unwrap(), 0x1234567890ABCDEF_i64);
        assert_eq!(input.read_v_int().unwrap(), 16384);
        assert_eq!(input.read_v_long().unwrap(), 1_000_000_000_000);
        assert_eq!(input.read_string().unwrap(), "stream test");
        let mut tail = [0u8; 4];
        input.read_bytes(Some(&mut tail), 0, 4).unwrap();
        assert_eq!(tail, [0x0A, 0x0B, 0x0C, 0x0D]);
    }

    /// `FileSwitchDirectory` routes files to primary/secondary directories by
    /// extension.
    #[test]
    fn file_switch_directory_routes_by_extension() {
        let primary = ByteBuffersDirectory::new();
        let secondary = ByteBuffersDirectory::new();
        let mut extensions = HashSet::new();
        extensions.insert("hot".to_string());
        let switch =
            FileSwitchDirectory::new(extensions, Box::new(primary), Box::new(secondary), false)
                .unwrap();
        let context = &*DEFAULT_IO_CONTEXT;

        {
            let mut out = switch.create_output("segment.hot", context).unwrap();
            out.write_byte(1).unwrap();
            out.close().unwrap();
        }
        {
            let mut out = switch.create_output("segment.cold", context).unwrap();
            out.write_byte(2).unwrap();
            out.close().unwrap();
        }

        assert_eq!(
            switch.list_all().unwrap(),
            vec!["segment.cold".to_string(), "segment.hot".to_string()]
        );

        {
            let mut input = switch.open_input("segment.hot", context).unwrap();
            assert_eq!(input.read_byte().unwrap(), 1);
        }
        {
            let mut input = switch.open_input("segment.cold", context).unwrap();
            assert_eq!(input.read_byte().unwrap(), 2);
        }

        switch.delete_file("segment.hot").unwrap();
        assert_eq!(switch.list_all().unwrap(), vec!["segment.cold".to_string()]);
    }

    /// `FileSwitchDirectory::get_extension` handles temporary suffixes.
    #[test]
    fn file_switch_directory_get_extension_handles_tmp() {
        assert_eq!(FileSwitchDirectory::get_extension("foo.bar"), "bar");
        assert_eq!(FileSwitchDirectory::get_extension("foo"), "");
        // Temporary files are named like "prefix_<ext>.tmp"; recover the real
        // extension from before ".tmp" when possible.
        assert_eq!(FileSwitchDirectory::get_extension("_0.fdx.tmp"), "fdx");
        assert_eq!(FileSwitchDirectory::get_extension("foo.tmp"), "tmp");
        // Java's `find()` takes the first `.letters` run: a pending file of
        // `foo.cfs` (`BaseDirectoryTestCase.testRenameTmpFile`) is a `cfs`.
        assert_eq!(FileSwitchDirectory::get_extension("foo.cfs__0.tmp"), "cfs");
        assert_eq!(FileSwitchDirectory::get_extension("a.b.c__1.tmp"), "b");
    }

    /// `FileSwitchDirectory` rejects "tmp" as a primary extension.
    #[test]
    fn file_switch_directory_rejects_tmp_extension() {
        let mut extensions = HashSet::new();
        extensions.insert("tmp".to_string());
        let result = FileSwitchDirectory::new(
            extensions,
            Box::new(ByteBuffersDirectory::new()),
            Box::new(ByteBuffersDirectory::new()),
            false,
        );
        assert!(result.is_err());
    }

    /// `NRTCachingDirectory` keeps small flush/merge outputs in RAM and writes
    /// large ones through to the delegate.
    #[test]
    fn nrt_caching_directory_caches_small_writes() {
        let inner = ByteBuffersDirectory::new();
        let cache = NRTCachingDirectory::new(Box::new(inner), 5.0, 60.0);
        let context = &*DEFAULT_IO_CONTEXT;

        // Small flush goes to cache.
        let flush = flush_io_context(FlushInfo::new(1, 1024));
        {
            let mut out = cache.create_output("small.bin", flush.as_ref()).unwrap();
            out.write_byte(1).unwrap();
            out.close().unwrap();
        }
        assert!(cache
            .list_cached_files()
            .unwrap()
            .iter()
            .any(|n| n == "small.bin"));
        assert!(cache.file_length("small.bin").unwrap() > 0);
        assert_eq!(
            crate::util::Accountable::ram_bytes_used(&cache),
            cache.file_length("small.bin").unwrap()
        );

        // Large flush bypasses cache.
        let large_flush = flush_io_context(FlushInfo::new(1, 10 * 1024 * 1024));
        {
            let mut out = cache
                .create_output("large.bin", large_flush.as_ref())
                .unwrap();
            out.write_byte(2).unwrap();
            out.close().unwrap();
        }
        assert!(!cache
            .list_cached_files()
            .unwrap()
            .iter()
            .any(|n| n == "large.bin"));

        // open_input reads from cache for small file.
        {
            let mut input = cache.open_input("small.bin", context).unwrap();
            assert_eq!(input.read_byte().unwrap(), 1);
        }

        // sync flushes cached file to delegate and clears cache.
        cache.sync(&["small.bin"]).unwrap();
        assert!(!cache
            .list_cached_files()
            .unwrap()
            .iter()
            .any(|n| n == "small.bin"));
        {
            let mut input = cache.open_input("small.bin", context).unwrap();
            assert_eq!(input.read_byte().unwrap(), 1);
        }
    }

    /// `NRTCachingDirectory` deletes cached and delegated files correctly.
    #[test]
    fn nrt_caching_directory_deletes_files() {
        let inner = ByteBuffersDirectory::new();
        let cache = NRTCachingDirectory::new(Box::new(inner), 5.0, 60.0);
        let flush = flush_io_context(FlushInfo::new(1, 1024));

        {
            let mut out = cache.create_output("a.bin", flush.as_ref()).unwrap();
            out.write_byte(1).unwrap();
            out.close().unwrap();
        }
        cache.delete_file("a.bin").unwrap();
        assert!(!cache
            .list_cached_files()
            .unwrap()
            .iter()
            .any(|n| n == "a.bin"));
        assert!(cache.file_length("a.bin").is_err());
    }

    /// `NRTCachingDirectory` keeps its `cacheSize` counter as Java does: an
    /// output closing in the cache adds its size, unless its file was deleted
    /// while it was open — the callback's `isCachedFile` check — while delete,
    /// rename and sync take the file's length off; `doCacheWrite` admits only
    /// a merge or a flush, and only while the cache, with it, stays within
    /// `maxCachedBytes`. Every line is the Java oracle's (`oracle9/Probe23.java
    /// nrt`, Lucene 10.5.0), for the same sequence.
    #[test]
    fn nrt_caching_directory_counts_its_cache_as_lucene() {
        use crate::util::Accountable;
        let dir = NRTCachingDirectory::new(
            Box::new(ByteBuffersDirectory::new()),
            1.0 / 1024.0,
            3.0 / 1024.0,
        );
        let mut log = Vec::new();
        let state = |dir: &NRTCachingDirectory, label: &str, log: &mut Vec<String>| {
            log.push(format!(
                "{label}: ram={} cached=[{}] all=[{}]",
                dir.ram_bytes_used(),
                dir.list_cached_files().unwrap().join(", "),
                dir.list_all().unwrap().join(", ")
            ));
        };
        let flush = |size: i64| flush_io_context(FlushInfo::new(1, size));
        let write = |dir: &NRTCachingDirectory, name: &str, len: usize, context: &dyn IOContext| {
            let mut out = dir.create_output(name, context).unwrap();
            out.write_bytes(&vec![0u8; len], 0, len).unwrap();
            out.close().unwrap();
        };

        state(&dir, "start", &mut log);
        write(&dir, "a", 1000, flush(1000).as_ref());
        state(&dir, "a flush 1000", &mut log);
        write(&dir, "b", 1000, flush(1000).as_ref());
        state(&dir, "b flush 1000", &mut log);
        write(&dir, "c", 1000, flush(1000).as_ref());
        state(&dir, "c flush 1000", &mut log);
        write(&dir, "d", 10, flush(10).as_ref());
        state(&dir, "d flush 10 (cache full)", &mut log);
        write(&dir, "e", 10, &*DEFAULT_IO_CONTEXT);
        state(&dir, "e DEFAULT", &mut log);
        write(&dir, "f", 10, flush(2000).as_ref());
        state(&dir, "f flush 2000 (too big)", &mut log);
        dir.delete_file("a").unwrap();
        state(&dir, "delete a", &mut log);
        write(&dir, "g", 500, flush(500).as_ref());
        state(&dir, "g flush 500", &mut log);
        dir.rename("b", "b2").unwrap();
        state(&dir, "rename b->b2", &mut log);
        dir.sync(&["c"]).unwrap();
        state(&dir, "sync c", &mut log);
        // The output closes after its file was deleted: the callback returns
        // no input and leaves the counter alone.
        let mut out = dir.create_output("h", flush(100).as_ref()).unwrap();
        out.write_bytes(&[0u8; 100], 0, 100).unwrap();
        dir.delete_file("h").unwrap();
        state(&dir, "delete h while open", &mut log);
        out.close().unwrap();
        state(&dir, "close h after delete", &mut log);
        let mut tmp = dir
            .create_temp_output("t", "x", flush(10).as_ref())
            .unwrap();
        tmp.write_bytes(&[0u8; 10], 0, 10).unwrap();
        tmp.close().unwrap();
        log.push(format!("temp name: {}", tmp.name()));
        state(&dir, "temp", &mut log);
        match dir.rename("g", "t_x_0.tmp") {
            Err(ref __lerr)
                if let LuceneErrorKind::IllegalArgument { message, .. } = &__lerr.kind =>
            {
                log.push(format!(
                    "rename onto cached: IllegalArgumentException: {message}"
                ))
            }
            other => panic!("expected IllegalArgumentException, got {other:?}"),
        }
        state(&dir, "after rename onto cached", &mut log);

        let java = [
            "start: ram=0 cached=[] all=[]",
            "a flush 1000: ram=1000 cached=[a] all=[a]",
            "b flush 1000: ram=2000 cached=[a, b] all=[a, b]",
            "c flush 1000: ram=3000 cached=[a, b, c] all=[a, b, c]",
            "d flush 10 (cache full): ram=3010 cached=[a, b, c, d] all=[a, b, c, d]",
            "e DEFAULT: ram=3010 cached=[a, b, c, d] all=[a, b, c, d, e]",
            "f flush 2000 (too big): ram=3010 cached=[a, b, c, d] all=[a, b, c, d, e, f]",
            "delete a: ram=2010 cached=[b, c, d] all=[b, c, d, e, f]",
            "g flush 500: ram=2510 cached=[b, c, d, g] all=[b, c, d, e, f, g]",
            "rename b->b2: ram=1510 cached=[c, d, g] all=[b2, c, d, e, f, g]",
            "sync c: ram=510 cached=[d, g] all=[b2, c, d, e, f, g]",
            "delete h while open: ram=510 cached=[d, g] all=[b2, c, d, e, f, g]",
            "close h after delete: ram=510 cached=[d, g] all=[b2, c, d, e, f, g]",
            "temp name: t_x_0.tmp",
            "temp: ram=520 cached=[d, g, t_x_0.tmp] all=[b2, c, d, e, f, g, t_x_0.tmp]",
            "rename onto cached: IllegalArgumentException: target file t_x_0.tmp already exists",
            "after rename onto cached: ram=20 cached=[d, t_x_0.tmp] \
             all=[b2, c, d, e, f, g, t_x_0.tmp]",
        ];
        assert_eq!(log, java);
    }

    /// `TrackingDirectoryWrapper` records created files and removes them on
    /// delete/rename.
    #[test]
    fn tracking_directory_wrapper_tracks_created_files() {
        let inner = ByteBuffersDirectory::new();
        let tracker = TrackingDirectoryWrapper::new(Box::new(inner));
        let context = &*DEFAULT_IO_CONTEXT;

        {
            let mut out = tracker.create_output("a.bin", context).unwrap();
            out.write_byte(1).unwrap();
            out.close().unwrap();
        }
        {
            let mut out = tracker.create_temp_output("tmp", ".bin", context).unwrap();
            let name = out.name().to_string();
            out.write_byte(2).unwrap();
            out.close().unwrap();
            assert!(tracker.get_created_files().contains(&name));
        }

        let created = tracker.get_created_files();
        assert!(created.contains("a.bin"));

        tracker.delete_file("a.bin").unwrap();
        assert!(!tracker.get_created_files().contains("a.bin"));

        {
            let mut out = tracker.create_output("src.bin", context).unwrap();
            out.write_byte(3).unwrap();
            out.close().unwrap();
        }
        tracker.rename("src.bin", "dst.bin").unwrap();
        let created = tracker.get_created_files();
        assert!(!created.contains("src.bin"));
        assert!(created.contains("dst.bin"));

        tracker.clear_created_files();
        assert!(tracker.get_created_files().is_empty());
    }

    /// `ByteBuffersDataOutput::copy_to` transfers all written bytes into another
    /// [`DataOutput`] without consuming the source.
    #[test]
    fn byte_buffers_copy_to_transfers_all_bytes() {
        let mut source = ByteBuffersDataOutput::new();
        for i in 0..2000i32 {
            source.write_int(i).unwrap();
        }

        let mut target = VecDataOutput::new();
        source.copy_to(&mut target).unwrap();
        assert_eq!(target.len(), source.size());

        // Source must still be readable.
        let mut input = source.to_data_input().unwrap();
        for i in 0..2000i32 {
            assert_eq!(input.read_int().unwrap(), i);
        }

        // Target must contain the same bytes.
        let target_input_src = target.into_inner();
        let mut target_input = ByteArrayDataInput::new(&target_input_src);
        for i in 0..2000i32 {
            assert_eq!(target_input.read_int().unwrap(), i);
        }
    }
    /// Regression test: a malformed varint must not abort the process.
    ///
    /// Lucene's `readVInt`/`readVLong` loop until a byte without the
    /// continuation bit (`DataInput.java:127-135`) and the JVM masks the shift
    /// count, so a stream of continuation bytes yields a garbage value and then
    /// an `EOFException`. This port shifted without masking, so a debug build
    /// aborted with "attempt to shift left with overflow" on bytes Lucene reads
    /// without complaint — reachable from any corrupt index file, since every
    /// codec length and pointer is a varint.
    #[test]
    fn a_malformed_varint_yields_a_value_or_an_error_but_never_a_panic() {
        // Ten continuation bytes then a terminator: far past the five bytes a
        // well-formed vInt can occupy.
        let mut bytes = vec![0xFFu8; 10];
        bytes.push(0x00);
        let mut input = ByteArrayDataInput::new(&bytes);
        let _ = input.read_v_int().expect("a garbage value, not a panic");
        let mut input = ByteArrayDataInput::new(&bytes);
        let _ = input.read_v_long().expect("a garbage value, not a panic");

        // Unterminated: the loop must end at the end of the input.
        let input_src = vec![0xFFu8; 32];
        let mut input = ByteArrayDataInput::new(&input_src);
        assert!(input.read_v_int().is_err(), "a truncated vInt must error");
        let input_src = vec![0xFFu8; 32];
        let mut input = ByteArrayDataInput::new(&input_src);
        assert!(input.read_v_long().is_err(), "a truncated vLong must error");

        // And well-formed values still round-trip, including the widest ones.
        for value in [0i32, 1, 127, 128, i32::MAX, -1, i32::MIN] {
            let mut out = VecDataOutput::new();
            out.write_v_int(value).unwrap();
            let input_src = out.into_inner();
            let mut input = ByteArrayDataInput::new(&input_src);
            assert_eq!(input.read_v_int().unwrap(), value, "vInt {value}");
        }
        for value in [0i64, 1, 127, 128, i64::MAX] {
            let mut out = VecDataOutput::new();
            out.write_v_long(value).unwrap();
            let input_src = out.into_inner();
            let mut input = ByteArrayDataInput::new(&input_src);
            assert_eq!(input.read_v_long().unwrap(), value, "vLong {value}");
        }
    }

    // -----------------------------------------------------------------------
    // Regression: lengths and counts read off disk must not size an allocation
    // -----------------------------------------------------------------------

    /// Encodes `value` the way `DataOutput.writeVInt` does, including the
    /// five-byte form a negative value takes.
    fn v_int(value: i32) -> Vec<u8> {
        let mut out = Vec::new();
        let mut i = value as u32;
        while (i & !0x7f) != 0 {
            out.push(((i & 0x7f) | 0x80) as u8);
            i >>= 7;
        }
        out.push(i as u8);
        out
    }

    /// `DataInput.readString` decodes with `new String(bytes, 0, length,
    /// UTF_8)` (`DataInput.java:230-235`), which never fails: each malformed
    /// sequence is U+FFFD by the JDK's rules. The expected strings are what
    /// Lucene 10.5.0's `ByteArrayDataInput.readString()` returned for the same
    /// bytes on OpenJDK 25.0.4.1, as UTF-16 units.
    #[test]
    fn read_string_decodes_invalid_utf8_as_lucene_does() {
        let cases: [(&[u8], &[u16]); 11] = [
            (
                &[
                    0x61, 0xFF, 0xC3, 0x28, 0xE2, 0x82, 0x41, 0xF0, 0x9F, 0x98, 0x80, 0xED, 0xA0,
                    0x80,
                ],
                &[
                    0x61, 0xFFFD, 0xFFFD, 0x28, 0xFFFD, 0x41, 0xD83D, 0xDE00, 0xFFFD,
                ],
            ),
            (&[0x80], &[0xFFFD]),
            (&[0x61, 0xC3], &[0x61, 0xFFFD]),
            (&[0xC0, 0x80], &[0xFFFD, 0xFFFD]),
            (&[0xE0, 0x80, 0x80], &[0xFFFD, 0xFFFD, 0xFFFD]),
            (&[0xF4, 0x90, 0x80, 0x80], &[0xFFFD, 0xFFFD, 0xFFFD, 0xFFFD]),
            (&[0xF5, 0xFE, 0xFF], &[0xFFFD, 0xFFFD, 0xFFFD]),
            (&[0xF0, 0x9F, 0x98], &[0xFFFD]),
            (&[0xED, 0xA0, 0xBD, 0xED, 0xB8, 0x80], &[0xFFFD, 0xFFFD]),
            (
                &[0xE2, 0x82, 0xAC, 0xE2, 0x28, 0xA1],
                &[0x20AC, 0xFFFD, 0x28, 0xFFFD],
            ),
            (
                &[
                    0x68, 0xC3, 0xA9, 0x20, 0xE2, 0x82, 0xAC, 0x20, 0xF0, 0x9F, 0x98, 0x80,
                ],
                &[0x68, 0xE9, 0x20, 0x20AC, 0x20, 0xD83D, 0xDE00],
            ),
        ];
        for (bytes, expected) in cases {
            let mut encoded = v_int(bytes.len() as i32);
            encoded.extend_from_slice(bytes);
            let mut input = ByteArrayDataInput::new(&encoded);
            let decoded = input
                .read_string()
                .expect("readString never rejects the bytes");
            assert_eq!(
                decoded.encode_utf16().collect::<Vec<u16>>(),
                expected,
                "{bytes:02X?}"
            );
            assert!(input.eof());
        }
    }

    #[test]
    fn a_negative_string_length_is_refused_not_allocated() {
        // Java reaches `new byte[length]` with it and throws
        // `NegativeArraySizeException` (`DataInput.java:230-234`). Before this
        // was fixed the cast to `usize` turned -1 into 2^64-1 and the
        // allocation aborted the process.
        for length in [-1i32, -2, i32::MIN] {
            let input_src = v_int(length);
            let mut input = ByteArrayDataInput::new(&input_src);
            let error = input
                .read_string()
                .expect_err("a negative length is not a string");
            assert!(
                matches!(
                    &error.kind,
                    LuceneErrorKind::Unchecked {
                        class: "java.lang.NegativeArraySizeException",
                        message: Some(message),
                        ..
                    } if *message == length.to_string()
                ),
                "length={length}: {error:?}"
            );
        }
    }

    #[test]
    fn an_over_long_string_length_ends_at_the_end_of_file() {
        // A length far larger than the input must fail as end-of-file after
        // allocating only what the input could deliver, never by trying to
        // reserve the length itself.
        let mut bytes = v_int(i32::MAX);
        bytes.extend_from_slice(b"abc");
        let mut input = ByteArrayDataInput::new(&bytes);
        assert!(
            input.read_string().is_err(),
            "a length the file cannot back must fail"
        );
    }

    #[test]
    fn a_negative_map_or_set_count_reads_nothing() {
        // `DataInput.readMapOfStrings` and `readSetOfStrings` loop
        // `for (int i = 0; i < count; i++)`, which runs zero times for a
        // negative count and returns an empty collection
        // (`DataInput.java:261-296`). Before this was fixed the cast to
        // `usize` turned the count into 2^64-1 and `with_capacity` aborted.
        let input_src = v_int(-1);
        let mut input = ByteArrayDataInput::new(&input_src);
        assert!(input.read_map_of_strings().expect("empty map").is_empty());
        let input_src = v_int(-7);
        let mut input = ByteArrayDataInput::new(&input_src);
        assert!(input.read_set_of_strings().expect("empty set").is_empty());
    }

    #[test]
    fn strings_longer_than_one_read_chunk_round_trip() {
        // The chunked read must reassemble a string that spans several chunks
        // exactly, or every long field name in a `.fnm` would come back cut.
        let text: String = std::iter::repeat_n('a', 40_000).collect();
        let mut out = VecDataOutput::new();
        out.write_string(&text).expect("write");
        let input_src = out.into_inner();
        let mut input = ByteArrayDataInput::new(&input_src);
        assert_eq!(input.read_string().expect("read"), text);
    }

    /// `ByteArrayDataOutput(byte[])` starts at 0, limits at `bytes.length`,
    /// and `getPosition` reports exactly what has been written. The expected
    /// bytes are Lucene's little-endian layout, byte for byte.
    #[test]
    fn byte_array_data_output_tracks_position_over_a_whole_buffer() {
        let mut buffer = [0u8; 16];
        let mut out = ByteArrayDataOutput::new(&mut buffer);
        assert_eq!(out.position(), 0);
        out.write_byte(0x42).expect("write");
        assert_eq!(out.position(), 1);
        out.write_short(0x0102).expect("write");
        assert_eq!(out.position(), 3);
        out.write_int(0x0304_0506).expect("write");
        assert_eq!(out.position(), 7);
        out.write_long(0x0708_090a_0b0c_0d0e).expect("write");
        assert_eq!(out.position(), 15);
        out.write_bytes(&[0x00, 0xff], 1, 1).expect("write");
        assert_eq!(out.position(), 16);

        assert_eq!(
            buffer,
            [
                0x42, // writeByte
                0x02, 0x01, // writeShort, little-endian
                0x06, 0x05, 0x04, 0x03, // writeInt, little-endian
                0x0e, 0x0d, 0x0c, 0x0b, 0x0a, 0x09, 0x08, 0x07, // writeLong
                0xff, // writeBytes
            ]
        );
    }

    /// `reset(byte[])` rebases at 0 over the whole array;
    /// `reset(byte[], int, int)` rebases at `offset` with a limit of
    /// `offset + len`, leaving everything outside that window alone.
    #[test]
    fn byte_array_data_output_reset_forms_rebase_position_and_limit() {
        let mut first = [0u8; 4];
        let mut second = [0xaau8; 8];

        let mut out = ByteArrayDataOutput::empty();
        assert_eq!(out.position(), 0);

        out.reset(&mut first);
        assert_eq!(out.position(), 0);
        out.write_int(1).expect("write");
        assert_eq!(out.position(), 4);

        out.reset_range(&mut second, 2, 4);
        assert_eq!(out.position(), 2);
        out.write_int(1).expect("write");
        assert_eq!(out.position(), 6);

        assert_eq!(first, [1, 0, 0, 0]);
        assert_eq!(second, [0xaa, 0xaa, 1, 0, 0, 0, 0xaa, 0xaa]);
    }

    /// The no-argument constructor resets over an empty buffer, like Lucene's
    /// `reset(BytesRef.EMPTY_BYTES)`: position 0, limit 0, no room at all.
    #[test]
    fn byte_array_data_output_empty_has_no_room() {
        let out = ByteArrayDataOutput::empty();
        assert_eq!(out.position(), 0);

        // Both the limit check and the buffer bound reject this write, so it
        // fails in every build profile.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut out = ByteArrayDataOutput::empty();
            out.write_byte(0).expect("write");
        }));
        assert!(result.is_err(), "an empty output must accept no write");
    }

    /// Regression guard for the limit check of every write method.
    ///
    /// The limit is 4 while the buffer is 16 bytes long, so a write that runs
    /// past the limit still lands well inside the buffer: nothing but the
    /// limit check can stop it. Removing any of those checks makes this test
    /// fail. The buffer is inspected afterwards to prove the check happens
    /// *before* the write, as Lucene's `assert pos + N <= limit` does — a
    /// rejected write leaves the buffer and the position untouched, which the
    /// byte-at-a-time `DataOutput` defaults would not guarantee.
    ///
    /// Lucene guards these writes with Java `assert`, which a default JVM does
    /// not evaluate; this port uses `debug_assert!`, which is likewise absent
    /// from a release build. The test therefore states the same precondition
    /// the Java tests do when they run with `-ea`.
    #[test]
    #[cfg(debug_assertions)]
    fn byte_array_data_output_rejects_writes_past_the_limit() {
        fn overflow(write: impl FnOnce(&mut dyn DataOutput) -> Result<()>) -> [u8; 16] {
            let mut buffer = [0u8; 16];
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut out = ByteArrayDataOutput::with_range(&mut buffer, 0, 4);
                out.write_int(0x0102_0304).expect("write");
                assert_eq!(out.position(), 4, "the limit must be reachable");
                write(&mut out).expect("write");
            }));
            assert!(result.is_err(), "a write past the limit must panic");
            buffer
        }

        let buffers = [
            overflow(|out: &mut dyn DataOutput| out.write_byte(0xff)),
            overflow(|out: &mut dyn DataOutput| out.write_bytes(&[0xff; 4], 0, 4)),
            overflow(|out: &mut dyn DataOutput| out.write_short(-1)),
            overflow(|out: &mut dyn DataOutput| out.write_int(-1)),
            overflow(|out: &mut dyn DataOutput| out.write_long(-1)),
        ];
        for buffer in buffers {
            assert_eq!(
                &buffer[..4],
                &[0x04, 0x03, 0x02, 0x01],
                "the write that fitted must still be there"
            );
            assert_eq!(
                &buffer[4..],
                &[0u8; 12],
                "a rejected write must not touch the buffer"
            );
        }
    }

    /// Lucene performs no bounds check in `reset`, so a limit past the end of
    /// the array is accepted and only reported when a write reaches it: there
    /// the JVM's array bound raises `ArrayIndexOutOfBoundsException`. The slice
    /// bound plays that part here, in every build profile.
    #[test]
    fn byte_array_data_output_cannot_write_past_the_buffer() {
        let mut buffer = [0u8; 4];
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut out = ByteArrayDataOutput::with_range(&mut buffer, 0, 8);
            out.write_int(0).expect("write");
            out.write_int(0).expect("write");
        }));
        assert!(result.is_err(), "a write past the buffer must panic");
    }

    /// The little-endian overrides must produce exactly the bytes the
    /// [`DataOutput`] defaults produce, and the inherited variable-length and
    /// string encodings must reach the fixed buffer unchanged: index-file
    /// compatibility with Lucene 10.6.1 depends on both.
    #[test]
    fn byte_array_data_output_matches_the_data_output_defaults() {
        fn write_all(out: &mut dyn DataOutput) -> Result<()> {
            for value in [i16::MIN, -1, 0, 1, i16::MAX] {
                out.write_short(value)?;
            }
            for value in [i32::MIN, -1, 0, 1, i32::MAX] {
                out.write_int(value)?;
            }
            for value in [i64::MIN, -1, 0, 1, i64::MAX] {
                out.write_long(value)?;
            }
            out.write_v_int(300)?;
            out.write_z_int(-5)?;
            out.write_v_long(1 << 40)?;
            out.write_z_long(-1 << 40)?;
            out.write_string("rucene")?;
            out.write_byte(0x7f)?;
            out.write_bytes(&[1, 2, 3, 4], 1, 2)
        }

        let mut expected = VecDataOutput::new();
        write_all(&mut expected).expect("write");
        let length = expected.len();

        let mut buffer = vec![0u8; length];
        let mut out = ByteArrayDataOutput::new(&mut buffer);
        write_all(&mut out).expect("write");
        let written = out.position();

        assert_eq!(written, length);
        assert_eq!(buffer, *expected.as_inner());

        // Read the fixed buffer back with the ported reader, to show the bytes
        // are the format and not merely a match between two writers.
        let mut input = ByteArrayDataInput::new(&buffer);
        for value in [i16::MIN, -1, 0, 1, i16::MAX] {
            assert_eq!(input.read_short().expect("read"), value);
        }
        for value in [i32::MIN, -1, 0, 1, i32::MAX] {
            assert_eq!(input.read_int().expect("read"), value);
        }
        for value in [i64::MIN, -1, 0, 1, i64::MAX] {
            assert_eq!(input.read_long().expect("read"), value);
        }
        assert_eq!(input.read_v_int().expect("read"), 300);
        assert_eq!(input.read_z_int().expect("read"), -5);
        assert_eq!(input.read_v_long().expect("read"), 1 << 40);
        assert_eq!(input.read_z_long().expect("read"), -1 << 40);
        assert_eq!(input.read_string().expect("read"), "rucene");
        assert_eq!(input.read_byte().expect("read"), 0x7f);
        let mut tail = [0u8; 2];
        input.read_bytes(Some(&mut tail), 0, 2).expect("read");
        assert_eq!(tail, [2, 3]);
        assert!(input.eof());
    }

    /// `ByteArrayDataInput(byte[])` starts at 0 and limits at `bytes.length`,
    /// so `length` is the buffer and `eof` is its end.
    #[test]
    fn byte_array_data_input_reads_a_whole_buffer() {
        let buffer = [0x42u8, 0x02, 0x01, 0x06, 0x05, 0x04, 0x03];
        let mut input = ByteArrayDataInput::new(&buffer);
        assert_eq!(input.position(), 0);
        assert_eq!(input.length(), 7);
        assert!(!input.eof());

        assert_eq!(input.read_byte().expect("read"), 0x42);
        assert_eq!(input.position(), 1);
        assert_eq!(input.read_short().expect("read"), 0x0102);
        assert_eq!(input.position(), 3);
        assert_eq!(input.read_int().expect("read"), 0x0304_0506);
        assert_eq!(input.position(), 7);
        assert!(input.eof());
    }

    /// `ByteArrayDataInput(byte[], int, int)` opens a window: the position
    /// starts at `offset` and the limit is `offset + len`. The buffer is longer
    /// than the window on both sides, so nothing here can be satisfied by a
    /// reader that answers against the buffer.
    #[test]
    fn byte_array_data_input_opens_a_window_over_the_callers_buffer() {
        let buffer = [0xAAu8, 0xBB, 0x01, 0x02, 0x03, 0x04, 0xCC, 0xDD];
        let mut input = ByteArrayDataInput::with_range(&buffer, 2, 4);
        assert_eq!(input.position(), 2, "the window starts at its offset");
        assert_eq!(input.length(), 6, "length is offset + len, not the buffer");
        assert!(!input.eof());

        let mut read = [0u8; 4];
        input.read_bytes(Some(&mut read), 0, 4).expect("read");
        assert_eq!(read, [0x01, 0x02, 0x03, 0x04]);
        assert_eq!(input.position(), 6);
        assert!(input.eof(), "the window ends before the buffer does");
    }

    /// **Regression guard.** `length()` and `eof()` must answer against the
    /// window's limit, never against the backing buffer — that difference is the
    /// whole reason `ByteArrayDataInput` carries a `limit`. The window is placed
    /// strictly inside a longer buffer so that a reader answering against
    /// `bytes.len()` reports 9 rather than 5 and never reaches `eof` where Java
    /// does.
    #[test]
    fn byte_array_data_input_length_and_eof_answer_against_the_limit() {
        let buffer = [0u8; 9];
        let mut input = ByteArrayDataInput::with_range(&buffer, 3, 2);

        assert_eq!(
            input.length(),
            5,
            "length must be offset + len (3 + 2), not the 9-byte buffer"
        );
        assert!(!input.eof());
        input.read_short().expect("read");
        assert_eq!(input.position(), 5);
        assert!(
            input.eof(),
            "eof must fire at the limit, with four bytes of buffer still to come"
        );

        // `reset` over the same buffer moves both fields back to the whole
        // array, which is the only state in which they agree.
        input.reset(&buffer);
        assert_eq!(input.length(), 9);
        assert!(!input.eof());
    }

    /// Both `reset` forms rebase position and limit, and the input may be
    /// pointed at a different buffer than the one it was built over.
    #[test]
    fn byte_array_data_input_reset_forms_rebase_position_and_limit() {
        let first = [1u8, 2, 3, 4];
        let second = [9u8, 8, 7, 6, 5];

        let mut input = ByteArrayDataInput::new(&first);
        assert_eq!(input.read_byte().expect("read"), 1);

        input.reset(&second);
        assert_eq!(input.position(), 0);
        assert_eq!(input.length(), 5);
        assert_eq!(input.read_byte().expect("read"), 9);

        input.reset_range(&second, 3, 2);
        assert_eq!(input.position(), 3);
        assert_eq!(input.length(), 5);
        assert_eq!(input.read_byte().expect("read"), 6);
        assert_eq!(input.read_byte().expect("read"), 5);
        assert!(input.eof());

        // `reset_range` back over the first buffer, to show the borrow is not
        // pinned to the buffer the input was constructed from.
        input.reset_range(&first, 1, 1);
        assert_eq!(input.position(), 1);
        assert_eq!(input.length(), 2);
        assert_eq!(input.read_byte().expect("read"), 2);
        assert!(input.eof());
    }

    /// `ByteArrayDataInput()` resets over `BytesRef.EMPTY_BYTES`: length zero,
    /// already at the end, and nothing to read until it is reset.
    #[test]
    fn byte_array_data_input_empty_reads_nothing() {
        let mut input = ByteArrayDataInput::empty();
        assert_eq!(input.position(), 0);
        assert_eq!(input.length(), 0);
        assert!(input.eof());
        assert!(input.read_byte().is_err());

        let bytes = [7u8];
        input.reset(&bytes);
        assert_eq!(input.length(), 1);
        assert_eq!(input.read_byte().expect("read"), 7);
    }

    /// The window bounds `length`/`eof`, not the reads. Java's `readByte` is
    /// `bytes[pos++]` and its `readBytes` a bare `System.arraycopy`
    /// (`ByteArrayDataInput.java:135-137`, `:141-144`), so a window that
    /// over-reads takes the bytes that follow it and fails only at the end of
    /// the backing array. That is what the term-vectors reader's per-field
    /// windows sit on, so it is pinned here.
    #[test]
    fn byte_array_data_input_reads_past_the_limit_but_not_past_the_buffer() {
        let buffer = [0x11u8, 0x22, 0x33, 0x44];
        let mut input = ByteArrayDataInput::with_range(&buffer, 0, 2);

        assert_eq!(input.read_byte().expect("read"), 0x11);
        assert_eq!(input.read_byte().expect("read"), 0x22);
        assert!(input.eof(), "the window is spent");

        // Past the limit, still inside the buffer: Java reads on, and so does
        // this port.
        assert_eq!(input.read_byte().expect("read"), 0x33);
        assert!(
            !input.eof(),
            "past the limit, `pos == limit` is false again, exactly as in Java"
        );
        assert_eq!(input.read_byte().expect("read"), 0x44);

        // Past the buffer: Java raises `ArrayIndexOutOfBoundsException`, this
        // port an `UnexpectedEof`.
        assert!(input.read_byte().is_err());
        let mut spill = [0u8; 1];
        assert!(input.read_bytes(Some(&mut spill), 0, 1).is_err());
        // `skipBytes` checks nothing (`ByteArrayDataInput.java:79-82`); the
        // read after it fails.
        input.skip_bytes(1).unwrap();
        assert!(input.read_byte().is_err());
    }

    /// The little-endian overrides must decode exactly what the byte-at-a-time
    /// [`DataInput`] defaults decode — index-file compatibility with Lucene
    /// 10.6.1 depends on it. When the whole width is not there the read fails,
    /// and the position still moves past it, as Java's `finally { pos +=
    /// Integer.BYTES; }` moves it (`ByteArrayDataInput.java:93-100`).
    #[test]
    fn byte_array_data_input_little_endian_overrides_match_the_defaults() {
        let mut out = VecDataOutput::new();
        for value in [i16::MIN, -1, 0, 1, i16::MAX] {
            out.write_short(value).expect("write");
        }
        for value in [i32::MIN, -1, 0, 1, i32::MAX] {
            out.write_int(value).expect("write");
        }
        for value in [i64::MIN, -1, 0, 1, i64::MAX] {
            out.write_long(value).expect("write");
        }
        let bytes = out.into_inner();

        // The control decodes with the default methods, because `MockIndexInput`
        // overrides none of them.
        let mut control = MockIndexInput::new(bytes.clone(), "control");
        let mut input = ByteArrayDataInput::new(&bytes);
        for _ in 0..5 {
            assert_eq!(
                input.read_short().expect("r"),
                control.read_short().expect("r")
            );
        }
        for _ in 0..5 {
            assert_eq!(input.read_int().expect("r"), control.read_int().expect("r"));
        }
        for _ in 0..5 {
            assert_eq!(
                input.read_long().expect("r"),
                control.read_long().expect("r")
            );
        }
        assert!(input.eof());
        assert_eq!(input.position(), bytes.len());

        // A width that does not fit fails, and the position passes it.
        let short_buffer = [1u8, 2, 3];
        let mut input = ByteArrayDataInput::new(&short_buffer);
        assert_eq!(input.read_short().expect("read"), 0x0201);
        assert!(input.read_int().is_err());
        assert_eq!(input.position(), 6, "moved past the width");
        assert!(input.read_long().is_err());
        assert_eq!(input.position(), 14);
        input.set_position(2);
        assert_eq!(input.read_byte().expect("read"), 3);
    }

    /// `rewind` sets the position to zero, not to the window's offset — Lucene
    /// documents the trap in as many words, "not right if you had called reset
    /// w/ non-zero offset" (`ByteArrayDataInput.java:51-52`) — while
    /// `set_position` moves anywhere, unchecked, as Java's does.
    #[test]
    fn byte_array_data_input_rewind_ignores_the_window_offset() {
        let buffer = [0xAAu8, 0xBB, 0x01, 0x02];
        let mut input = ByteArrayDataInput::with_range(&buffer, 2, 2);
        assert_eq!(input.read_byte().expect("read"), 0x01);

        input.rewind();
        assert_eq!(input.position(), 0, "rewind goes to zero, not to offset 2");
        assert_eq!(input.read_byte().expect("read"), 0xAA);

        input.set_position(3);
        assert_eq!(input.position(), 3);
        assert_eq!(input.read_byte().expect("read"), 0x02);

        // Unchecked, like Java: a position past the buffer is taken now and
        // reported only when a read reaches it.
        input.set_position(99);
        assert_eq!(input.position(), 99);
        assert!(input.read_byte().is_err());
    }

    /// `FileSwitchDirectory.close()` (`FileSwitchDirectory.java:82-88`) is
    /// `IOUtils.close(primaryDir, secondaryDir)`: the secondary directory is
    /// closed even when closing the primary fails, the first failure is
    /// rethrown, and `doClose` stays set.
    #[test]
    fn file_switch_close_closes_the_secondary_past_a_primary_failure() {
        let fsd = FileSwitchDirectory::new(
            HashSet::from(["fdt".to_string()]),
            Box::new(FaultyDirectory::new("close")),
            Box::new(ByteBuffersDirectory::new()),
            true,
        )
        .unwrap();
        let error = fsd.close().unwrap_err();
        assert_eq!(error.to_string(), "I/O error: close refused");
        assert!(
            matches!(fsd.secondary_dir().ensure_open(), Err(ref __lerr) if matches!(&__lerr.kind, LuceneErrorKind::AlreadyClosed { .. })),
            "the secondary directory is closed"
        );
    }

    /// `new byte[length]` for the two lengths past the JVM's limit fails with
    /// this text whatever the heap (measured on OpenJDK 25).
    #[test]
    fn read_string_refuses_the_lengths_the_jvm_refuses() {
        for low in [0xFE, 0xFF] {
            let bytes = [low, 0xFF, 0xFF, 0xFF, 0x07];
            let error = ByteArrayDataInput::new(&bytes).read_string().unwrap_err();
            assert!(
                matches!(error.kind(), LuceneErrorKind::Unchecked { class, message, .. }
                    if *class == "java.lang.OutOfMemoryError"
                        && message.as_deref() == Some("Requested array size exceeds VM limit")),
                "{error:?}"
            );
        }
    }

    /// `NIOFSIndexInput` and `BufferedIndexInput.SlicedIndexInput` extend
    /// `BufferedIndexInput`, so each of their bulk reads is one of its own,
    /// and gives the values single reads give: from an aligned and an
    /// unaligned position, and across the end of the 1024-byte buffer.
    #[test]
    fn bulk_reads_reach_the_buffered_input() {
        let temp = tempfile::tempdir().unwrap();
        let dir = NIOFSDirectory::open(temp.path()).unwrap();
        let context = &*DEFAULT_IO_CONTEXT;
        let bytes: Vec<u8> = (0..8200u32).map(|i| (i * 31 + 7) as u8).collect();
        let mut out = dir.create_output("f", context).unwrap();
        out.write_bytes(&bytes, 0, bytes.len()).unwrap();
        out.close().unwrap();
        let open = || dir.open_input("f", context).unwrap();
        let inputs: [Box<dyn IndexInput>; 4] = [
            open(),
            open().clone_input().unwrap(),
            open().slice("s", 3, 8190).unwrap(),
            Box::new(BufferedIndexInput::wrap("w", open(), 3, 8190).unwrap()),
        ];
        let reads = || BUFFERED_ARRAY_READS.with(std::cell::Cell::get);
        for mut input in inputs {
            for start in [0, 1, 1000, 1021] {
                for length in [1, 7, 800] {
                    let name = format!("{} {start} {length}", input.resource_description());

                    let mut ints = vec![0; length + 2];
                    input.seek(start).unwrap();
                    let before = reads();
                    input.read_ints(Some(&mut ints), 1, length).unwrap();
                    assert_eq!(reads() - before, 1, "readInts {name}");
                    let end = input.file_pointer().unwrap();
                    input.seek(start).unwrap();
                    let single: Vec<i32> = (0..length).map(|_| input.read_int().unwrap()).collect();
                    assert_eq!(ints[1..=length], single, "readInts {name}");
                    assert_eq!((ints[0], ints[length + 1]), (0, 0), "readInts {name}");
                    assert_eq!(input.file_pointer().unwrap(), end, "readInts {name}");

                    let mut longs = vec![0; length + 2];
                    input.seek(start).unwrap();
                    let before = reads();
                    input.read_longs(Some(&mut longs), 1, length).unwrap();
                    assert_eq!(reads() - before, 1, "readLongs {name}");
                    let end = input.file_pointer().unwrap();
                    input.seek(start).unwrap();
                    let single: Vec<i64> =
                        (0..length).map(|_| input.read_long().unwrap()).collect();
                    assert_eq!(longs[1..=length], single, "readLongs {name}");
                    assert_eq!((longs[0], longs[length + 1]), (0, 0), "readLongs {name}");
                    assert_eq!(input.file_pointer().unwrap(), end, "readLongs {name}");

                    let mut floats = vec![0.0; length + 2];
                    input.seek(start).unwrap();
                    let before = reads();
                    input.read_floats(Some(&mut floats), 1, length).unwrap();
                    assert_eq!(reads() - before, 1, "readFloats {name}");
                    let end = input.file_pointer().unwrap();
                    input.seek(start).unwrap();
                    let single: Vec<u32> = (0..length)
                        .map(|_| input.read_int().unwrap() as u32)
                        .collect();
                    let bits: Vec<u32> = floats[1..=length].iter().map(|f| f.to_bits()).collect();
                    assert_eq!(bits, single, "readFloats {name}");
                    assert_eq!(
                        (floats[0], floats[length + 1]),
                        (0.0, 0.0),
                        "readFloats {name}"
                    );
                    assert_eq!(input.file_pointer().unwrap(), end, "readFloats {name}");
                }
            }
        }
    }

    /// The `OutOfMemoryError` of an allocation comes from HotSpot, which
    /// builds it with suppression disabled: `addSuppressed` records nothing,
    /// as `IOUtils.closeWhileHandlingException` would try on it.
    #[test]
    fn an_out_of_memory_error_of_read_string_suppresses_nothing() {
        let bytes = [0xFF, 0xFF, 0xFF, 0xFF, 0x07];
        let mut error = ByteArrayDataInput::new(&bytes).read_string().unwrap_err();
        error.add_suppressed(LuceneError::illegal_state("close failed"));
        assert!(error.get_suppressed().is_empty(), "{error:?}");
    }
}
