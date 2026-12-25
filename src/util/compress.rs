//! Compression utilities ported from `org.apache.lucene.util.compress`.
//!
//! This module provides LZ4 block compression/decompression and a specialized
//! packer for lowercase ASCII strings, matching the behavior of Apache Lucene
//! Core 10.6.1.

#![deny(unsafe_code)]

use crate::error::{LuceneError, LuceneErrorKind, Result};
use crate::store::{DataInput, DataOutput};

// -----------------------------------------------------------------------------
// LZ4
// -----------------------------------------------------------------------------

/// Maximum distance of a reference in the LZ4 window.
///
/// Equivalent to `org.apache.lucene.util.compress.LZ4.MAX_DISTANCE`.
pub const LZ4_MAX_DISTANCE: usize = 1 << 16;

const LZ4_MEMORY_USAGE: usize = 14;
/// Minimum length of a match.
///
/// Equivalent to `org.apache.lucene.util.compress.LZ4.MIN_MATCH`
/// (package-private in Java; public here for the port of `LZ4TestCase`).
pub const LZ4_MIN_MATCH: usize = 4;
/// The last 5 bytes must be encoded as literals.
///
/// Equivalent to `org.apache.lucene.util.compress.LZ4.LAST_LITERALS`
/// (package-private in Java; public here for the port of `LZ4TestCase`).
pub const LZ4_LAST_LITERALS: usize = 5;
const LZ4_HASH_LOG_HC: u32 = 15;
const LZ4_HASH_TABLE_SIZE_HC: usize = 1 << LZ4_HASH_LOG_HC;
const LZ4_MAX_ATTEMPTS: usize = 256;

const HASH_MULTIPLIER: u32 = 0x9E3779B1;

fn lz4_hash(i: u32, hash_bits: u32) -> usize {
    let i = i.wrapping_mul(HASH_MULTIPLIER);
    (i >> (32 - hash_bits)) as usize
}

fn lz4_hash_hc(i: u32) -> usize {
    lz4_hash(i, LZ4_HASH_LOG_HC)
}

/// Reads four bytes as a `u32` using the native byte order of the Lucene
/// reference platform (x86_64 little-endian).
///
/// The Java original uses `BitUtil.VH_NATIVE_INT`, which is little-endian on the
/// hardware that produces the reference index files. Using little-endian here
/// ensures byte-for-byte compatibility with those files.
///
/// Equivalent to `org.apache.lucene.util.compress.LZ4#readInt`.
#[inline]
fn read_native_int(buf: &[u8], i: usize) -> u32 {
    // PERF (rmp #679): one range check for the four bytes instead of four.
    let b = &buf[i..i + 4];
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

/// Returns the number of consecutive matching bytes starting at `o1` and `o2`,
/// bounded by `limit`.
///
/// Mirrors `org.apache.lucene.util.compress.LZ4.commonBytes`, which is built
/// on `Arrays.mismatch`.
#[inline]
fn common_bytes(b: &[u8], o1: usize, o2: usize, limit: usize) -> usize {
    debug_assert!(o1 < o2);
    // The second range [o2, limit) is always the shorter (or equal) one because
    // o1 < o2. We count matching bytes up to the point where that range ends,
    // mirroring Java's Arrays.mismatch(b, o1, limit, b, o2, limit).
    let len = limit - o2;
    let (x, y) = (&b[o1..o1 + len], &b[o2..o2 + len]);
    // PERF (rmp #679): eight bytes per step, as `Arrays.mismatch` compares
    // wide words; the first differing byte of a word is its lowest set byte
    // of the XOR (little-endian), so the index returned is the same.
    let (xw, _) = x.as_chunks::<8>();
    let (yw, _) = y.as_chunks::<8>();
    for (i, (a, c)) in xw.iter().zip(yw).enumerate() {
        let diff = u64::from_le_bytes(*a) ^ u64::from_le_bytes(*c);
        if diff != 0 {
            return i * 8 + (diff.trailing_zeros() / 8) as usize;
        }
    }
    let done = xw.len() * 8;
    for i in done..len {
        if x[i] != y[i] {
            return i;
        }
    }
    len
}

fn encode_len<O: DataOutput + ?Sized>(l: usize, out: &mut O) -> Result<()> {
    let mut l = l;
    while l >= 0xFF {
        out.write_byte(0xFF)?;
        l -= 0xFF;
    }
    out.write_byte(l as u8)
}

fn encode_literals<O: DataOutput + ?Sized>(
    bytes: &[u8],
    token: u8,
    anchor: usize,
    literal_len: usize,
    out: &mut O,
) -> Result<()> {
    out.write_byte(token)?;
    if literal_len >= 0x0F {
        encode_len(literal_len - 0x0F, out)?;
    }
    out.write_bytes(bytes, anchor, literal_len)
}

fn encode_last_literals<O: DataOutput + ?Sized>(
    bytes: &[u8],
    anchor: usize,
    literal_len: usize,
    out: &mut O,
) -> Result<()> {
    let token = (literal_len.min(0x0F) << 4) as u8;
    encode_literals(bytes, token, anchor, literal_len, out)
}

fn encode_sequence<O: DataOutput + ?Sized>(
    bytes: &[u8],
    anchor: usize,
    match_ref: usize,
    match_off: usize,
    match_len: usize,
    out: &mut O,
) -> Result<()> {
    let literal_len = match_off - anchor;
    debug_assert!(match_len >= LZ4_MIN_MATCH);
    let token =
        ((literal_len.min(0x0F) << 4) as u8) | ((match_len - LZ4_MIN_MATCH).min(0x0F) as u8);
    encode_literals(bytes, token, anchor, literal_len, out)?;

    let match_dec = match_off - match_ref;
    debug_assert!(match_dec > 0 && match_dec < (1 << 16));
    out.write_short(match_dec as i16)?;

    if match_len >= LZ4_MIN_MATCH + 0x0F {
        encode_len(match_len - 0x0F - LZ4_MIN_MATCH, out)?;
    }
    Ok(())
}

/// Hash table used by the LZ4 compressor to find repeated 4-byte sequences.
///
/// Equivalent to `org.apache.lucene.util.compress.LZ4.HashTable`.
pub trait Lz4HashTable: Send + Sync {
    /// Reset this hash table in order to compress the given content.
    fn reset(&mut self, bytes: &[u8], off: usize, len: usize) -> Result<()>;

    /// Initialize `dict_len` bytes to be used as a dictionary.
    fn init_dictionary(&mut self, bytes: &[u8], dict_len: usize);

    /// Advance the cursor to `off` and return an index that stores the same
    /// 4 bytes as `bytes[off..off+4]`. This may only be called on strictly
    /// increasing sequences of offsets. A return value of `None` indicates
    /// that no other index could be found.
    fn get(&mut self, bytes: &[u8], off: usize) -> Option<usize>;

    /// Return an index that is less than `off` and stores the same 4 bytes.
    /// Unlike [`Self::get`], this does not need to be called on increasing
    /// offsets. A return value of `None` indicates that no other index could
    /// be found.
    fn previous(&mut self, bytes: &[u8], off: usize) -> Option<usize>;
    /// Whether this table is fully reset: an assertion helper, which panics
    /// (Java's `assert`) on a slot still holding a previous content.
    ///
    /// Equivalent to `LZ4.HashTable.assertReset()` (`LZ4.java:216`),
    /// package-private in Java; public here for the port of `LZ4TestCase`.
    fn assert_reset(&self) -> bool;
}

enum OffsetTable {
    U16(Vec<u16>),
    U32(Vec<u32>),
}

impl OffsetTable {
    fn size(&self) -> usize {
        match self {
            OffsetTable::U16(v) => v.len(),
            OffsetTable::U32(v) => v.len(),
        }
    }

    fn bits_per_value(&self) -> usize {
        match self {
            OffsetTable::U16(_) => 16,
            OffsetTable::U32(_) => 32,
        }
    }

    fn get_and_set(&mut self, index: usize, value: usize) -> usize {
        match self {
            OffsetTable::U16(v) => {
                let prev = v[index] as usize;
                v[index] = value as u16;
                prev
            }
            OffsetTable::U32(v) => {
                let prev = v[index] as usize;
                v[index] = value as u32;
                prev
            }
        }
    }
}

/// Simple lossy hash table that only stores the last occurrence for each hash
/// on 2^14 bytes of memory.
///
/// Equivalent to `org.apache.lucene.util.compress.LZ4.FastCompressionHashTable`.
pub struct FastCompressionHashTable {
    base: usize,
    end: usize,
    // Lucene uses -1 as the sentinel before the first offset; isize preserves it.
    last_off: isize,
    hash_log: u32,
    table: OffsetTable,
}

impl Default for FastCompressionHashTable {
    fn default() -> Self {
        Self::new()
    }
}

impl FastCompressionHashTable {
    /// Creates a new empty fast compression hash table.
    pub fn new() -> Self {
        Self {
            base: 0,
            end: 0,
            last_off: 0,
            hash_log: 0,
            table: OffsetTable::U16(Vec::new()),
        }
    }
}

impl Lz4HashTable for FastCompressionHashTable {
    fn reset(&mut self, bytes: &[u8], off: usize, len: usize) -> Result<()> {
        // `Objects.checkFromIndexSize(off, len, bytes.length)`
        // (`LZ4.java:316`, `:412`).
        if off > bytes.len() || len > bytes.len() - off {
            return Err(crate::store::check_from_index_size_ioobe(
                off as i32,
                len as i32,
                bytes.len(),
            ));
        }
        let end = off + len;
        self.base = off;
        self.end = end;
        let bits_per_offset = if len.saturating_sub(LZ4_LAST_LITERALS) < (1 << 16) {
            16
        } else {
            32
        };
        let bits_per_offset_log = 32u32 - ((bits_per_offset - 1) as u32).leading_zeros();
        self.hash_log = LZ4_MEMORY_USAGE as u32 + 3 - bits_per_offset_log;
        let table_size = 1usize << self.hash_log;
        if self.table.size() < table_size || self.table.bits_per_value() < bits_per_offset {
            self.table = if bits_per_offset > 16 {
                debug_assert!(bits_per_offset == 32);
                OffsetTable::U32(vec![0; table_size])
            } else {
                debug_assert!(bits_per_offset == 16);
                OffsetTable::U16(vec![0; table_size])
            };
        }
        self.last_off = off as isize - 1;
        Ok(())
    }

    fn init_dictionary(&mut self, bytes: &[u8], dict_len: usize) {
        // PERF (rmp #679): the table's width is matched once, not per entry;
        // the same `hashTable.set(h, i)` for every `i` (`LZ4.java:330-337`).
        let (base, hash_log) = (self.base, self.hash_log);
        match &mut self.table {
            OffsetTable::U16(table) => {
                for i in 0..dict_len {
                    let h = lz4_hash(read_native_int(bytes, base + i), hash_log);
                    // `Table16.set` (`LZ4.java:243-246`).
                    debug_assert!(i < 1 << 16);
                    table[h] = i as u16;
                }
            }
            OffsetTable::U32(table) => {
                for i in 0..dict_len {
                    let h = lz4_hash(read_native_int(bytes, base + i), hash_log);
                    table[h] = i as u32;
                }
            }
        }
        self.last_off += dict_len as isize;
    }

    #[inline]
    fn get(&mut self, bytes: &[u8], off: usize) -> Option<usize> {
        debug_assert!(off as isize > self.last_off);
        debug_assert!(off < self.end);
        let v = read_native_int(bytes, off);
        let h = lz4_hash(v, self.hash_log);
        let ref_offset = self.base + self.table.get_and_set(h, off - self.base);
        self.last_off = off as isize;
        if ref_offset < off
            && off - ref_offset < LZ4_MAX_DISTANCE
            && read_native_int(bytes, ref_offset) == v
        {
            Some(ref_offset)
        } else {
            None
        }
    }

    fn previous(&mut self, _bytes: &[u8], _off: usize) -> Option<usize> {
        None
    }

    /// Equivalent to `FastCompressionHashTable.assertReset()`
    /// (`LZ4.java:380-382`).
    fn assert_reset(&self) -> bool {
        true
    }
}

/// Higher-precision hash table that stores up to 256 occurrences of 4-byte
/// sequences in the last 2^16 bytes.
///
/// Equivalent to `org.apache.lucene.util.compress.LZ4.HighCompressionHashTable`.
pub struct HighCompressionHashTable {
    base: usize,
    next: usize,
    end: usize,
    hash_table: Vec<i32>,
    chain_table: Vec<u16>,
    attempts: usize,
}

impl Default for HighCompressionHashTable {
    fn default() -> Self {
        Self::new()
    }
}

impl HighCompressionHashTable {
    /// Creates a new empty high-compression hash table.
    pub fn new() -> Self {
        Self {
            base: 0,
            next: 0,
            end: 0,
            hash_table: vec![-1; LZ4_HASH_TABLE_SIZE_HC],
            chain_table: vec![0xFFFF; LZ4_MAX_DISTANCE],
            attempts: 0,
        }
    }

    fn add_hash(&mut self, bytes: &[u8], off: usize) {
        let v = read_native_int(bytes, off);
        let h = lz4_hash_hc(v);
        // Java is `int delta = off - hashTable[h]; if (delta <= 0 || delta >=
        // MAX_DISTANCE) { delta = MAX_DISTANCE - 1; }` (`LZ4.java:475-484`),
        // and the subtraction is **signed** for two reasons. The unset slot
        // holds `-1`, and — the one that bites — `reset` deliberately keeps the
        // table when the previous span was shorter than the window
        // (`LZ4.java:411-431`), so a stale entry can hold an offset *larger*
        // than `off`. Computing this in `usize`, as this port used to, made
        // that case underflow: a debug build aborted and a release build
        // wrapped. The single guard below covers both, exactly as Java's does.
        let delta = off as i64 - i64::from(self.hash_table[h]);
        let delta = if delta <= 0 || delta >= LZ4_MAX_DISTANCE as i64 {
            LZ4_MAX_DISTANCE - 1
        } else {
            delta as usize
        };
        self.chain_table[off & (LZ4_MAX_DISTANCE - 1)] = delta as u16;
        self.hash_table[h] = off as i32;
    }
}

impl Lz4HashTable for HighCompressionHashTable {
    /// Equivalent to `HighCompressionHashTable.assertReset()`
    /// (`LZ4.java:500-505`): every chain slot is `(short) 0xFFFF`.
    fn assert_reset(&self) -> bool {
        for (i, &slot) in self.chain_table.iter().enumerate() {
            assert!(slot == 0xFFFF, "{i}");
        }
        true
    }

    fn reset(&mut self, bytes: &[u8], off: usize, len: usize) -> Result<()> {
        // `Objects.checkFromIndexSize(off, len, bytes.length)`
        // (`LZ4.java:316`, `:412`).
        if off > bytes.len() || len > bytes.len() - off {
            return Err(crate::store::check_from_index_size_ioobe(
                off as i32,
                len as i32,
                bytes.len(),
            ));
        }
        let end = off + len;
        if self.end.saturating_sub(self.base) < self.chain_table.len() {
            let start_offset = self.base & (LZ4_MAX_DISTANCE - 1);
            let end_offset = if self.end == 0 {
                0
            } else {
                ((self.end - 1) & (LZ4_MAX_DISTANCE - 1)) + 1
            };
            if start_offset < end_offset {
                self.chain_table[start_offset..end_offset].fill(0xFFFF);
            } else {
                self.chain_table[0..end_offset].fill(0xFFFF);
                self.chain_table[start_offset..].fill(0xFFFF);
            }
        } else {
            self.hash_table.fill(-1);
            self.chain_table.fill(0xFFFF);
        }
        self.base = off;
        self.next = off;
        self.end = end;
        Ok(())
    }

    fn init_dictionary(&mut self, bytes: &[u8], dict_len: usize) {
        debug_assert_eq!(self.next, self.base);
        for i in 0..dict_len {
            self.add_hash(bytes, self.base + i);
        }
        self.next += dict_len;
    }

    fn get(&mut self, bytes: &[u8], off: usize) -> Option<usize> {
        debug_assert!(off >= self.next);
        debug_assert!(off < self.end);
        while self.next < off {
            self.add_hash(bytes, self.next);
            self.next += 1;
        }
        let v = read_native_int(bytes, off);
        let h = lz4_hash_hc(v);
        self.attempts = 0;

        let ref_i32 = self.hash_table[h];
        if ref_i32 < 0 || (ref_i32 as usize) >= off {
            return None;
        }
        let mut ref_offset = ref_i32 as usize;
        let min = self.base.max(off.saturating_sub(LZ4_MAX_DISTANCE - 1));
        while ref_offset >= min && self.attempts < LZ4_MAX_ATTEMPTS {
            if read_native_int(bytes, ref_offset) == v {
                return Some(ref_offset);
            }
            let delta = self.chain_table[ref_offset & (LZ4_MAX_DISTANCE - 1)] as usize;
            if delta == 0 || delta >= LZ4_MAX_DISTANCE {
                return None;
            }
            let next_ref = (ref_offset as isize).checked_sub(delta as isize)?;
            if next_ref < min as isize {
                return None;
            }
            ref_offset = next_ref as usize;
            self.attempts += 1;
        }
        None
    }

    fn previous(&mut self, bytes: &[u8], off: usize) -> Option<usize> {
        let v = read_native_int(bytes, off);
        let delta = self.chain_table[off & (LZ4_MAX_DISTANCE - 1)] as usize;
        if delta == 0 || delta >= LZ4_MAX_DISTANCE {
            return None;
        }
        let next_ref = (off as isize).checked_sub(delta as isize)?;
        if next_ref < self.base as isize {
            return None;
        }
        let mut ref_offset = next_ref as usize;
        while self.attempts < LZ4_MAX_ATTEMPTS {
            if read_native_int(bytes, ref_offset) == v {
                return Some(ref_offset);
            }
            let delta = self.chain_table[ref_offset & (LZ4_MAX_DISTANCE - 1)] as usize;
            if delta == 0 || delta >= LZ4_MAX_DISTANCE {
                return None;
            }
            let next_ref = (ref_offset as isize).checked_sub(delta as isize)?;
            if next_ref < self.base as isize {
                return None;
            }
            ref_offset = next_ref as usize;
            self.attempts += 1;
        }
        None
    }
}

/// LZ4 compression and decompression routines.
///
/// Equivalent to `org.apache.lucene.util.compress.LZ4`.
pub struct Lz4;

impl Lz4 {
    /// Compress `bytes[off:off+len]` into `out` using at most 16kB of memory.
    ///
    /// `ht` should not be shared across threads but can be reused.
    ///
    /// Equivalent to `org.apache.lucene.util.compress.LZ4.compress`.
    pub fn compress<O: DataOutput + ?Sized, H: Lz4HashTable + ?Sized>(
        bytes: &[u8],
        off: usize,
        len: usize,
        out: &mut O,
        ht: &mut H,
    ) -> Result<()> {
        Self::compress_with_dictionary(bytes, off, 0, len, out, ht)
    }

    /// Compress `bytes[dict_off+dict_len:dict_off+dict_len+len]` into `out`,
    /// using `bytes[dict_off:dict_off+dict_len]` as a dictionary. `dict_len`
    /// must not exceed [`LZ4_MAX_DISTANCE`].
    ///
    /// Equivalent to `org.apache.lucene.util.compress.LZ4.compressWithDictionary`.
    ///
    /// Generic over the output and the hash table, as [`decompress`](Self::decompress)
    /// is over its input: a caller holding the concrete types (the stored
    /// fields compressor holds a `ByteBuffersDataOutput` and a
    /// `FastCompressionHashTable`) gets the per-position `get` and the
    /// per-token writes statically dispatched and inlined, as the JIT
    /// devirtualises Java's monomorphic call sites (rmp #679); a caller
    /// holding trait objects instantiates it with them.
    pub fn compress_with_dictionary<O: DataOutput + ?Sized, H: Lz4HashTable + ?Sized>(
        bytes: &[u8],
        dict_off: usize,
        dict_len: usize,
        len: usize,
        out: &mut O,
        ht: &mut H,
    ) -> Result<()> {
        // `Objects.checkFromIndexSize(dictOff, dictLen, bytes.length)` and
        // `Objects.checkFromIndexSize(dictOff + dictLen, len, bytes.length)`
        // (`LZ4.java:527-528`).
        if dict_off > bytes.len() || dict_len > bytes.len() - dict_off {
            return Err(crate::store::check_from_index_size_ioobe(
                dict_off as i32,
                dict_len as i32,
                bytes.len(),
            ));
        }
        let start = dict_off + dict_len;
        if len > bytes.len() - start {
            return Err(crate::store::check_from_index_size_ioobe(
                start as i32,
                len as i32,
                bytes.len(),
            ));
        }
        if dict_len > LZ4_MAX_DISTANCE {
            return Err(LuceneError::illegal_argument(format!(
                "dictLen must not be greater than 64kB, but got {dict_len}"
            )));
        }

        let end = dict_off + dict_len + len;
        let mut off = dict_off + dict_len;
        let mut anchor = off;

        if len > LZ4_LAST_LITERALS + LZ4_MIN_MATCH {
            let limit = end - LZ4_LAST_LITERALS;
            let match_limit = limit - LZ4_MIN_MATCH;
            ht.reset(bytes, dict_off, dict_len + len)?;
            ht.init_dictionary(bytes, dict_len);

            loop {
                // Find a match.
                let ref_offset = loop {
                    if off >= match_limit {
                        break None;
                    }
                    if let Some(r) = ht.get(bytes, off) {
                        debug_assert!(r >= dict_off && r < off);
                        debug_assert_eq!(read_native_int(bytes, r), read_native_int(bytes, off));
                        break Some(r);
                    }
                    off += 1;
                };
                let Some(mut ref_offset) = ref_offset else {
                    break;
                };

                // Compute match length.
                let mut match_len = LZ4_MIN_MATCH
                    + common_bytes(
                        bytes,
                        ref_offset + LZ4_MIN_MATCH,
                        off + LZ4_MIN_MATCH,
                        limit,
                    );

                // Try to find a better (longer) match.
                let min = off.saturating_sub(LZ4_MAX_DISTANCE - 1).max(dict_off);
                let mut r = ht.previous(bytes, ref_offset);
                while let Some(prev_ref) = r {
                    if prev_ref < min {
                        break;
                    }
                    debug_assert_eq!(
                        read_native_int(bytes, prev_ref),
                        read_native_int(bytes, off)
                    );
                    let prev_match_len = LZ4_MIN_MATCH
                        + common_bytes(bytes, prev_ref + LZ4_MIN_MATCH, off + LZ4_MIN_MATCH, limit);
                    if prev_match_len > match_len {
                        ref_offset = prev_ref;
                        match_len = prev_match_len;
                    }
                    r = ht.previous(bytes, prev_ref);
                }

                encode_sequence(bytes, anchor, ref_offset, off, match_len, out)?;
                off += match_len;
                anchor = off;

                if off > limit {
                    break;
                }
            }
        }

        let literal_len = end - anchor;
        debug_assert!(literal_len >= LZ4_LAST_LITERALS || literal_len == len);
        encode_last_literals(bytes, anchor, literal_len, out)
    }

    /// Decompress at least `decompressed_len` bytes into `dest[d_off:]`. The
    /// destination buffer must be large enough to hold all decompressed data.
    ///
    /// Returns the final destination offset.
    ///
    /// Equivalent to `org.apache.lucene.util.compress.LZ4.decompress`.
    ///
    /// Generic over the input so that a caller holding a concrete input type
    /// gets its `read_byte`/`read_short`/`read_bytes` calls statically
    /// dispatched and inlined, as the JIT devirtualises Java's monomorphic
    /// call site; a caller holding `dyn DataInput` instantiates it with the
    /// trait object and keeps dynamic dispatch.
    pub fn decompress<I: DataInput + ?Sized>(
        input: &mut I,
        decompressed_len: usize,
        dest: &mut [u8],
        d_off: usize,
    ) -> Result<usize> {
        Self::decompress_with(input, decompressed_len, dest, d_off, |_| None)
    }

    /// [`decompress`](Self::decompress), with `window` lending the input's
    /// unread bytes when it can, for the 16-byte literal copy below.
    ///
    /// PERF: Java copies a literal run with `readBytes` and a non-overlapping
    /// match with `System.arraycopy` of `fastLen` bytes (`LZ4.java:105-140`);
    /// both are short, variable-length copies, which in Rust are `memmove`
    /// calls. When 16 bytes fit before `dest_end`, a literal run of at most 16
    /// bytes and a match whose distance is at least 16 are copied here in
    /// fixed 16-byte steps instead, which compile to register moves. Every
    /// byte written lies below `dest_end` and is overwritten by the
    /// decompression that follows if it is past the run, so `dest[..dest_end]`
    /// ends byte-identical; a match of distance 16 or more copied in 16-byte
    /// steps reads only bytes already final, as the byte-by-byte copy does.
    /// Every other case, and every error, takes Java's path unchanged.
    #[inline]
    pub(crate) fn decompress_with<I: DataInput + ?Sized>(
        input: &mut I,
        decompressed_len: usize,
        dest: &mut [u8],
        d_off: usize,
        window: fn(&I) -> Option<&[u8]>,
    ) -> Result<usize> {
        let dest_end = d_off + decompressed_len;
        let mut d_off = d_off;
        // The fixed copies need `dest_end` inside `dest`; Java's checks apply
        // otherwise.
        let fixed_copies = dest_end <= dest.len();

        // PERF: when the input lends its unread bytes, whole sequences are
        // decoded straight from them with a local cursor (`decode_sequences`);
        // the input is then advanced once by the bytes consumed. The loop
        // below resumes at the first sequence the fast path declines, from
        // the same input position and `d_off`, so every error is Java's.
        if fixed_copies {
            if let Some(src) = window(input) {
                let (end, consumed, finished) = decode_sequences(src, dest, d_off, dest_end);
                input.skip_bytes(consumed as i64)?;
                if finished {
                    return Ok(end);
                }
                d_off = end;
            }
        }

        loop {
            // Literals.
            let token = input.read_byte()? as usize;
            let mut literal_len = token >> 4;
            if literal_len == 0x0F {
                loop {
                    let len = input.read_byte()?;
                    literal_len += len as usize;
                    if len != 0xFF {
                        break;
                    }
                }
            }
            if literal_len != 0 {
                let mut copied = false;
                if fixed_copies && literal_len <= 16 && d_off + 16 <= dest_end {
                    if let Some(chunk) = window(input).and_then(|w| w.get(..16)) {
                        let chunk: [u8; 16] = copy16(chunk);
                        dest[d_off..d_off + 16].copy_from_slice(&chunk);
                        input.skip_bytes(literal_len as i64)?;
                        copied = true;
                    }
                }
                if !copied {
                    // `compressed.readBytes(dest, dOff, literalLen)`: a run the
                    // buffer cannot hold fails with the input's own range check.
                    input.read_bytes(Some(dest), d_off, literal_len)?;
                }
                d_off += literal_len;
            }

            if d_off >= dest_end {
                break;
            }

            // Match.
            let match_dec = input.read_short()? as u16 as usize;
            if match_dec == 0 {
                return Err(LuceneError::from(LuceneErrorKind::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "offset 0 is invalid",
                ))));
            }
            if match_dec > d_off {
                // The match would reference bytes before `dest[0]`, which this
                // call never wrote (`LZ4.java`, `decompress`). `d_off` is the
                // position in `dest`, so a preset dictionary placed before the
                // output counts as available.
                return Err(LuceneError::from(LuceneErrorKind::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "match offset {match_dec} is invalid, only {d_off} bytes are available"
                    ),
                ))));
            }

            let mut match_len = token & 0x0F;
            if match_len == 0x0F {
                loop {
                    let len = input.read_byte()?;
                    match_len += len as usize;
                    if len != 0xFF {
                        break;
                    }
                }
            }
            match_len += LZ4_MIN_MATCH;

            let fixed_len = (match_len + 15) & !15;
            if fixed_copies && match_dec >= 16 && d_off + fixed_len <= dest_end {
                // Each 16-byte step reads `[src, src + 16)`, which ends at or
                // before `dst` because the distance is at least 16.
                let mut src = d_off - match_dec;
                let mut dst = d_off;
                let match_end = d_off + match_len;
                while dst < match_end {
                    let chunk: [u8; 16] = copy16(&dest[src..src + 16]);
                    dest[dst..dst + 16].copy_from_slice(&chunk);
                    src += 16;
                    dst += 16;
                }
                d_off = match_end;
                if d_off >= dest_end {
                    break;
                }
                continue;
            }

            let fast_len = (match_len + 7) & !7;
            if match_dec < match_len || d_off + fast_len > dest_end {
                // Overlap -> naive incremental copy: `dest[dOff] = dest[ref]`,
                // whose right-hand side is read before the store is checked
                // (JLS 15.26.1), each an `ArrayIndexOutOfBoundsException`.
                let mut ref_pos = d_off - match_dec;
                let match_end = d_off + match_len;
                while d_off < match_end {
                    if ref_pos >= dest.len() {
                        return Err(crate::store::array_index_out_of_bounds(
                            ref_pos as i64,
                            dest.len(),
                        ));
                    }
                    if d_off >= dest.len() {
                        return Err(crate::store::array_index_out_of_bounds(
                            d_off as i64,
                            dest.len(),
                        ));
                    }
                    dest[d_off] = dest[ref_pos];
                    ref_pos += 1;
                    d_off += 1;
                }
            } else {
                // No overlap -> `System.arraycopy(dest, dOff - matchDec, dest,
                // dOff, fastLen)`, with its checks and messages.
                let src_pos = d_off - match_dec;
                let aioobe = |message: String| {
                    Err(LuceneError::unchecked(
                        "java.lang.ArrayIndexOutOfBoundsException",
                        message,
                    ))
                };
                if src_pos + fast_len > dest.len() {
                    return aioobe(format!(
                        "arraycopy: last source index {} out of bounds for byte[{}]",
                        src_pos + fast_len,
                        dest.len()
                    ));
                }
                if d_off + fast_len > dest.len() {
                    return aioobe(format!(
                        "arraycopy: last destination index {} out of bounds for byte[{}]",
                        d_off + fast_len,
                        dest.len()
                    ));
                }
                dest.copy_within(src_pos..src_pos + fast_len, d_off);
                d_off += match_len;
            }

            if d_off >= dest_end {
                break;
            }
        }

        Ok(d_off)
    }
}

/// Decodes whole LZ4 sequences of `LZ4.decompress` (`LZ4.java:88-142`) from
/// `src`, the input's unread bytes, into `dest` from `d_off`; `dest_end` lies
/// inside `dest`.
///
/// Returns `(d_off, consumed, finished)`. `finished` is `true` when Java's
/// loop ends (`dOff >= destEnd` after a sequence). Otherwise the fast path
/// stopped at the start of a sequence it declines — one whose bytes run past
/// `src`, a zero or out-of-range match offset, a copy past `dest` — and
/// `(d_off, consumed)` is that sequence's start, from which Java's loop
/// resumes with its own reads, copies and errors. Re-decoding the declined
/// sequence rewrites the same bytes, so the restart is exact.
///
/// PERF: Java reads every token and length byte through `DataInput.readByte`
/// and copies an overlapping match byte by byte (`LZ4.java:130-134`). Here the
/// cursor stays in a register, and the copies are fixed-size register moves
/// whenever their bytes stay below `dest_end`:
/// * a literal run of at most 16 bytes: one 16-byte move;
/// * a match of at most 16 bytes that does not overlap its source (Java's
///   `System.arraycopy` branch): one 8- or 16-byte move;
/// * a match at distance 16 or more: 16-byte steps, and at distance 8 to 15:
///   8-byte steps; each step reads only bytes already final, as the byte
///   copy does;
/// * a match at distance 1 to 7 (overlapping): its output is periodic with
///   period `distance`, `dest[dOff + j] == dest[dOff - distance + j %
///   distance]`; the period is replicated into a 64-bit word and stored in
///   steps of the largest multiple of the period not above 8, so every store
///   holds the bytes the byte copy writes there.
///
/// Bytes stored past a run's end lie below `dest_end` and are overwritten by
/// the sequences that follow before any match reads them (a match only reads
/// below the current `dOff`), so `dest[..dOff]` ends byte-identical to
/// Java's, and nothing is written at or past `dest_end` except the exact runs
/// Java writes there.
#[inline]
fn decode_sequences(
    src: &[u8],
    dest: &mut [u8],
    mut d_off: usize,
    dest_end: usize,
) -> (usize, usize, bool) {
    debug_assert!(dest_end <= dest.len());
    let mut sp = 0usize;
    loop {
        let (seq_d_off, seq_sp) = (d_off, sp);
        macro_rules! decline {
            () => {
                return (seq_d_off, seq_sp, false)
            };
        }
        macro_rules! next_byte {
            () => {{
                let Some(&b) = src.get(sp) else { decline!() };
                sp += 1;
                b as usize
            }};
        }

        // Literals.
        let token = next_byte!();
        let mut literal_len = token >> 4;
        if literal_len == 0x0F {
            loop {
                let len = next_byte!();
                literal_len += len;
                if len != 0xFF {
                    break;
                }
            }
        }
        if literal_len != 0 {
            if literal_len <= 16 && d_off + 16 <= dest_end && sp + 16 <= src.len() {
                let chunk: [u8; 16] = copy16(&src[sp..]);
                dest[d_off..d_off + 16].copy_from_slice(&chunk);
            } else {
                let (Some(from), Some(to)) = (
                    src.get(sp..sp + literal_len),
                    dest.get_mut(d_off..d_off + literal_len),
                ) else {
                    decline!()
                };
                to.copy_from_slice(from);
            }
            sp += literal_len;
            d_off += literal_len;
        }
        if d_off >= dest_end {
            return (d_off, sp, true);
        }

        // Match.
        let Some(&offset) = src.get(sp..).and_then(|rest| rest.first_chunk::<2>()) else {
            decline!()
        };
        sp += 2;
        let match_dec = u16::from_le_bytes(offset) as usize;
        if match_dec == 0 || match_dec > d_off {
            decline!()
        }
        let mut match_len = token & 0x0F;
        if match_len == 0x0F {
            loop {
                let len = next_byte!();
                match_len += len;
                if len != 0xFF {
                    break;
                }
            }
        }
        match_len += LZ4_MIN_MATCH;
        let match_end = d_off + match_len;
        if match_end > dest.len() {
            decline!()
        }

        let from = d_off - match_dec;
        if match_len <= match_dec && match_len <= 16 && d_off + 16 <= dest_end {
            // No overlap: Java's `System.arraycopy` branch (`LZ4.java`,
            // `decompress`). PERF (rmp #689, F10-5): one load of the match
            // source no wider than needed, so it rarely spans the stores that
            // just wrote the bytes before `d_off` (a load over several
            // pending stores cannot be forwarded and stalls). The source
            // `[from, from + match_len)` lies below `d_off` and is final; the
            // bytes stored past `match_end` lie below `dest_end` and are
            // overwritten by the sequences that follow, as above.
            if match_len <= 8 {
                let chunk: [u8; 8] = copy8(&dest[from..]);
                dest[d_off..d_off + 8].copy_from_slice(&chunk);
            } else {
                let chunk: [u8; 16] = copy16(&dest[from..]);
                dest[d_off..d_off + 16].copy_from_slice(&chunk);
            }
        } else if (8..32).contains(&match_dec) && match_end + 32 <= dest_end {
            // PERF (rmp #689): one 32-byte load of the match source, stored
            // every `match_dec` bytes. A chained 8- or 16-byte copy at a
            // distance below 32 loads bytes its previous step has just
            // stored, at an offset the store cannot forward from, and stalls
            // on every step. Here the output's period (`match_dec` bytes,
            // final: `[from, d_off)`) leads every store, so each byte of
            // `[d_off, match_end)` is written from the period at its offset
            // modulo `match_dec`, as the byte copy writes it; the bytes after
            // a store's period are overwritten by the next store or, past
            // `match_end`, by the sequences that follow.
            let chunk: [u8; 32] = copy32(&dest[from..]);
            let mut d = d_off;
            while d < match_end {
                dest[d..d + 32].copy_from_slice(&chunk);
                d += match_dec;
            }
        } else if match_dec >= 16 && d_off + ((match_len + 15) & !15) <= dest_end {
            let (mut s, mut d) = (from, d_off);
            while d < match_end {
                let chunk: [u8; 16] = copy16(&dest[s..]);
                dest[d..d + 16].copy_from_slice(&chunk);
                s += 16;
                d += 16;
            }
        } else if match_dec >= 8 && d_off + ((match_len + 7) & !7) <= dest_end {
            let (mut s, mut d) = (from, d_off);
            while d < match_end {
                let chunk: [u8; 8] = copy8(&dest[s..]);
                dest[d..d + 8].copy_from_slice(&chunk);
                s += 8;
                d += 8;
            }
        } else if match_dec < 8 && match_end + 7 <= dest_end {
            // `from + 8 <= d_off + 8 <= dest_end`: the load is in bounds; its
            // bytes at and past `d_off` are masked off.
            let bits = match_dec * 8;
            let mut pattern = u64::from_le_bytes(copy8(&dest[from..])) & ((1u64 << bits) - 1);
            let mut width = bits;
            while width < 64 {
                pattern |= pattern << width;
                width *= 2;
            }
            let pattern = pattern.to_le_bytes();
            let step = 8 - 8 % match_dec;
            let mut d = d_off;
            while d < match_end {
                dest[d..d + 8].copy_from_slice(&pattern);
                d += step;
            }
        } else if match_dec >= match_len {
            dest.copy_within(from..from + match_len, d_off);
        } else {
            // Overlap near `dest_end`: Java's byte copy, bounds checked above.
            for d in d_off..match_end {
                dest[d] = dest[d - match_dec];
            }
        }
        d_off = match_end;
        if d_off >= dest_end {
            return (d_off, sp, true);
        }
    }
}

/// The first 8 bytes of `bytes`, which holds at least 8, by value.
#[inline(always)]
fn copy8(bytes: &[u8]) -> [u8; 8] {
    let mut chunk = [0u8; 8];
    chunk.copy_from_slice(&bytes[..8]);
    chunk
}

/// The first 16 bytes of `bytes`, which holds at least 16, by value: a fixed
/// size the copy compiles to one register move for.
#[inline(always)]
fn copy16(bytes: &[u8]) -> [u8; 16] {
    let mut chunk = [0u8; 16];
    chunk.copy_from_slice(&bytes[..16]);
    chunk
}

/// The first 32 bytes of `bytes`, which holds at least 32, by value.
#[inline(always)]
fn copy32(bytes: &[u8]) -> [u8; 32] {
    let mut chunk = [0u8; 32];
    chunk.copy_from_slice(&bytes[..32]);
    chunk
}

// -----------------------------------------------------------------------------
// LowercaseAsciiCompression
// -----------------------------------------------------------------------------

/// Compact encoding for strings that mostly contain lowercase ASCII characters,
/// digits, '.', '-' and '_'.
///
/// Equivalent to `org.apache.lucene.util.compress.LowercaseAsciiCompression`.
pub struct LowercaseAsciiCompression;

impl LowercaseAsciiCompression {
    fn is_compressible(b: u8) -> bool {
        let high3_bits = (b as usize + 1) & !0x1F;
        high3_bits == 0x20 || high3_bits == 0x60
    }

    /// Compress `input[0..len]` into `out`. Returns `false` if the content
    /// cannot be compressed. The number of bytes written is guaranteed to be
    /// less than `len` when compression succeeds.
    ///
    /// `tmp` must have length at least `len` and is used as scratch space.
    ///
    /// Equivalent to `org.apache.lucene.util.compress.LowercaseAsciiCompression.compress`.
    pub fn compress(
        input: &[u8],
        len: usize,
        tmp: &mut [u8],
        out: &mut dyn DataOutput,
    ) -> Result<bool> {
        if len < 8 {
            return Ok(false);
        }
        // `in[i]` and `tmp[i]` for `i < len`: the JVM's
        // `ArrayIndexOutOfBoundsException` where an array is shorter than
        // `len`.
        let aioobe =
            |array: &[u8]| crate::store::array_index_out_of_bounds(array.len() as i64, array.len());

        // Count exceptions and fail compression if there are too many of them.
        let max_exceptions = len >> 5;
        let mut previous_exception_index = 0usize;
        let mut num_exceptions = 0usize;
        for i in 0..len {
            let Some(&b) = input.get(i) else {
                return Err(aioobe(input));
            };
            if !Self::is_compressible(b) {
                while i - previous_exception_index > 0xFF {
                    num_exceptions += 1;
                    previous_exception_index += 0xFF;
                }
                num_exceptions += 1;
                if num_exceptions > max_exceptions {
                    return Ok(false);
                }
                previous_exception_index = i;
            }
        }
        debug_assert!(num_exceptions <= max_exceptions);

        // Move all bytes to the [0, 0x40) range (6 bits).
        let compressed_len = len - (len >> 2);
        debug_assert!(compressed_len < len);
        for i in 0..len {
            // `tmp[i] = (byte) ((b & 0x1F) | ((b & 0x40) >>> 1))` with
            // `b = (in[i] & 0xFF) + 1`: `in[i]` is read before the store.
            let Some(&b) = input.get(i) else {
                return Err(aioobe(input));
            };
            if i >= tmp.len() {
                return Err(aioobe(tmp));
            }
            let b = b as usize + 1;
            tmp[i] = ((b & 0x1F) | ((b & 0x40) >> 1)) as u8;
        }

        // Pack the bytes so that 4 ASCII chars occupy 3 bytes.
        let mut o = 0usize;
        #[allow(clippy::needless_range_loop)]
        for i in compressed_len..len {
            tmp[o] |= (tmp[i] & 0x30) << 2;
            o += 1;
        }
        #[allow(clippy::needless_range_loop)]
        for i in compressed_len..len {
            tmp[o] |= (tmp[i] & 0x0C) << 4;
            o += 1;
        }
        #[allow(clippy::needless_range_loop)]
        for i in compressed_len..len {
            tmp[o] |= (tmp[i] & 0x03) << 6;
            o += 1;
        }
        debug_assert!(o <= compressed_len);

        out.write_bytes(tmp, 0, compressed_len)?;

        // Record exceptions.
        out.write_v_int(num_exceptions as i32)?;
        if num_exceptions > 0 {
            previous_exception_index = 0;
            let mut num_exceptions2 = 0usize;
            for i in 0..len {
                let b = input[i];
                if !Self::is_compressible(b) {
                    while i - previous_exception_index > 0xFF {
                        out.write_byte(0xFF)?;
                        previous_exception_index += 0xFF;
                        out.write_byte(input[previous_exception_index])?;
                        num_exceptions2 += 1;
                    }
                    out.write_byte((i - previous_exception_index) as u8)?;
                    previous_exception_index = i;
                    out.write_byte(b)?;
                    num_exceptions2 += 1;
                }
            }
            if num_exceptions != num_exceptions2 {
                return Err(LuceneError::illegal_state(format!(
                    "{num_exceptions} <> {num_exceptions2} {}",
                    crate::util::BytesRef::new(input[..len].to_vec()).to_hex_string()
                )));
            }
        }

        Ok(true)
    }

    /// Decompress data that has been compressed with [`Self::compress`].
    /// `len` must be the original length, not the compressed length.
    ///
    /// Equivalent to `org.apache.lucene.util.compress.LowercaseAsciiCompression.decompress`.
    pub fn decompress(input: &mut dyn DataInput, out: &mut [u8], len: usize) -> Result<()> {
        let saved = len >> 2;
        let compressed_len = len - saved;

        // Copy the packed bytes.
        input.read_bytes(Some(out), 0, compressed_len)?;

        // Restore the leading 2 bits of each packed byte into whole bytes.
        #[allow(clippy::needless_range_loop)]
        for i in 0..saved {
            // The right-hand side reads only bytes below `compressedLen`, which
            // `readBytes` filled; the store past `out` is the JVM's
            // `ArrayIndexOutOfBoundsException`.
            if compressed_len + i >= out.len() {
                return Err(crate::store::array_index_out_of_bounds(
                    (compressed_len + i) as i64,
                    out.len(),
                ));
            }
            out[compressed_len + i] = ((out[i] & 0xC0) >> 2)
                | ((out[saved + i] & 0xC0) >> 4)
                | ((out[(saved << 1) + i] & 0xC0) >> 6);
        }

        // Move back to the original range.
        for byte in out.iter_mut().take(len) {
            let b = *byte as usize;
            *byte = (((b & 0x1F) | 0x20 | ((b & 0x20) << 1)) - 1) as u8;
        }

        // Restore exceptions.
        // `for (int i = 0; i < numExceptions; ++i)`: none for a negative count.
        let num_exceptions = input.read_v_int()?.max(0) as usize;
        let mut i = 0usize;
        for _ in 0..num_exceptions {
            i += input.read_byte()? as usize;
            // `out[i] = in.readByte()`: the byte is read before the store is
            // checked.
            let b = input.read_byte()?;
            if i >= out.len() {
                return Err(crate::store::array_index_out_of_bounds(i as i64, out.len()));
            }
            out[i] = b;
        }
        Ok(())
    }
}

// -----------------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{ByteArrayDataInput, VecDataOutput};

    /// A slice input that lends its unread bytes, as the mapped stored-fields
    /// input does, so that `decompress_with` takes the 16-byte literal copies.
    struct WindowInput<'a> {
        bytes: &'a [u8],
        pos: usize,
        /// The end of the bytes the input lends (the reads still see them
        /// all), so that the fast path meets the end of its window.
        window_end: usize,
    }

    impl DataInput for WindowInput<'_> {
        fn read_byte(&mut self) -> Result<u8> {
            let b = self.bytes[self.pos];
            self.pos += 1;
            Ok(b)
        }
        fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
            std::borrow::Cow::Borrowed("WindowInput")
        }
        fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
            if let Some(b) = b {
                b[offset..offset + len].copy_from_slice(&self.bytes[self.pos..self.pos + len]);
            }
            self.pos += len;
            Ok(())
        }
        fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
            self.pos += num_bytes as usize;
            Ok(())
        }
    }

    fn window_of<'a>(input: &'a WindowInput<'_>) -> Option<&'a [u8]> {
        input.bytes.get(input.pos..input.window_end.max(input.pos))
    }

    /// The LZ4 block format decoded byte by byte: the reference the fast
    /// copies must reproduce.
    fn reference_decode(src: &[u8], dest_len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(dest_len);
        let mut p = 0usize;
        loop {
            let token = src[p] as usize;
            p += 1;
            let mut lit = token >> 4;
            if lit == 15 {
                loop {
                    let l = src[p] as usize;
                    p += 1;
                    lit += l;
                    if l != 255 {
                        break;
                    }
                }
            }
            out.extend_from_slice(&src[p..p + lit]);
            p += lit;
            if out.len() >= dest_len {
                break;
            }
            let dec = u16::from_le_bytes([src[p], src[p + 1]]) as usize;
            p += 2;
            let mut ml = token & 15;
            if ml == 15 {
                loop {
                    let l = src[p] as usize;
                    p += 1;
                    ml += l;
                    if l != 255 {
                        break;
                    }
                }
            }
            ml += LZ4_MIN_MATCH;
            for _ in 0..ml {
                let b = out[out.len() - dec];
                out.push(b);
            }
            if out.len() >= dest_len {
                break;
            }
        }
        out
    }

    /// Deterministic test inputs: word text, byte runs (matches of distance
    /// 1..64, overlapping and not) and incompressible noise.
    fn lz4_inputs() -> Vec<Vec<u8>> {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let words = [
            "the", "market", "said", "pct", "billion", "oil", "prices", "rose", "shares",
            "company", "reuter", "dlrs", "year", "trade", "bank",
        ];
        let mut inputs = Vec::new();
        for size in [9usize, 17, 31, 100, 1000, 4096, 16384, 60000] {
            let mut text = Vec::new();
            while text.len() < size {
                text.extend_from_slice(words[(next() % words.len() as u64) as usize].as_bytes());
                text.push(b' ');
            }
            text.truncate(size);
            inputs.push(text);
            let mut runs = Vec::new();
            while runs.len() < size {
                let period = 1 + (next() % 64) as usize;
                let unit: Vec<u8> = (0..period).map(|_| next() as u8).collect();
                for _ in 0..(1 + next() % 8) {
                    runs.extend_from_slice(&unit);
                }
            }
            runs.truncate(size);
            inputs.push(runs);
            inputs.push((0..size).map(|_| next() as u8).collect());
        }
        inputs
    }

    /// The 16-byte copies of `decompress_with` (with and without a lending
    /// input) give the byte-by-byte result, at any destination offset, and
    /// write nothing at or past `dest_end`.
    #[test]
    fn lz4_fixed_copies_match_byte_by_byte_decoding() {
        for (n, input) in lz4_inputs().iter().enumerate() {
            for high in [false, true] {
                let mut out = VecDataOutput::new();
                if high {
                    Lz4::compress(
                        input,
                        0,
                        input.len(),
                        &mut out,
                        &mut HighCompressionHashTable::new(),
                    )
                    .unwrap();
                } else {
                    Lz4::compress(
                        input,
                        0,
                        input.len(),
                        &mut out,
                        &mut FastCompressionHashTable::new(),
                    )
                    .unwrap();
                }
                let compressed = out.into_inner();
                let reference = reference_decode(&compressed, input.len());
                assert_eq!(
                    &reference[..input.len()],
                    &input[..],
                    "reference, input {n}"
                );
                for d_off in [0usize, 3, 40] {
                    for lend in [false, true] {
                        let mut dest = vec![0xA5u8; d_off + input.len() + 64];
                        let end = if lend {
                            let mut inp = WindowInput {
                                bytes: &compressed,
                                pos: 0,
                                window_end: compressed.len(),
                            };
                            Lz4::decompress_with(&mut inp, input.len(), &mut dest, d_off, window_of)
                                .unwrap()
                        } else {
                            let mut inp = ByteArrayDataInput::new(&compressed);
                            Lz4::decompress(&mut inp, input.len(), &mut dest, d_off).unwrap()
                        };
                        assert_eq!(end, d_off + reference.len(), "input {n} high {high}");
                        assert_eq!(
                            &dest[d_off..end],
                            &reference[..],
                            "input {n} high {high} lend {lend}"
                        );
                        assert!(
                            dest[..d_off].iter().all(|&b| b == 0xA5),
                            "before d_off, input {n}"
                        );
                        assert!(
                            dest[end..].iter().all(|&b| b == 0xA5),
                            "past dest_end, input {n}"
                        );
                    }
                }
            }
        }
    }

    /// A match offset that points before the bytes the caller made available
    /// is refused with Java's message by both paths: with nothing before
    /// `d_off`, and one byte past a dictionary placed there. The streams are
    /// those of `TestDecompressLZ4.testDecompressOffsetBeyondOutput` and
    /// `testDecompressOffsetBeyondOutputWithDictionary`.
    #[test]
    fn lz4_refuses_an_offset_before_the_available_bytes() {
        for (offset, d_off, message) in [
            (
                8u8,
                0usize,
                "match offset 8 is invalid, only 0 bytes are available",
            ),
            (
                5,
                4,
                "match offset 5 is invalid, only 4 bytes are available",
            ),
        ] {
            let bytes = [0, offset, 0, 7 << 4, 0, 0, 0, 0, 0, 0, 0];
            for lend in [true, false] {
                let mut dest = vec![0u8; d_off + 18];
                let mut input = WindowInput {
                    bytes: &bytes,
                    pos: 0,
                    window_end: if lend { bytes.len() } else { 0 },
                };
                let error =
                    Lz4::decompress_with(&mut input, 18, &mut dest, d_off, window_of).unwrap_err();
                assert!(error.to_string().contains(message), "lend {lend}: {error}");
            }
        }
    }

    /// `decompress_with` over a lending input, whose window may end before
    /// the compressed bytes do, leaves the same destination bytes (all of
    /// them), returns the same offset and consumes the same input bytes as
    /// Java's byte-by-byte path over a non-lending input, for whole and
    /// partial decompressed lengths and a tight or roomy destination.
    #[test]
    fn lz4_sequence_fast_path_matches_the_java_path() {
        for (n, input) in lz4_inputs().iter().enumerate() {
            let mut out = VecDataOutput::new();
            Lz4::compress(
                input,
                0,
                input.len(),
                &mut out,
                &mut HighCompressionHashTable::new(),
            )
            .unwrap();
            let compressed = out.into_inner();
            let len = input.len();
            for want in [1, len / 3, len.saturating_sub(1), len] {
                for d_off in [0usize, 5] {
                    for slack in [0usize, 64] {
                        let size = d_off + len + slack;
                        let mut expected = vec![0x5Au8; size];
                        let mut java = ByteArrayDataInput::new(&compressed);
                        let java_end = Lz4::decompress(&mut java, want, &mut expected, d_off);
                        let java_pos = java.position();
                        for cut in [compressed.len(), compressed.len() / 2, 3, 0] {
                            let mut dest = vec![0x5Au8; size];
                            let mut inp = WindowInput {
                                bytes: &compressed,
                                pos: 0,
                                window_end: cut,
                            };
                            let end =
                                Lz4::decompress_with(&mut inp, want, &mut dest, d_off, window_of);
                            let what = format!(
                                "input {n} want {want} d_off {d_off} slack {slack} cut {cut}"
                            );
                            assert_eq!(end.is_ok(), java_end.is_ok(), "{what}");
                            if let (Ok(end), Ok(java_end)) = (&end, &java_end) {
                                assert_eq!(end, java_end, "{what}");
                                assert_eq!(inp.pos, java_pos, "{what}");
                                assert_eq!(dest, expected, "{what}");
                            }
                        }
                    }
                }
            }
        }
    }

    fn lz4_round_trip(input: &[u8], ht: &mut dyn Lz4HashTable) {
        let mut out = VecDataOutput::new();
        Lz4::compress(input, 0, input.len(), &mut out, ht).unwrap();
        let compressed = out.into_inner();

        let mut decompressed = vec![0u8; input.len()];
        let mut input_stream = ByteArrayDataInput::new(&compressed);
        Lz4::decompress(&mut input_stream, input.len(), &mut decompressed, 0).unwrap();
        assert_eq!(
            decompressed,
            input,
            "LZ4 round-trip failed for {} bytes",
            input.len()
        );
    }

    fn lower_round_trip(input: &[u8]) {
        let mut tmp = vec![0u8; input.len()];
        let mut out = VecDataOutput::new();
        let ok =
            LowercaseAsciiCompression::compress(input, input.len(), &mut tmp, &mut out).unwrap();
        if !ok {
            return;
        }
        let compressed = out.into_inner();
        assert!(
            compressed.len() < input.len(),
            "compression must shrink the input"
        );

        let mut decompressed = vec![0u8; input.len()];
        let mut input_stream = ByteArrayDataInput::new(&compressed);
        LowercaseAsciiCompression::decompress(&mut input_stream, &mut decompressed, input.len())
            .unwrap();
        assert_eq!(decompressed, input);
    }

    // -------------------------------------------------------------------------
    // LZ4 unit tests
    // -------------------------------------------------------------------------

    #[test]
    fn lz4_fast_empty() {
        let input = b"";
        let mut ht = FastCompressionHashTable::new();
        lz4_round_trip(input, &mut ht);
    }

    #[test]
    fn lz4_fast_tiny() {
        let mut ht = FastCompressionHashTable::new();
        lz4_round_trip(b"a", &mut ht);
        lz4_round_trip(b"abc", &mut ht);
        lz4_round_trip(b"abcdefghij", &mut ht);
    }

    #[test]
    fn lz4_fast_repeated_run() {
        let mut ht = FastCompressionHashTable::new();
        lz4_round_trip(&[b'a'; 10], &mut ht);
        lz4_round_trip(&[b'a'; 100], &mut ht);
        lz4_round_trip(&vec![b'a'; 1000], &mut ht);
    }

    #[test]
    fn lz4_fast_repeated_pattern() {
        let mut ht = FastCompressionHashTable::new();
        lz4_round_trip(b"abcabcabcabc", &mut ht);
        let s = "the quick brown fox ".repeat(50);
        lz4_round_trip(s.as_bytes(), &mut ht);
    }

    #[test]
    fn lz4_fast_random_ascii() {
        let mut ht = FastCompressionHashTable::new();
        let s = "Lorem ipsum dolor sit amet, consectetur adipiscing elit. Sed do eiusmod tempor incididunt ut labore et dolore magna aliqua.";
        lz4_round_trip(s.as_bytes(), &mut ht);
    }

    #[test]
    fn lz4_high_various_inputs() {
        let mut ht = HighCompressionHashTable::new();
        lz4_round_trip(b"", &mut ht);
        lz4_round_trip(b"hello world", &mut ht);
        lz4_round_trip(&vec![b'x'; 500], &mut ht);
        let s = "abcabcabcabcabcabcabcabc".repeat(20);
        lz4_round_trip(s.as_bytes(), &mut ht);
    }

    #[test]
    fn lz4_fast_known_vector_aaaaaaaaaa() {
        // Java's FastCompressionHashTable emits the input unchanged for this
        // length: matchLimit = (10 - LAST_LITERALS) - MIN_MATCH = 1, so the
        // search loop terminates before it can evaluate offset 1.
        let input = vec![b'a'; 10];
        let expected = &[
            0xA0u8, 0x61, 0x61, 0x61, 0x61, 0x61, 0x61, 0x61, 0x61, 0x61, 0x61,
        ];
        let mut out = VecDataOutput::new();
        let mut ht = FastCompressionHashTable::new();
        Lz4::compress(&input, 0, input.len(), &mut out, &mut ht).unwrap();
        let compressed = out.into_inner();
        assert_eq!(&compressed, expected);

        let mut decompressed = vec![0u8; input.len()];
        let mut input_stream = ByteArrayDataInput::new(&compressed);
        Lz4::decompress(&mut input_stream, input.len(), &mut decompressed, 0).unwrap();
        assert_eq!(decompressed, input);
    }

    #[test]
    fn lz4_fast_known_vector_abcabcabcabc() {
        // Java's FastCompressionHashTable again emits the input unchanged:
        // matchLimit = (12 - LAST_LITERALS) - MIN_MATCH = 3, so the search loop
        // terminates at offset 3 before it can find the repeated "abca" block.
        let input = b"abcabcabcabc";
        let expected = &[
            0xC0u8, 0x61, 0x62, 0x63, 0x61, 0x62, 0x63, 0x61, 0x62, 0x63, 0x61, 0x62, 0x63,
        ];
        let mut out = VecDataOutput::new();
        let mut ht = FastCompressionHashTable::new();
        Lz4::compress(input, 0, input.len(), &mut out, &mut ht).unwrap();
        let compressed = out.into_inner();
        assert_eq!(&compressed, expected);

        let mut decompressed = vec![0u8; input.len()];
        let mut input_stream = ByteArrayDataInput::new(&compressed);
        Lz4::decompress(&mut input_stream, input.len(), &mut decompressed, 0).unwrap();
        assert_eq!(&decompressed, input);
    }

    #[test]
    fn lz4_decompress_rejects_zero_offset() {
        // Token 0x00 (0 literals, 0 match length with no extra), short 0x0000.
        let data = &[0x00u8, 0x00, 0x00];
        let mut dest = vec![0u8; 4];
        let mut input = ByteArrayDataInput::new(data);
        let result = Lz4::decompress(&mut input, 4, &mut dest, 0);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("offset 0"));
    }

    #[test]
    fn lz4_decompress_overlap_run() {
        // Hand-crafted stream that exercises the overlap copy path in the
        // decompressor: token 0x10 (1 literal, match len 4), literal 'a',
        // matchDec 1, then last 4 literals. This is *not* the output that the
        // fast compressor produces for 10 'a's (which is all literals).
        let data = &[0x11u8, 0x61, 0x01, 0x00, 0x40, 0x61, 0x61, 0x61, 0x61];
        let mut dest = vec![0u8; 10];
        let mut input = ByteArrayDataInput::new(data);
        Lz4::decompress(&mut input, 10, &mut dest, 0).unwrap();
        assert_eq!(dest, vec![b'a'; 10]);
    }

    #[test]
    fn lz4_compress_bounds_checks() {
        let input = b"hello";
        let mut out = VecDataOutput::new();
        let mut ht = FastCompressionHashTable::new();
        assert!(Lz4::compress(input, 0, 10, &mut out, &mut ht).is_err());
        assert!(Lz4::compress(input, 10, 1, &mut out, &mut ht).is_err());
    }

    // -------------------------------------------------------------------------
    // LowercaseAsciiCompression unit tests
    // -------------------------------------------------------------------------

    #[test]
    fn lower_empty_and_short() {
        let mut tmp = vec![0u8; 8];
        let mut out = VecDataOutput::new();
        assert!(!LowercaseAsciiCompression::compress(b"", 0, &mut tmp, &mut out).unwrap());
        assert!(!LowercaseAsciiCompression::compress(b"hello", 5, &mut tmp, &mut out).unwrap());
    }

    #[test]
    fn lower_round_trip_compressible() {
        lower_round_trip(b"hello.world-1_2");
        lower_round_trip(b"the_quick_brown_fox_jumps_over_the_lazy_dog");
        lower_round_trip(b"abcdefghijklmnopqrstuvwxyz");
        lower_round_trip(b"1234567890.-_");
        lower_round_trip("abc".repeat(20).as_bytes());
        lower_round_trip(b"a b c d e f g"); // spaces are compressible
    }

    #[test]
    fn lower_rejects_too_many_exceptions() {
        let input = b"hello World"; // uppercase 'W' is the only exception, len=11 -> max=0
        let mut tmp = vec![0u8; input.len()];
        let mut out = VecDataOutput::new();
        assert!(
            !LowercaseAsciiCompression::compress(input, input.len(), &mut tmp, &mut out).unwrap()
        );
    }

    #[test]
    fn lower_known_vector_helloworld() {
        // Hand-traced from the Java path for "hello.world-1_2" (15 bytes,
        // all compressible, no exceptions).
        let input = b"hello.world-1_2";
        let expected = &[
            0x69u8, 0xA6, 0x6D, 0x2D, 0x30, 0x0F, 0xB8, 0x30, 0xF3, 0x2D, 0x25, 0x0E, 0x00,
        ];
        let mut tmp = vec![0u8; input.len()];
        let mut out = VecDataOutput::new();
        assert!(
            LowercaseAsciiCompression::compress(input, input.len(), &mut tmp, &mut out).unwrap()
        );
        let compressed = out.into_inner();
        assert_eq!(&compressed, expected);

        let mut decompressed = vec![0u8; input.len()];
        let mut input_stream = ByteArrayDataInput::new(&compressed);
        LowercaseAsciiCompression::decompress(&mut input_stream, &mut decompressed, input.len())
            .unwrap();
        assert_eq!(&decompressed, input);
    }

    #[test]
    fn lower_with_exception_round_trip() {
        // 32 characters, one exception -> max_exceptions = 1.
        let input = [b'a'; 31];
        let mut input = input.to_vec();
        input.push(b'W');
        lower_round_trip(&input);
    }

    #[test]
    fn lower_decompress_bounds_checks() {
        let data = &[0x00u8, 0x00, 0x00]; // 3 bytes of packed data + 0 exceptions
        let mut out = vec![0u8; 4];
        let mut input = ByteArrayDataInput::new(data);
        // len=4 needs compressed_len=3 and saved=1, but input is only 3 bytes.
        assert!(LowercaseAsciiCompression::decompress(&mut input, &mut out, 4).is_err());
    }
    /// A decoder must never panic on bytes it did not write.
    ///
    /// Java's `LZ4.decompress` raises `ArrayIndexOutOfBoundsException` for a
    /// truncated or hostile stream; this port returns
    /// `LuceneErrorKind::CorruptIndex`. Before the bounds checks these inputs
    /// aborted the process in a debug build ("attempt to subtract with
    /// overflow") and produced a wild slice index in a release build.
    #[test]
    fn a_corrupt_lz4_stream_is_reported_and_never_panics() {
        // token 0x00: no literals, then a match at distance 1 with nothing
        // decoded yet, so the match reaches behind the start of the block.
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("match before the block start", vec![0x00, 0x01, 0x00]),
            ("huge match distance", vec![0x00, 0xFF, 0xFF]),
            (
                "literal run longer than the buffer",
                vec![
                    0xF0, 0xFF, 0x01, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16,
                ],
            ),
            (
                "match longer than the buffer",
                vec![0x1F, b'a', 0x01, 0x00, 0xFF, 0xFF, 0xFF],
            ),
        ];
        for (name, bytes) in cases {
            let mut input = ByteArrayDataInput::new(&bytes);
            let mut dest = vec![0u8; 8];
            let outcome = Lz4::decompress(&mut input, 8, &mut dest, 0);
            assert!(
                outcome.is_err(),
                "{name}: a corrupt stream must be reported, got {outcome:?}"
            );
        }
    }

    /// The bounds checks must not reject anything a real encoder produces.
    #[test]
    fn the_corruption_checks_do_not_reject_valid_streams() {
        for length in [0usize, 1, 7, 64, 1000, 40_000] {
            let data: Vec<u8> = (0..length).map(|i| ((i * 13) % 61) as u8).collect();
            let mut out = VecDataOutput::new();
            let mut table = FastCompressionHashTable::new();
            Lz4::compress(&data, 0, data.len(), &mut out, &mut table).unwrap();
            let input_src = out.into_inner();
            let mut input = ByteArrayDataInput::new(&input_src);
            let mut dest = vec![0u8; data.len() + 7];
            let produced = Lz4::decompress(&mut input, data.len(), &mut dest, 0).unwrap();
            assert_eq!(produced, data.len());
            assert_eq!(&dest[..data.len()], &data[..]);
        }
    }
    /// Regression test: a reused high-compression table can hold a stale offset
    /// larger than the current one.
    ///
    /// `HighCompressionHashTable::reset` keeps the hash table whenever the
    /// previous span was shorter than the 64 KiB window (`LZ4.java:411-431`),
    /// so `hashTable[h]` can point *ahead* of the offset being added when the
    /// next span starts over at a lower offset. Java computes
    /// `off - hashTable[h]` in a signed `int` and guards `delta <= 0`; doing it
    /// in `usize` underflowed — a debug build aborted with "attempt to subtract
    /// with overflow", a release build wrapped.
    ///
    /// The construction is deliberate: the first span is long enough for the
    /// match loop to hash a high offset, carries a marker well inside the
    /// region it hashes, and is still short enough for `reset` to keep the
    /// table; the second span opens with the same marker at offset 0. That is
    /// the only shape in which the stale entry lies ahead of the new offset.
    #[test]
    fn a_reused_high_compression_table_survives_a_stale_forward_offset() {
        const MARKER: &[u8; 4] = b"ZZZZ";

        let mut first: Vec<u8> = (0..1000u32).map(|i| ((i * 37 + 11) % 251) as u8).collect();
        first[500..504].copy_from_slice(MARKER);
        let mut second: Vec<u8> = MARKER.to_vec();
        second.extend((0..200u32).map(|i| ((i * 53 + 7) % 251) as u8));

        let mut table = HighCompressionHashTable::new();
        let mut out = VecDataOutput::new();
        Lz4::compress(&first, 0, first.len(), &mut out, &mut table).unwrap();
        // The marker's hash slot now holds offset 500; this span hashes it
        // again at offset 0.
        Lz4::compress(&second, 0, second.len(), &mut out, &mut table).unwrap();

        // And everything written must still decode to what went in.
        let input_src = out.into_inner();
        let mut input = ByteArrayDataInput::new(&input_src);
        for expected in [&first[..], &second[..]] {
            let mut dest = vec![0u8; expected.len() + 7];
            let produced = Lz4::decompress(&mut input, expected.len(), &mut dest, 0).unwrap();
            assert_eq!(produced, expected.len());
            assert_eq!(&dest[..expected.len()], expected);
        }
    }

    /// The high-compression table must agree with Java's formula for an unset
    /// slot too, which Java leaves to the same guard rather than special-casing.
    #[test]
    fn the_high_compression_table_round_trips_from_a_fresh_state() {
        for length in [4usize, 64, 4096, 70_000] {
            let data: Vec<u8> = (0..length).map(|i| ((i / 7) % 251) as u8).collect();
            let mut table = HighCompressionHashTable::new();
            let mut out = VecDataOutput::new();
            Lz4::compress(&data, 0, data.len(), &mut out, &mut table).unwrap();
            let input_src = out.into_inner();
            let mut input = ByteArrayDataInput::new(&input_src);
            let mut dest = vec![0u8; data.len() + 7];
            Lz4::decompress(&mut input, data.len(), &mut dest, 0).unwrap();
            assert_eq!(&dest[..data.len()], &data[..], "length {length}");
        }
    }

    /// An input that implements only the required `DataInput` methods, so
    /// `read_short` takes the trait's byte-by-byte default.
    struct ReadsOnly<'a> {
        bytes: &'a [u8],
        pos: usize,
    }

    impl DataInput for ReadsOnly<'_> {
        fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
            std::borrow::Cow::Borrowed("ReadsOnly")
        }

        fn read_byte(&mut self) -> Result<u8> {
            let b = *self.bytes.get(self.pos).ok_or_else(|| {
                crate::store::array_index_out_of_bounds(self.pos as i64, self.bytes.len())
            })?;
            self.pos += 1;
            Ok(b)
        }

        fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
            let b = crate::store::require_array(b)?;
            for i in 0..len {
                let v = self.read_byte()?;
                if offset + i >= b.len() {
                    return Err(crate::store::array_index_out_of_bounds(
                        (offset + i) as i64,
                        b.len(),
                    ));
                }
                b[offset + i] = v;
            }
            Ok(())
        }

        fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
            self.pos += num_bytes as usize;
            Ok(())
        }
    }

    fn outcome(result: Result<usize>, dest: Vec<u8>, consumed: usize) -> (String, Vec<u8>, usize) {
        let result = match result {
            Ok(d) => format!("ok {d}"),
            Err(e) => format!("err {:?}", e.to_string().split(':').next()),
        };
        (result, dest, consumed)
    }

    /// The monomorphised instantiation (concrete `ByteArrayDataInput`) and the
    /// trait-object one decode, write, consume and fail identically, on valid,
    /// corrupted and truncated blocks; so does an input with the default
    /// byte-by-byte `read_short`, up to the bytes consumed.
    #[test]
    fn concrete_and_dyn_inputs_decode_identically() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut compared = 0;
        let mut errors = 0;
        for length in [0usize, 1, 5, 13, 16, 17, 100, 255, 300, 4096, 70_000] {
            let data: Vec<u8> = (0..length)
                .map(|i| match (i / 97) % 4 {
                    0 => (i % 3) as u8,
                    1 => (next() % 256) as u8,
                    2 => b"abcdefgh"[i % 8],
                    _ => 0,
                })
                .collect();
            let mut out = VecDataOutput::new();
            let mut ht = FastCompressionHashTable::new();
            Lz4::compress(&data, 0, data.len(), &mut out, &mut ht).unwrap();
            let compressed = out.into_inner();
            let mut variants = vec![compressed.clone()];
            for _ in 0..40 {
                let mut corrupt = compressed.clone();
                if !corrupt.is_empty() {
                    let at = (next() as usize) % corrupt.len();
                    corrupt[at] = (next() % 256) as u8;
                }
                variants.push(corrupt);
            }
            for cut in [1usize, 2, 3, 9] {
                if compressed.len() > cut {
                    variants.push(compressed[..compressed.len() - cut].to_vec());
                }
            }
            for variant in &variants {
                for (dest_len, d_off) in
                    [(data.len() + 7, 0), (data.len() + 20, 5), (data.len(), 0)]
                {
                    let mut concrete = ByteArrayDataInput::new(variant);
                    let mut dest = vec![0xA5u8; dest_len];
                    let r = Lz4::decompress(&mut concrete, data.len(), &mut dest, d_off);
                    let a = outcome(r, dest, concrete.position());

                    let mut boxed = ByteArrayDataInput::new(variant);
                    let dyn_input: &mut dyn DataInput = &mut boxed;
                    let mut dest = vec![0xA5u8; dest_len];
                    let r = Lz4::decompress(dyn_input, data.len(), &mut dest, d_off);
                    let b = outcome(r, dest, boxed.position());
                    assert_eq!(a, b, "block of {length} bytes");

                    let mut plain = ReadsOnly {
                        bytes: variant,
                        pos: 0,
                    };
                    let mut dest = vec![0xA5u8; dest_len];
                    let r = Lz4::decompress(&mut plain, data.len(), &mut dest, d_off);
                    let c = outcome(r, dest, plain.pos);
                    assert_eq!(a.0.starts_with("ok"), c.0.starts_with("ok"));
                    if a.0.starts_with("ok") {
                        assert_eq!(a, c, "block of {length} bytes");
                    }
                    if a.0.starts_with("err") {
                        errors += 1;
                    }
                    compared += 1;
                }
            }
            let mut input = ByteArrayDataInput::new(&compressed);
            let mut dest = vec![0u8; data.len() + 7];
            assert_eq!(
                Lz4::decompress(&mut input, data.len(), &mut dest, 0).unwrap(),
                data.len()
            );
            assert_eq!(&dest[..data.len()], &data[..]);
        }
        // Non-vacuity: the corrupted blocks reach the error paths.
        assert!(compared > 1000 && errors > 100, "{compared} {errors}");
    }
}
