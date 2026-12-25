//! Additional small utilities used by codecs, ported from `org.apache.lucene.util`.
//!
//! Contains `LongValues`, `LongBitSet`, `PriorityQueue`, `MergedIterator`, and
//! `Version`.

#![deny(unsafe_code)]

use std::{
    cmp::Ordering,
    collections::BinaryHeap,
    fmt::{self, Debug, Display, Formatter},
    iter::Iterator,
    vec::Vec,
};

use crate::{
    error::LuceneError,
    util::{Accountable, ArrayUtil, StrictStringTokenizer},
    LuceneErrorKind,
};

// ---------------------------------------------------------------------------
// LongValues
// ---------------------------------------------------------------------------

/// Abstraction over an array of longs.
///
/// Implementations return the value at the given index. The `IDENTITY` and
/// `ZEROES` instances are provided for convenience as
/// [`IdentityLongValues`] and [`ZeroesLongValues`].
///
/// Equivalent to `org.apache.lucene.util.LongValues`.
///
/// Not to be confused with `org.apache.lucene.search.LongValues`, an unrelated
/// abstract class of the same simple name: that one is the per-document view of
/// a `LongValuesSource`, addressed with `advanceExact(int)` and read with
/// `longValue()` rather than indexed, and is ported separately as
/// [`crate::search::LongValues`]. Lucene really does declare both.
pub trait LongValues {
    /// Returns the value at `index`.
    ///
    /// Equivalent to `org.apache.lucene.util.LongValues#get`.
    fn get(&self, index: i64) -> i64;

    /// Writes the values of `[start, start + values.len())` to `values`.
    ///
    /// **This has no counterpart in Lucene.** It is the loop of
    /// `PanamaDocValuesRangeSupport.rangeIntoBitSet` that loads its scratch
    /// buffer with one [`get`](Self::get) per lane, which HotSpot inlines. As a
    /// method of the trait the loop is compiled once per implementation, with
    /// a direct call of its `get`, and only the batch is dispatched. None
    /// should override it with other values.
    #[doc(hidden)]
    fn fill(&self, start: i64, values: &mut [i64]) {
        for (index, value) in (start..).zip(values) {
            *value = self.get(index);
        }
    }

    /// Answers `instanceof` and the identity of the shared `LongValues.ZEROES`
    /// and `LongValues.IDENTITY` instances: the default `None`, overridden by
    /// [`ZeroesLongValues`] and [`IdentityLongValues`], which stand for those
    /// two singletons (`LongValues.java:27-44`).
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }
}

/// A `LongValues` implementation that returns `index`.
#[derive(Debug, Copy, Clone, Default)]
pub struct IdentityLongValues;

impl LongValues for IdentityLongValues {
    fn get(&self, index: i64) -> i64 {
        index
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
}

/// A `LongValues` implementation that always returns zero.
#[derive(Debug, Copy, Clone, Default)]
pub struct ZeroesLongValues;

impl LongValues for ZeroesLongValues {
    fn get(&self, _index: i64) -> i64 {
        0
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
}

// ---------------------------------------------------------------------------
// LongBitSet
// ---------------------------------------------------------------------------

/// Port of `org.apache.lucene.util.LongBitSet`.
///
/// BitSet of fixed length backed by a `Vec<i64>`, indexed with a `long`,
/// equivalent to Lucene's `LongBitSet`.
///
/// Use this only when you need to store more than 2.1B bits; otherwise prefer
/// [`FixedBitSet`](crate::util::FixedBitSet).
#[derive(Clone, Debug)]
pub struct LongBitSet {
    bits: Vec<i64>,
    num_bits: i64,
    num_words: i32,
}

impl LongBitSet {
    /// Maximum number of bits supported by this bit set.
    pub const MAX_NUM_BITS: i64 = 64 * (ArrayUtil::MAX_ARRAY_LENGTH as i64);

    /// Returns the number of 64-bit words needed to hold `num_bits`.
    ///
    /// # Errors
    ///
    /// Returns `LuceneErrorKind::IllegalArgument` if `num_bits` is negative or
    /// exceeds [`Self::MAX_NUM_BITS`].
    pub fn bits2words(num_bits: i64) -> Result<i32, LuceneError> {
        if !(0..=Self::MAX_NUM_BITS).contains(&num_bits) {
            return Err(LuceneError::illegal_argument(format!(
                "numBits must be 0 .. {}; got: {}",
                Self::MAX_NUM_BITS,
                num_bits
            )));
        }
        Ok(((num_bits - 1) >> 6) as i32 + 1)
    }

    /// Creates a new bit set large enough to hold `num_bits`.
    ///
    /// # Errors
    ///
    /// Returns `LuceneErrorKind::IllegalArgument` if `num_bits` is out of range.
    pub fn new(num_bits: i64) -> Result<Self, LuceneError> {
        let num_words = Self::bits2words(num_bits)?;
        Ok(Self {
            bits: vec![0i64; num_words as usize],
            num_bits,
            num_words,
        })
    }

    /// Returns a bit set that can hold at least `num_bits`, reusing `bits` when
    /// it is already large enough.
    ///
    /// Equivalent to `org.apache.lucene.util.LongBitSet#ensureCapacity`, which
    /// hands back the argument untouched when `numBits < bits.numBits`, and
    /// otherwise wraps the (possibly grown) backing array in a new instance
    /// whose length is the *whole* array (`arr.length << 6`), not `numBits`.
    ///
    /// Growing depends on the ghost bits being clear, exactly as Java's comment
    /// records: were a bit past `numBits` set, widening the length would make it
    /// visible in the returned set.
    ///
    /// Java's signature is `static LongBitSet ensureCapacity(LongBitSet, long)`
    /// and either returns its argument or a new instance sharing its array.
    /// This port takes the set by value, which is how Rust expresses the same
    /// "consume and hand back" ownership without copying the buffer.
    ///
    /// # Errors
    ///
    /// Returns `LuceneErrorKind::IllegalArgument` when `num_bits` is out of the
    /// range [`bits2words`](Self::bits2words) accepts.
    pub fn ensure_capacity(bits: LongBitSet, num_bits: i64) -> Result<LongBitSet, LuceneError> {
        if num_bits < bits.num_bits {
            return Ok(bits);
        }
        // Depends on the ghost bits being clear!
        // (Otherwise, they may become visible in the new instance)
        let num_words = Self::bits2words(num_bits)?;
        let mut arr = bits.bits;
        if num_words as usize >= arr.len() {
            arr = ArrayUtil::grow_long(arr, num_words as usize + 1);
        }
        let new_num_bits = (arr.len() as i64) << 6;
        Self::from_bits(arr, new_num_bits)
    }

    /// Creates a bit set from an existing backing buffer.
    ///
    /// Any "ghost" bits past `num_bits` must be clear.
    ///
    /// # Errors
    ///
    /// Returns `LuceneErrorKind::IllegalArgument` if the buffer is too small.
    pub fn from_bits(stored_bits: Vec<i64>, num_bits: i64) -> Result<Self, LuceneError> {
        let num_words = Self::bits2words(num_bits)?;
        if (num_words as usize) > stored_bits.len() {
            return Err(LuceneError::illegal_argument(format!(
                "The given long array is too small  to hold {} bits",
                num_bits
            )));
        }
        let set = Self {
            bits: stored_bits,
            num_bits,
            num_words,
        };
        debug_assert!(set.verify_ghost_bits_clear());
        Ok(set)
    }

    fn verify_ghost_bits_clear(&self) -> bool {
        for &word in &self.bits[(self.num_words as usize)..] {
            if word != 0 {
                return false;
            }
        }
        if (self.num_bits & 0x3f) == 0 {
            return true;
        }
        // Java's `-1L << numBits` uses only the low six bits of the count.
        let mask = (-1i64 as u64).wrapping_shl(self.num_bits as u32);
        let last = self.bits[(self.num_words - 1) as usize] as u64;
        (last & mask) == 0
    }

    /// Returns the number of bits stored in this bitset.
    pub fn length(&self) -> i64 {
        self.num_bits
    }

    /// Returns a reference to the backing `i64` buffer.
    pub fn get_bits(&self) -> &[i64] {
        &self.bits
    }

    /// Returns the number of set bits.
    pub fn cardinality(&self) -> i64 {
        let mut total = 0i64;
        for &word in &self.bits[..(self.num_words as usize)] {
            total += (word as u64).count_ones() as i64;
        }
        total
    }

    /// Returns the value of the bit at `index`.
    ///
    /// # Panics
    ///
    /// Panics if `index` is out of bounds.
    pub fn get(&self, index: i64) -> bool {
        debug_assert!(
            index >= 0 && index < self.num_bits,
            "index={index}, numBits={}",
            self.num_bits
        );
        let word_num = (index >> 6) as usize;
        let bitmask = 1i64.wrapping_shl(index as u32);
        ((self.bits[word_num] as u64) & (bitmask as u64)) != 0
    }

    /// Sets the bit at `index`.
    ///
    /// # Panics
    ///
    /// Panics if `index` is out of bounds.
    pub fn set(&mut self, index: i64) {
        debug_assert!(
            index >= 0 && index < self.num_bits,
            "index={index} numBits={}",
            self.num_bits
        );
        let word_num = (index >> 6) as usize;
        let bitmask = 1i64.wrapping_shl(index as u32);
        self.bits[word_num] |= bitmask;
    }

    /// Sets the bit at `index` and returns its previous value.
    ///
    /// # Panics
    ///
    /// Panics if `index` is out of bounds.
    pub fn get_and_set(&mut self, index: i64) -> bool {
        debug_assert!(
            index >= 0 && index < self.num_bits,
            "index={index}, numBits={}",
            self.num_bits
        );
        let word_num = (index >> 6) as usize;
        let bitmask = 1i64.wrapping_shl(index as u32);
        let val = (self.bits[word_num] as u64 & bitmask as u64) != 0;
        self.bits[word_num] |= bitmask;
        val
    }

    /// Clears the bit at `index`.
    ///
    /// # Panics
    ///
    /// Panics if `index` is out of bounds.
    pub fn clear(&mut self, index: i64) {
        debug_assert!(
            index >= 0 && index < self.num_bits,
            "index={index}, numBits={}",
            self.num_bits
        );
        let word_num = (index >> 6) as usize;
        let bitmask = 1i64.wrapping_shl(index as u32);
        self.bits[word_num] &= !bitmask;
    }

    /// Clears the bit at `index` and returns its previous value.
    ///
    /// # Panics
    ///
    /// Panics if `index` is out of bounds.
    pub fn get_and_clear(&mut self, index: i64) -> bool {
        debug_assert!(
            index >= 0 && index < self.num_bits,
            "index={index}, numBits={}",
            self.num_bits
        );
        let word_num = (index >> 6) as usize;
        let bitmask = 1i64.wrapping_shl(index as u32);
        let val = (self.bits[word_num] as u64 & bitmask as u64) != 0;
        self.bits[word_num] &= !bitmask;
        val
    }

    /// Returns the index of the first set bit at or after `index`, or `-1`.
    ///
    /// # Panics
    ///
    /// Panics if `index` is out of bounds.
    pub fn next_set_bit(&self, index: i64) -> i64 {
        debug_assert!(
            index >= 0 && index < self.num_bits,
            "index={index}, numBits={}",
            self.num_bits
        );
        let mut i = (index >> 6) as usize;
        let word = (self.bits[i] as u64) >> (index & 0x3f);
        if word != 0 {
            return index + word.trailing_zeros() as i64;
        }
        i += 1;
        while (i as i32) < self.num_words {
            let word = self.bits[i] as u64;
            if word != 0 {
                return ((i as i64) << 6) + word.trailing_zeros() as i64;
            }
            i += 1;
        }
        -1
    }

    /// Returns the index of the last set bit at or before `index`, or `-1`.
    ///
    /// # Panics
    ///
    /// Panics if `index` is out of bounds.
    pub fn prev_set_bit(&self, index: i64) -> i64 {
        debug_assert!(
            index >= 0 && index < self.num_bits,
            "index={index} numBits={}",
            self.num_bits
        );
        let i = (index >> 6) as usize;
        let sub_index = (index & 0x3f) as i32;
        let word = (self.bits[i] as u64) << (63 - sub_index);
        if word != 0 {
            return ((i as i64) << 6) + sub_index as i64 - word.leading_zeros() as i64;
        }
        let mut j = i as i32 - 1;
        while j >= 0 {
            let word = self.bits[j as usize] as u64;
            if word != 0 {
                return ((j as i64) << 6) + 63 - word.leading_zeros() as i64;
            }
            j -= 1;
        }
        -1
    }

    /// `self = self OR other`
    ///
    /// # Panics
    ///
    /// Panics if `other` has more words than `self`.
    pub fn or(&mut self, other: &LongBitSet) {
        debug_assert!(
            other.num_words <= self.num_words,
            "numWords={}, other.numWords={}",
            self.num_words,
            other.num_words
        );
        let pos = self.num_words.min(other.num_words) as usize;
        for i in 0..pos {
            self.bits[i] |= other.bits[i];
        }
    }

    /// `self = self XOR other`
    ///
    /// # Panics
    ///
    /// Panics if `other` has more words than `self`.
    pub fn xor(&mut self, other: &LongBitSet) {
        debug_assert!(
            other.num_words <= self.num_words,
            "numWords={}, other.numWords={}",
            self.num_words,
            other.num_words
        );
        let pos = self.num_words.min(other.num_words) as usize;
        for i in 0..pos {
            self.bits[i] ^= other.bits[i];
        }
    }

    /// Returns true if this set and `other` share any set bit.
    pub fn intersects(&self, other: &LongBitSet) -> bool {
        let pos = self.num_words.min(other.num_words) as usize;
        for i in 0..pos {
            if (self.bits[i] as u64 & other.bits[i] as u64) != 0 {
                return true;
            }
        }
        false
    }

    /// `self = self AND other`
    pub fn and(&mut self, other: &LongBitSet) {
        let pos = self.num_words.min(other.num_words) as usize;
        for i in 0..pos {
            self.bits[i] &= other.bits[i];
        }
        if self.num_words > other.num_words {
            for i in pos..(self.num_words as usize) {
                self.bits[i] = 0;
            }
        }
    }

    /// `self = self AND NOT other`
    pub fn and_not(&mut self, other: &LongBitSet) {
        let pos = self.num_words.min(other.num_words) as usize;
        for i in 0..pos {
            self.bits[i] &= !other.bits[i];
        }
    }

    /// Scans the backing store to check if all bits are clear.
    pub fn scan_is_empty(&self) -> bool {
        for &word in &self.bits[..(self.num_words as usize)] {
            if word != 0 {
                return false;
            }
        }
        true
    }

    /// Flips bits in the range `[start_index, end_index)`.
    ///
    /// The range is only asserted, as in `LongBitSet.flip(long, long)`
    /// (`LongBitSet.java:310-312`).
    pub fn flip_range(&mut self, start_index: i64, end_index: i64) {
        debug_assert!(start_index >= 0 && start_index < self.num_bits);
        debug_assert!(end_index >= 0 && end_index <= self.num_bits);
        if end_index <= start_index {
            return;
        }
        let start_word = (start_index >> 6) as usize;
        let end_word = ((end_index - 1) >> 6) as usize;
        let start_mask = (-1i64).wrapping_shl(start_index as u32) as u64;
        let end_mask = u64::MAX.wrapping_shr(((-end_index) as u64) as u32);
        if start_word == end_word {
            self.bits[start_word] ^= (start_mask & end_mask) as i64;
            return;
        }
        self.bits[start_word] ^= start_mask as i64;
        for word in &mut self.bits[(start_word + 1)..end_word] {
            *word = !*word;
        }
        self.bits[end_word] ^= end_mask as i64;
    }

    /// Flips the bit at `index`.
    ///
    /// # Panics
    ///
    /// Panics if `index` is out of bounds.
    pub fn flip(&mut self, index: i64) {
        debug_assert!(
            index >= 0 && index < self.num_bits,
            "index={index} numBits={}",
            self.num_bits
        );
        let word_num = (index >> 6) as usize;
        let bitmask = 1i64.wrapping_shl(index as u32);
        self.bits[word_num] ^= bitmask;
    }

    /// Sets bits in the range `[start_index, end_index)`.
    ///
    /// # Panics
    ///
    /// Panics if the range is out of bounds or reversed.
    pub fn set_range(&mut self, start_index: i64, end_index: i64) {
        debug_assert!(
            start_index >= 0 && start_index < self.num_bits,
            "startIndex={start_index}, numBits={}",
            self.num_bits
        );
        debug_assert!(
            end_index >= 0 && end_index <= self.num_bits,
            "endIndex={end_index}, numBits={}",
            self.num_bits
        );
        if end_index <= start_index {
            return;
        }
        let start_word = (start_index >> 6) as usize;
        let end_word = ((end_index - 1) >> 6) as usize;
        let start_mask = (-1i64).wrapping_shl(start_index as u32) as u64;
        let end_mask = u64::MAX.wrapping_shr(((-end_index) as u64) as u32);
        if start_word == end_word {
            self.bits[start_word] |= (start_mask & end_mask) as i64;
            return;
        }
        self.bits[start_word] |= start_mask as i64;
        for word in &mut self.bits[(start_word + 1)..end_word] {
            *word = !0i64;
        }
        self.bits[end_word] |= end_mask as i64;
    }

    /// Clears bits in the range `[start_index, end_index)`.
    ///
    /// # Panics
    ///
    /// Panics if the range is out of bounds or reversed.
    pub fn clear_range(&mut self, start_index: i64, end_index: i64) {
        debug_assert!(
            start_index >= 0 && start_index < self.num_bits,
            "startIndex={start_index}, numBits={}",
            self.num_bits
        );
        debug_assert!(
            end_index >= 0 && end_index <= self.num_bits,
            "endIndex={end_index}, numBits={}",
            self.num_bits
        );
        if end_index <= start_index {
            return;
        }
        let start_word = (start_index >> 6) as usize;
        let end_word = ((end_index - 1) >> 6) as usize;
        let mut start_mask = (-1i64).wrapping_shl(start_index as u32) as u64;
        let mut end_mask = u64::MAX.wrapping_shr(((-end_index) as u64) as u32);
        start_mask = !start_mask;
        end_mask = !end_mask;
        if start_word == end_word {
            self.bits[start_word] &= (start_mask | end_mask) as i64;
            return;
        }
        self.bits[start_word] &= start_mask as i64;
        for word in &mut self.bits[(start_word + 1)..end_word] {
            *word = 0;
        }
        self.bits[end_word] &= end_mask as i64;
    }
}

impl PartialEq for LongBitSet {
    fn eq(&self, other: &Self) -> bool {
        self.num_bits == other.num_bits && self.bits == other.bits
    }
}

impl Eq for LongBitSet {}

impl LongBitSet {
    /// Java's `LongBitSet.hashCode()`, reproduced exactly.
    ///
    /// The loop walks the words from the last to the first, folding each into a
    /// 64-bit accumulator rotated left by one bit, then folds the two halves
    /// together and adds `0x98761234` so that an empty set does not hash to
    /// zero. It depends on the ghost bits above `num_bits` being clear, which is
    /// the invariant the setters maintain.
    pub fn hash_code(&self) -> i32 {
        let mut h: i64 = 0;
        for i in (0..self.num_words as usize).rev() {
            h ^= self.bits[i];
            h = (h << 1) | ((h as u64) >> 63) as i64; // rotate left
        }
        // `0x98761234` is an `int` literal in Java, so it is the negative value
        // that bit pattern denotes, and the addition wraps.
        (((h >> 32) ^ h) as i32).wrapping_add(0x9876_1234_u32 as i32)
    }
}

impl std::hash::Hash for LongBitSet {
    /// Feeds the exact `i32` that [`LongBitSet::hash_code`] computes, so this is
    /// consistent with [`PartialEq`]: two sets that compare equal have equal
    /// `num_bits` and equal words, hence the same `hash_code`.
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_i32(self.hash_code());
    }
}

impl Accountable for LongBitSet {
    fn ram_bytes_used(&self) -> i64 {
        // Base object estimate (8-byte header + 3 refs) plus the long array.
        8 + 3 * 4 + 16 + 8 * self.bits.len() as i64
    }
}

// ---------------------------------------------------------------------------
// PriorityQueue
// ---------------------------------------------------------------------------

/// Priority ordering callback for [`PriorityQueue`].
///
/// Equivalent to overriding `lessThan` in Lucene's abstract `PriorityQueue`.
pub trait PriorityQueueComparator<T> {
    /// Returns true iff `a` is less than `b`.
    fn less_than(&self, a: &T, b: &T) -> bool;
}

/// Port of `org.apache.lucene.util.PriorityQueue`.
///
/// A priority queue that maintains a partial ordering so that the least element
/// is always available in constant time, equivalent to Lucene's `PriorityQueue`.
///
/// The heap is 1-based; index 0 is unused. Insertion and removal take
/// `O(log size)` time; removal of an arbitrary element takes linear time.
pub struct PriorityQueue<T, C: PriorityQueueComparator<T>> {
    heap: Vec<Option<T>>,
    size: usize,
    max_size: usize,
    comparator: C,
}

impl<T, C: PriorityQueueComparator<T>> PriorityQueue<T, C> {
    /// Creates an empty priority queue of the configured size.
    pub fn new(max_size: usize, comparator: C) -> Result<Self, LuceneError> {
        if max_size >= ArrayUtil::MAX_ARRAY_LENGTH {
            return Err(LuceneError::illegal_argument(format!(
                "maxSize must be >= 0 and < {}; got: {}",
                ArrayUtil::MAX_ARRAY_LENGTH,
                max_size
            )));
        }
        // heap[0] is unused; allocate max_size + 1 slots. When max_size is 0
        // we still allocate a small array so top() can always return heap[1].
        let heap_size = if max_size == 0 { 2 } else { max_size + 1 };
        Ok(Self {
            heap: (0..heap_size).map(|_| None).collect(),
            size: 0,
            max_size,
            comparator,
        })
    }

    /// Adds all elements to the queue in bulk, building the heap in a single
    /// pass.
    ///
    /// Equivalent to `PriorityQueue.addAll(Collection)`
    /// (`PriorityQueue.java:125-139`): an element past the heap array throws
    /// `ArrayIndexOutOfBoundsException`, and the `finally` block still
    /// re-heapifies the elements added before it.
    pub fn add_all<I: IntoIterator<Item = T>>(&mut self, elements: I) {
        let mut overflow = None;
        for element in elements {
            let index = self.size + 1;
            if index >= self.heap.len() {
                overflow = Some(index);
                break;
            }
            self.heap[index] = Some(element);
            self.size += 1;
        }
        if self.size > 0 {
            for i in (1..=(self.size / 2)).rev() {
                self.down_heap(i);
            }
        }
        if let Some(index) = overflow {
            crate::store::java_nio_file::throw_unchecked(
                "java.lang.ArrayIndexOutOfBoundsException",
                Some(&format!(
                    "Index {index} out of bounds for length {}",
                    self.heap.len()
                )),
            );
        }
    }

    /// Adds an element in `O(log size)` time and returns the new top.
    ///
    /// # Panics
    ///
    /// Panics if the queue is already full.
    pub fn add(&mut self, element: T) -> Option<&T> {
        let index = self.size + 1;
        self.heap[index] = Some(element);
        self.size = index;
        self.up_heap(index);
        self.heap[1].as_ref()
    }

    /// Adds an element, returning the element that was dropped if the queue is
    /// full and the new element is not smaller than the current top.
    pub fn insert_with_overflow(&mut self, element: T) -> Option<T> {
        if self.size < self.max_size {
            self.add(element);
            None
        } else if self.size > 0
            && self
                .comparator
                .less_than(self.heap[1].as_ref().unwrap(), &element)
        {
            let ret = self.heap[1].take().unwrap();
            self.heap[1] = Some(element);
            self.update_top();
            Some(ret)
        } else {
            Some(element)
        }
    }

    /// Returns the least element without removing it.
    pub fn top(&self) -> Option<&T> {
        self.heap[1].as_ref()
    }

    /// Returns the least element without removing it, for mutation in place.
    ///
    /// Java's `top()` hands back the element itself, which the caller is free
    /// to mutate before calling `updateTop()`; Rust splits that into a shared
    /// and a mutable borrow, so the mutating half lives here.
    pub fn top_mut(&mut self) -> Option<&mut T> {
        self.heap[1].as_mut()
    }

    /// Removes and returns the least element in `O(log size)` time.
    pub fn pop(&mut self) -> Option<T> {
        if self.size == 0 {
            return None;
        }
        let result = self.heap[1].take();
        if self.size > 1 {
            self.heap[1] = self.heap[self.size].take();
            self.size -= 1;
            self.down_heap(1);
        } else {
            self.size = 0;
        }
        result
    }

    /// Re-establishes the heap after the top element has been mutated in place.
    pub fn update_top(&mut self) -> Option<&T> {
        self.down_heap(1);
        self.heap[1].as_ref()
    }

    /// Replaces the top with `new_top` and re-establishes the heap.
    pub fn update_top_with(&mut self, new_top: T) -> Option<&T> {
        self.heap[1] = Some(new_top);
        self.update_top()
    }

    /// Returns the number of elements currently stored.
    pub fn size(&self) -> usize {
        self.size
    }

    /// Removes all elements from the queue.
    pub fn clear(&mut self) {
        for i in 0..=self.size {
            self.heap[i] = None;
        }
        self.size = 0;
    }

    /// Removes an existing element by identity, returning true if found.
    pub fn remove(&mut self, element: &T) -> bool
    where
        T: PartialEq,
    {
        for i in 1..=self.size {
            if self.heap[i].as_ref() == Some(element) {
                self.heap[i] = self.heap[self.size].take();
                self.heap[self.size] = None;
                self.size -= 1;
                if i <= self.size && !self.up_heap(i) {
                    self.down_heap(i);
                }
                return true;
            }
        }
        false
    }

    fn up_heap(&mut self, orig_pos: usize) -> bool {
        let mut i = orig_pos;
        let node = self.heap[i].take().unwrap();
        let mut j = i >> 1;
        while j > 0
            && self
                .comparator
                .less_than(&node, self.heap[j].as_ref().unwrap())
        {
            self.heap[i] = self.heap[j].take();
            i = j;
            j >>= 1;
        }
        self.heap[i] = Some(node);
        i != orig_pos
    }

    fn down_heap(&mut self, mut i: usize) {
        let node = self.heap[i].take().unwrap();
        let mut j = i << 1;
        let mut k = j + 1;
        if k <= self.size
            && self.comparator.less_than(
                self.heap[k].as_ref().unwrap(),
                self.heap[j].as_ref().unwrap(),
            )
        {
            j = k;
        }
        while j <= self.size
            && self
                .comparator
                .less_than(self.heap[j].as_ref().unwrap(), &node)
        {
            self.heap[i] = self.heap[j].take();
            i = j;
            j = i << 1;
            k = j + 1;
            if k <= self.size
                && self.comparator.less_than(
                    self.heap[k].as_ref().unwrap(),
                    self.heap[j].as_ref().unwrap(),
                )
            {
                j = k;
            }
        }
        self.heap[i] = Some(node);
    }

    /// Returns an iterator over the live elements, in heap order (unspecified
    /// to the caller).
    ///
    /// Equivalent to `org.apache.lucene.util.PriorityQueue#iterator()` (the
    /// queue is `Iterable<T>`). Rust's `Iterator::next` returns `None` when
    /// exhausted where Java's throws `NoSuchElementException`.
    pub fn iter(&self) -> impl Iterator<Item = &T> + '_ {
        self.heap[1..=self.size]
            .iter()
            .map(|e| e.as_ref().expect("INVARIANT: slots 1..=size hold elements"))
    }

    /// Returns the internal heap array.
    ///
    /// The heap is one-based: slot `0` is unused and slots `1..=size` hold the
    /// live elements, so the empty slots come back as `None` exactly as Java's
    /// `Object[]` holds `null` there.
    ///
    /// Java declares this `protected final` so that only extensions reach it;
    /// Rust has no `protected`, so it is `pub` like every other accessor of
    /// this port.
    ///
    /// Equivalent to `org.apache.lucene.util.PriorityQueue#getHeapArray`.
    pub fn heap_array(&self) -> &[Option<T>] {
        &self.heap
    }

    /// Returns the comparator, with whatever state its
    /// [`less_than`](PriorityQueueComparator::less_than) reads.
    ///
    /// Java's `lessThan` is a method of the `PriorityQueue` subclass and reads
    /// that subclass's own fields; `MultiTermsEnum.TermMergeQueue`, for one,
    /// compares the live terms of the `TermsEnumWithSlice` objects it holds.
    /// Here that state belongs to the comparator, and this accessor and
    /// [`comparator_mut`](Self::comparator_mut) are how the queue's owner
    /// reaches it, as the subclass reaches its fields.
    pub fn comparator(&self) -> &C {
        &self.comparator
    }

    /// Mutable counterpart of [`comparator`](Self::comparator).
    ///
    /// Changing what a queued element compares as breaks the heap order until
    /// the caller restores it, exactly as mutating Java's `top()` does until
    /// `updateTop()` is called.
    pub fn comparator_mut(&mut self) -> &mut C {
        &mut self.comparator
    }

    /// Creates a queue pre-populated with `max_size` sentinel objects, so that
    /// `size() == max_size` after construction.
    ///
    /// Equivalent to `PriorityQueue(int maxSize, Supplier<T> sentinelObjectSupplier)`
    /// (`PriorityQueue.java:79-112`); a supplier returning `None` for its first
    /// call (Java's `null`) leaves the queue empty.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new).
    pub fn with_sentinels(
        max_size: usize,
        comparator: C,
        mut sentinel_object_supplier: impl FnMut() -> Option<T>,
    ) -> Result<Self, LuceneError> {
        let mut queue = Self::new(max_size, comparator)?;
        // If sentinel objects are supported, populate the queue with them
        // (`PriorityQueue.java:103-111`): every slot of the heap array from 1
        // on, including the spare slot of a zero-size queue, while `size`
        // becomes `maxSize`. A later `None` (Java's `null`) is stored as is.
        if let Some(sentinel) = sentinel_object_supplier() {
            queue.heap[1] = Some(sentinel);
            for i in 2..queue.heap.len() {
                queue.heap[i] = sentinel_object_supplier();
            }
            queue.size = max_size;
        }
        Ok(queue)
    }
}

impl<T, C: PriorityQueueComparator<T>> IntoIterator for PriorityQueue<T, C> {
    type Item = T;
    type IntoIter = IntoIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        let cap = self.size;
        IntoIter {
            heap: self.heap,
            size: cap,
            index: 1,
        }
    }
}

/// Iterator over the internal heap of a [`PriorityQueue`].
///
/// Iteration order is unspecified.
pub struct IntoIter<T> {
    heap: Vec<Option<T>>,
    size: usize,
    index: usize,
}

impl<T> Iterator for IntoIter<T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        if self.index <= self.size {
            let item = self.heap[self.index].take();
            self.index += 1;
            item
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------
// MergedIterator
// ---------------------------------------------------------------------------

/// Java's natural ordering, `Comparable.compareTo`, of the elements a
/// [`MergedIterator`] merges: Java's `MergedIterator<T extends Comparable<T>>`
/// orders its queue with `a.current.compareTo(b.current)`
/// (`MergedIterator.java:148-156`).
///
/// For the integer types Rust's `Ord` is Java's `compareTo`. For `String` it is
/// not: `String.compareTo` compares UTF-16 code units, while `str::cmp`
/// compares UTF-8 bytes, and the two disagree once a character at `U+E000` or
/// above meets a supplementary one; `String` therefore compares with
/// [`compare_utf16`](crate::util::compare_utf16).
pub trait JavaComparable: Eq {
    /// Equivalent to `Comparable.compareTo(T)`.
    fn compare_to(&self, other: &Self) -> Ordering;
}

impl JavaComparable for String {
    /// Equivalent to `String.compareTo(String)`.
    fn compare_to(&self, other: &Self) -> Ordering {
        crate::util::compare_utf16(self, other)
    }
}

macro_rules! java_comparable_by_ord {
    ($($t:ty),*) => {
        $(
            impl JavaComparable for $t {
                fn compare_to(&self, other: &Self) -> Ordering {
                    self.cmp(other)
                }
            }
        )*
    };
}

java_comparable_by_ord!(i8, i16, i32, i64);

/// Port of `org.apache.lucene.util.MergedIterator`.
///
/// Provides a merged sorted view from several sorted iterators, ordered by
/// [`JavaComparable`], Java's `compareTo`.
///
/// With `remove_duplicates` enabled, equal elements from different iterators
/// are deduplicated; with it disabled, all elements are returned. The input
/// iterators must be sorted and must not yield `None` as a "real" element.
///
/// `'a` is the lifetime of the sub-iterators, which Java's merge holds by
/// reference: they may borrow what they iterate, as `MultiFields.iterator()`'s
/// `subs[i].iterator()` do.
pub struct MergedIterator<'a, T: JavaComparable> {
    current: Option<T>,
    queue: BinaryHeap<SubIterator<'a, T>>,
    top: Vec<TopState<'a, T>>,
    remove_duplicates: bool,
}

struct SubIterator<'a, T: JavaComparable> {
    current: T,
    source: Box<dyn Iterator<Item = T> + 'a>,
    index: usize,
}

struct TopState<'a, T> {
    source: Box<dyn Iterator<Item = T> + 'a>,
    index: usize,
}

impl<T: JavaComparable> PartialEq for SubIterator<'_, T> {
    fn eq(&self, other: &Self) -> bool {
        self.current == other.current && self.index == other.index
    }
}

impl<T: JavaComparable> Eq for SubIterator<'_, T> {}

impl<T: JavaComparable> PartialOrd for SubIterator<'_, T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T: JavaComparable> Ord for SubIterator<'_, T> {
    fn cmp(&self, other: &Self) -> Ordering {
        // BinaryHeap is a max-heap, so we reverse comparisons to get a min-heap.
        let cmp = self.current.compare_to(&other.current);
        if cmp != Ordering::Equal {
            return cmp.reverse();
        }
        self.index.cmp(&other.index).reverse()
    }
}

impl<'a, T: JavaComparable> MergedIterator<'a, T> {
    /// Creates a merged iterator with duplicate removal enabled.
    ///
    /// Equivalent to `MergedIterator(Iterator<T>...)`.
    pub fn new<I>(iterators: I) -> Self
    where
        I: IntoIterator<Item = Box<dyn Iterator<Item = T> + 'a>>,
    {
        Self::with_remove_duplicates(true, iterators)
    }

    /// Creates a merged iterator, optionally removing duplicates.
    ///
    /// Equivalent to `MergedIterator(boolean, Iterator<T>...)`, which takes
    /// the first element of each sub-iterator up front.
    pub fn with_remove_duplicates<I>(remove_duplicates: bool, iterators: I) -> Self
    where
        I: IntoIterator<Item = Box<dyn Iterator<Item = T> + 'a>>,
    {
        let mut queue = BinaryHeap::new();
        for (index, mut source) in iterators.into_iter().enumerate() {
            if let Some(current) = source.next() {
                queue.push(SubIterator {
                    current,
                    source,
                    index,
                });
            }
        }
        Self {
            current: None,
            queue,
            top: Vec::with_capacity(4),
            remove_duplicates,
        }
    }

    fn pull_top(&mut self) {
        // `assert numTop == 0` (`MergedIterator.java:111`).
        debug_assert!(self.top.is_empty());
        if let Some(top) = self.queue.pop() {
            let value = top.current;
            self.top.push(TopState {
                source: top.source,
                index: top.index,
            });
            if self.remove_duplicates {
                while let Some(next) = self.queue.peek() {
                    if next.current == value {
                        let next = self.queue.pop().unwrap();
                        self.top.push(TopState {
                            source: next.source,
                            index: next.index,
                        });
                    } else {
                        break;
                    }
                }
            }
            self.current = Some(value);
        } else {
            self.current = None;
        }
    }

    fn push_top(&mut self) {
        for mut state in self.top.drain(..) {
            if let Some(current) = state.source.next() {
                self.queue.push(SubIterator {
                    current,
                    source: state.source,
                    index: state.index,
                });
            }
        }
    }
}

impl<T: JavaComparable> Iterator for MergedIterator<'_, T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        self.push_top();
        self.pull_top();
        self.current.take()
    }
}

// ---------------------------------------------------------------------------
// Version
// ---------------------------------------------------------------------------

/// Port of `org.apache.lucene.util.Version`.
///
/// Lucene version compatibility marker, equivalent to Lucene's `Version`.
///
/// Encodes `major.minor.bugfix.prerelease` into a single integer so that
/// ordering comparisons are simple bit comparisons.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub struct Version {
    /// Major version.
    pub major: u8,
    /// Minor version.
    pub minor: u8,
    /// Bugfix number.
    pub bugfix: u8,
    /// Prerelease version: 0 (final), 1, or 2.
    pub prerelease: u8,
    encoded: i32,
}

impl Version {
    /// Lucene 9.0.0.
    pub const LUCENE_9_0_0: Version = Version::new_const(9, 0, 0, 0);
    /// Lucene 9.1.0.
    pub const LUCENE_9_1_0: Version = Version::new_const(9, 1, 0, 0);
    /// Lucene 9.2.0.
    pub const LUCENE_9_2_0: Version = Version::new_const(9, 2, 0, 0);
    /// Lucene 9.3.0.
    pub const LUCENE_9_3_0: Version = Version::new_const(9, 3, 0, 0);
    /// Lucene 9.4.0.
    pub const LUCENE_9_4_0: Version = Version::new_const(9, 4, 0, 0);
    /// Lucene 9.4.1.
    pub const LUCENE_9_4_1: Version = Version::new_const(9, 4, 1, 0);
    /// Lucene 9.4.2.
    pub const LUCENE_9_4_2: Version = Version::new_const(9, 4, 2, 0);
    /// Lucene 9.5.0.
    pub const LUCENE_9_5_0: Version = Version::new_const(9, 5, 0, 0);
    /// Lucene 9.6.0.
    pub const LUCENE_9_6_0: Version = Version::new_const(9, 6, 0, 0);
    /// Lucene 9.7.0.
    pub const LUCENE_9_7_0: Version = Version::new_const(9, 7, 0, 0);
    /// Lucene 9.8.0.
    pub const LUCENE_9_8_0: Version = Version::new_const(9, 8, 0, 0);
    /// Lucene 9.9.0.
    pub const LUCENE_9_9_0: Version = Version::new_const(9, 9, 0, 0);
    /// Lucene 9.9.1.
    pub const LUCENE_9_9_1: Version = Version::new_const(9, 9, 1, 0);
    /// Lucene 9.9.2.
    pub const LUCENE_9_9_2: Version = Version::new_const(9, 9, 2, 0);
    /// Lucene 9.10.0.
    pub const LUCENE_9_10_0: Version = Version::new_const(9, 10, 0, 0);
    /// Lucene 9.11.0.
    pub const LUCENE_9_11_0: Version = Version::new_const(9, 11, 0, 0);
    /// Lucene 9.11.1.
    pub const LUCENE_9_11_1: Version = Version::new_const(9, 11, 1, 0);
    /// Lucene 9.12.0.
    pub const LUCENE_9_12_0: Version = Version::new_const(9, 12, 0, 0);
    /// Lucene 9.12.1.
    pub const LUCENE_9_12_1: Version = Version::new_const(9, 12, 1, 0);
    /// Lucene 9.12.2.
    pub const LUCENE_9_12_2: Version = Version::new_const(9, 12, 2, 0);
    /// Lucene 9.12.3.
    pub const LUCENE_9_12_3: Version = Version::new_const(9, 12, 3, 0);
    /// Lucene 9.12.4.
    pub const LUCENE_9_12_4: Version = Version::new_const(9, 12, 4, 0);
    /// Lucene 10.0.0.
    pub const LUCENE_10_0_0: Version = Version::new_const(10, 0, 0, 0);
    /// Lucene 10.1.0.
    pub const LUCENE_10_1_0: Version = Version::new_const(10, 1, 0, 0);
    /// Lucene 10.2.0.
    pub const LUCENE_10_2_0: Version = Version::new_const(10, 2, 0, 0);
    /// Lucene 10.2.1.
    pub const LUCENE_10_2_1: Version = Version::new_const(10, 2, 1, 0);
    /// Lucene 10.2.2.
    pub const LUCENE_10_2_2: Version = Version::new_const(10, 2, 2, 0);
    /// Lucene 10.3.0.
    pub const LUCENE_10_3_0: Version = Version::new_const(10, 3, 0, 0);
    /// Lucene 10.3.1.
    pub const LUCENE_10_3_1: Version = Version::new_const(10, 3, 1, 0);
    /// Lucene 10.3.2.
    pub const LUCENE_10_3_2: Version = Version::new_const(10, 3, 2, 0);
    /// Lucene 10.4.0.
    pub const LUCENE_10_4_0: Version = Version::new_const(10, 4, 0, 0);
    /// Lucene 10.5.0.
    pub const LUCENE_10_5_0: Version = Version::new_const(10, 5, 0, 0);
    /// Lucene 10.5.1.
    pub const LUCENE_10_5_1: Version = Version::new_const(10, 5, 1, 0);
    /// Lucene 10.5.2.
    pub const LUCENE_10_5_2: Version = Version::new_const(10, 5, 2, 0);
    /// Lucene 10.6.0.
    pub const LUCENE_10_6_0: Version = Version::new_const(10, 6, 0, 0);
    /// Lucene 10.6.1.
    pub const LUCENE_10_6_1: Version = Version::new_const(10, 6, 1, 0);
    /// Latest supported version.
    pub const LATEST: Version = Version::LUCENE_10_6_1;
    /// Constant for backwards compatibility.
    pub const LUCENE_CURRENT: Version = Version::LATEST;
    /// Minimal supported major version of an index.
    pub const MIN_SUPPORTED_MAJOR: i32 = Version::LATEST.major as i32 - 1;

    const fn new_const(major: u8, minor: u8, bugfix: u8, prerelease: u8) -> Self {
        let encoded = ((major as i32) << 18)
            | ((minor as i32) << 10)
            | ((bugfix as i32) << 2)
            | prerelease as i32;
        Self {
            major,
            minor,
            bugfix,
            prerelease,
            encoded,
        }
    }

    /// Equivalent to the private constructor `Version(int, int, int, int)`
    /// (`Version.java:451-484`), with its range checks in Java's order.
    ///
    /// # Errors
    ///
    /// Returns Java's `IllegalArgumentException` messages for a component
    /// that does not fit its bits, and for a prerelease on a non-major release.
    fn from_ints(
        major: i32,
        minor: i32,
        bugfix: i32,
        prerelease: i32,
    ) -> Result<Self, LuceneError> {
        // NOTE: do not enforce major version so we remain future proof, except to
        // make sure it fits in the 8 bits we encode it into:
        if !(0..=255).contains(&major) {
            return Err(LuceneError::illegal_argument(format!(
                "Illegal major version: {major}"
            )));
        }
        if !(0..=255).contains(&minor) {
            return Err(LuceneError::illegal_argument(format!(
                "Illegal minor version: {minor}"
            )));
        }
        if !(0..=255).contains(&bugfix) {
            return Err(LuceneError::illegal_argument(format!(
                "Illegal bugfix version: {bugfix}"
            )));
        }
        if !(0..=2).contains(&prerelease) {
            return Err(LuceneError::illegal_argument(format!(
                "Illegal prerelease version: {prerelease}"
            )));
        }
        if prerelease != 0 && (minor != 0 || bugfix != 0) {
            return Err(LuceneError::illegal_argument(format!(
                "Prerelease version only supported with major release (got prerelease: {}, minor: {}, bugfix: {})",
                prerelease, minor, bugfix
            )));
        }
        let version = Self::new_const(major as u8, minor as u8, bugfix as u8, prerelease as u8);
        debug_assert!(version.encoded_is_valid());
        Ok(version)
    }

    /// Returns whether the encoded value agrees with the four components.
    ///
    /// Equivalent to the private `Version.encodedIsValid()`, which Java only
    /// evaluates inside an `assert` at the end of the constructor;
    /// `debug_assert!` is the same arrangement here.
    fn encoded_is_valid(&self) -> bool {
        debug_assert_eq!(i32::from(self.major), (self.encoded >> 18) & 0xFF);
        debug_assert_eq!(i32::from(self.minor), (self.encoded >> 10) & 0xFF);
        debug_assert_eq!(i32::from(self.bugfix), (self.encoded >> 2) & 0xFF);
        debug_assert_eq!(i32::from(self.prerelease), self.encoded & 0x03);
        true
    }

    /// Returns this version's hash code: its encoded value.
    ///
    /// Equivalent to `Version.hashCode()` (`return encodedValue;`).
    pub fn hash_code(&self) -> i32 {
        self.encoded
    }

    /// Returns the crate's full implementation version.
    ///
    /// Equivalent to `Version.getPackageImplementationVersion()`, which reads
    /// the `Implementation-Version` attribute the build stamps into the JAR
    /// manifest and falls back to `"unknown"`. Cargo stamps the same fact into
    /// `CARGO_PKG_VERSION` at compile time, so the value is read from there and
    /// is never absent.
    pub fn get_package_implementation_version() -> &'static str {
        env!("CARGO_PKG_VERSION")
    }

    /// Parses a dot-separated version of the form `major.minor.bugfix.prerelease`.
    ///
    /// Equivalent to `Version.parse(String)` (`Version.java:288-384`): the
    /// parts are split with a [`StrictStringTokenizer`] on `'.'` and read as
    /// `int`s, then the constructor checks their ranges. The bugfix and
    /// prerelease components are optional, and the parsed version does not need
    /// to exist as a predefined constant.
    ///
    /// # Errors
    ///
    /// Java's `java.text.ParseException` ([`PARSE_EXCEPTION`]), as a
    /// [`LuceneErrorKind::Unchecked`] of that class with Java's message; the
    /// `NumberFormatException` or `IllegalArgumentException` Java attaches
    /// with `initCause` is its [`source`](std::error::Error::source).
    pub fn parse(version: &str) -> Result<Self, LuceneError> {
        let not_in_form = || {
            parse_exception(
                format!("Version is not in form major.minor.bugfix(.prerelease) (got: {version})"),
                None,
            )
        };
        let mut tokens = StrictStringTokenizer::new(version, '.');
        if !tokens.has_more_tokens() {
            return Err(not_in_form());
        }
        let major = parse_version_component(&tokens.next_token()?, "major", version)?;
        if !tokens.has_more_tokens() {
            return Err(not_in_form());
        }
        let minor = parse_version_component(&tokens.next_token()?, "minor", version)?;
        let mut bugfix = 0;
        let mut prerelease = 0;
        if tokens.has_more_tokens() {
            bugfix = parse_version_component(&tokens.next_token()?, "bugfix", version)?;
            if tokens.has_more_tokens() {
                prerelease = parse_version_component(&tokens.next_token()?, "prerelease", version)?;
                if prerelease == 0 {
                    return Err(parse_exception(
                        format!(
                            "Invalid value {prerelease} for prerelease; should be 1 or 2 (got: {version})"
                        ),
                        None,
                    ));
                }
                if tokens.has_more_tokens() {
                    // Too many tokens!
                    return Err(not_in_form());
                }
            }
        }
        Self::from_ints(major, minor, bugfix, prerelease).map_err(|iae| {
            parse_exception(
                format!(
                    "failed to parse version string \"{version}\": {}",
                    java_message(&iae)
                ),
                Some(iae),
            )
        })
    }

    /// Parses a version number leniently, accepting constant names such as
    /// `LATEST`, `LUCENE_CURRENT`, `LUCENE_X_Y`, `LUCENE_X_Y_Z`, or `LUCENE_XY`.
    ///
    /// Equivalent to `Version.parseLeniently(String)` (`Version.java:393-420`):
    /// the input is upper-cased, the three `LUCENE_` spellings are rewritten to
    /// `major.minor.bugfix` in Java's order, and whatever results — a plain
    /// `8.11.0` included — goes to [`parse`](Self::parse).
    ///
    /// # Errors
    ///
    /// When [`parse`](Self::parse) fails, Java throws a new `ParseException`
    /// `failed to parse lenient version string "<input>": <reason>` whose cause
    /// is the first; this port raises the same [`PARSE_EXCEPTION`] kind with
    /// that message and the first error as its source.
    pub fn parse_leniently(version: &str) -> Result<Self, LuceneError> {
        let version_orig = version;
        let version = version.to_uppercase();
        match version.as_str() {
            "LATEST" | "LUCENE_CURRENT" => Ok(Self::LATEST),
            _ => {
                let version = Self::lenient_rewrite(&version);
                Self::parse(&version).map_err(|pe| {
                    parse_exception(
                        format!(
                            "failed to parse lenient version string \"{version_orig}\": {}",
                            java_message(&pe)
                        ),
                        Some(pe),
                    )
                })
            }
        }
    }

    /// The three `replaceFirst` calls of `parseLeniently` (`Version.java:401-405`):
    /// `^LUCENE_(\d+)_(\d+)_(\d+)$` to `$1.$2.$3`, then `^LUCENE_(\d+)_(\d+)$`
    /// to `$1.$2.0`, then `^LUCENE_(\d)(\d)$` to `$1.$2.0`. A later pattern
    /// can only match an input the earlier ones left alone, so the first match
    /// decides; `\d` is an ASCII digit, as in Java's default regex syntax.
    fn lenient_rewrite(version: &str) -> String {
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        if let Some(rest) = version.strip_prefix("LUCENE_") {
            let parts: Vec<&str> = rest.split('_').collect();
            match parts.as_slice() {
                [a, b, c] if digits(a) && digits(b) && digits(c) => {
                    return format!("{a}.{b}.{c}");
                }
                [a, b] if digits(a) && digits(b) => return format!("{a}.{b}.0"),
                [ab] if ab.len() == 2 && digits(ab) => {
                    return format!("{}.{}.0", &ab[..1], &ab[1..]);
                }
                _ => {}
            }
        }
        version.to_string()
    }

    /// Creates a version from raw numeric components.
    ///
    /// Equivalent to `Version.fromBits(int, int, int)` (`Version.java:427-429`):
    /// the components are Java `int`s, checked by the constructor.
    ///
    /// # Errors
    ///
    /// Returns Java's `IllegalArgumentException` (`Illegal major version: <n>`,
    /// and likewise for the minor and bugfix components) for a component
    /// outside `0..=255`.
    pub fn from_bits(major: i32, minor: i32, bugfix: i32) -> Result<Self, LuceneError> {
        Self::from_ints(major, minor, bugfix, 0)
    }

    /// Returns true if this version is the same or after `other`.
    pub fn on_or_after(&self, other: &Version) -> bool {
        self.encoded >= other.encoded
    }
}

impl Display for Version {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if self.prerelease == 0 {
            write!(f, "{}.{}.{}", self.major, self.minor, self.bugfix)
        } else {
            write!(
                f,
                "{}.{}.{}.{}",
                self.major, self.minor, self.bugfix, self.prerelease
            )
        }
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.encoded.cmp(&other.encoded)
    }
}

/// The `getMessage()` of the `IllegalArgumentException`s and `ParseException`s
/// `Version.parse` chains, which [`Display`] would prefix with the variant.
fn java_message(error: &LuceneError) -> String {
    match error {
        __lerr if let LuceneErrorKind::IllegalArgument { message, .. } = &__lerr.kind => {
            message.clone()
        }
        __lerr
            if let LuceneErrorKind::Unchecked {
                message: Some(message),
                ..
            } = &__lerr.kind =>
        {
            message.clone()
        }
        other => other.to_string(),
    }
}

/// The binary name of `java.text.ParseException`, which `Version.parse` and
/// `Version.parseLeniently` throw.
pub const PARSE_EXCEPTION: &str = "java.text.ParseException";

/// A `java.text.ParseException` with its `errorOffset`.
///
/// Equivalent to `new ParseException(message, errorOffset)`, carried as
/// [`LuceneErrorKind::Throwable`];
/// build one with [`ParseException::error`] and read it back with
/// [`ParseException::of`]. The parse exceptions this crate raised before it
/// existed are [`LuceneErrorKind::Unchecked`] values of class
/// [`PARSE_EXCEPTION`], whose `errorOffset` is 0.
#[derive(Debug, Clone)]
pub struct ParseException {
    message: String,
    error_offset: i32,
    /// The cause `Throwable.initCause` recorded, if any.
    cause: Option<std::sync::Arc<LuceneError>>,
}

impl PartialEq for ParseException {
    /// The message, the offset, and the same cause object (Java compares
    /// throwables by identity; this compares the parse data and the cause
    /// reference).
    fn eq(&self, other: &Self) -> bool {
        self.message == other.message
            && self.error_offset == other.error_offset
            && match (&self.cause, &other.cause) {
                (None, None) => true,
                (Some(a), Some(b)) => std::sync::Arc::ptr_eq(a, b),
                _ => false,
            }
    }
}

impl ParseException {
    /// `new ParseException(message, errorOffset)` as a [`LuceneError`].
    pub fn error(message: impl Into<String>, error_offset: i32) -> LuceneError {
        LuceneError::from(LuceneErrorKind::Throwable(std::sync::Arc::new(Self {
            message: message.into(),
            error_offset,
            cause: None,
        })))
    }

    /// `new ParseException(message, errorOffset)` followed by
    /// `initCause(cause)`, as a [`LuceneError`].
    ///
    /// Equivalent to `Throwable.initCause(Throwable)` on a fresh
    /// `ParseException`, whose `getCause()` then answers `cause`.
    pub fn error_with_cause(
        message: impl Into<String>,
        error_offset: i32,
        cause: LuceneError,
    ) -> LuceneError {
        LuceneError::from(LuceneErrorKind::Throwable(std::sync::Arc::new(Self {
            message: message.into(),
            error_offset,
            cause: Some(std::sync::Arc::new(cause)),
        })))
    }

    /// Equivalent to `getCause()`.
    pub fn get_cause(&self) -> Option<&std::sync::Arc<LuceneError>> {
        self.cause.as_ref()
    }

    /// The `ParseException` `error` stands for, when it is one built by
    /// [`ParseException::error`].
    pub fn of(error: &LuceneError) -> Option<&ParseException> {
        match error.kind() {
            LuceneErrorKind::Throwable(throwable) => throwable.as_any().downcast_ref(),
            _ => None,
        }
    }

    /// Equivalent to `getErrorOffset()`.
    pub fn get_error_offset(&self) -> i32 {
        self.error_offset
    }

    /// Equivalent to `getMessage()`.
    pub fn get_message(&self) -> &str {
        &self.message
    }
}

impl crate::error::JavaThrowable for ParseException {
    fn java_class(&self) -> &'static str {
        PARSE_EXCEPTION
    }

    fn get_message(&self) -> Option<&str> {
        Some(&self.message)
    }

    fn get_cause(&self) -> Option<&std::sync::Arc<LuceneError>> {
        self.cause.as_ref()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Whether `error` is a `java.text.ParseException`: one built by
/// [`ParseException::error`], or an
/// [`LuceneErrorKind::Unchecked`]
/// value of class [`PARSE_EXCEPTION`].
pub fn is_parse_exception(error: &LuceneError) -> bool {
    match error.kind() {
        LuceneErrorKind::Unchecked { class, .. } => *class == PARSE_EXCEPTION,
        LuceneErrorKind::Throwable(throwable) => throwable.java_class() == PARSE_EXCEPTION,
        _ => false,
    }
}

/// The binary name of `java.lang.NumberFormatException`, which
/// `Integer.parseInt` throws.
const NUMBER_FORMAT_EXCEPTION: &str = "java.lang.NumberFormatException";

/// `new ParseException(message, 0)`, with `initCause(cause)` when `cause` is
/// given.
fn parse_exception(message: String, cause: Option<LuceneError>) -> LuceneError {
    LuceneError::from(LuceneErrorKind::Unchecked {
        class: PARSE_EXCEPTION,
        message: Some(message),
        cause: cause.map(std::sync::Arc::new),
    })
}

/// Reads one component with `Integer.parseInt`, wrapping its failure as
/// `Version.parse` does: `Failed to parse <name> version from "<token>" (got:
/// <version>)`, with the `NumberFormatException` (`For input string:
/// "<token>"`) as its cause.
fn parse_version_component(token: &str, name: &str, version: &str) -> Result<i32, LuceneError> {
    java_parse_int(token).ok_or_else(|| {
        parse_exception(
            format!("Failed to parse {name} version from \"{token}\" (got: {version})"),
            Some(LuceneError::unchecked(
                NUMBER_FORMAT_EXCEPTION,
                format!("For input string: \"{token}\""),
            )),
        )
    })
}

/// `Integer.parseInt(String)`, or `None` where it throws
/// `NumberFormatException`: an optional leading `-` or `+`, then at least one
/// digit, each UTF-16 code unit read with `Character.digit(char, 10)` — so the
/// decimal digits of every script count — and a result that fits an `int`.
pub fn java_parse_int(s: &str) -> Option<i32> {
    const RADIX: i32 = 10;
    let units: Vec<u16> = s.encode_utf16().collect();
    let digit = |unit: u16| {
        char::from_u32(u32::from(unit))
            .and_then(|c| crate::util::java_character_digit(c, RADIX as u32))
            .map(|d| d as i32)
    };
    let first = *units.first()?;
    let mut i = 0;
    let mut negative = false;
    let mut limit = -i32::MAX;
    if first < u16::from(b'0') {
        // Possible leading "+" or "-".
        if first == u16::from(b'-') {
            negative = true;
            limit = i32::MIN;
        } else if first != u16::from(b'+') {
            return None;
        }
        if units.len() == 1 {
            return None;
        }
        i += 1;
    }
    let multmin = limit / RADIX;
    let mut result = 0i32;
    while i < units.len() {
        let d = digit(units[i])?;
        i += 1;
        if result < multmin {
            return None;
        }
        result *= RADIX;
        if result < limit + d {
            return None;
        }
        result -= d;
    }
    Some(if negative { result } else { -result })
}

/// `Long.parseLong(String)`, or `None` where it throws
/// `NumberFormatException`: the same grammar as [`java_parse_int`], with a
/// result that fits a `long`.
pub fn java_parse_long(s: &str) -> Option<i64> {
    java_parse_long_radix(s, 10)
}

/// `Long.parseLong(String, int)` for a radix in `2..=36`, or `None` where it
/// throws `NumberFormatException`: an optional leading `+` or `-`, then at
/// least one digit as `Character.digit` reads it in `radix`, with a result
/// that fits a `long` (`Long.java:688-740`).
pub fn java_parse_long_radix(s: &str, radix: u32) -> Option<i64> {
    debug_assert!((2..=36).contains(&radix));
    let radix_long = i64::from(radix);
    let units: Vec<u16> = s.encode_utf16().collect();
    let digit = |unit: u16| {
        char::from_u32(u32::from(unit))
            .and_then(|c| crate::util::java_character_digit(c, radix))
            .map(i64::from)
    };
    let first = *units.first()?;
    let mut i = 0;
    let mut negative = false;
    let mut limit = -i64::MAX;
    if first < u16::from(b'0') {
        // Possible leading "+" or "-".
        if first == u16::from(b'-') {
            negative = true;
            limit = i64::MIN;
        } else if first != u16::from(b'+') {
            return None;
        }
        if units.len() == 1 {
            return None;
        }
        i += 1;
    }
    let multmin = limit / radix_long;
    let mut result = 0i64;
    while i < units.len() {
        let d = digit(units[i])?;
        i += 1;
        if result < multmin {
            return None;
        }
        result *= radix_long;
        if result < limit + d {
            return None;
        }
        result -= d;
    }
    Some(if negative { result } else { -result })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// JDK 25 `Long.parseLong`: an optional sign, the full `long` range, and
    /// `NumberFormatException` one past it.
    #[test]
    fn java_parse_long_matches_jdk_25() {
        assert_eq!(java_parse_long("+42"), Some(42));
        assert_eq!(java_parse_long("-9223372036854775808"), Some(i64::MIN));
        assert_eq!(java_parse_long("9223372036854775807"), Some(i64::MAX));
        assert_eq!(java_parse_long("9223372036854775808"), None);
        assert_eq!(java_parse_long("-"), None);
        assert_eq!(java_parse_long(""), None);
        assert_eq!(java_parse_long("1 "), None);
    }

    /// `Version.parse` reads each component with `Integer.parseInt`, whose
    /// `Character.digit` accepts the decimal digits of every script, and a
    /// lone sign is not a number. Measured against `lucene-core-10.5.0.jar`
    /// (`oracle/fix/MiscFix.java`, item 23): Devanagari `९.१.०` parses as
    /// `9.1.0`, and `+.1.0` fails with `Failed to parse major version from
    /// "+" (got: +.1.0)`, cause `For input string: "+"`.
    #[test]
    fn version_components_parse_with_java_integer_rules() {
        assert_eq!(
            Version::parse("\u{096F}.\u{0967}.\u{0966}")
                .unwrap()
                .to_string(),
            "9.1.0"
        );
        match Version::parse("+.1.0") {
            Err(ref __lerr)
                if let LuceneErrorKind::Unchecked {
                    class: PARSE_EXCEPTION,
                    message: Some(message),
                    cause: Some(cause),
                } = &__lerr.kind =>
            {
                assert_eq!(
                    message,
                    "Failed to parse major version from \"+\" (got: +.1.0)"
                );
                assert!(matches!(&cause.as_ref().kind, LuceneErrorKind::Unchecked {
                        class: NUMBER_FORMAT_EXCEPTION,
                        message: Some(m),
                        ..
                    } if m == "For input string: \"+\""));
            }
            other => panic!("expected the major-version failure, got {other:?}"),
        }
    }

    #[test]
    fn long_values_identity_and_zeroes() {
        assert_eq!(IdentityLongValues.get(42), 42);
        assert_eq!(ZeroesLongValues.get(42), 0);
    }

    #[test]
    fn long_bit_set_basic() {
        let mut bs = LongBitSet::new(200).unwrap();
        assert_eq!(bs.length(), 200);
        assert!(!bs.get(50));

        bs.set(50);
        assert!(bs.get(50));
        assert_eq!(bs.cardinality(), 1);

        bs.clear(50);
        assert!(!bs.get(50));

        bs.set_range(10, 20);
        assert_eq!(bs.cardinality(), 10);
        assert!(bs.get(15));
        assert!(!bs.get(20));

        bs.clear_range(15, 18);
        assert!(!bs.get(15));
        assert!(bs.get(14));
        assert!(bs.get(18));

        bs.flip(100);
        assert!(bs.get(100));
        bs.flip(100);
        assert!(!bs.get(100));
    }

    #[test]
    fn long_bit_set_next_and_prev() {
        let mut bs = LongBitSet::new(1000).unwrap();
        bs.set(10);
        bs.set(100);
        bs.set(500);

        assert_eq!(bs.next_set_bit(0), 10);
        assert_eq!(bs.next_set_bit(11), 100);
        assert_eq!(bs.next_set_bit(101), 500);
        assert_eq!(bs.next_set_bit(501), -1);

        assert_eq!(bs.prev_set_bit(500), 500);
        assert_eq!(bs.prev_set_bit(499), 100);
        assert_eq!(bs.prev_set_bit(99), 10);
        assert_eq!(bs.prev_set_bit(9), -1);
    }

    #[test]
    fn long_bit_set_logical_ops() {
        let mut a = LongBitSet::new(64).unwrap();
        let mut b = LongBitSet::new(64).unwrap();
        a.set(1);
        a.set(2);
        b.set(2);
        b.set(3);

        let mut or = LongBitSet::new(64).unwrap();
        or.or(&a);
        or.or(&b);
        assert!(or.get(1) && or.get(2) && or.get(3));

        let mut and = a.clone();
        and.and(&b);
        assert!(!and.get(1));
        assert!(and.get(2));
        assert!(!and.get(3));

        let mut not_b = a.clone();
        not_b.and_not(&b);
        assert!(not_b.get(1));
        assert!(!not_b.get(2));
    }

    #[test]
    fn priority_queue_basic() {
        struct IntComparator;
        impl PriorityQueueComparator<i32> for IntComparator {
            fn less_than(&self, a: &i32, b: &i32) -> bool {
                a < b
            }
        }

        let mut pq = PriorityQueue::new(10, IntComparator).unwrap();
        for &v in [5, 3, 8, 1, 2].iter() {
            pq.add(v);
        }
        assert_eq!(pq.size(), 5);
        assert_eq!(pq.top(), Some(&1));

        let mut sorted = Vec::new();
        while let Some(v) = pq.pop() {
            sorted.push(v);
        }
        assert_eq!(sorted, vec![1, 2, 3, 5, 8]);
    }

    #[test]
    fn priority_queue_insert_with_overflow() {
        struct RevComparator;
        impl PriorityQueueComparator<i32> for RevComparator {
            fn less_than(&self, a: &i32, b: &i32) -> bool {
                a > b
            }
        }

        // Max-heap of size 3
        let mut pq = PriorityQueue::new(3, RevComparator).unwrap();
        for v in [1, 2, 3, 4, 0] {
            pq.insert_with_overflow(v);
        }
        let mut sorted = Vec::new();
        while let Some(v) = pq.pop() {
            sorted.push(v);
        }
        // Java insertWithOverflow on a max-heap keeps the smallest three values seen.
        assert_eq!(sorted, vec![2, 1, 0]);
    }

    #[test]
    fn priority_queue_remove() {
        struct IntComparator;
        impl PriorityQueueComparator<i32> for IntComparator {
            fn less_than(&self, a: &i32, b: &i32) -> bool {
                a < b
            }
        }

        let mut pq = PriorityQueue::new(10, IntComparator).unwrap();
        pq.add_all([3, 1, 4, 1, 5].iter().copied());
        // Remove one of the 1s
        let to_remove = 1;
        assert!(pq.remove(&to_remove));
        let mut sorted = Vec::new();
        while let Some(v) = pq.pop() {
            sorted.push(v);
        }
        assert_eq!(sorted, vec![1, 3, 4, 5]);
    }

    #[test]
    fn merged_iterator_dedup_and_all() {
        let a: Box<dyn Iterator<Item = i32>> = Box::new([1, 2, 3].into_iter());
        let b: Box<dyn Iterator<Item = i32>> = Box::new([2, 3, 4].into_iter());
        let merged = MergedIterator::with_remove_duplicates(true, [a, b]);
        assert_eq!(merged.collect::<Vec<_>>(), vec![1, 2, 3, 4]);

        let a: Box<dyn Iterator<Item = i32>> = Box::new([1, 2, 3].into_iter());
        let b: Box<dyn Iterator<Item = i32>> = Box::new([2, 3, 4].into_iter());
        let merged = MergedIterator::with_remove_duplicates(false, [a, b]);
        assert_eq!(merged.collect::<Vec<_>>(), vec![1, 2, 2, 3, 3, 4]);
    }

    /// rmp #306: a `MergedIterator<String>` orders by Java's
    /// `String.compareTo`, UTF-16 code units, where Rust's UTF-8 order puts a
    /// supplementary character after `U+E000`–`U+FFFF`. The two subs' heads
    /// meet across that boundary, so the merge itself decides the order.
    /// Oracle `scratchpad/fixF/oracle/Utf16Oracle.java`, "across the
    /// boundary": `[a, \u{10000}, \u{E000}, \u{FFFD}]`.
    #[test]
    fn merged_iterator_orders_strings_as_java_string_compare_to() {
        let strings = |names: &[&str]| -> Box<dyn Iterator<Item = String>> {
            Box::new(
                names
                    .iter()
                    .map(|name| name.to_string())
                    .collect::<Vec<_>>()
                    .into_iter(),
            )
        };
        let merged = MergedIterator::new([
            strings(&["a", "\u{10000}"]),
            strings(&["\u{E000}", "\u{FFFD}"]),
        ]);
        assert_eq!(
            merged.collect::<Vec<_>>(),
            vec!["a", "\u{10000}", "\u{E000}", "\u{FFFD}"]
        );
    }

    #[test]
    fn version_constants_and_parse() {
        assert_eq!(Version::LATEST, Version::LUCENE_10_6_1);
        assert_eq!(Version::LATEST.to_string(), "10.6.1");
        assert_eq!(Version::LUCENE_CURRENT, Version::LATEST);
        assert_eq!(Version::MIN_SUPPORTED_MAJOR, 9);
        for (text, constant) in [
            ("10.5.0", Version::LUCENE_10_5_0),
            ("10.5.1", Version::LUCENE_10_5_1),
            ("10.5.2", Version::LUCENE_10_5_2),
            ("10.6.0", Version::LUCENE_10_6_0),
            ("10.6.1", Version::LUCENE_10_6_1),
        ] {
            assert_eq!(Version::parse(text).unwrap(), constant, "{text}");
            assert_eq!(constant.to_string(), text);
        }
        let v = Version::parse("10.5.0").unwrap();
        assert!(v.on_or_after(&Version::LUCENE_9_0_0));
        assert!(!Version::LUCENE_9_0_0.on_or_after(&v));

        let v2 = Version::parse_leniently("LUCENE_10_5_0").unwrap();
        assert_eq!(v2, Version::LUCENE_10_5_0);

        let v3 = Version::parse_leniently("LATEST").unwrap();
        assert_eq!(v3, Version::LATEST);
    }

    /// `Version.parseLeniently` accepts the `LUCENE_` spellings and a plain
    /// version, and wraps a failure of `parse` with its own message and cause;
    /// every expectation is the Java oracle's (`Lenient.java`).
    #[test]
    fn parse_leniently_rewrites_and_wraps_as_lucene_does() {
        for (input, expected) in [
            ("8.11.0", "8.11.0"),
            ("LUCENE_8_11", "8.11.0"),
            ("lucene_9_5_1", "9.5.1"),
            ("LUCENE_99", "9.9.0"),
            ("LUCENE_CURRENT", "10.6.1"),
            ("latest", "10.6.1"),
        ] {
            assert_eq!(
                Version::parse_leniently(input).unwrap().to_string(),
                expected,
                "{input}"
            );
        }
        for (input, cause) in [
            (
                "foo",
                "Failed to parse major version from \"FOO\" (got: FOO)",
            ),
            (
                "LUCENE_9",
                "Failed to parse major version from \"LUCENE_9\" (got: LUCENE_9)",
            ),
            ("9.x", "Failed to parse minor version from \"X\" (got: 9.X)"),
            (
                "LUCENE_1_2_3_4",
                "Failed to parse major version from \"LUCENE_1_2_3_4\" (got: LUCENE_1_2_3_4)",
            ),
        ] {
            let error = Version::parse_leniently(input).unwrap_err();
            let LuceneErrorKind::Unchecked {
                class: PARSE_EXCEPTION,
                message: Some(message),
                cause: Some(source),
            } = &error.kind
            else {
                panic!("{error:?}");
            };
            assert_eq!(
                message,
                &format!("failed to parse lenient version string \"{input}\": {cause}")
            );
            assert_eq!(java_message(source), cause);
        }
    }

    /// `Version.parse` splits with `StrictStringTokenizer`, reads `int`s and
    /// lets the constructor check their ranges; every expectation is the Java
    /// oracle's (`ParseV.java`).
    #[test]
    fn parse_reads_ints_and_checks_ranges_as_lucene_does() {
        assert_eq!(Version::parse("10.0.0.1").unwrap().to_string(), "10.0.0.1");
        assert_eq!(Version::parse("+9.1").unwrap().to_string(), "9.1.0");
        for (input, message, cause) in [
            (
                "256.0.0",
                "failed to parse version string \"256.0.0\": Illegal major version: 256",
                Some("illegal argument: Illegal major version: 256"),
            ),
            (
                "-1.0.0",
                "failed to parse version string \"-1.0.0\": Illegal major version: -1",
                Some("illegal argument: Illegal major version: -1"),
            ),
            (
                "10",
                "Version is not in form major.minor.bugfix(.prerelease) (got: 10)",
                None,
            ),
            (
                "10.5.0.0",
                "Invalid value 0 for prerelease; should be 1 or 2 (got: 10.5.0.0)",
                None,
            ),
            (
                "",
                "Failed to parse major version from \"\" (got: )",
                Some("java.lang.NumberFormatException: For input string: \"\""),
            ),
        ] {
            let error = Version::parse(input).unwrap_err();
            assert_eq!(java_message(&error), message, "{input}");
            let source = std::error::Error::source(&error).map(|e| e.to_string());
            assert_eq!(source, cause.map(str::to_string), "{input}");
        }
    }

    #[test]
    fn version_rejects_invalid() {
        assert!(Version::parse("10").is_err());
        assert!(Version::parse("10.5.0.0").is_err());
        // 256 does not fit the 8 bits the constructor encodes a major into.
        assert!(Version::parse("256.0.0").is_err());
        assert!(Version::parse_leniently("LUCENE_BAD").is_err());
    }

    #[test]
    fn version_accepts_optional_components() {
        let v = Version::parse("10.5").unwrap();
        assert_eq!(v, Version::LUCENE_10_5_0);
    }

    /// Modelled on Lucene's `TestLongBitSet#testEnsureCapacity`.
    ///
    /// Java can hand back either the argument or a new instance sharing its
    /// array, so its test also checks *which*. This port takes the set by
    /// value, so sharing is not observable; what remains observable — and what
    /// is checked here — is that the bits survive, that growing widens the
    /// length to the whole backing array, and that a request that already fits
    /// changes nothing.
    #[test]
    fn ensure_capacity_grows_and_reuses_like_lucene() {
        let mut bits = LongBitSet::new(5).unwrap();
        bits.set(1);
        bits.set(4);

        // Grow "within the word": numBits 8 still needs one word, but Java
        // grows anyway because `numWords >= arr.length`.
        let grown = LongBitSet::ensure_capacity(bits, 8).unwrap();
        assert!(grown.get(1));
        assert!(grown.get(4));
        // The new length is the whole array, not the requested 8 bits.
        assert_eq!(grown.length(), (grown.get_bits().len() as i64) << 6);
        assert!(grown.length() >= 64);

        // A request that already fits is a no-op: `numBits < bits.numBits`.
        let len_before = grown.length();
        let reused = LongBitSet::ensure_capacity(grown, len_before - 2).unwrap();
        assert_eq!(reused.length(), len_before);
        assert!(reused.get(1));
        assert!(reused.get(4));

        // Grow beyond one word.
        let mut bits = LongBitSet::new(5).unwrap();
        bits.set(1);
        bits.set(4);
        let wide = LongBitSet::ensure_capacity(bits, 72).unwrap();
        assert!(wide.get(1));
        assert!(wide.get(4));
        assert!(wide.length() >= 72);
        assert_eq!(wide.length(), (wide.get_bits().len() as i64) << 6);
        // Everything above the two set bits is clear.
        for i in 0..wide.length() {
            assert_eq!(wide.get(i), i == 1 || i == 4, "bit {i}");
        }
    }

    /// `ensure_capacity` must keep working when the set is already wide enough
    /// for the request but the request equals the current length, which is the
    /// `numBits < bits.numBits` boundary Java writes with a strict `<`.
    #[test]
    fn ensure_capacity_at_the_exact_length_still_grows() {
        let mut bits = LongBitSet::new(64).unwrap();
        bits.set(63);
        let len = bits.length();
        // numBits == numBits is *not* `<`, so Java takes the growing branch.
        let grown = LongBitSet::ensure_capacity(bits, len).unwrap();
        assert!(grown.get(63));
        assert!(grown.length() > len);
    }
}
