//! Lucene 9.0 doc-values format implementation.
//!
//! Ports `org.apache.lucene.codecs.lucene90.Lucene90DocValuesFormat`,
//! `Lucene90DocValuesConsumer`, `Lucene90DocValuesProducer` and `IndexedDISI`
//! from Apache Lucene Core 10.6.1.
//!
//! Four files are written per segment:
//!
//! * `.dvd` – doc-values data.
//! * `.dvm` – doc-values metadata.
//! * `.dvs` – doc-values skip index (since version 1).
//! * `.dvp` – doc-values presence, i.e. the `IndexedDISI` for sparse fields
//!   (since version 3; older segments keep it in `.dvd`).
//!
//! The format supports numeric, binary, sorted, sorted-set and sorted-numeric
//! doc values, using `IndexedDISI` for documents-with-values, `DirectMonotonic`
//! for monotonic addresses, `DirectWriter` for bit-packed values, and
//! `BlockPacked` for multi-block varying-BPV numerics.

#![deny(unsafe_code)]

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use crate::codecs::codec_util::{
    check_footer_after, check_index_header, checksum_entire_file, retrieve_checksum, write_footer,
    write_index_header,
};
use crate::codecs::doc_values::{
    BinaryDocValues, DocValuesConsumer, DocValuesFormat, DocValuesProducer, DocValuesSkipper,
    EmptyBinaryDocValues, NumericDocValues, SortedDocValues, SortedNumericDocValues,
    SortedSetDocValues,
};
use crate::codecs::state::{SegmentReadState, SegmentWriteState};
use crate::codecs::stub::FieldInfo;
use crate::error::{LuceneError, LuceneErrorKind, Result};
use crate::index::doc_values::DocValuesIterator;
use crate::index::doc_values::{binary_values_one_by_one, ordinal_range_one_by_one};
use crate::index::index_file_names::segment_file_name;
use crate::internal::vectorization::doc_values_range_support::range_mask;
use crate::search::{DocIdSetIterator, SortedSetSelector, SortedSetSelectorType, NO_MORE_DOCS};
use crate::store::SharedIndexInput;
use crate::store::{
    ByteArrayDataOutput, ByteBuffersDataOutput, ByteBuffersIndexOutput, DataOutput, IOContext,
    IndexInput, IndexOutput, MemorySegment, RandomAccessInput,
};
use crate::util::compress::{FastCompressionHashTable, Lz4};
use crate::util::packed::{
    lock_random_access_input, DirectMonotonicMeta, DirectMonotonicReader, DirectMonotonicWriter,
    DirectReader, DirectWriter,
};
use crate::util::{ArrayUtil, BytesRef, BytesRefBuilder, IOUtils, MathUtil, StringHelper};

// -----------------------------------------------------------------------------
// Format constants
// -----------------------------------------------------------------------------

/// `Lucene90DocValuesProducer.DOC_VALUES_RANGE_SUPPORT`: the selected
/// provider's range support, looked up once (`Lucene90DocValuesProducer.java:526-529`).
static DOC_VALUES_RANGE_SUPPORT: std::sync::LazyLock<
    &'static dyn crate::internal::vectorization::DocValuesRangeSupport,
> = std::sync::LazyLock::new(|| {
    crate::internal::vectorization::get_instance().get_doc_values_range_support()
});

#[cfg(test)]
thread_local! {
    /// The calls of [`DOC_VALUES_RANGE_SUPPORT`] this thread made: the method
    /// and the bounds it received, which tell raw from decoded evaluation.
    static RANGE_SUPPORT_CALLS: RefCell<Vec<(&'static str, i64, i64)>> =
        const { RefCell::new(Vec::new()) };
}

/// `Lucene90DocValuesProducer.DOC_VALUES_BULK_DECODE_SUPPORT`: the selected
/// provider's bulk decoder, looked up once (`Lucene90DocValuesProducer.java:530-533`).
static DOC_VALUES_BULK_DECODE_SUPPORT: std::sync::LazyLock<
    &'static dyn crate::internal::vectorization::DocValuesBulkDecodeSupport,
> = std::sync::LazyLock::new(|| {
    crate::internal::vectorization::get_instance().get_doc_values_bulk_decode_support()
});

const DATA_CODEC: &str = "Lucene90DocValuesData";
const META_CODEC: &str = "Lucene90DocValuesMetadata";
const SKIP_INDEX_CODEC: &str = "Lucene90DocValuesSkipIndex";
const DISI_CODEC: &str = "Lucene90DocValuesDISI";

/// `Lucene90DocValuesFormat.DATA_EXTENSION`; package-private in Java, `pub` for the
/// core tests.
pub const DATA_EXTENSION: &str = "dvd";
const META_EXTENSION: &str = "dvm";
const SKIP_INDEX_EXTENSION: &str = "dvs";
/// `Lucene90DocValuesFormat.DISI_EXTENSION`; package-private in Java, `pub` for the
/// core tests.
pub const DISI_EXTENSION: &str = "dvp";

const VERSION_START: i32 = 0;
#[allow(dead_code)]
const VERSION_SKIPPER_SEPARATE_FILE: i32 = 1;
#[allow(dead_code)]
const VERSION_SKIPPER_MAX_VALUE_COUNT: i32 = 2;
/// Moves the sparse-field `IndexedDISI` from `.dvd` into a dedicated `.dvp`
/// file.
const VERSION_DISI_SEPARATE_FILE: i32 = 3;
const VERSION_CURRENT: i32 = VERSION_DISI_SEPARATE_FILE;

const TYPE_NUMERIC: u8 = 0;
const TYPE_BINARY: u8 = 1;
const TYPE_SORTED: u8 = 2;
const TYPE_SORTED_SET: u8 = 3;
const TYPE_SORTED_NUMERIC: u8 = 4;

/// `Lucene90DocValuesFormat.DIRECT_MONOTONIC_BLOCK_SHIFT`; package-private in Java, `pub` for the
/// core tests.
pub const DIRECT_MONOTONIC_BLOCK_SHIFT: i32 = 16;

const NUMERIC_BLOCK_SHIFT: i32 = 14;
/// `Lucene90DocValuesFormat.NUMERIC_BLOCK_SIZE`; package-private in Java, `pub` for the
/// core tests.
pub const NUMERIC_BLOCK_SIZE: usize = 1 << NUMERIC_BLOCK_SHIFT;

const TERMS_DICT_BLOCK_LZ4_SHIFT: i32 = 6;
/// `Lucene90DocValuesFormat.TERMS_DICT_BLOCK_LZ4_SIZE`; package-private in Java, `pub` for the
/// core tests.
pub const TERMS_DICT_BLOCK_LZ4_SIZE: usize = 1 << TERMS_DICT_BLOCK_LZ4_SHIFT;
const TERMS_DICT_BLOCK_LZ4_MASK: usize = TERMS_DICT_BLOCK_LZ4_SIZE - 1;

const TERMS_DICT_REVERSE_INDEX_SHIFT: i32 = 10;
const TERMS_DICT_REVERSE_INDEX_SIZE: usize = 1 << TERMS_DICT_REVERSE_INDEX_SHIFT;
const TERMS_DICT_REVERSE_INDEX_MASK: usize = TERMS_DICT_REVERSE_INDEX_SIZE - 1;

const DEFAULT_SKIP_INDEX_INTERVAL_SIZE: i32 = 4096;
#[allow(dead_code)]
const SKIP_INDEX_INTERVAL_BYTES: i64 = 29;
#[allow(dead_code)]
const SKIP_INDEX_LEVEL_SHIFT: i32 = 3;
#[allow(dead_code)]
const SKIP_INDEX_MAX_LEVEL: usize = 4;

/// Jump length per level, pre-computed from Java's static initializer
/// (`Lucene90DocValuesFormat.java:242-256`). The skipper's `advance` skips
/// this many bytes past an interval whose `maxDocID` is below the target
/// (`Lucene90DocValuesProducer.java:2650-2653`).
const SKIP_INDEX_JUMP_LENGTH_PER_LEVEL: [i64; SKIP_INDEX_MAX_LEVEL] = [
    SKIP_INDEX_INTERVAL_BYTES - 5,
    SKIP_INDEX_INTERVAL_BYTES - 5 + (1 << SKIP_INDEX_LEVEL_SHIFT) * SKIP_INDEX_INTERVAL_BYTES - 1,
    SKIP_INDEX_INTERVAL_BYTES - 5
        + (1 << SKIP_INDEX_LEVEL_SHIFT) * SKIP_INDEX_INTERVAL_BYTES
        + (1 << (2 * SKIP_INDEX_LEVEL_SHIFT)) * SKIP_INDEX_INTERVAL_BYTES
        - (1 << SKIP_INDEX_LEVEL_SHIFT)
        - 1,
    SKIP_INDEX_INTERVAL_BYTES - 5
        + (1 << SKIP_INDEX_LEVEL_SHIFT) * SKIP_INDEX_INTERVAL_BYTES
        + (1 << (2 * SKIP_INDEX_LEVEL_SHIFT)) * SKIP_INDEX_INTERVAL_BYTES
        + (1 << (3 * SKIP_INDEX_LEVEL_SHIFT)) * SKIP_INDEX_INTERVAL_BYTES
        - (1 << SKIP_INDEX_LEVEL_SHIFT)
        - (1 << (2 * SKIP_INDEX_LEVEL_SHIFT))
        - 1,
];

// -----------------------------------------------------------------------------
// IndexedDISI
// -----------------------------------------------------------------------------

use crate::codecs::lucene90::indexed_disi::{write_bit_set, IndexedDISI, DEFAULT_DENSE_RANK_POWER};

// -----------------------------------------------------------------------------

// Format
// -----------------------------------------------------------------------------

/// Lucene 9.0 doc-values format.
#[derive(Debug, Clone, Copy)]
pub struct Lucene90DocValuesFormat {
    skip_index_interval_size: i32,
}

impl Lucene90DocValuesFormat {
    /// Creates a new format instance with the default skip-index interval size.
    pub fn new() -> Self {
        Self::with_interval(DEFAULT_SKIP_INDEX_INTERVAL_SIZE)
    }

    /// Creates a new format instance with the given skip-index interval size.
    ///
    /// Equivalent to `Lucene90DocValuesFormat(int)`
    /// (`Lucene90DocValuesFormat.java:152-159`).
    ///
    /// # Panics
    ///
    /// With Java's `IllegalArgumentException` (its class and message, as the
    /// panic text) when `skip_index_interval_size` is less than 2.
    pub fn with_interval(skip_index_interval_size: i32) -> Self {
        if skip_index_interval_size < 2 {
            panic!(
                "java.lang.IllegalArgumentException: skipIndexIntervalSize must be > 1, got [{skip_index_interval_size}]"
            );
        }
        Self {
            skip_index_interval_size,
        }
    }
}

impl Default for Lucene90DocValuesFormat {
    fn default() -> Self {
        Self::new()
    }
}

impl DocValuesFormat for Lucene90DocValuesFormat {
    fn name(&self) -> &str {
        "Lucene90"
    }

    fn fields_consumer<'a>(
        &self,
        state: &SegmentWriteState<'a>,
    ) -> Result<Box<dyn DocValuesConsumer + 'a>> {
        Ok(Box::new(Lucene90DocValuesConsumer::new(
            state,
            self.skip_index_interval_size,
        )?))
    }

    fn fields_producer<'a>(
        &self,
        state: &SegmentReadState<'a>,
    ) -> Result<Box<dyn DocValuesProducer>> {
        Ok(Box::new(Lucene90DocValuesProducer::new(state)?))
    }
}

// -----------------------------------------------------------------------------
// Consumer
// -----------------------------------------------------------------------------

/// Writer for [`Lucene90DocValuesFormat`].
///
/// The four outputs are opened in the segment's directory by the constructor
/// and written as each field arrives, as Java's are
/// (`Lucene90DocValuesConsumer.java:73-137`).
pub struct Lucene90DocValuesConsumer<'a> {
    data: Box<dyn IndexOutput>,
    meta: Box<dyn IndexOutput>,
    skip_index: Box<dyn IndexOutput>,
    /// The `.dvp` file, which takes the `IndexedDISI` of every sparse field. It
    /// is always created: without a sparse field it holds only its header and
    /// its footer.
    disi_data: Box<dyn IndexOutput>,
    /// Set once [`close`](DocValuesConsumer::close) ran: Java nulls the four
    /// outputs (`:162`), so a second close does nothing.
    closed: bool,
    /// Scratch buffer for the terms dictionary, reused across every field of
    /// the segment that writes one.
    ///
    /// Equivalent to the field `termsDictBuffer`
    /// (`Lucene90DocValuesConsumer.java:69`), allocated once at `1 << 14`
    /// bytes in the constructor (`:85`) and grown in place by
    /// [`Self::maybe_grow_buffer`]. It is a field, and not a local of
    /// [`Self::add_terms_dict_values`], because Lucene makes it one: a second
    /// terms-dictionary field in the same segment starts from the length the
    /// first grew it to.
    terms_dict_buffer: Vec<u8>,
    max_doc: i32,
    #[allow(dead_code)]
    skip_index_interval_size: i32,
    _context: std::marker::PhantomData<&'a dyn IOContext>,
}

/// One interval of the doc-values skip index: the document range it covers and
/// the value range within it.
///
/// Equivalent to `Lucene90DocValuesConsumer.SkipAccumulator`. A range query can
/// skip a whole interval whose value range does not meet it, which is the
/// entire purpose of the `.dvs` file.
#[derive(Debug, Clone)]
struct SkipAccumulator {
    min_doc_id: i32,
    max_doc_id: i32,
    doc_count: i32,
    min_value: i64,
    max_value: i64,
}

impl SkipAccumulator {
    /// Starts an interval at `doc_id`.
    fn new(doc_id: i32) -> Self {
        Self {
            min_doc_id: doc_id,
            max_doc_id: doc_id,
            doc_count: 0,
            min_value: i64::MAX,
            max_value: i64::MIN,
        }
    }

    /// Returns whether this interval is full.
    ///
    /// Equivalent to `SkipAccumulator.isDone(int, int, long, int)`. Past the
    /// interval size the accumulator keeps taking documents while doing so
    /// costs nothing: while the next document is single-valued, holds the one
    /// value this interval already holds, and continues it without a gap. Such
    /// documents narrow no range, so splitting on them would only add intervals
    /// a query still has to read.
    fn is_done(
        &self,
        skip_index_interval_size: i32,
        value_count: i32,
        next_value: i64,
        next_doc: i32,
    ) -> bool {
        if self.doc_count < skip_index_interval_size {
            return false;
        }
        value_count > 1
            || self.min_value != self.max_value
            || self.min_value != next_value
            || self.doc_count != next_doc - self.min_doc_id
    }

    /// Widens the value range by one value.
    ///
    /// Equivalent to `SkipAccumulator.accumulate(long)`.
    fn accumulate(&mut self, value: i64) {
        self.min_value = self.min_value.min(value);
        self.max_value = self.max_value.max(value);
    }

    /// Widens this interval to cover another one.
    ///
    /// Equivalent to `SkipAccumulator.accumulate(SkipAccumulator)`.
    fn accumulate_other(&mut self, other: &Self) {
        debug_assert!(self.min_doc_id <= other.min_doc_id && self.max_doc_id < other.max_doc_id);
        self.max_doc_id = other.max_doc_id;
        self.min_value = self.min_value.min(other.min_value);
        self.max_value = self.max_value.max(other.max_value);
        self.doc_count += other.doc_count;
    }

    /// Extends this interval to `doc_id`.
    ///
    /// Equivalent to `SkipAccumulator.nextDoc(int)`.
    fn next_doc(&mut self, doc_id: i32) {
        self.max_doc_id = doc_id;
        self.doc_count += 1;
    }

    /// Merges `length` consecutive intervals into one.
    ///
    /// Equivalent to `SkipAccumulator.merge(List, int, int)`, which is how a
    /// higher level of the skip index is built out of the level below it.
    fn merge(list: &[Self], index: usize, length: usize) -> Self {
        let mut acc = Self::new(list[index].min_doc_id);
        for i in 0..length {
            acc.accumulate_other(&list[index + i]);
        }
        acc
    }
}

/// Builds the level above `accumulators` by merging every group of
/// `1 << SKIP_INDEX_LEVEL_SHIFT` intervals.
///
/// Equivalent to `Lucene90DocValuesConsumer.buildLevel(List)`. A trailing group
/// that is not full is dropped: a partial interval at a higher level would
/// claim to cover documents the level below still has to be read for.
fn build_level(accumulators: &[SkipAccumulator]) -> Vec<SkipAccumulator> {
    let level_size = 1usize << SKIP_INDEX_LEVEL_SHIFT;
    let mut collector = Vec::new();
    if accumulators.len() < level_size {
        return collector;
    }
    let mut i = 0usize;
    while i + level_size <= accumulators.len() {
        collector.push(SkipAccumulator::merge(accumulators, i, level_size));
        i += level_size;
    }
    collector
}

/// Returns how many levels the interval at `index` starts.
///
/// Equivalent to `Lucene90DocValuesConsumer.getLevels(int, int)`. An interval
/// starts a level only where its index is aligned to that level's span and
/// enough intervals remain to fill it, which is what lets a reader skip a whole
/// level by reading one entry.
fn get_levels(index: usize, size: usize) -> usize {
    if (index as u32).trailing_zeros() >= SKIP_INDEX_LEVEL_SHIFT as u32 {
        let left = size - index;
        for level in (1..SKIP_INDEX_MAX_LEVEL).rev() {
            let number_intervals = 1usize << (SKIP_INDEX_LEVEL_SHIFT as usize * level);
            if left >= number_intervals && index.is_multiple_of(number_intervals) {
                return level + 1;
            }
        }
    }
    1
}

impl fmt::Debug for Lucene90DocValuesConsumer<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lucene90DocValuesConsumer")
            .field("max_doc", &self.max_doc)
            .finish_non_exhaustive()
    }
}

impl Lucene90DocValuesConsumer<'_> {
    /// Writes one field's skip index: the value range of every interval, at
    /// every level.
    ///
    /// Equivalent to `Lucene90DocValuesConsumer.writeSkipIndex(FieldInfo, DocValuesProducer)`.
    /// The metadata entry that follows records where the index starts, how long
    /// it is, and the field's global range — which is what lets a query decide
    /// in one read whether the field can match at all.
    ///
    /// # Errors
    ///
    /// Propagates whatever reading the values or writing the index raises.
    fn write_skip_index(
        &mut self,
        field: &FieldInfo,
        values_producer: &dyn DocValuesProducer,
    ) -> Result<()> {
        debug_assert_ne!(
            field.doc_values_skip_index_type,
            crate::index::DocValuesSkipIndexType::NONE
        );
        let start = self.skip_index.file_pointer();
        let mut values =
            crate::codecs::doc_values::non_null(values_producer.get_sorted_numeric(field)?, field)?;
        let mut global_max_value = i64::MIN;
        let mut global_min_value = i64::MAX;
        let mut global_doc_count = 0i32;
        let mut global_max_value_count = 0i32;
        let mut max_doc_id = -1i32;
        // Java's `accumulator` is the last element of `accumulators` (the same
        // object, `Lucene90DocValuesConsumer.java:305-333`): `open` says
        // whether it is non-null, and the open interval is widened in place
        // as the last element of the list.
        let mut accumulators: Vec<SkipAccumulator> = Vec::new();
        let mut open = false;
        let max_accumulators =
            1usize << (SKIP_INDEX_LEVEL_SHIFT as usize * (SKIP_INDEX_MAX_LEVEL - 1));

        let mut doc = values.next_doc()?;
        while doc != NO_MORE_DOCS {
            let value_count = values.doc_value_count()?;
            let first_value = values.next_value()?;
            global_max_value_count = global_max_value_count.max(value_count);
            if open {
                let acc = accumulators
                    .last()
                    .expect("INVARIANT: the open accumulator is the last element");
                if acc.is_done(self.skip_index_interval_size, value_count, first_value, doc) {
                    global_max_value = global_max_value.max(acc.max_value);
                    global_min_value = global_min_value.min(acc.min_value);
                    global_doc_count += acc.doc_count;
                    max_doc_id = acc.max_doc_id;
                    open = false;
                    if accumulators.len() == max_accumulators {
                        self.write_levels(&accumulators)?;
                        accumulators.clear();
                    }
                }
            }
            if !open {
                accumulators.push(SkipAccumulator::new(doc));
                open = true;
            }
            let acc = accumulators
                .last_mut()
                .expect("INVARIANT: an accumulator was just opened if there was none");
            acc.next_doc(doc);
            acc.accumulate(first_value);
            for _ in 1..value_count {
                let value = values.next_value()?;
                acc.accumulate(value);
            }
            doc = values.next_doc()?;
        }

        if let Some(acc) = accumulators.last() {
            global_max_value = global_max_value.max(acc.max_value);
            global_min_value = global_min_value.min(acc.min_value);
            global_doc_count += acc.doc_count;
            max_doc_id = acc.max_doc_id;
        }
        if !accumulators.is_empty() {
            self.write_levels(&accumulators)?;
        }

        self.meta.write_long(start)?;
        self.meta
            .write_long(self.skip_index.file_pointer() - start)?;
        debug_assert!(global_doc_count == 0 || global_max_value >= global_min_value);
        self.meta.write_long(global_max_value)?;
        self.meta.write_long(global_min_value)?;
        debug_assert!(global_doc_count <= max_doc_id + 1);
        self.meta.write_int(global_doc_count)?;
        self.meta.write_int(max_doc_id)?;
        self.meta.write_int(global_max_value_count)?;
        Ok(())
    }

    /// Writes every interval, each preceded by the number of levels it starts.
    ///
    /// Equivalent to `Lucene90DocValuesConsumer.writeLevels(List)`. The levels
    /// of one interval are written from the highest down, so a reader that
    /// skips at the top level never has to read the lower ones.
    fn write_levels(&mut self, accumulators: &[SkipAccumulator]) -> Result<()> {
        let mut levels: Vec<Vec<SkipAccumulator>> = Vec::with_capacity(SKIP_INDEX_MAX_LEVEL);
        levels.push(accumulators.to_vec());
        for i in 0..SKIP_INDEX_MAX_LEVEL - 1 {
            let next = build_level(&levels[i]);
            levels.push(next);
        }
        let total_accumulators = accumulators.len();
        for index in 0..total_accumulators {
            let level_count = get_levels(index, total_accumulators);
            self.skip_index.write_byte(level_count as u8)?;
            for level in (0..level_count).rev() {
                let accumulator =
                    &levels[level][index >> (SKIP_INDEX_LEVEL_SHIFT as usize * level)];
                self.skip_index.write_int(accumulator.max_doc_id)?;
                self.skip_index.write_int(accumulator.min_doc_id)?;
                self.skip_index.write_long(accumulator.max_value)?;
                self.skip_index.write_long(accumulator.min_value)?;
                self.skip_index.write_int(accumulator.doc_count)?;
            }
        }
        Ok(())
    }
}

impl<'a> Lucene90DocValuesConsumer<'a> {
    /// Equivalent to `Lucene90DocValuesConsumer(SegmentWriteState, int,
    /// String, String, String, String, String, String, String, String)`
    /// (`Lucene90DocValuesConsumer.java:73-137`): when it fails,
    /// `IOUtils.closeWhileHandlingException(this)` runs `close()` over the
    /// outputs created so far.
    fn new(state: &SegmentWriteState<'a>, skip_index_interval_size: i32) -> Result<Self> {
        let mut data: Option<Box<dyn IndexOutput>> = None;
        let mut meta: Option<Box<dyn IndexOutput>> = None;
        let mut skip_index: Option<Box<dyn IndexOutput>> = None;
        let mut disi_data: Option<Box<dyn IndexOutput>> = None;
        let opened = IOUtils::try_block(|| -> Result<i32> {
            let data_name = segment_file_name(
                &state.segment_info.name,
                &state.segment_suffix,
                DATA_EXTENSION,
            );
            let data = data.insert(state.directory.create_output(&data_name, state.context)?);
            write_index_header(
                data.as_mut(),
                DATA_CODEC,
                VERSION_CURRENT,
                &state.segment_info.id(),
                &state.segment_suffix,
            )?;

            let meta_name = segment_file_name(
                &state.segment_info.name,
                &state.segment_suffix,
                META_EXTENSION,
            );
            let meta = meta.insert(state.directory.create_output(&meta_name, state.context)?);
            write_index_header(
                meta.as_mut(),
                META_CODEC,
                VERSION_CURRENT,
                &state.segment_info.id(),
                &state.segment_suffix,
            )?;

            let skip_name = segment_file_name(
                &state.segment_info.name,
                &state.segment_suffix,
                SKIP_INDEX_EXTENSION,
            );
            let skip_index =
                skip_index.insert(state.directory.create_output(&skip_name, state.context)?);
            write_index_header(
                skip_index.as_mut(),
                SKIP_INDEX_CODEC,
                VERSION_CURRENT,
                &state.segment_info.id(),
                &state.segment_suffix,
            )?;

            let disi_name = segment_file_name(
                &state.segment_info.name,
                &state.segment_suffix,
                DISI_EXTENSION,
            );
            let disi_data =
                disi_data.insert(state.directory.create_output(&disi_name, state.context)?);
            write_index_header(
                disi_data.as_mut(),
                DISI_CODEC,
                VERSION_CURRENT,
                &state.segment_info.id(),
                &state.segment_suffix,
            )?;
            state.segment_info.max_doc()
        });
        let max_doc = match opened {
            Ok(max_doc) => max_doc,
            Err(error) => {
                // `IOUtils.closeWhileHandlingException(this)`
                // (`Lucene90DocValuesConsumer.java:131-135`).
                IOUtils::close_while_handling_exception([Some(|| {
                    Self::close_outputs(
                        data.as_mut(),
                        meta.as_mut(),
                        skip_index.as_mut(),
                        disi_data.as_mut(),
                    )
                })])?;
                return Err(error.rethrow());
            }
        };
        let expect = "INVARIANT: the constructor created every output";

        Ok(Self {
            data: data.expect(expect),
            meta: meta.expect(expect),
            skip_index: skip_index.expect(expect),
            disi_data: disi_data.expect(expect),
            // `this.termsDictBuffer = new byte[1 << 14]`,
            // `Lucene90DocValuesConsumer.java:85`. A Java array of that length
            // is zero-filled and *has* that length; a `Vec::with_capacity`
            // would have length zero, which would make every growth test in
            // `maybe_grow_buffer` compare against nothing.
            terms_dict_buffer: vec![0u8; 1 << 14],
            max_doc,
            skip_index_interval_size,
            closed: false,
            _context: std::marker::PhantomData,
        })
    }
}

/// The statistics `writeValues` gathers in its second pass over the values
/// (`Lucene90DocValuesConsumer.java:411-462`).
#[derive(Debug, Clone)]
struct NumericStats {
    /// `numDocsWithValue`.
    num_docs_with_value: i32,
    /// `minMax.numValues`.
    num_values: i64,
    min: i64,
    max: i64,
    gcd: i64,
    unique_values: Option<Vec<i64>>,
    do_blocks: bool,
}

impl NumericStats {
    /// The statistics pass of `writeValues`
    /// (`Lucene90DocValuesConsumer.java:411-462`) over a fresh iterator: the
    /// GCD of the deltas from `first_value`, the global and per-block bit
    /// budgets, and the unique values up to 256 of them.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`] with Java's messages when
    /// ordinals do not start at zero or share a GCD other than one
    /// (`Lucene90DocValuesConsumer.java:450-459`), and propagates whatever
    /// reading the values raises.
    fn compute(
        values: &mut dyn SortedNumericDocValues,
        first_value: i64,
        ords: bool,
    ) -> Result<Self> {
        let mut num_docs_with_value = 0i32;
        let mut min_max = MinMaxTracker::new();
        let mut block_min_max = MinMaxTracker::new();
        let mut gcd = 0i64;
        let mut unique = if ords { None } else { Some(HashSet::new()) };

        let mut doc = values.next_doc()?;
        while doc != NO_MORE_DOCS {
            let count = values.doc_value_count()?;
            for _ in 0..count {
                let v = values.next_value()?;
                // Ordinals take the same GCD computation as any other value;
                // Java only checks the result afterwards.
                if gcd != 1 {
                    if !(i64::MIN / 2..=i64::MAX / 2).contains(&v) {
                        // In that case `v - minValue` might overflow and make
                        // the GCD computation return wrong results.
                        gcd = 1;
                    } else {
                        gcd = MathUtil::gcd(gcd, v - first_value);
                    }
                }

                block_min_max.update(v);
                if block_min_max.num_values == NUMERIC_BLOCK_SIZE as i64 {
                    min_max.update_from(&block_min_max);
                    block_min_max.next_block();
                }

                if let Some(ref mut set) = unique {
                    if set.insert(v) && set.len() > 256 {
                        unique = None;
                    }
                }
            }
            num_docs_with_value += 1;
            doc = values.next_doc()?;
        }

        min_max.update_from(&block_min_max);
        min_max.finish();
        block_min_max.finish();

        if ords && min_max.num_values > 0 {
            if min_max.min != 0 {
                return Err(LuceneError::illegal_state(format!(
                    "The min value for ordinals should always be 0, got {}",
                    min_max.min
                )));
            }
            if min_max.max != 0 && gcd != 1 {
                return Err(LuceneError::illegal_state(format!(
                    "GCD compression should never be used on ordinals, found gcd={gcd}"
                )));
            }
        }
        debug_assert!(block_min_max.space_in_bits <= min_max.space_in_bits);

        let unique_values = unique.map(|set| {
            let mut vec: Vec<i64> = set.into_iter().collect();
            vec.sort_unstable();
            vec
        });

        // "We do blocks if that appears to save 10+% storage"
        // (`Lucene90DocValuesConsumer.java:508-510`). `writeValues` only
        // consults it once the unique-value table has been ruled out.
        let do_blocks = min_max.space_in_bits > 0
            && (block_min_max.space_in_bits as f64 / min_max.space_in_bits as f64) <= 0.9;

        Ok(Self {
            num_docs_with_value,
            num_values: min_max.num_values,
            min: min_max.min,
            max: min_max.max,
            gcd,
            unique_values,
            do_blocks,
        })
    }
}

/// Tracks the bounds of a run of values and the packed bits they need.
///
/// Equivalent to `Lucene90DocValuesConsumer.MinMaxTracker`
/// (`Lucene90DocValuesConsumer.java:198-238`): `spaceInBits` accumulates over
/// every [`finish`](Self::finish), and [`reset`](Self::reset) leaves it alone,
/// so the per-block tracker ends up holding the sum over all blocks.
#[derive(Debug)]
struct MinMaxTracker {
    min: i64,
    max: i64,
    num_values: i64,
    space_in_bits: i64,
}

impl MinMaxTracker {
    fn new() -> Self {
        Self {
            min: i64::MAX,
            max: i64::MIN,
            num_values: 0,
            space_in_bits: 0,
        }
    }

    /// `reset()`: the bounds and the count, never the space.
    fn reset(&mut self) {
        self.min = i64::MAX;
        self.max = i64::MIN;
        self.num_values = 0;
    }

    /// `update(long)`.
    fn update(&mut self, v: i64) {
        self.min = self.min.min(v);
        self.max = self.max.max(v);
        self.num_values += 1;
    }

    /// `update(MinMaxTracker)`.
    fn update_from(&mut self, other: &Self) {
        self.min = self.min.min(other.min);
        self.max = self.max.max(other.max);
        self.num_values += other.num_values;
    }

    /// `finish()`: adds the bits of the current run. Java's `max - min`
    /// wraps for a range wider than `Long.MAX_VALUE`, and
    /// `unsignedBitsRequired` then answers 64.
    fn finish(&mut self) {
        if self.max > self.min {
            // `spaceInBits += bitsRequired * numValues`, in Java's wrapping `long`.
            self.space_in_bits = self.space_in_bits.wrapping_add(
                i64::from(DirectWriter::unsigned_bits_required(
                    self.max.wrapping_sub(self.min),
                ))
                .wrapping_mul(self.num_values),
            );
        }
    }

    /// `nextBlock()`.
    fn next_block(&mut self) {
        self.finish();
        self.reset();
    }
}

impl<'a> Lucene90DocValuesConsumer<'a> {
    /// Writes the docs-with-field entry of a field that `num_docs_with_field`
    /// documents have: `-2` for none, `-1` for all, otherwise the
    /// `IndexedDISI` bit set of a fresh iterator over the documents
    /// (`Lucene90DocValuesConsumer.java:466-479, 652-665`).
    ///
    /// PERF: the documents are streamed from `docs`, a new iterator of the
    /// producer, as Java's `IndexedDISI.writeBitSet(valuesProducer.get…(field),
    /// …)` streams them; no copy of the document list is kept.
    fn write_docs_with_field(
        &mut self,
        num_docs_with_field: i32,
        docs: impl FnOnce() -> Result<Box<dyn DocIdSetIterator>>,
    ) -> Result<()> {
        if num_docs_with_field == 0 {
            // meta[-2, 0]: No documents with values
            self.meta.write_long(-2)?; // docsWithFieldOffset
            self.meta.write_long(0)?; // docsWithFieldLength
            self.meta.write_short(-1)?; // jumpTableEntryCount
            self.meta.write_byte(-1i8 as u8)?; // denseRankPower
        } else if num_docs_with_field == self.max_doc {
            // meta[-1, 0]: All documents have values
            self.meta.write_long(-1)?; // docsWithFieldOffset
            self.meta.write_long(0)?; // docsWithFieldLength
            self.meta.write_short(-1)?; // jumpTableEntryCount
            self.meta.write_byte(-1i8 as u8)?; // denseRankPower
        } else {
            // meta[disi.offset, disi.length]: IndexedDISI region in .dvp for
            // documents with values
            self.write_disi(docs()?.as_mut())?;
        }
        Ok(())
    }

    /// Writes a sparse field's `IndexedDISI` to the `.dvp` file and records its
    /// offset, length and shape in the metadata.
    ///
    /// Equivalent to the private
    /// `Lucene90DocValuesConsumer.writeDISI(DocIdSetIterator)`.
    fn write_disi(&mut self, values: &mut dyn DocIdSetIterator) -> Result<()> {
        let offset = self.disi_data.file_pointer();
        self.meta.write_long(offset)?; // docsWithFieldOffset (into .dvp)
        let jump_table_entry_count =
            write_bit_set(values, self.disi_data.as_mut(), DEFAULT_DENSE_RANK_POWER)?;
        // docsWithFieldLength (region in .dvp)
        self.meta
            .write_long(self.disi_data.file_pointer() - offset)?;
        self.meta.write_short(jump_table_entry_count)?;
        self.meta.write_byte(DEFAULT_DENSE_RANK_POWER as u8)?;
        Ok(())
    }

    /// Writes the values of a numeric, sorted-numeric or ordinal field and
    /// returns `(numDocsWithValue, numValues)`.
    ///
    /// Equivalent to `Lucene90DocValuesConsumer.writeValues(FieldInfo,
    /// DocValuesProducer, boolean)` (`Lucene90DocValuesConsumer.java:402-542`).
    /// PERF: like Java, it streams the producer once per pass — the first
    /// value, the statistics, the docs-with-field bit set and the values —
    /// instead of holding every document and value of the field in memory
    /// for the whole write.
    ///
    /// # Errors
    ///
    /// Returns the ordinal checks of [`NumericStats::compute`] and propagates
    /// whatever reading the values or writing the outputs raises.
    fn write_values(
        &mut self,
        field: &FieldInfo,
        values_producer: &dyn DocValuesProducer,
        ords: bool,
    ) -> Result<(i32, i64)> {
        // `firstValue` is the first value of the first document, or `0` when
        // no document has one (`Lucene90DocValuesConsumer.java:404-410`). A
        // field whose every value belongs to a deleted document has none left
        // after a merge; the trackers then keep their initial bounds and the
        // `gcd` its initial `0`, and the values are written as they are.
        let first_value = {
            let mut values = crate::codecs::doc_values::non_null(
                values_producer.get_sorted_numeric(field)?,
                field,
            )?;
            if values.next_doc()? != NO_MORE_DOCS {
                values.next_value()?
            } else {
                0
            }
        };
        let mut stats = {
            let mut values = crate::codecs::doc_values::non_null(
                values_producer.get_sorted_numeric(field)?,
                field,
            )?;
            NumericStats::compute(values.as_mut(), first_value, ords)?
        };
        let num_docs_with_value = stats.num_docs_with_value;
        let num_values = stats.num_values;

        self.write_docs_with_field(num_docs_with_value, || {
            let values: Box<dyn DocIdSetIterator> = crate::codecs::doc_values::non_null(
                values_producer.get_sorted_numeric(field)?,
                field,
            )?;
            Ok(values)
        })?;

        self.meta.write_long(num_values)?;

        let mut min = stats.min;
        let mut gcd = stats.gcd;

        // Java's control flow: the unique-value table is only used when it is
        // strictly cheaper than direct packing; otherwise the table is
        // discarded (`uniqueValues = null`) and the values fall through to the
        // doBlocks / single-block path, which includes the `min = 0`
        // normalization that keeps small positive ranges at their natural bit
        // width. The fall-through must apply the same normalization — skipping
        // it writes a different `min` than Lucene for ranges like 1..=11.
        let (num_bits_per_value, table_size, table, encode) = if num_values == 0
            || stats.min >= stats.max
        {
            (0u8, -1i32, None, None)
        } else if let Some(unique) = stats.unique_values.take_if(|u| {
            DirectWriter::unsigned_bits_required((u.len() as i64) - 1)
                < DirectWriter::unsigned_bits_required(
                    stats.max.wrapping_sub(stats.min) / stats.gcd,
                )
        }) {
            let bits = DirectWriter::unsigned_bits_required((unique.len() as i64) - 1) as u8;
            let mut encode = HashMap::with_capacity(unique.len());
            for (i, &v) in unique.iter().enumerate() {
                encode.insert(v, i as i64);
            }
            min = 0;
            gcd = 1;
            (bits, unique.len() as i32, Some(unique), Some(encode))
        } else {
            let direct_bits =
                DirectWriter::unsigned_bits_required(stats.max.wrapping_sub(stats.min) / stats.gcd);
            if stats.do_blocks {
                (0xFFu8, -2 - NUMERIC_BLOCK_SHIFT, None, None)
            } else {
                let single_bits = direct_bits;
                if gcd == 1
                    && min > 0
                    && DirectWriter::unsigned_bits_required(stats.max) == single_bits
                {
                    min = 0;
                }
                (single_bits as u8, -1, None, None)
            }
        };

        self.meta.write_int(table_size)?;
        if let Some(ref table) = table {
            for &v in table {
                self.meta.write_long(v)?;
            }
        }
        self.meta.write_byte(num_bits_per_value)?;
        self.meta.write_long(min)?;
        self.meta.write_long(gcd)?;
        let value_offset = self.data.file_pointer();
        self.meta.write_long(value_offset)?;

        let jump_table_offset = if num_values == 0 || num_bits_per_value == 0 {
            -1i64
        } else if num_bits_per_value == 0xFF {
            let mut values = crate::codecs::doc_values::non_null(
                values_producer.get_sorted_numeric(field)?,
                field,
            )?;
            self.write_values_multiple_blocks(values.as_mut(), gcd)?
        } else {
            let mut values = crate::codecs::doc_values::non_null(
                values_producer.get_sorted_numeric(field)?,
                field,
            )?;
            self.write_values_single_block(
                values.as_mut(),
                num_values,
                num_bits_per_value as i32,
                min,
                gcd,
                encode.as_ref(),
            )?
        };

        let values_length = self.data.file_pointer() - value_offset;
        self.meta.write_long(values_length)?;
        self.meta.write_long(jump_table_offset)?;

        Ok((num_docs_with_value, num_values))
    }

    /// `writeValuesSingleBlock` (`Lucene90DocValuesConsumer.java:544-564`),
    /// over a fresh iterator of the field.
    fn write_values_single_block(
        &mut self,
        values: &mut dyn SortedNumericDocValues,
        num_values: i64,
        num_bits_per_value: i32,
        min: i64,
        gcd: i64,
        encode: Option<&HashMap<i64, i64>>,
    ) -> Result<i64> {
        let mut writer = DirectWriter::new(self.data.as_mut(), num_values, num_bits_per_value)?;
        let mut doc = values.next_doc()?;
        while doc != NO_MORE_DOCS {
            let count = values.doc_value_count()?;
            for _ in 0..count {
                let v = values.next_value()?;
                let encoded = if let Some(map) = encode {
                    *map.get(&v).expect("value not in table")
                } else {
                    v.wrapping_sub(min) / gcd
                };
                writer.add(encoded)?;
            }
            doc = values.next_doc()?;
        }
        writer.finish()?;
        Ok(-1)
    }

    /// `writeValuesMultipleBlocks` (`Lucene90DocValuesConsumer.java:567-598`),
    /// over a fresh iterator of the field; returns the offset of the jump
    /// table.
    fn write_values_multiple_blocks(
        &mut self,
        values: &mut dyn SortedNumericDocValues,
        gcd: i64,
    ) -> Result<i64> {
        let mut offsets: Vec<i64> = Vec::new();
        let mut buffer = vec![0i64; NUMERIC_BLOCK_SIZE];
        let mut encode_buffer = ByteBuffersDataOutput::new_resettable_instance();
        let mut up_to = 0;
        let mut doc = values.next_doc()?;
        while doc != NO_MORE_DOCS {
            let count = values.doc_value_count()?;
            for _ in 0..count {
                buffer[up_to] = values.next_value()?;
                up_to += 1;
                if up_to == NUMERIC_BLOCK_SIZE {
                    offsets.push(self.data.file_pointer());
                    self.write_block(&buffer[..NUMERIC_BLOCK_SIZE], gcd, &mut encode_buffer)?;
                    up_to = 0;
                }
            }
            doc = values.next_doc()?;
        }
        if up_to > 0 {
            offsets.push(self.data.file_pointer());
            self.write_block(&buffer[..up_to], gcd, &mut encode_buffer)?;
        }
        let offsets_origo = self.data.file_pointer();
        for &off in &offsets {
            self.data.write_long(off)?;
        }
        self.data.write_long(offsets_origo)?;
        Ok(offsets_origo)
    }

    fn write_block(
        &mut self,
        values: &[i64],
        gcd: i64,
        encode_buffer: &mut ByteBuffersDataOutput,
    ) -> Result<()> {
        debug_assert!(!values.is_empty());
        let mut min = values[0];
        let mut max = values[0];
        for &v in values.iter().skip(1) {
            // Java's `assert Math.floorMod(values[i] - min, gcd) == 0`
            // (`Lucene90DocValuesConsumer.java:607`), with its wrapping
            // subtraction: an assertion, so compiled out of release builds as
            // Java runs without `-ea`.
            debug_assert_eq!(v.wrapping_sub(min).rem_euclid(gcd), 0);
            min = min.min(v);
            max = max.max(v);
        }
        if min == max {
            self.data.write_byte(0)?;
            self.data.write_long(min)?;
        } else {
            let bits_per_value = DirectWriter::unsigned_bits_required(max.wrapping_sub(min) / gcd);
            encode_buffer.reset()?;
            debug_assert!(encode_buffer.size() == 0);
            let mut writer = DirectWriter::new(encode_buffer, values.len() as i64, bits_per_value)?;
            for &v in values {
                writer.add(v.wrapping_sub(min) / gcd)?;
            }
            writer.finish()?;
            self.data.write_byte(bits_per_value as u8)?;
            self.data.write_long(min)?;
            self.data.write_int(encode_buffer.size() as i32)?;
            encode_buffer.copy_to(self.data.as_mut())?;
        }
        Ok(())
    }

    /// Returns whether every document carries at most one value.
    ///
    /// A singleton view answers immediately; otherwise the whole set is scanned
    /// for a document with more than one value, which is what decides between
    /// the two `SORTED_SET` layouts.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while scanning the values.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene90.Lucene90DocValuesConsumer#isSingleValued`.
    fn is_single_valued(mut values: Box<dyn SortedSetDocValues>) -> Result<bool> {
        if values.is_singleton() {
            return Ok(true);
        }
        debug_assert_eq!(values.doc_id(), -1);
        let mut doc = values.next_doc()?;
        while doc != NO_MORE_DOCS {
            let doc_value_count = values.doc_value_count()?;
            debug_assert!(doc_value_count > 0);
            if doc_value_count > 1 {
                return Ok(false);
            }
            doc = values.next_doc()?;
        }
        Ok(true)
    }

    /// Writes one `SORTED` field: its ordinals laid out like a numeric field,
    /// followed by its terms dictionary.
    ///
    /// `add_type_byte` is set only by the sorted-set path, which prefixes the
    /// layout with a `0` byte saying the field turned out to be single-valued.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the values or writing the
    /// metadata and data files.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene90.Lucene90DocValuesConsumer#doAddSortedField`.
    fn do_add_sorted_field(
        &mut self,
        field: &FieldInfo,
        values_producer: &dyn DocValuesProducer,
        add_type_byte: bool,
    ) -> Result<()> {
        // Lucene wraps the sorted values in an `EmptyDocValuesProducer` whose
        // `getSortedNumeric` is the singleton view of their ordinals, and feeds
        // that to both the skip index and `writeValues`
        // (`Lucene90DocValuesConsumer.java:699-758`).
        let producer = SortedOrdinalsProducer {
            inner: values_producer,
        };
        if field.doc_values_skip_index_type != crate::index::DocValuesSkipIndexType::NONE {
            self.write_skip_index(field, &producer)?;
        }
        if add_type_byte {
            self.meta.write_byte(0u8)?; // multiValued (0 = singleValued)
        }
        // PERF: `writeValues(field, producer, true)` streams the ordinals
        // (`Lucene90DocValuesConsumer.java:758`).
        self.write_values(field, &producer, true)?;

        // `addTermsDict(DocValues.singleton(valuesProducer.getSorted(field)))`
        // (`Lucene90DocValuesConsumer.java:759`).
        let sorted =
            crate::codecs::doc_values::non_null(values_producer.get_sorted(field)?, field)?;
        let mut singleton = crate::index::doc_values::SingletonSortedSetDocValues::new(sorted)?;
        self.add_terms_dict_values(&mut singleton)?;
        Ok(())
    }

    /// Writes one `SORTED_NUMERIC` field: its values laid out like a numeric
    /// field, then the number of documents with a value and, when some document
    /// carries more than one, the monotonic addresses that delimit each
    /// document's run.
    ///
    /// `ords` is set only by the sorted-set path, which prefixes the layout
    /// with a `1` byte saying the field is multi-valued and whose values are
    /// ordinals rather than user values.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the values or writing the
    /// metadata and data files.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene90.Lucene90DocValuesConsumer#doAddSortedNumericField`.
    fn do_add_sorted_numeric_field(
        &mut self,
        field: &FieldInfo,
        values_producer: &dyn DocValuesProducer,
        ords: bool,
    ) -> Result<()> {
        if field.doc_values_skip_index_type != crate::index::DocValuesSkipIndexType::NONE {
            self.write_skip_index(field, values_producer)?;
        }
        if ords {
            self.meta.write_byte(1u8)?; // multiValued (1 = multiValued)
        }
        // PERF: streamed by `writeValues`, and the addresses below by one more
        // pass, as in Java (`Lucene90DocValuesConsumer.java:931, 947-954`).
        let (num_docs_with_field, num_values) = self.write_values(field, values_producer, ords)?;
        debug_assert!(num_values >= num_docs_with_field as i64);

        self.meta.write_int(num_docs_with_field)?;
        if num_values > num_docs_with_field as i64 {
            let start = self.data.file_pointer();
            self.meta.write_long(start)?;
            self.meta.write_v_int(DIRECT_MONOTONIC_BLOCK_SHIFT)?;

            let mut addresses_writer = DirectMonotonicWriter::new(
                self.meta.as_mut(),
                self.data.as_mut(),
                num_docs_with_field as i64 + 1,
                DIRECT_MONOTONIC_BLOCK_SHIFT,
            )?;
            let mut addr = 0i64;
            addresses_writer.add(addr)?;
            let mut values = crate::codecs::doc_values::non_null(
                values_producer.get_sorted_numeric(field)?,
                field,
            )?;
            let mut doc = values.next_doc()?;
            while doc != NO_MORE_DOCS {
                addr += values.doc_value_count()? as i64;
                addresses_writer.add(addr)?;
                doc = values.next_doc()?;
            }
            addresses_writer.finish()?;
            self.meta.write_long(self.data.file_pointer() - start)?;
        }
        Ok(())
    }

    /// Compresses one terms-dictionary block into the data file and returns its
    /// uncompressed length in bytes.
    ///
    /// The block's own first term is its LZ4 dictionary, so the compressed
    /// payload covers only the bytes written after it.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while writing to the data file.
    ///
    /// Divergence: Lucene reads `this.data` and `this.termsDictBuffer` from the
    /// instance (`Lucene90DocValuesConsumer.java:848-855`). Here the caller is
    /// holding a `DirectMonotonicWriter` that borrows `self.meta` for the whole
    /// terms-dictionary loop, so `&mut self` cannot be taken again; the data
    /// output and the buffer are passed explicitly instead. Nothing else
    /// changes: the same bytes are written in the same order.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene90.Lucene90DocValuesConsumer#compressAndGetTermsDictBlockLength`.
    fn compress_and_get_terms_dict_block_length(
        data: &mut dyn IndexOutput,
        terms_dict_buffer: &[u8],
        buffered_position: usize,
        dict_length: usize,
        ht: &mut FastCompressionHashTable,
    ) -> Result<usize> {
        let uncompressed_length = buffered_position - dict_length;
        data.write_v_int(uncompressed_length as i32)?;
        Lz4::compress_with_dictionary(
            terms_dict_buffer,
            0,
            dict_length,
            uncompressed_length,
            data,
            ht,
        )?;
        Ok(uncompressed_length)
    }

    /// Grows the terms-dictionary buffer when `term_length` more bytes would
    /// not fit into it.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene90.Lucene90DocValuesConsumer#maybeGrowBuffer`
    /// (`Lucene90DocValuesConsumer.java:857-864`). Java rebuilds the
    /// `ByteArrayDataOutput` over the new array at the position the old one had
    /// reached and returns it; here the array and the position are the two
    /// things the caller carries, and the view over them is built per write
    /// burst (see [`Self::write_buffered`]), so there is no output object to
    /// rebuild and only the array is touched.
    ///
    /// The test is spelled `pos + term_length + 1 >= original_length` where
    /// Java spells it `pos + termLength >= originalLength - 1`. The two are the
    /// same inequality over integers; Java may evaluate `originalLength - 1` on
    /// an empty array and get `-1` harmlessly, whereas the same subtraction on
    /// a `usize` would wrap.
    fn maybe_grow_buffer(terms_dict_buffer: &mut Vec<u8>, position: usize, term_length: usize) {
        let original_length = terms_dict_buffer.len();
        if position + term_length + 1 >= original_length {
            *terms_dict_buffer = ArrayUtil::grow(
                std::mem::take(terms_dict_buffer),
                original_length + term_length,
            );
        }
    }

    /// Writes into `terms_dict_buffer` at `position` through a
    /// [`ByteArrayDataOutput`], and returns the position the output reached.
    ///
    /// This is Lucene's `bufferedOutput` (`Lucene90DocValuesConsumer.java:785`):
    /// a `ByteArrayDataOutput` over the terms-dictionary array, positioned where
    /// the last write left off and limited by the array's length. Every write in
    /// [`Self::add_terms_dict_values`] goes through it, so the encoding — the
    /// `writeVInt` in particular — is the ported one and not a second copy of it.
    ///
    /// # Divergence: the view is rebuilt per burst instead of being held
    ///
    /// Java keeps one `ByteArrayDataOutput` alive across the whole loop while
    /// also reading `termsDictBuffer` directly, both to compress a finished
    /// block (`:853`) and to test its length before growing it (`:858`). Those
    /// are two live references to one array, one of them writing, which Rust
    /// forbids: a `ByteArrayDataOutput<'a>` holds `&'a mut [u8]` for as long as
    /// it lives, and nothing else may look at the array meanwhile. The array
    /// and the position are therefore what the loop carries, and the view is
    /// constructed around them for each burst of writes and dropped again —
    /// which is exactly the object Java rebuilds on every growth
    /// (`new ByteArrayDataOutput(termsDictBuffer, pos, termsDictBuffer.length - pos)`,
    /// `:861`), only built more often. It allocates nothing: the view is a
    /// slice reference and two indices.
    fn write_buffered<F>(terms_dict_buffer: &mut [u8], position: usize, write: F) -> Result<usize>
    where
        F: FnOnce(&mut ByteArrayDataOutput<'_>) -> Result<()>,
    {
        let limit = terms_dict_buffer.len();
        let mut buffered_output =
            ByteArrayDataOutput::with_range(terms_dict_buffer, position, limit - position);
        write(&mut buffered_output)?;
        Ok(buffered_output.position())
    }

    /// Writes the terms dictionary of a sorted or sorted-set field, then its
    /// reverse index.
    ///
    /// Equivalent to `Lucene90DocValuesConsumer.addTermsDict(SortedSetDocValues)`
    /// (`Lucene90DocValuesConsumer.java:762-846`): the terms are walked with
    /// `values.termsEnum()` (`:782`), so a merge reads the merged dictionary
    /// sequentially through `DocValuesConsumer.MergedTermsEnum`; the reverse
    /// index walks a second `termsEnum()` of the same values (`:882`).
    fn add_terms_dict_values(&mut self, values: &mut dyn SortedSetDocValues) -> Result<()> {
        let value_count = values.get_value_count()?;
        self.meta.write_v_long(value_count)?;
        self.meta.write_int(DIRECT_MONOTONIC_BLOCK_SHIFT)?;

        let num_blocks =
            (value_count + TERMS_DICT_BLOCK_LZ4_MASK as i64) >> TERMS_DICT_BLOCK_LZ4_SHIFT;
        let address_buffer = ByteBuffersDataOutput::new();
        let mut address_output =
            ByteBuffersIndexOutput::new(address_buffer, "terms_dict_address", "terms_dict_address");
        let mut writer = DirectMonotonicWriter::new(
            self.meta.as_mut(),
            &mut address_output,
            num_blocks,
            DIRECT_MONOTONIC_BLOCK_SHIFT,
        )?;

        let mut previous = BytesRefBuilder::new();
        let start = self.data.file_pointer();
        let mut max_length = 0i32;
        let mut max_block_length = 0i32;
        let mut ht = FastCompressionHashTable::new();
        // Lucene's `bufferedOutput` is a `ByteArrayDataOutput` over
        // `termsDictBuffer` (`Lucene90DocValuesConsumer.java:785`). Here the
        // array is `self.terms_dict_buffer` and the output's position is
        // carried alongside it; `Self::write_buffered` builds the view for each
        // burst of writes. See its documentation for why it cannot be held.
        let terms_dict_buffer = &mut self.terms_dict_buffer;
        let mut buffered_position = 0usize;
        let mut dict_length = 0usize;

        let mut ord = 0i64;
        let mut iterator = values.terms_enum()?;
        while let Some(term) = iterator.next()? {
            if (ord as usize & TERMS_DICT_BLOCK_LZ4_MASK) == 0 {
                if ord != 0 {
                    // flush the previous block
                    let uncompressed_length = Self::compress_and_get_terms_dict_block_length(
                        self.data.as_mut(),
                        terms_dict_buffer,
                        buffered_position,
                        dict_length,
                        &mut ht,
                    )?;
                    max_block_length = max_block_length.max(uncompressed_length as i32);
                    // `bufferedOutput.reset(termsDictBuffer)` (`:795`): back to
                    // position 0 over the whole array, however long it has
                    // grown by now.
                    buffered_position = 0;
                }

                writer.add(self.data.file_pointer() - start)?;
                // Write the first term both to the index output, and to the buffer where we'll
                // use it as a dictionary for compression
                self.data.write_v_int(term.length as i32)?;
                self.data
                    .write_bytes(&term.bytes, term.offset, term.length)?;
                Self::maybe_grow_buffer(terms_dict_buffer, buffered_position, term.length);
                buffered_position =
                    Self::write_buffered(terms_dict_buffer, buffered_position, |out| {
                        out.write_bytes(&term.bytes, term.offset, term.length)
                    })?;
                dict_length = term.length;
            } else {
                // PERF: `StringHelper.bytesDifference(previous.get(), term)`
                // (`Lucene90DocValuesConsumer.java:807`) on the builder's own
                // buffer, not a clone of it per term.
                let prefix = StringHelper::bytes_difference(previous.get_ref(), term)? as usize;
                let suffix_length = term.length - prefix;
                debug_assert!(suffix_length > 0); // terms are unique
                                                  // Will write (suffixLength + 1 byte + 2 vint) bytes. Grow the buffer in need.
                Self::maybe_grow_buffer(terms_dict_buffer, buffered_position, suffix_length + 11);
                let prefix_clipped = prefix.min(15);
                let suffix_clipped = (suffix_length - 1).min(15);
                let b = (prefix_clipped | (suffix_clipped << 4)) as u8;
                buffered_position =
                    Self::write_buffered(terms_dict_buffer, buffered_position, |out| {
                        out.write_byte(b)?;
                        if prefix >= 15 {
                            out.write_v_int((prefix - 15) as i32)?;
                        }
                        if suffix_length >= 16 {
                            out.write_v_int((suffix_length - 16) as i32)?;
                        }
                        out.write_bytes(&term.bytes, term.offset + prefix, suffix_length)
                    })?;
            }
            max_length = max_length.max(term.length as i32);
            previous.copy_ref(term);
            ord += 1;
        }
        drop(iterator);
        // Compress and write out the last block
        if buffered_position > dict_length {
            let uncompressed_length = Self::compress_and_get_terms_dict_block_length(
                self.data.as_mut(),
                terms_dict_buffer,
                buffered_position,
                dict_length,
                &mut ht,
            )?;
            max_block_length = max_block_length.max(uncompressed_length as i32);
        }

        writer.finish()?;
        self.meta.write_int(max_length)?;
        self.meta.write_int(max_block_length)?;
        self.meta.write_long(start)?;
        self.meta.write_long(self.data.file_pointer() - start)?;

        let start = self.data.file_pointer();
        address_output.to_array_copy()?.iter().for_each(|&b| {
            let _ = self.data.write_byte(b);
        });
        self.meta.write_long(start)?;
        self.meta.write_long(self.data.file_pointer() - start)?;

        // Now write the reverse terms index
        self.write_terms_index_values(values)?;
        Ok(())
    }

    /// Writes the reverse terms index of a sorted or sorted-set field.
    ///
    /// Equivalent to `Lucene90DocValuesConsumer.writeTermsIndex(SortedSetDocValues)`
    /// (`Lucene90DocValuesConsumer.java:866-913`), walking `values.termsEnum()`
    /// (`:882`).
    fn write_terms_index_values(&mut self, values: &mut dyn SortedSetDocValues) -> Result<()> {
        let value_count = values.get_value_count()?;
        self.meta.write_int(TERMS_DICT_REVERSE_INDEX_SHIFT)?;
        let start = self.data.file_pointer();
        let num_blocks = 1
            + ((value_count + TERMS_DICT_REVERSE_INDEX_MASK as i64)
                >> TERMS_DICT_REVERSE_INDEX_SHIFT);
        let address_buffer = ByteBuffersDataOutput::new();
        let mut address_output = ByteBuffersIndexOutput::new(
            address_buffer,
            "terms_index_address",
            "terms_index_address",
        );
        let mut writer = DirectMonotonicWriter::new(
            self.meta.as_mut(),
            &mut address_output,
            num_blocks,
            DIRECT_MONOTONIC_BLOCK_SHIFT,
        )?;
        let mut iterator = values.terms_enum()?;
        let mut previous = BytesRefBuilder::new();
        let mut offset = 0i64;
        let mut ord = 0i64;
        while let Some(term) = iterator.next()? {
            if (ord as usize & TERMS_DICT_REVERSE_INDEX_MASK) == 0 {
                writer.add(offset)?;
                let sort_key_length = if ord == 0 {
                    0
                } else {
                    // PERF: `sortKeyLength(previous.get(), term)` (`:894`) on
                    // the builder's own buffer.
                    StringHelper::sort_key_length(previous.get_ref(), term)?
                };
                offset += sort_key_length as i64;
                self.data
                    .write_bytes(&term.bytes, term.offset, sort_key_length as usize)?;
            } else if (ord as usize & TERMS_DICT_REVERSE_INDEX_MASK)
                == TERMS_DICT_REVERSE_INDEX_MASK
            {
                previous.copy_ref(term);
            }
            ord += 1;
        }
        writer.add(offset)?;
        writer.finish()?;
        self.meta.write_long(start)?;
        self.meta.write_long(self.data.file_pointer() - start)?;
        let start = self.data.file_pointer();
        address_output.to_array_copy()?.iter().for_each(|&b| {
            let _ = self.data.write_byte(b);
        });
        self.meta.write_long(start)?;
        self.meta.write_long(self.data.file_pointer() - start)?;
        Ok(())
    }
}

impl<'a> DocValuesConsumer for Lucene90DocValuesConsumer<'a> {
    fn add_numeric_field(
        &mut self,
        field: &FieldInfo,
        values: &dyn DocValuesProducer,
    ) -> Result<()> {
        self.meta.write_int(field.number)?;
        self.meta.write_byte(TYPE_NUMERIC)?;
        // A numeric field is seen as a single-valued sorted-numeric one, the
        // shape both the skip index and `writeValues` read; Lucene writes the
        // skip index between the type byte and the values, and the reader
        // reads it in the same place (`Lucene90DocValuesConsumer.java:181-195`).
        let producer = SingletonNumericProducer { inner: values };
        if field.doc_values_skip_index_type != crate::index::DocValuesSkipIndexType::NONE {
            self.write_skip_index(field, &producer)?;
        }
        // PERF: streamed by `writeValues`, as in Java.
        self.write_values(field, &producer, false)?;
        Ok(())
    }

    fn add_binary_field(
        &mut self,
        field: &FieldInfo,
        values: &dyn DocValuesProducer,
    ) -> Result<()> {
        self.meta.write_int(field.number)?;
        self.meta.write_byte(TYPE_BINARY)?;

        // PERF: Java's three passes (`Lucene90DocValuesConsumer.java:631-690`):
        // the values are written as they are read, then the docs-with-field
        // bit set and the addresses are each streamed from a fresh iterator;
        // no copy of the field's documents or values is kept.
        let mut binary = crate::codecs::doc_values::non_null(values.get_binary(field)?, field)?;
        let start = self.data.file_pointer();
        self.meta.write_long(start)?; // dataOffset
        let mut num_docs_with_field = 0i32;
        let mut min_length = i32::MAX;
        let mut max_length = 0i32;
        let mut doc = binary.next_doc()?;
        while doc != NO_MORE_DOCS {
            num_docs_with_field += 1;
            let v = binary.binary_value()?;
            let length = v.length as i32;
            self.data.write_bytes(&v.bytes, v.offset, v.length)?;
            min_length = min_length.min(length);
            max_length = max_length.max(length);
            doc = binary.next_doc()?;
        }
        debug_assert!(num_docs_with_field <= self.max_doc);
        self.meta.write_long(self.data.file_pointer() - start)?; // dataLength

        self.write_docs_with_field(num_docs_with_field, || {
            let binary: Box<dyn DocIdSetIterator> =
                crate::codecs::doc_values::non_null(values.get_binary(field)?, field)?;
            Ok(binary)
        })?;

        self.meta.write_int(num_docs_with_field)?;
        self.meta.write_int(min_length)?;
        self.meta.write_int(max_length)?;
        if max_length > min_length {
            let start = self.data.file_pointer();
            self.meta.write_long(start)?;
            self.meta.write_v_int(DIRECT_MONOTONIC_BLOCK_SHIFT)?;
            let mut writer = DirectMonotonicWriter::new(
                self.meta.as_mut(),
                self.data.as_mut(),
                num_docs_with_field as i64 + 1,
                DIRECT_MONOTONIC_BLOCK_SHIFT,
            )?;
            let mut addr = 0i64;
            writer.add(addr)?;
            let mut binary = crate::codecs::doc_values::non_null(values.get_binary(field)?, field)?;
            let mut doc = binary.next_doc()?;
            while doc != NO_MORE_DOCS {
                addr += binary.binary_value()?.length as i64;
                writer.add(addr)?;
                doc = binary.next_doc()?;
            }
            writer.finish()?;
            self.meta.write_long(self.data.file_pointer() - start)?;
        }
        Ok(())
    }

    fn add_sorted_field(
        &mut self,
        field: &FieldInfo,
        values: &dyn DocValuesProducer,
    ) -> Result<()> {
        self.meta.write_int(field.number)?;
        self.meta.write_byte(TYPE_SORTED)?;
        self.do_add_sorted_field(field, values, false)
    }

    fn add_sorted_numeric_field(
        &mut self,
        field: &FieldInfo,
        values: &dyn DocValuesProducer,
    ) -> Result<()> {
        self.meta.write_int(field.number)?;
        self.meta.write_byte(TYPE_SORTED_NUMERIC)?;
        self.do_add_sorted_numeric_field(field, values, false)
    }

    fn add_sorted_set_field(
        &mut self,
        field: &FieldInfo,
        values: &dyn DocValuesProducer,
    ) -> Result<()> {
        self.meta.write_int(field.number)?;
        self.meta.write_byte(TYPE_SORTED_SET)?;

        // Java decides the layout with `isSingleValued`
        // (Lucene90DocValuesConsumer.java:959-973): a full scan of the sorted
        // set for any document carrying more than one value. The scan runs on
        // one iterator and both write paths below request fresh iterators, so
        // producers must return independent cursors per call.
        if Self::is_single_valued(crate::codecs::doc_values::non_null(
            values.get_sorted_set(field)?,
            field,
        )?)? {
            // Java's `doAddSortedField(field, ..., addTypeByte=true)` route:
            // meta byte 0, the minimum ord of every document laid out exactly
            // like `TYPE_SORTED`, then the terms dictionary
            // (Lucene90DocValuesConsumer.java:979-992).
            let producer = MinOrdinalOfSortedSetProducer { inner: values };
            return self.do_add_sorted_field(field, &producer, true);
        }

        // Multi-valued: Java's `doAddSortedNumericField(field, ..., ords=true)`
        // route (Lucene90DocValuesConsumer.java:996-1063).
        let producer = OrdinalsAsSortedNumericProducer { inner: values };
        self.do_add_sorted_numeric_field(field, &producer, true)?;

        // `addTermsDict(valuesProducer.getSortedSet(field))` (`:1065`).
        let mut sorted_set =
            crate::codecs::doc_values::non_null(values.get_sorted_set(field)?, field)?;
        self.add_terms_dict_values(sorted_set.as_mut())?;
        Ok(())
    }

    /// Equivalent to `Lucene90DocValuesConsumer.close()`
    /// (`Lucene90DocValuesConsumer.java:139-164`): the EOF marker and the four
    /// footers, then the outputs closed in Java's order.
    fn close(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        Self::close_outputs(
            Some(&mut self.data),
            Some(&mut self.meta),
            Some(&mut self.skip_index),
            Some(&mut self.disi_data),
        )
    }
}

impl Lucene90DocValuesConsumer<'_> {
    /// The body of `Lucene90DocValuesConsumer.close()`
    /// (`Lucene90DocValuesConsumer.java:139-178`) over the outputs that are
    /// not null: the EOF marker and the footers, then
    /// `IOUtils.close(data, meta, skipIndex, disiData)`, or
    /// `IOUtils.closeWhileHandlingException(data, meta, skipIndex, disiData)` when
    /// writing them failed.
    fn close_outputs(
        mut data: Option<&mut Box<dyn IndexOutput>>,
        mut meta: Option<&mut Box<dyn IndexOutput>>,
        mut skip_index: Option<&mut Box<dyn IndexOutput>>,
        mut disi_data: Option<&mut Box<dyn IndexOutput>>,
    ) -> Result<()> {
        let written = IOUtils::try_block(|| {
            if let Some(meta) = meta.as_deref_mut() {
                meta.write_int(-1)?; // write EOF marker
                write_footer(meta.as_mut())?; // write checksum
            }
            if let Some(data) = data.as_deref_mut() {
                write_footer(data.as_mut())?; // write checksum
            }
            if let Some(skip_index) = skip_index.as_deref_mut() {
                write_footer(skip_index.as_mut())?;
            }
            if let Some(disi_data) = disi_data.as_deref_mut() {
                write_footer(disi_data.as_mut())?; // write checksum
            }
            Ok(())
        });
        let closeables = [data, meta, skip_index, disi_data].map(|o| o.map(|o| move || o.close()));
        match written {
            Ok(()) => IOUtils::close(closeables),
            Err(error) => {
                IOUtils::close_while_handling_exception(closeables)?;
                Err(error.rethrow())
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Producer
// -----------------------------------------------------------------------------

/// Java's `new byte[length]`.
///
/// A negative length raises the JVM's `NegativeArraySizeException`, and a
/// length the heap cannot hold its `OutOfMemoryError` (`Java heap space`);
/// Rust would abort the process on the failed allocation instead, so the
/// allocation is first probed with `try_reserve_exact` and its failure raised
/// as that `OutOfMemoryError`.
///
/// The array itself is a zeroed allocation (`vec![0; length]`), whose pages
/// the kernel supplies untouched until they are written, as the JVM's zeroed
/// heap arrays are. Filling a reservation with `resize` instead writes every
/// byte, and a corrupt `maxLength` of up to 2 GiB sizes a buffer per binary
/// view of which the reads touch only the values they read.
fn new_byte_array(length: i32) -> Result<Vec<u8>> {
    if length < 0 {
        return Err(LuceneError::unchecked(
            "java.lang.NegativeArraySizeException",
            length.to_string(),
        ));
    }
    Vec::<u8>::new()
        .try_reserve_exact(length as usize)
        .map_err(|_| LuceneError::jvm_out_of_memory("Java heap space"))?;
    Ok(vec![0; length as usize])
}

/// The JVM's `ArrayIndexOutOfBoundsException` for `array[index]` on an array
/// of `length` elements: `Index <index> out of bounds for length <length>`.
fn array_index_out_of_bounds(index: i64, length: usize) -> LuceneError {
    LuceneError::unchecked(
        "java.lang.ArrayIndexOutOfBoundsException",
        format!("Index {index} out of bounds for length {length}"),
    )
}

/// Java's `array[index]` read on an `int[]`.
fn int_array_get(array: &[i32], index: i32) -> Result<i32> {
    usize::try_from(index)
        .ok()
        .and_then(|i| array.get(i).copied())
        .ok_or_else(|| array_index_out_of_bounds(i64::from(index), array.len()))
}

/// Java's `array[index]` slot on a `long[]`, for a store.
fn long_array_slot(array: &mut [i64], index: i32) -> Result<&mut i64> {
    let length = array.len();
    usize::try_from(index)
        .ok()
        .and_then(|i| array.get_mut(i))
        .ok_or_else(|| array_index_out_of_bounds(i64::from(index), length))
}

/// `throw new CorruptIndexException(message, in)`
/// (`CorruptIndexException.java:31-34`): the message followed by the input's
/// `toString()` as the resource description.
fn corrupt_in<T>(message: String, input: &dyn IndexInput) -> Result<T> {
    Err(LuceneError::corrupt_index(message, input.to_java_string()))
}

fn corrupt<T>(message: String) -> Result<T> {
    Err(LuceneError::from(LuceneErrorKind::corrupt_index_message(
        message,
    )))
}

/// The largest table `readNumeric` accepts, verbatim from
/// `Lucene90DocValuesProducer.java:395-397`.
const MAX_TABLE_SIZE: i32 = 256;

/// One `NUMERIC` metadata entry, exactly the fields `readNumeric` reads
/// (`Lucene90DocValuesProducer.java:372-402`). Nothing is decoded here: the
/// values stay in the file until an iterator asks for one.
#[derive(Debug, Clone)]
struct NumericEntry {
    docs_with_field_offset: i64,
    docs_with_field_length: i64,
    jump_table_entry_count: i16,
    dense_rank_power: i8,
    num_values: i64,
    table: Option<Vec<i64>>,
    /// `-1` unless the entry was written with per-block widths.
    block_shift: i32,
    bits_per_value: u8,
    min_value: i64,
    gcd: i64,
    values_offset: i64,
    values_length: i64,
    /// Where the per-block offsets start in the data file, `-1` without them.
    ///
    /// Equivalent to `NumericEntry.valueJumpTableOffset`.
    value_jump_table_offset: i64,
}

/// One `BINARY` metadata entry (`Lucene90DocValuesProducer.java:404-439`).
#[derive(Debug, Clone)]
struct BinaryEntry {
    data_offset: i64,
    data_length: i64,
    docs_with_field_offset: i64,
    docs_with_field_length: i64,
    jump_table_entry_count: i16,
    dense_rank_power: i8,
    num_docs_with_field: i32,
    min_length: i32,
    max_length: i32,
    addresses_offset: i64,
    addresses_meta: Option<Arc<DirectMonotonicMeta>>,
    addresses_length: i64,
}

/// One term dictionary's metadata (`Lucene90DocValuesProducer.java:469-490`).
///
/// Java also keeps `maxTermLength` and `maxBlockLength`, which only size its
/// scratch buffers; this port grows its buffers to each term and block.
#[derive(Debug, Clone)]
struct TermsDictEntry {
    terms_dict_size: i64,
    terms_addresses_meta: Arc<DirectMonotonicMeta>,
    terms_data_offset: i64,
    terms_data_length: i64,
    terms_addresses_offset: i64,
    terms_addresses_length: i64,
    terms_dict_index_shift: i32,
    terms_index_addresses_meta: Arc<DirectMonotonicMeta>,
    terms_index_offset: i64,
    terms_index_length: i64,
    terms_index_addresses_offset: i64,
    terms_index_addresses_length: i64,
    /// `maxTermLength`: the size of the enum's term buffer.
    max_term_length: i32,
    /// `maxBlockLength`: with `maxTermLength`, the size of its block buffer.
    max_block_length: i32,
}

#[derive(Debug, Clone)]
struct SortedEntry {
    ords: NumericEntry,
    terms_dict: TermsDictEntry,
}

/// A `SORTED_NUMERIC` entry, or the ordinals of a multi-valued `SORTED_SET`.
#[derive(Debug, Clone)]
struct SortedNumericEntry {
    numeric: NumericEntry,
    num_docs_with_field: i32,
    addresses_offset: i64,
    addresses_meta: Option<Arc<DirectMonotonicMeta>>,
    addresses_length: i64,
}

/// `SORTED_SET` has two layouts, chosen by the `multiValued` byte
/// (`Lucene90DocValuesProducer.java:450-467`).
#[derive(Debug, Clone)]
enum SortedSetEntry {
    /// Every document carries at most one value: written exactly like `SORTED`.
    Single(SortedEntry),
    Multi {
        ords: SortedNumericEntry,
        terms_dict: TermsDictEntry,
    },
}

/// One doc-values skip-index metadata entry, exactly the fields
/// `readDocValueSkipperMeta` reads (`Lucene90DocValuesProducer.java:370-386`).
#[derive(Debug, Clone, Copy)]
struct DocValuesSkipperEntry {
    offset: i64,
    length: i64,
    min_value: i64,
    max_value: i64,
    doc_count: i32,
    max_doc_id: i32,
    max_value_count: i32,
}

/// The skipper `getSkipper` returns.
///
/// Equivalent to the anonymous `DocValuesSkipper` of
/// `Lucene90DocValuesProducer.getSkipper(FieldInfo)`
/// (`Lucene90DocValuesProducer.java:2617-2710`).
struct Lucene90DocValuesSkipper {
    entry: DocValuesSkipperEntry,
    input: Box<dyn IndexInput>,
    min_doc_id: [i32; SKIP_INDEX_MAX_LEVEL],
    max_doc_id: [i32; SKIP_INDEX_MAX_LEVEL],
    min_value: [i64; SKIP_INDEX_MAX_LEVEL],
    max_value: [i64; SKIP_INDEX_MAX_LEVEL],
    doc_count: [i32; SKIP_INDEX_MAX_LEVEL],
    levels: i32,
}

impl Lucene90DocValuesSkipper {
    fn new(entry: DocValuesSkipperEntry, input: Box<dyn IndexInput>) -> Self {
        Self {
            entry,
            input,
            min_doc_id: [-1; SKIP_INDEX_MAX_LEVEL],
            max_doc_id: [-1; SKIP_INDEX_MAX_LEVEL],
            min_value: [0; SKIP_INDEX_MAX_LEVEL],
            max_value: [0; SKIP_INDEX_MAX_LEVEL],
            doc_count: [0; SKIP_INDEX_MAX_LEVEL],
            levels: 1,
        }
    }
}

impl DocValuesSkipper for Lucene90DocValuesSkipper {
    fn advance(&mut self, target: i32) -> Result<()> {
        if target > self.entry.max_doc_id {
            // skipper is exhausted
            self.min_doc_id = [crate::search::NO_MORE_DOCS; SKIP_INDEX_MAX_LEVEL];
            self.max_doc_id = [crate::search::NO_MORE_DOCS; SKIP_INDEX_MAX_LEVEL];
            return Ok(());
        }
        // find next interval
        debug_assert!(
            target > self.max_doc_id[0],
            "target {target} must be bigger that current interval {}",
            self.max_doc_id[0]
        );
        loop {
            self.levels = i32::from(self.input.read_byte()? as i8);
            // `Lucene90DocValuesProducer.java:2644-2662`: Java asserts
            // `0 < levels <= SKIP_INDEX_MAX_LEVEL`; without assertions a level
            // above the maximum throws ArrayIndexOutOfBoundsException at
            // `maxDocID[levels - 1]`, and a negative level throws it at
            // `maxDocID[levels]` in the level adjustment once the empty
            // per-level loop leaves the interval valid. Both are reported as a
            // corrupt index, the port's mapping of an index-driven
            // out-of-bounds access. A zero level reads no level, stays valid,
            // and `maxDocID[0] < target` leaves `levels == 0`, as in Java.
            if self.levels > SKIP_INDEX_MAX_LEVEL as i32 || self.levels < 0 {
                return Err(LuceneError::corrupt_index(
                    format!("level out of range [{}]", self.levels),
                    self.input.resource_description(),
                ));
            }
            debug_assert!(self.levels > 0, "level out of range [{}]", self.levels);
            let mut valid = true;
            // check if current interval is competitive or we can jump to the
            // next position
            for level in (0..self.levels as usize).rev() {
                self.max_doc_id[level] = self.input.read_int()?;
                if self.max_doc_id[level] < target {
                    // the jump for the level
                    self.input
                        .skip_bytes(SKIP_INDEX_JUMP_LENGTH_PER_LEVEL[level])?;
                    valid = false;
                    break;
                }
                self.min_doc_id[level] = self.input.read_int()?;
                self.max_value[level] = self.input.read_long()?;
                self.min_value[level] = self.input.read_long()?;
                self.doc_count[level] = self.input.read_int()?;
            }
            if valid {
                // adjust levels
                while (self.levels as usize) < SKIP_INDEX_MAX_LEVEL
                    && self.max_doc_id[self.levels as usize] >= target
                {
                    self.levels += 1;
                }
                return Ok(());
            }
        }
    }

    fn num_levels(&self) -> i32 {
        self.levels
    }

    fn min_doc_id(&self, level: i32) -> i32 {
        self.min_doc_id[level as usize]
    }

    fn max_doc_id(&self, level: i32) -> i32 {
        self.max_doc_id[level as usize]
    }

    fn min_value(&self, level: i32) -> i64 {
        self.min_value[level as usize]
    }

    fn max_value(&self, level: i32) -> i64 {
        self.max_value[level as usize]
    }

    fn doc_count(&self, level: i32) -> i32 {
        self.doc_count[level as usize]
    }

    fn global_min_value(&self) -> i64 {
        self.entry.min_value
    }

    fn global_max_value(&self) -> i64 {
        self.entry.max_value
    }

    fn global_doc_count(&self) -> i32 {
        self.entry.doc_count
    }

    fn max_value_count(&self) -> i32 {
        self.entry.max_value_count
    }
}

/// The metadata entries of a [`Lucene90DocValuesProducer`], one map per
/// entry type, as Java's `numerics`, `binaries`, `sorted`, `sortedSets`,
/// `sortedNumerics` and `skippers` (`Lucene90DocValuesProducer.java:63-68`).
// PERF: one map per type sizes each slot to its own entry type; one map of a
// five-variant enum sized every slot to the largest (`SortedSetEntry`).
#[derive(Debug, Default)]
struct DocValuesEntries {
    numerics: HashMap<i32, NumericEntry>,
    binaries: HashMap<i32, BinaryEntry>,
    sorted: HashMap<i32, SortedEntry>,
    sorted_sets: HashMap<i32, SortedSetEntry>,
    sorted_numerics: HashMap<i32, SortedNumericEntry>,
    skippers: HashMap<i32, DocValuesSkipperEntry>,
}

impl DocValuesEntries {
    /// How many fields have a values entry.
    fn len(&self) -> usize {
        self.numerics.len()
            + self.binaries.len()
            + self.sorted.len()
            + self.sorted_sets.len()
            + self.sorted_numerics.len()
    }
}

/// Reader for [`Lucene90DocValuesFormat`].
///
/// The entries hold metadata only; every value is read from `data` when an
/// iterator asks for it, as `Lucene90DocValuesProducer` does. Nothing that
/// comes off disk sizes an allocation at open time.
pub struct Lucene90DocValuesProducer {
    data: SharedIndexInput,
    max_doc: i32,
    /// The metadata maps, shared with every merge instance as Java's cloning
    /// constructor shares its maps (`Lucene90DocValuesProducer.java:221-252`).
    // PERF: shared, not copied, by `get_merge_instance`.
    entries: Arc<DocValuesEntries>,
    /// The `.dvs` skip-index file, opened when the segment was written at
    /// [`VERSION_SKIPPER_SEPARATE_FILE`] or later; older segments keep their
    /// skip index inside the data file.
    ///
    /// Equivalent to `Lucene90DocValuesProducer.skipIndexData`
    /// (`Lucene90DocValuesProducer.java:70,160-188`).
    skip_index_data: Option<SharedIndexInput>,
    /// The `.dvp` file of the sparse fields' `IndexedDISI`s. `None` for a
    /// segment written before [`VERSION_DISI_SEPARATE_FILE`], which still keeps
    /// the `IndexedDISI` in `.dvd`.
    ///
    /// Equivalent to `Lucene90DocValuesProducer.disiData`.
    disi_data: Option<SharedIndexInput>,
    /// Set on the instance `get_merge_instance` hands out, exactly as Lucene's
    /// `merging` field is (`Lucene90DocValuesProducer.java:76, 249-263`).
    merging: bool,
}

impl fmt::Debug for Lucene90DocValuesProducer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lucene90DocValuesProducer")
            .field("max_doc", &self.max_doc)
            .field("fields", &self.entries.len())
            .finish_non_exhaustive()
    }
}

impl Lucene90DocValuesProducer {
    fn new(state: &SegmentReadState) -> Result<Self> {
        let meta_name = segment_file_name(
            &state.segment_info.name,
            &state.segment_suffix,
            META_EXTENSION,
        );
        let max_doc = state.segment_info.max_doc()?;
        // `try (ChecksumIndexInput in = state.directory.openChecksumInput(
        // metaName))`, whose `try` block's failure `CodecUtil.checkFooter(in,
        // priorE)` weighs in the `finally`
        // (`Lucene90DocValuesProducer.java:101-125`).
        let mut meta = state.directory.open_checksum_input(&meta_name)?;
        let (version, entries) = IOUtils::try_with_resource(
            meta.as_mut(),
            |meta| {
                let read = IOUtils::try_block(|| -> Result<_> {
                    let version = check_index_header(
                        &mut *meta,
                        META_CODEC,
                        VERSION_START,
                        VERSION_CURRENT,
                        &state.segment_info.id(),
                        &state.segment_suffix,
                    )?;

                    let mut entries = Self::read_fields(&mut *meta, state.field_infos, version)?;

                    if version < VERSION_SKIPPER_MAX_VALUE_COUNT {
                        Self::infer_max_value_counts(&mut entries, state.field_infos);
                    }
                    Ok((version, entries))
                });
                check_footer_after(&mut *meta, read)
            },
            |meta| meta.close(),
        )?;

        // The data file is opened once the metadata is read, as Java does
        // (`Lucene90DocValuesProducer.java:136-157`).
        let data_name = segment_file_name(
            &state.segment_info.name,
            &state.segment_suffix,
            DATA_EXTENSION,
        );
        let mut data = state.directory.open_input(
            &data_name,
            /* withHints, `Lucene90DocValuesProducer.java:131` */
            state
                .context
                .with_hints(&[crate::store::FileTypeHint::Data.shared()])
                .as_ref(),
        )?;
        // `IOUtils.closeWhileHandlingException(this.data)` when a check fails
        // (`Lucene90DocValuesProducer.java:154-157`).
        IOUtils::try_or_close(
            data.as_mut(),
            |data| {
                let version2 = check_index_header(
                    &mut *data,
                    DATA_CODEC,
                    VERSION_START,
                    VERSION_CURRENT,
                    &state.segment_info.id(),
                    &state.segment_suffix,
                )?;
                if version != version2 {
                    return Err(LuceneError::corrupt_index(
                        format!("Format versions mismatch: meta={version}, data={version2}"),
                        data.resource_description(),
                    ));
                }
                // NOTE: data file is too costly to verify checksum against all
                // the bytes on open, but for now we at least verify proper
                // structure of the checksum footer, which detects some forms of
                // corruption such as file truncation (`Lucene90DocValuesProducer.java:147-151`).
                let _ = retrieve_checksum(&mut *data)?;
                Ok(())
            },
            |data| data.close(),
        )?;

        // `Lucene90DocValuesProducer.java:160-188`: from
        // VERSION_SKIPPER_SEPARATE_FILE on, the skip index lives in its own
        // file, whose header must carry the metadata's version.
        let mut skip_index_data = if version >= VERSION_SKIPPER_SEPARATE_FILE {
            let mut skip_in: Option<Box<dyn IndexInput>> = None;
            let opened = IOUtils::try_block(|| -> Result<()> {
                let skip_index_name = segment_file_name(
                    &state.segment_info.name,
                    &state.segment_suffix,
                    SKIP_INDEX_EXTENSION,
                );
                let skip_in = skip_in.insert(
                    state.directory.open_input(
                        &skip_index_name,
                        /* withHints, `Lucene90DocValuesProducer.java:167` */
                        state
                            .context
                            .with_hints(&[crate::store::FileTypeHint::Index.shared()])
                            .as_ref(),
                    )?,
                );
                let skip_version = check_index_header(
                    &mut **skip_in,
                    SKIP_INDEX_CODEC,
                    VERSION_SKIPPER_SEPARATE_FILE,
                    VERSION_CURRENT,
                    &state.segment_info.id(),
                    &state.segment_suffix,
                )?;
                if version != skip_version {
                    return Err(LuceneError::corrupt_index(
                        format!(
                            "Format versions mismatch: meta={version}, skipIndex={skip_version}"
                        ),
                        skip_in.resource_description(),
                    ));
                }
                let _ = retrieve_checksum(&mut **skip_in)?;
                Ok(())
            });
            if let Err(t) = opened {
                // `IOUtils.closeWhileSuppressingExceptions(t, data, skipIn)`,
                // then `throw t` (`Lucene90DocValuesProducer.java:181-184`).
                return Err(t.rethrow_closing(
                    [Some(&mut data), skip_in.as_mut()].map(|i| i.map(|i| move || i.close())),
                ));
            }
            skip_in
        } else {
            None
        };

        let disi_data = if version >= VERSION_DISI_SEPARATE_FILE {
            let mut disi_in: Option<Box<dyn IndexInput>> = None;
            let opened = IOUtils::try_block(|| -> Result<()> {
                let disi_name = segment_file_name(
                    &state.segment_info.name,
                    &state.segment_suffix,
                    DISI_EXTENSION,
                );
                let disi_in = disi_in.insert(
                    state.directory.open_input(
                        &disi_name,
                        state
                            .context
                            .with_hints(&[crate::store::FileTypeHint::Index.shared()])
                            .as_ref(),
                    )?,
                );
                let disi_version = check_index_header(
                    &mut **disi_in,
                    DISI_CODEC,
                    VERSION_DISI_SEPARATE_FILE,
                    VERSION_CURRENT,
                    &state.segment_info.id(),
                    &state.segment_suffix,
                )?;
                if version != disi_version {
                    return Err(LuceneError::corrupt_index(
                        format!("Format versions mismatch: meta={version}, disi={disi_version}"),
                        disi_in.resource_description(),
                    ));
                }
                let _ = retrieve_checksum(&mut **disi_in)?;
                Ok(())
            });
            if let Err(t) = opened {
                // `IOUtils.closeWhileSuppressingExceptions(t, data,
                // skipIndexData, disiIn)`, then `throw t`.
                return Err(t.rethrow_closing(
                    [Some(&mut data), skip_index_data.as_mut(), disi_in.as_mut()]
                        .map(|i| i.map(|i| move || i.close())),
                ));
            }
            disi_in
        } else {
            None
        };
        Ok(Self {
            data: SharedIndexInput::new(data),
            max_doc,
            entries: Arc::new(entries),
            skip_index_data: skip_index_data.map(SharedIndexInput::new),
            disi_data: disi_data.map(SharedIndexInput::new),
            merging: false,
        })
    }

    // -------------------------------------------------------------------------
    // Metadata parsing — no data file access at all
    // -------------------------------------------------------------------------

    /// Reads one metadata entry per field, until the terminating `-1`.
    ///
    /// Equivalent to `Lucene90DocValuesProducer.readFields(IndexInput, FieldInfos)`.
    /// The field number is resolved against the field infos, and one the
    /// segment does not declare is refused before a single offset of its entry
    /// is used.
    fn read_fields(
        meta: &mut dyn IndexInput,
        field_infos: &crate::index::FieldInfos,
        version: i32,
    ) -> Result<DocValuesEntries> {
        let mut entries = DocValuesEntries::default();
        loop {
            let field_number = meta.read_int()?;
            if field_number == -1 {
                break;
            }
            let Some(info) = field_infos.field_info_checked(field_number)? else {
                // `Lucene90DocValuesProducer.java:342`.
                return corrupt_in(format!("Invalid field number: {field_number}"), meta);
            };
            let kind = meta.read_byte()?;
            if info.doc_values_skip_index_type != crate::index::DocValuesSkipIndexType::NONE {
                entries.skippers.insert(
                    info.number,
                    Self::read_doc_value_skipper_meta(meta, version)?,
                );
            }
            // `numerics.put(info.number, readNumeric(meta))` and its siblings
            // (`Lucene90DocValuesProducer.java:348-359`).
            match kind {
                TYPE_NUMERIC => {
                    entries
                        .numerics
                        .insert(info.number, Self::read_numeric(meta)?);
                }
                TYPE_BINARY => {
                    entries
                        .binaries
                        .insert(info.number, Self::read_binary(meta)?);
                }
                TYPE_SORTED => {
                    entries.sorted.insert(info.number, Self::read_sorted(meta)?);
                }
                TYPE_SORTED_SET => {
                    entries
                        .sorted_sets
                        .insert(info.number, Self::read_sorted_set(meta)?);
                }
                TYPE_SORTED_NUMERIC => {
                    entries
                        .sorted_numerics
                        .insert(info.number, Self::read_sorted_numeric(meta)?);
                }
                // `Lucene90DocValuesProducer.java:359`.
                _ => return corrupt_in(format!("invalid type: {kind}"), meta),
            }
        }
        Ok(entries)
    }

    /// Reads one field's skip-index metadata: where its intervals live in the
    /// `.dvs` file and the global bounds they summarise.
    ///
    /// A segment written before [`VERSION_SKIPPER_MAX_VALUE_COUNT`] carries no
    /// maximum value count, so it is left at `-1` (unknown) for a non-empty
    /// field and `0` for an empty one, which
    /// [`infer_max_value_counts`](Self::infer_max_value_counts) then tries to
    /// resolve from the field's own entry.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the metadata file.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene90.Lucene90DocValuesProducer#readDocValueSkipperMeta`.
    fn read_doc_value_skipper_meta(
        meta: &mut dyn IndexInput,
        version: i32,
    ) -> Result<DocValuesSkipperEntry> {
        let offset = meta.read_long()?;
        let length = meta.read_long()?;
        let max_value = meta.read_long()?;
        let min_value = meta.read_long()?;
        let doc_count = meta.read_int()?;
        let max_doc_id = meta.read_int()?;
        let max_value_count = if version >= VERSION_SKIPPER_MAX_VALUE_COUNT {
            meta.read_int()?
        } else if doc_count == 0 {
            0
        } else {
            -1
        };

        Ok(DocValuesSkipperEntry {
            offset,
            length,
            min_value,
            max_value,
            doc_count,
            max_doc_id,
            max_value_count,
        })
    }

    /// Fills in the maximum value count of every skipper read from a segment
    /// written before [`VERSION_SKIPPER_MAX_VALUE_COUNT`], wherever the field's
    /// own entry proves it can only be `1`.
    ///
    /// A numeric or sorted field carries exactly one value per document by
    /// definition; a sorted-numeric or sorted-set one does when it wrote as
    /// many values as it has documents with a value. Any other field keeps
    /// `-1`, meaning "unknown".
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene90.Lucene90DocValuesProducer#inferMaxValueCounts`.
    fn infer_max_value_counts(
        entries: &mut DocValuesEntries,
        field_infos: &crate::index::FieldInfos,
    ) {
        let DocValuesEntries {
            sorted_sets,
            sorted_numerics,
            skippers,
            ..
        } = entries;
        for (field_number, entry) in skippers.iter_mut() {
            if entry.max_value_count != -1 || entry.doc_count == 0 {
                continue;
            }
            let mut inferred_max_value_count = -1i32;
            if let Some(info) = field_infos.field_info_by_number(*field_number) {
                match info.doc_values_type {
                    crate::index::DocValuesType::NUMERIC | crate::index::DocValuesType::SORTED => {
                        inferred_max_value_count = 1;
                    }
                    crate::index::DocValuesType::SORTED_NUMERIC => {
                        if let Some(sne) = sorted_numerics.get(field_number) {
                            if sne.numeric.num_values == i64::from(sne.num_docs_with_field) {
                                inferred_max_value_count = 1;
                            }
                        }
                    }
                    crate::index::DocValuesType::SORTED_SET => {
                        match sorted_sets.get(field_number) {
                            Some(SortedSetEntry::Single(_)) => {
                                inferred_max_value_count = 1;
                            }
                            Some(SortedSetEntry::Multi { ords, .. })
                                if ords.numeric.num_values
                                    == i64::from(ords.num_docs_with_field) =>
                            {
                                inferred_max_value_count = 1;
                            }
                            _ => {}
                        }
                    }
                    // Every other doc-values type leaves the count unknown.
                    _ => {}
                }
            }
            if inferred_max_value_count != -1 {
                entry.max_value_count = inferred_max_value_count;
            }
        }
    }

    /// Returns the packed-integer reader to use for a values slice, choosing
    /// the merge-specialised one while this producer is serving a merge.
    ///
    /// Divergence: this port's numeric decoding reads values through the
    /// fallible `get_checked` accessors, which report a read past the end of a
    /// corrupt block instead of panicking as `LongValues::get` would, so it
    /// does not go through this method's boxed `LongValues`: the readers make
    /// the same choice themselves through [`DirectReaderValues`] — the
    /// single-block `Table` and `Packed` shapes of [`NumericValueSource`] and
    /// [`VaryingBpvReader`] alike.
    ///
    /// # Errors
    ///
    /// Returns the error `DirectReader` raises for an unsupported width.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene90.Lucene90DocValuesProducer#getDirectReaderInstance`.
    #[allow(dead_code)]
    fn get_direct_reader_instance(
        &self,
        slice: SharedRandomAccess,
        bits_per_value: i32,
        offset: i64,
        num_values: i64,
    ) -> Result<Box<dyn crate::util::extra::LongValues>> {
        if self.merging {
            Ok(Box::new(DirectReader::get_merge_instance(
                slice,
                bits_per_value,
                offset,
                num_values,
            )))
        } else {
            Ok(Box::new(DirectReader::with_random_access(
                slice,
                bits_per_value,
                offset,
            )?))
        }
    }

    /// Returns whether an entry's values can be read a whole byte at a time.
    ///
    /// Equivalent to `Lucene90DocValuesProducer.canBulkDecodeByteAligned(NumericEntry)`:
    /// only a single-block entry whose width is a positive multiple of eight
    /// bits sits on byte boundaries.
    ///
    /// The values source keeps the entry's `blockShift` and `bitsPerValue`
    /// rather than the entry itself, so those two fields are what this takes.
    fn can_bulk_decode_byte_aligned(block_shift: i32, bits_per_value: i32) -> bool {
        block_shift < 0 && bits_per_value > 0 && (bits_per_value & 0x07) == 0
    }

    /// Returns whether `docs[docs_offset..docs_offset + size]` is a run of
    /// consecutive document numbers.
    ///
    /// Equivalent to `Lucene90DocValuesProducer.isContiguous(int, int[], int)`.
    /// Only a contiguous run maps onto a contiguous byte range, which is what
    /// makes a bulk read possible.
    fn is_contiguous(size: i32, docs: &[i32], docs_offset: i32) -> Result<bool> {
        // `int` arithmetic, which wraps, and Java's array reads.
        Ok(size == 0
            || int_array_get(docs, docs_offset.wrapping_add(size).wrapping_sub(1))?
                .wrapping_sub(int_array_get(docs, docs_offset)?)
                == size.wrapping_sub(1))
    }

    /// Returns how many bytes past the values a bulk decode may read.
    ///
    /// Equivalent to `Lucene90DocValuesProducer.paddingBytesNeededForBulkDecode(int)`.
    /// The decoder reads a whole `long` for the wider widths and a whole `int`
    /// for 24 bits, so the tail must be padded to keep the last read in bounds.
    fn padding_bytes_needed_for_bulk_decode(bits_per_value: i32) -> i32 {
        match bits_per_value {
            24 => 1,
            40 | 48 | 56 => std::mem::size_of::<i64>() as i32 - bits_per_value / 8,
            _ => 0,
        }
    }

    /// Replaces each decoded ordinal with the table value it stands for.
    ///
    /// Equivalent to `Lucene90DocValuesProducer.applyTable(long[], int, long[], int)`,
    /// the last step of reading a table-compressed numeric field.
    fn apply_table(values: &mut [i64], values_offset: i32, table: &[i64], size: i32) -> Result<()> {
        let end = values_offset.wrapping_add(size);
        let mut i = values_offset;
        while i < end {
            let slot = long_array_slot(values, i)?;
            // `table[(int) values[i]]`.
            let ordinal = *slot as i32;
            *slot = usize::try_from(ordinal)
                .ok()
                .and_then(|ordinal| table.get(ordinal).copied())
                .ok_or_else(|| array_index_out_of_bounds(i64::from(ordinal), table.len()))?;
            i += 1;
        }
        Ok(())
    }

    /// Undoes the GCD and minimum-value compression of a numeric field.
    ///
    /// Equivalent to `Lucene90DocValuesProducer.applyGcdDelta(long[], int, long, long, int)`.
    fn apply_gcd_delta(
        values: &mut [i64],
        values_offset: i32,
        mul: i64,
        delta: i64,
        size: i32,
    ) -> Result<()> {
        let end = values_offset.wrapping_add(size);
        let mut i = values_offset;
        while i < end {
            let slot = long_array_slot(values, i)?;
            *slot = mul.wrapping_mul(*slot).wrapping_add(delta);
            i += 1;
        }
        Ok(())
    }

    /// Returns the fixed number of values every document of a sorted-numeric
    /// field holds, or `-1` when it varies.
    ///
    /// Equivalent to `Lucene90DocValuesProducer.fixedCardinality(SortedNumericEntry, DocValuesSkipperEntry)`.
    /// A fixed cardinality is what lets the range scan address a document's
    /// values by multiplication rather than through the offsets.
    fn fixed_cardinality(
        num_values: i64,
        num_docs_with_field: i32,
        skipper_max_value_count: Option<i32>,
    ) -> i32 {
        let Some(max_value_count) = skipper_max_value_count else {
            return -1;
        };
        if max_value_count <= 1 || num_docs_with_field == 0 {
            return -1;
        }
        let num_docs = i64::from(num_docs_with_field);
        if num_values % num_docs != 0 {
            return -1;
        }
        let cardinality = num_values / num_docs;
        if cardinality > i64::from(i32::MAX) || cardinality != i64::from(max_value_count) {
            return -1;
        }
        cardinality as i32
    }

    /// Returns whether any value in `[start, end)` falls in `[min_value, max_value]`.
    ///
    /// Equivalent to `Lucene90DocValuesProducer.sortedNumericMatchesRange(LongValues, long, long, long, long)`.
    /// The values of a document are sorted, so the first one at or above the
    /// lower bound decides the answer.
    ///
    /// `values` is the fallible accessor of the field's values, so a corrupt
    /// index reports an error where Java's `LongValues.get` throws.
    fn sorted_numeric_matches_range(
        values: &impl Fn(i64) -> Result<i64>,
        start: i64,
        end: i64,
        min_value: i64,
        max_value: i64,
    ) -> Result<bool> {
        for value_offset in start..end {
            let value = values(value_offset)?;
            if value >= min_value {
                return Ok(value <= max_value);
            }
        }
        Ok(false)
    }

    /// Transforms the query bounds `[min_value, max_value]` into the encoded
    /// domain where stored values satisfy `stored = raw * mul + delta`. `None`
    /// means that the range is empty: no raw value can match.
    ///
    /// Equivalent to
    /// `Lucene90DocValuesProducer.transformGcdBounds(long, long, long, long, int)`.
    ///
    /// # Errors
    ///
    /// Java's `ArithmeticException("/ by zero")` when `mul` is 0, which only a
    /// corrupt entry holds.
    fn transform_gcd_bounds(
        min_value: i64,
        max_value: i64,
        mul: i64,
        delta: i64,
        bits_per_value: i32,
    ) -> Result<Option<(i64, i64)>> {
        debug_assert!(mul > 0);
        if max_value < delta {
            return Ok(None);
        }
        debug_assert!(Self::can_transform_gcd_bounds(
            min_value,
            max_value,
            delta,
            bits_per_value
        ));
        let by_zero = || LuceneError::unchecked("java.lang.ArithmeticException", "/ by zero");
        let encoded_min = if min_value <= delta {
            0
        } else {
            // `Math.ceilDiv`.
            let dividend = min_value.wrapping_sub(delta);
            if mul == 0 {
                return Err(by_zero());
            }
            let quotient = dividend.wrapping_div(mul);
            let rounds_up = dividend.wrapping_rem(mul) != 0 && (dividend ^ mul) >= 0;
            quotient.wrapping_add(i64::from(rounds_up))
        };
        let encoded_max = if max_value == i64::MAX {
            i64::MAX
        } else {
            // `Math.floorDiv`.
            let dividend = max_value.wrapping_sub(delta);
            if mul == 0 {
                return Err(by_zero());
            }
            let quotient = dividend.wrapping_div(mul);
            let rounds_down = dividend.wrapping_rem(mul) != 0 && (dividend ^ mul) < 0;
            quotient.wrapping_sub(i64::from(rounds_down))
        };
        if encoded_min > encoded_max {
            return Ok(None);
        }
        Ok(Some((encoded_min, encoded_max)))
    }

    /// Checks whether query bounds can be safely transformed to encoded bounds.
    ///
    /// Equivalent to
    /// `Lucene90DocValuesProducer.canTransformGcdBounds(long, long, long, int)`.
    fn can_transform_gcd_bounds(
        min_value: i64,
        max_value: i64,
        delta: i64,
        bits_per_value: i32,
    ) -> bool {
        if max_value < delta || delta >= 0 {
            return true;
        }
        let highest_safe_bound = i64::MAX + delta;
        let lower_safe = min_value <= delta || min_value <= highest_safe_bound;
        let upper_safe = max_value <= highest_safe_bound
            || (max_value == i64::MAX && bits_per_value < i64::BITS as i32);
        lower_safe && upper_safe
    }

    /// Runs `evaluate` over `values` as the `LongValues` a
    /// `DocValuesRangeSupport` reads.
    ///
    /// **Divergence from Lucene 10.6.1, declared.** Java's values are a
    /// `LongValues` whose `get` cannot declare an `IOException`; a read failure
    /// escapes as an unchecked exception and aborts the evaluation. Here the
    /// reads are fallible: the first failure is kept, the remaining reads of
    /// the call answer 0, and the failure is returned when the support
    /// returns. The bit set is in an unspecified state after an error in both
    /// implementations, and a caller receiving the error does not use it.
    fn with_fallible_values<V: ValueReads + ?Sized>(
        values: &V,
        evaluate: impl FnOnce(&dyn crate::util::LongValues),
    ) -> Result<()> {
        struct Fallible<'a, V: ?Sized> {
            values: &'a V,
            error: std::cell::RefCell<Option<LuceneError>>,
        }
        impl<V: ValueReads + ?Sized> crate::util::LongValues for Fallible<'_, V> {
            fn get(&self, index: i64) -> i64 {
                if self.error.borrow().is_some() {
                    return 0;
                }
                match self.values.read(index) {
                    Ok(value) => value,
                    Err(error) => {
                        *self.error.borrow_mut() = Some(error);
                        0
                    }
                }
            }

            fn fill(&self, start: i64, values: &mut [i64]) {
                if self.error.borrow().is_some() {
                    values.fill(0);
                } else if let Err(error) = self.values.read_run(start, values) {
                    *self.error.borrow_mut() = Some(error);
                }
            }
        }
        let adapter = Fallible {
            values,
            error: std::cell::RefCell::new(None),
        };
        evaluate(&adapter);
        match adapter.error.into_inner() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Sets a bit for every document in `[from_doc, to_doc)` whose single value
    /// falls in `[min_value, max_value]`.
    ///
    /// Equivalent to `Lucene90DocValuesProducer.rangeIntoBitSet(LongValues, int, int, long, long, FixedBitSet, int)`,
    /// which Java forwards to the `DocValuesRangeSupport` of the selected
    /// vectorization provider (`DOC_VALUES_RANGE_SUPPORT`). The values are read
    /// through [`with_fallible_values`](Self::with_fallible_values).
    #[allow(clippy::too_many_arguments)]
    fn range_into_bit_set<V: ValueReads + ?Sized>(
        values: &V,
        from_doc: i32,
        to_doc: i32,
        min_value: i64,
        max_value: i64,
        bit_set: &mut crate::util::FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        #[cfg(test)]
        RANGE_SUPPORT_CALLS.with_borrow_mut(|calls| calls.push(("range", min_value, max_value)));
        Self::with_fallible_values(values, |values| {
            DOC_VALUES_RANGE_SUPPORT.range_into_bit_set(
                values, from_doc, to_doc, min_value, max_value, bit_set, offset,
            );
        })
    }

    /// Reads a contiguous run of byte-aligned values in one go, decoding them
    /// into `values`.
    ///
    /// Equivalent to `Lucene90DocValuesProducer.bulkDecodeByteAlignedValues(RandomAccessInput, NumericEntry, int, int[], int, long[], int, byte[])`.
    /// Returns `None` — and leaves `values` untouched — whenever the fast path
    /// does not apply, so the caller falls back to reading one value per
    /// document. The scratch buffer is returned so the caller can keep it.
    #[allow(clippy::too_many_arguments)]
    fn bulk_decode_byte_aligned_values(
        slice: &mut dyn RandomAccessInput,
        bits_per_value: i32,
        block_shift: i32,
        size: i32,
        docs: &[i32],
        docs_offset: i32,
        values: &mut [i64],
        values_offset: i32,
        bytes: &mut Vec<u8>,
    ) -> Result<bool> {
        if !Self::can_bulk_decode_byte_aligned(block_shift, bits_per_value)
            || !Self::is_contiguous(size, docs, docs_offset)?
        {
            return Ok(false);
        }
        let bytes_per_value = bits_per_value / 8;
        let byte_count_long = i64::from(size) * i64::from(bytes_per_value);
        if byte_count_long > i64::from(i32::MAX) {
            return Ok(false);
        }
        let byte_count = byte_count_long as i32;
        let read_byte_count = if byte_count == 0 {
            0
        } else {
            byte_count.wrapping_add(Self::padding_bytes_needed_for_bulk_decode(bits_per_value))
        };
        let offset = if byte_count == 0 {
            0
        } else {
            i64::from(int_array_get(docs, docs_offset)?) * i64::from(bytes_per_value)
        };
        if offset.wrapping_add(i64::from(read_byte_count)) > slice.length() {
            return Ok(false);
        }
        if (bytes.len() as i64) < i64::from(read_byte_count) {
            *bytes = new_byte_array(read_byte_count)?;
        }
        if byte_count != 0 {
            // A negative count reaches the read as Java passes it; the input
            // rejects the range it does not hold.
            slice.read_bytes_at(offset, bytes, 0, read_byte_count as usize)?;
            if values_offset < 0 {
                return Err(array_index_out_of_bounds(
                    i64::from(values_offset),
                    values.len(),
                ));
            }
            DOC_VALUES_BULK_DECODE_SUPPORT.decode_byte_aligned(
                bytes,
                0,
                bits_per_value as u32,
                values,
                values_offset as usize,
                size as usize,
            )?;
        }
        Ok(true)
    }

    fn read_numeric(meta: &mut dyn IndexInput) -> Result<NumericEntry> {
        let docs_with_field_offset = meta.read_long()?;
        let docs_with_field_length = meta.read_long()?;
        let jump_table_entry_count = meta.read_short()?;
        let dense_rank_power = meta.read_byte()? as i8;
        let num_values = meta.read_long()?;
        let table_size = meta.read_int()?;
        if table_size > MAX_TABLE_SIZE {
            // `Lucene90DocValuesProducer.java:396`.
            return corrupt_in(format!("invalid table size: {table_size}"), meta);
        }
        let table = if table_size > 0 {
            Some(
                (0..table_size)
                    .map(|_| meta.read_long())
                    .collect::<Result<Vec<_>>>()?,
            )
        } else {
            None
        };
        // `tableSize < -1` encodes the per-block width layout as
        // `-2 - blockShift` (`Lucene90DocValuesProducer.java:394-400`).
        let block_shift = if table_size < -1 { -2 - table_size } else { -1 };
        let bits_per_value = meta.read_byte()?;
        let min_value = meta.read_long()?;
        let gcd = meta.read_long()?;
        let values_offset = meta.read_long()?;
        let values_length = meta.read_long()?;
        let value_jump_table_offset = meta.read_long()?;
        Ok(NumericEntry {
            docs_with_field_offset,
            docs_with_field_length,
            jump_table_entry_count,
            dense_rank_power,
            num_values,
            table,
            block_shift,
            bits_per_value,
            min_value,
            gcd,
            values_offset,
            values_length,
            value_jump_table_offset,
        })
    }

    fn read_binary(meta: &mut dyn IndexInput) -> Result<BinaryEntry> {
        let data_offset = meta.read_long()?;
        let data_length = meta.read_long()?;
        let docs_with_field_offset = meta.read_long()?;
        let docs_with_field_length = meta.read_long()?;
        let jump_table_entry_count = meta.read_short()?;
        let dense_rank_power = meta.read_byte()? as i8;
        let num_docs_with_field = meta.read_int()?;
        let min_length = meta.read_int()?;
        let max_length = meta.read_int()?;
        let mut addresses_offset = 0;
        let mut addresses_meta = None;
        let mut addresses_length = 0;
        if min_length < max_length {
            addresses_offset = meta.read_long()?;
            let num_addresses = i64::from(num_docs_with_field).wrapping_add(1);
            let block_shift = meta.read_v_int()?;
            addresses_meta = Some(Arc::new(DirectMonotonicMeta::load(
                meta,
                num_addresses,
                block_shift,
            )?));
            addresses_length = meta.read_long()?;
        }
        Ok(BinaryEntry {
            data_offset,
            data_length,
            docs_with_field_offset,
            docs_with_field_length,
            jump_table_entry_count,
            dense_rank_power,
            num_docs_with_field,
            min_length,
            max_length,
            addresses_offset,
            addresses_meta,
            addresses_length,
        })
    }

    fn read_sorted(meta: &mut dyn IndexInput) -> Result<SortedEntry> {
        let ords = Self::read_numeric(meta)?;
        let terms_dict = Self::read_term_dict(meta)?;
        Ok(SortedEntry { ords, terms_dict })
    }

    fn read_sorted_set(meta: &mut dyn IndexInput) -> Result<SortedSetEntry> {
        let multi_valued = meta.read_byte()?;
        match multi_valued {
            0 => Ok(SortedSetEntry::Single(Self::read_sorted(meta)?)),
            1 => {
                let ords = Self::read_sorted_numeric(meta)?;
                let terms_dict = Self::read_term_dict(meta)?;
                Ok(SortedSetEntry::Multi { ords, terms_dict })
            }
            // `Lucene90DocValuesProducer.java:460`.
            other => corrupt_in(format!("Invalid multiValued flag: {other}"), meta),
        }
    }

    fn read_sorted_numeric(meta: &mut dyn IndexInput) -> Result<SortedNumericEntry> {
        let numeric = Self::read_numeric(meta)?;
        let num_docs_with_field = meta.read_int()?;
        let mut addresses_offset = 0;
        let mut addresses_meta = None;
        let mut addresses_length = 0;
        if i64::from(num_docs_with_field) != numeric.num_values {
            addresses_offset = meta.read_long()?;
            let block_shift = meta.read_v_int()?;
            addresses_meta = Some(Arc::new(DirectMonotonicMeta::load(
                meta,
                i64::from(num_docs_with_field).wrapping_add(1),
                block_shift,
            )?));
            addresses_length = meta.read_long()?;
        }
        Ok(SortedNumericEntry {
            numeric,
            num_docs_with_field,
            addresses_offset,
            addresses_meta,
            addresses_length,
        })
    }

    fn read_term_dict(meta: &mut dyn IndexInput) -> Result<TermsDictEntry> {
        let terms_dict_size = meta.read_v_long()?;
        let block_shift = meta.read_int()?;
        let addresses_size = shift_up_round(terms_dict_size, TERMS_DICT_BLOCK_LZ4_SHIFT as u32);
        let terms_addresses_meta = Arc::new(DirectMonotonicMeta::load(
            meta,
            addresses_size,
            block_shift,
        )?);
        let max_term_length = meta.read_int()?;
        let max_block_length = meta.read_int()?;
        let terms_data_offset = meta.read_long()?;
        let terms_data_length = meta.read_long()?;
        let terms_addresses_offset = meta.read_long()?;
        let terms_addresses_length = meta.read_long()?;
        let terms_dict_index_shift = meta.read_int()?;
        let index_size = shift_up_round(terms_dict_size, terms_dict_index_shift as u32);
        let terms_index_addresses_meta = Arc::new(DirectMonotonicMeta::load(
            meta,
            index_size.wrapping_add(1),
            block_shift,
        )?);
        let terms_index_offset = meta.read_long()?;
        let terms_index_length = meta.read_long()?;
        let terms_index_addresses_offset = meta.read_long()?;
        let terms_index_addresses_length = meta.read_long()?;
        Ok(TermsDictEntry {
            terms_dict_size,
            terms_addresses_meta,
            terms_data_offset,
            terms_data_length,
            terms_addresses_offset,
            terms_addresses_length,
            terms_dict_index_shift,
            terms_index_addresses_meta,
            terms_index_offset,
            terms_index_length,
            terms_index_addresses_offset,
            terms_index_addresses_length,
            max_term_length,
            max_block_length,
        })
    }
}

/// Java's `(value + (1L << shift) - 1) >>> shift`.
///
/// The shift can come off disk, and Java takes its low six bits rather than
/// refusing it, so a corrupt file has to produce here whatever it produces
/// there — an absurd block count the metadata load then runs out of input on,
/// never an overflow.
fn shift_up_round(value: i64, shift: u32) -> i64 {
    let shift = shift & 63;
    let value = value as u64;
    (value.wrapping_add(1u64 << shift).wrapping_sub(1) >> shift) as i64
}

type SharedRandomAccess = crate::util::packed::SharedRandomAccessInput;

/// `data.randomAccessSlice(offset, length)`, shared by the readers that decode
/// it. The slice itself rejects a region the file does not hold, with
/// `IndexInput.slice`'s `IllegalArgumentException`, as in Java.
fn shared_random_access(
    data: &dyn IndexInput,
    offset: i64,
    length: i64,
) -> Result<SharedRandomAccess> {
    Ok(crate::util::packed::shared_random_access_input(
        data.random_access_slice(offset, length)?,
    ))
}

/// The bytes of the region [`shared_random_access`] slices, when `data` is a
/// memory-mapped input that holds the region in one mapped segment, and `None`
/// otherwise. Reached through Lucene's own
/// `MemorySegmentAccessInput.segmentSliceOrNull`, as the norms' values are.
fn segment_of(data: &dyn IndexInput, offset: i64, length: i64) -> Option<MemorySegment> {
    data.as_memory_segment_access_input()?
        .segment_slice_or_null(offset, length)
        .ok()
        .flatten()
}

// -----------------------------------------------------------------------------
// Lazy views over the data file
// -----------------------------------------------------------------------------

/// The documents that carry a value, and the ordinal of the current one within
/// the value stream.
///
/// Mirrors the split `Lucene90DocValuesProducer` makes between its
/// `Dense*DocValues` and `Sparse*DocValues` inner classes: a dense field needs
/// no documents-with-field stream and indexes its values by document id, while
/// a sparse one indexes them by `IndexedDISI.index()`.
// The `Sparse` variant is kept inline: a cursor is built once per doc-values
// iterator and never moved on the per-document path, while boxing the
// `IndexedDISI` would add a pointer indirection to every sparse advance.
#[allow(clippy::large_enum_variant)]
enum DocsCursor {
    /// `docsWithFieldOffset == -2`: no document carries the field.
    Empty { doc: i32 },
    /// `docsWithFieldOffset == -1`: every document carries it.
    Dense { max_doc: i32, doc: i32 },
    /// An `IndexedDISI` stream names the documents.
    Sparse { disi: IndexedDISI },
}

impl DocsCursor {
    /// Returns whether every document of the segment carries the field.
    ///
    /// The bulk read path applies only to a dense field: a sparse one has no
    /// value for every document of a contiguous run.
    fn is_dense(&self) -> bool {
        matches!(self, Self::Dense { .. })
    }

    /// Leaves the cursor on `doc`, as Lucene's bulk override does after
    /// reading a run.
    fn set_doc_id(&mut self, doc_id: i32) {
        if let Self::Dense { doc, .. } = self {
            *doc = doc_id;
        }
    }

    /// The cursor over the documents of an entry. A sparse one is what
    /// `Lucene90DocValuesProducer.newIndexedDISI` builds: since
    /// [`VERSION_DISI_SEPARATE_FILE`] its bytes live in the `.dvp` file,
    /// `disi_data`; for older segments, which have none, they are inline in
    /// `.dvd`, `data`. The offset, length and shape are read from the metadata
    /// in both cases.
    #[allow(clippy::too_many_arguments)]
    fn new(
        data: &dyn IndexInput,
        disi_data: Option<&dyn IndexInput>,
        max_doc: i32,
        offset: i64,
        length: i64,
        jump_table_entry_count: i16,
        dense_rank_power: i8,
        cost: i64,
    ) -> Result<Self> {
        if offset == -2 {
            return Ok(Self::Empty { doc: -1 });
        }
        if offset == -1 {
            return Ok(Self::Dense { max_doc, doc: -1 });
        }
        Ok(Self::Sparse {
            disi: IndexedDISI::new(
                disi_data.unwrap_or(data),
                offset,
                length,
                i32::from(jump_table_entry_count),
                dense_rank_power,
                cost,
            )?,
        })
    }

    #[inline]
    fn doc_id(&self) -> i32 {
        match self {
            Self::Empty { doc } | Self::Dense { doc, .. } => *doc,
            Self::Sparse { disi } => disi.doc_id(),
        }
    }

    fn next_doc(&mut self) -> Result<i32> {
        match self {
            Self::Empty { doc } => {
                *doc = NO_MORE_DOCS;
                Ok(NO_MORE_DOCS)
            }
            Self::Dense { doc, .. } => {
                let target = doc.wrapping_add(1);
                self.advance(target)
            }
            Self::Sparse { disi } => disi.next_doc(),
        }
    }

    #[inline]
    fn advance(&mut self, target: i32) -> Result<i32> {
        match self {
            Self::Empty { doc } => {
                *doc = NO_MORE_DOCS;
                Ok(NO_MORE_DOCS)
            }
            // `DenseNumericDocValues.advance` (`Lucene90DocValuesProducer.java:
            // 787-793`) tests only the upper bound. A `next_doc` past the end
            // overflows `doc + 1` to `Integer.MIN_VALUE` in Java exactly as it
            // wraps to `i32::MIN` here, and Java then stores that as the
            // document id; the iterator contract forbids the call, and both
            // sides answer it with the same rubbish rather than a check.
            Self::Dense { max_doc, doc } => {
                *doc = if target >= *max_doc {
                    NO_MORE_DOCS
                } else {
                    target
                };
                Ok(*doc)
            }
            Self::Sparse { disi } => disi.advance(target),
        }
    }

    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        match self {
            // `DocValues.empty*().advanceExact` (`DocValues.java:79-82` and the
            // other empty iterators): `doc = target; return false;`.
            Self::Empty { doc } => {
                *doc = target;
                Ok(false)
            }
            // `DenseNumericDocValues.advanceExact` (`Lucene90DocValuesProducer
            // .java:703-707`) sets the document and answers `true` without
            // testing anything: every document of a dense field has a value by
            // definition, and a target outside the segment is a caller error
            // the contract leaves undefined.
            Self::Dense { doc, .. } => {
                *doc = target;
                Ok(true)
            }
            Self::Sparse { disi } => disi.advance_exact(target),
        }
    }

    /// `docIDRunEnd()` of Lucene's dense and sparse iterators
    /// (`Lucene90DocValuesProducer.java:807,861`); an empty field has
    /// `DocIdSetIterator`'s default.
    fn doc_id_run_end(&mut self) -> Result<i32> {
        match self {
            Self::Empty { doc } => Ok(doc.wrapping_add(1)),
            Self::Dense { max_doc, .. } => Ok(*max_doc),
            Self::Sparse { disi } => disi.doc_id_run_end(),
        }
    }

    /// `intoBitSet(int, FixedBitSet, int)` of Lucene's dense and sparse
    /// iterators (`Lucene90DocValuesProducer.java:812-819,851-853`); an empty
    /// field has `DocIdSetIterator`'s default.
    #[allow(clippy::wrong_self_convention)] // Java's name
    fn into_bit_set(
        &mut self,
        up_to: i32,
        bit_set: &mut crate::util::FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        match self {
            Self::Empty { doc } => {
                debug_assert!(offset <= *doc);
                if *doc < up_to {
                    bit_set.set((*doc - offset) as usize);
                    *doc = NO_MORE_DOCS;
                }
                Ok(())
            }
            Self::Dense { max_doc, doc } => {
                debug_assert!(offset <= *doc);
                let up_to = up_to.min(*max_doc);
                if up_to > *doc {
                    bit_set.set_range((*doc - offset) as usize, (up_to - offset) as usize);
                    self.advance(up_to)?;
                }
                Ok(())
            }
            Self::Sparse { disi } => disi.into_bit_set(up_to, bit_set, offset),
        }
    }

    /// The ordinal of the current document within the value stream.
    ///
    /// A dense field indexes its values by document id and a sparse one by
    /// `IndexedDISI.index()`, which is what Lucene's `Dense*DocValues` and
    /// `Sparse*DocValues` do. The cursor is **not** checked for being
    /// positioned: `DocValuesIterator` leaves the result undefined unless it
    /// is, and Lucene reads at whatever `doc` holds — a constant field even
    /// answers with its constant after the iterator is exhausted
    /// (`Lucene90DocValuesProducer.java:881-885`). An out-of-range ordinal
    /// still cannot read out of bounds: it reaches `DirectReader::get_checked`,
    /// which reports the read past the end rather than serving it.
    #[inline]
    fn index(&self) -> i64 {
        match self {
            Self::Empty { .. } => -1,
            Self::Dense { doc, .. } => i64::from(*doc),
            Self::Sparse { disi } => i64::from(disi.index()),
        }
    }

    fn cost(&self, cost: i64) -> i64 {
        match self {
            Self::Empty { .. } => 0,
            Self::Dense { max_doc, .. } => i64::from(*max_doc),
            Self::Sparse { .. } => cost,
        }
    }
}

/// How a numeric entry's values are decoded, one at a time, from the file.
///
/// The three shapes are the ones `getNumeric` branches on
/// (`Lucene90DocValuesProducer.java:875-...`): a constant that lives in the
/// metadata, an ordinal into a unique-value table, and `gcd * packed + min`.
enum NumericValueSource {
    Constant(i64),
    /// Values split into blocks of `2^blockShift` with their own width, read
    /// through Java's `VaryingBPVReader`.
    Varying(RefCell<VaryingBpvReader>),
    Table {
        reader: DirectReaderValues,
        table: Vec<i64>,
        /// The packed region, kept for the bulk read path.
        slice: SharedRandomAccess,
        bits_per_value: i32,
        block_shift: i32,
    },
    Packed {
        reader: DirectReaderValues,
        min: i64,
        gcd: i64,
        /// The packed region, kept for the bulk read path.
        slice: SharedRandomAccess,
        bits_per_value: i32,
        block_shift: i32,
    },
}

/// The values a `rangeIntoBitSet` evaluates: Java's `LongValues`, whose reads
/// are fallible here
/// ([`with_fallible_values`](Lucene90DocValuesProducer::with_fallible_values)).
trait ValueReads {
    /// The value at `index`.
    fn read(&self, index: i64) -> Result<i64>;

    /// Writes the values of `[start, start + values.len())` to `values`, read
    /// in order; fails as the first [`read`](Self::read) of them that does.
    fn read_run(&self, start: i64, values: &mut [i64]) -> Result<()> {
        for (index, value) in (start..).zip(values) {
            *value = self.read(index)?;
        }
        Ok(())
    }
}

impl<F: Fn(i64) -> Result<i64>> ValueReads for F {
    fn read(&self, index: i64) -> Result<i64> {
        self(index)
    }
}

impl ValueReads for DirectReaderValues {
    fn read(&self, index: i64) -> Result<i64> {
        self.get_checked(index)
    }

    fn read_run(&self, start: i64, values: &mut [i64]) -> Result<()> {
        match self {
            Self::Direct(reader) => reader.fill_checked(start, values),
            Self::Zeroes | Self::Merge(_) => {
                for (index, value) in (start..).zip(values) {
                    *value = self.get_checked(index)?;
                }
                Ok(())
            }
        }
    }
}

impl ValueReads for NumericValueSource {
    fn read(&self, index: i64) -> Result<i64> {
        self.value(index)
    }

    /// The packed values are decoded as a run, and the GCD and the delta are
    /// applied to it afterwards, as `longValues` applies them
    /// (`applyGcdDelta`).
    fn read_run(&self, start: i64, values: &mut [i64]) -> Result<()> {
        if let Self::Packed {
            reader, min, gcd, ..
        } = self
        {
            reader.read_run(start, values)?;
            if *gcd == 1 && *min == 0 {
                // The values are stored as they are.
                return Ok(());
            }
            for value in values {
                *value = gcd.wrapping_mul(*value).wrapping_add(*min);
            }
            return Ok(());
        }
        for (index, value) in (start..).zip(values) {
            *value = self.value(index)?;
        }
        Ok(())
    }
}

/// The answer of [`NumericValueSource::encoded_range`].
enum EncodedRange<'a> {
    /// No document matches.
    Empty,
    /// The raw values of `reader` are compared with the translated bounds.
    Raw {
        reader: &'a DirectReaderValues,
        lo: i64,
        hi: i64,
    },
    /// The decoded values are compared with the original bounds.
    Decoded,
}

impl NumericValueSource {
    /// `merging` is the producer's: a merge instance reads the packed values,
    /// of one block or of blocks of different widths, through `DirectReader`'s
    /// merge instance.
    fn new(data: &dyn IndexInput, entry: &NumericEntry, merging: bool) -> Result<Self> {
        if entry.bits_per_value == 0 {
            return Ok(Self::Constant(entry.min_value));
        }
        let slice = shared_random_access(data, entry.values_offset, entry.values_length)?;
        if entry.block_shift >= 0 {
            // Dense or sparse, "split into blocks of different bits per value"
            // (`Lucene90DocValuesProducer.java:911-915, 1113-1117, 1173-1175`).
            return Ok(Self::Varying(RefCell::new(VaryingBpvReader::new(
                data, entry, slice, merging,
            )?)));
        }
        // `getDirectReaderInstance(slice, entry.bitsPerValue, 0L,
        // entry.numValues)` (`Lucene90DocValuesProducer.java:937, 1126`).
        let reader = if merging {
            DirectReaderValues::Merge(DirectReader::get_merge_instance(
                Arc::clone(&slice),
                i32::from(entry.bits_per_value),
                0,
                entry.num_values,
            ))
        } else {
            DirectReaderValues::Direct(
                DirectReader::with_random_access(
                    Arc::clone(&slice),
                    i32::from(entry.bits_per_value),
                    0,
                )?
                .with_segment(segment_of(
                    data,
                    entry.values_offset,
                    entry.values_length,
                )),
            )
        };
        let bits_per_value = i32::from(entry.bits_per_value);
        Ok(match entry.table {
            Some(ref table) => Self::Table {
                reader,
                table: table.clone(),
                slice,
                bits_per_value,
                block_shift: entry.block_shift,
            },
            None => Self::Packed {
                reader,
                min: entry.min_value,
                gcd: entry.gcd,
                slice,
                bits_per_value,
                block_shift: entry.block_shift,
            },
        })
    }

    /// How the range `[min_value, max_value]` is evaluated over these values.
    ///
    /// Equivalent to the `hasGcdEncoding && canTransformGcdBounds(...)` test of
    /// `getSortedNumeric` and the translation that follows it: a single-block
    /// entry without a table, with a GCD or a delta, is evaluated on its raw
    /// values when the bounds can be translated without overflow.
    fn encoded_range(&self, min_value: i64, max_value: i64) -> Result<EncodedRange<'_>> {
        let Self::Packed {
            reader,
            min,
            gcd,
            bits_per_value,
            ..
        } = self
        else {
            return Ok(EncodedRange::Decoded);
        };
        if (*gcd == 1 && *min == 0)
            || !Lucene90DocValuesProducer::can_transform_gcd_bounds(
                min_value,
                max_value,
                *min,
                *bits_per_value,
            )
        {
            return Ok(EncodedRange::Decoded);
        }
        Ok(
            match Lucene90DocValuesProducer::transform_gcd_bounds(
                min_value,
                max_value,
                *gcd,
                *min,
                *bits_per_value,
            )? {
                Some((lo, hi)) => EncodedRange::Raw { reader, lo, hi },
                None => EncodedRange::Empty,
            },
        )
    }

    /// PERF: the common layout is read inline; the others, whose error paths
    /// need a large frame, are out of line in [`value_slow`](Self::value_slow).
    #[inline(always)]
    fn value(&self, index: i64) -> Result<i64> {
        if let Self::Packed {
            reader: DirectReaderValues::Direct(reader),
            min,
            gcd,
            ..
        } = self
        {
            return Ok(gcd
                .wrapping_mul(reader.get_checked(index)?)
                .wrapping_add(*min));
        }
        self.value_slow(index)
    }

    #[inline(never)]
    fn value_slow(&self, index: i64) -> Result<i64> {
        match self {
            Self::Constant(value) => Ok(*value),
            Self::Varying(reader) => reader.borrow_mut().get_long_value(index),
            Self::Table { reader, table, .. } => {
                // `table[(int) values.get(index)]`: the JVM's
                // `ArrayIndexOutOfBoundsException` for an ordinal the table
                // does not hold.
                let ordinal = reader.get_checked(index)? as i32;
                usize::try_from(ordinal)
                    .ok()
                    .and_then(|ordinal| table.get(ordinal).copied())
                    .ok_or_else(|| array_index_out_of_bounds(i64::from(ordinal), table.len()))
            }
            // Java's arithmetic wraps here; a corrupt `min` or `gcd` must
            // produce the value Java would produce, not an overflow panic.
            Self::Packed {
                reader, min, gcd, ..
            } => Ok(gcd
                .wrapping_mul(reader.get_checked(index)?)
                .wrapping_add(*min)),
        }
    }
}

/// Reader for longs split into blocks of different bits per value.
///
/// Equivalent to `Lucene90DocValuesProducer.VaryingBPVReader`
/// (`Lucene90DocValuesProducer.java:2537-2607`). Each block starts with its
/// width byte and its `delta` long, followed, for a non-zero width, by the
/// byte length of its packed values and the values themselves. The values must
/// be requested in increasing order: the next block is reached by walking
/// from the current one, and any other block through the offsets jump table
/// the consumer writes after the last block. Each block's values are read the
/// way `getDirectReaderInstance` chooses (`Lucene90DocValuesProducer.java:866-873`):
/// through `DirectReader`'s merge instance, sized to the block, while the
/// producer serves a merge, and through a plain `DirectReader` otherwise.
struct VaryingBpvReader {
    slice: SharedRandomAccess,
    /// The jump table: the data-file offset of every block, `None` when the
    /// entry has none (`valueJumpTableOffset == -1`).
    rank_slice: Option<SharedRandomAccess>,
    values_offset: i64,
    shift: i32,
    mul: i64,
    mask: i64,
    block: i64,
    delta: i64,
    offset: i64,
    block_end_offset: i64,
    /// `entry.numValues`, which bounds the last block's merge instance.
    num_values: i64,
    /// The producer's `merging` flag.
    merging: bool,
    values: DirectReaderValues,
}

/// The `LongValues` `getDirectReaderInstance` returns
/// (`Lucene90DocValuesProducer.java:866-873`) — what a single-block numeric
/// entry reads its values through, and what Java's `VaryingBPVReader.values`
/// holds for the block it sits on.
enum DirectReaderValues {
    /// `LongValues.ZEROES`, the values of a width-0 block.
    Zeroes,
    /// `DirectReader.getInstance(slice, bitsPerValue, offset)`.
    Direct(DirectReader),
    /// `DirectReader.getMergeInstance(slice, bitsPerValue, offset, numValues)`.
    Merge(crate::util::packed::DirectReaderMergeInstance),
}

impl DirectReaderValues {
    #[inline]
    fn get_checked(&self, index: i64) -> Result<i64> {
        match self {
            Self::Zeroes => Ok(0),
            Self::Direct(values) => values.get_checked(index),
            Self::Merge(values) => values.get_checked(index),
        }
    }
}

impl VaryingBpvReader {
    fn new(
        data: &dyn IndexInput,
        entry: &NumericEntry,
        slice: SharedRandomAccess,
        merging: bool,
    ) -> Result<Self> {
        let rank_slice = if entry.value_jump_table_offset == -1 {
            None
        } else {
            Some(shared_random_access(
                data,
                entry.value_jump_table_offset,
                data.length().wrapping_sub(entry.value_jump_table_offset),
            )?)
        };
        let shift = entry.block_shift;
        Ok(Self {
            slice,
            rank_slice,
            values_offset: entry.values_offset,
            shift,
            mul: entry.gcd,
            // Java's `(1 << shift) - 1` is an `int`.
            mask: i64::from(1i32.wrapping_shl(shift as u32).wrapping_sub(1)),
            block: -1,
            delta: 0,
            offset: 0,
            block_end_offset: 0,
            num_values: entry.num_values,
            merging,
            values: DirectReaderValues::Zeroes,
        })
    }

    /// `getLongValue(long)`.
    fn get_long_value(&mut self, index: i64) -> Result<i64> {
        // Java's `index >>> shift` on a `long`, whose shift count is masked to
        // six bits.
        let block = ((index as u64).wrapping_shr(self.shift as u32)) as i64;
        if self.block != block {
            let mut bits_per_value;
            loop {
                // If the needed block is the one directly following the
                // current block, it is cheaper to avoid the cache.
                if let Some(ref rank_slice) = self.rank_slice {
                    if block != self.block.wrapping_add(1) {
                        // Java's `long` arithmetic wraps: a corrupt jump-table
                        // entry yields an offset the next checked read rejects.
                        self.block_end_offset = lock_random_access_input(rank_slice)
                            .read_long_at(block.wrapping_mul(8))?
                            .wrapping_sub(self.values_offset);
                        self.block = block.wrapping_sub(1);
                    }
                }
                let mut slice = lock_random_access_input(&self.slice);
                self.offset = self.block_end_offset;
                // `slice.readByte` is signed in Java.
                bits_per_value = i32::from(slice.read_byte_at(self.offset)? as i8);
                self.offset = self.offset.wrapping_add(1);
                self.delta = slice.read_long_at(self.offset)?;
                self.offset = self.offset.wrapping_add(8);
                if bits_per_value == 0 {
                    self.block_end_offset = self.offset;
                } else {
                    let length = slice.read_int_at(self.offset)?;
                    self.offset = self.offset.wrapping_add(4);
                    self.block_end_offset = self.offset.wrapping_add(i64::from(length));
                }
                self.block = self.block.wrapping_add(1);
                if self.block == block {
                    break;
                }
            }
            // `Math.toIntExact(Math.min(1 << shift, entry.numValues - (block
            // << shift)))`, computed for every block, a width-0 one included.
            let num_values = crate::error::to_int_exact(std::cmp::min(
                i64::from(1i32.wrapping_shl(self.shift as u32)),
                self.num_values
                    .wrapping_sub(block.wrapping_shl(self.shift as u32)),
            ))?;
            self.values = if bits_per_value == 0 {
                DirectReaderValues::Zeroes
            } else if self.merging {
                DirectReaderValues::Merge(DirectReader::get_merge_instance(
                    Arc::clone(&self.slice),
                    bits_per_value,
                    self.offset,
                    i64::from(num_values),
                ))
            } else {
                DirectReaderValues::Direct(DirectReader::with_random_access(
                    Arc::clone(&self.slice),
                    bits_per_value,
                    self.offset,
                )?)
            };
        }
        let value = self.values.get_checked(index & self.mask)?;
        Ok(self.mul.wrapping_mul(value).wrapping_add(self.delta))
    }
}

/// `Object.toString()` of the anonymous `Lucene90DocValuesProducer$n` class
/// a getter returns; none of them declares a `toString()`. The numbering is
/// javac's, in source order (`javap` on `lucene-core-10.5.0.jar`).
fn producer_anonymous_to_string(n: u32) -> String {
    crate::index::index_reader::java_object_to_string_stand_in(&format!(
        "org.apache.lucene.codecs.lucene90.Lucene90DocValuesProducer${n}"
    ))
}

/// The anonymous class `getNumeric(NumericEntry)` returns for `docs` and
/// `values` (`Lucene90DocValuesProducer.java:875-1087`): `$1`-`$5` dense and
/// `$6`-`$10` sparse, each in the order constant, blocks, table, plain packed,
/// `gcd`/`min` packed; an empty entry is `DocValues.emptyNumeric()`.
fn numeric_to_string(docs: &DocsCursor, values: &NumericValueSource) -> String {
    let base = match docs {
        DocsCursor::Empty { .. } => {
            return crate::index::index_reader::java_object_to_string_stand_in(
                "org.apache.lucene.index.DocValues$2",
            )
        }
        DocsCursor::Dense { .. } => 1,
        DocsCursor::Sparse { .. } => 6,
    };
    let offset = match values {
        NumericValueSource::Constant(_) => 0,
        NumericValueSource::Varying(_) => 1,
        NumericValueSource::Table { .. } => 2,
        NumericValueSource::Packed { min: 0, gcd: 1, .. } => 3,
        NumericValueSource::Packed { .. } => 4,
    };
    producer_anonymous_to_string(base + offset)
}

/// Whether ordinals take the specialised single-block path of `getSorted` and
/// `getSortedSet` (`ordsEntry.blockShift < 0 && ordsEntry.bitsPerValue > 0`).
fn single_block_ordinals(values: &NumericValueSource) -> bool {
    matches!(
        values,
        NumericValueSource::Table { .. } | NumericValueSource::Packed { .. }
    )
}

/// The anonymous `BaseSortedDocValues` `getSorted(SortedEntry)` returns
/// (`Lucene90DocValuesProducer.java:1481-1623`): `$20` dense and `$21` sparse
/// on the single-block path, `$22` otherwise.
fn sorted_to_string(docs: &DocsCursor, values: &NumericValueSource) -> String {
    producer_anonymous_to_string(match docs {
        DocsCursor::Dense { .. } if single_block_ordinals(values) => 20,
        DocsCursor::Sparse { .. } if single_block_ordinals(values) => 21,
        _ => 22,
    })
}
/// A `NUMERIC` field, read one value at a time.
pub(crate) struct LazyNumericDocValues {
    docs: DocsCursor,
    values: NumericValueSource,
    cost: i64,
    /// Scratch buffer the bulk read path reuses between calls.
    ///
    /// Equivalent to the `private byte[] bulkBytes` each of Lucene's dense
    /// numeric views keeps.
    bulk_bytes: Vec<u8>,
}

impl LazyNumericDocValues {
    fn new(
        data: &dyn IndexInput,
        disi_data: Option<&dyn IndexInput>,
        max_doc: i32,
        entry: &NumericEntry,
        merging: bool,
    ) -> Result<Self> {
        let docs = DocsCursor::new(
            data,
            disi_data,
            max_doc,
            entry.docs_with_field_offset,
            entry.docs_with_field_length,
            entry.jump_table_entry_count,
            entry.dense_rank_power,
            entry.num_values,
        )?;
        Ok(Self {
            docs,
            values: NumericValueSource::new(data, entry, merging)?,
            cost: entry.num_values,
            bulk_bytes: Vec::new(),
        })
    }

    /// Sets the bit `doc - offset` of every document of
    /// `[self.doc_id(), up_to)` whose value is in `[min_value, max_value]`,
    /// and leaves the iterator on the first document at or above `up_to`.
    ///
    /// Equivalent to `TwoPhaseIterator.intoBitSet`
    /// (`TwoPhaseIterator.java:147-154`) over this iterator with the check
    /// `DocValuesRangeIterator.forRange` installs, `v >= min && v <= max`: the
    /// same documents, values and order.
    ///
    /// PERF: the JIT inlines `nextDoc`, `matches` and `longValue` in that
    /// loop. Here they are direct calls, and in a dense field, where the next
    /// document is the next value, the values are read in runs.
    pub(crate) fn confirm_range_into_bit_set(
        &mut self,
        up_to: i32,
        min_value: i64,
        max_value: i64,
        bit_set: &mut crate::util::FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        if let DocsCursor::Dense { max_doc, doc } = &mut self.docs {
            let end = up_to.min(*max_doc);
            let mut run = [0i64; 64];
            while *doc < end {
                let count = (end - *doc).min(64);
                let run = &mut run[..count as usize];
                self.values.read_run(i64::from(*doc), run)?;
                let mask = range_mask(run, min_value, max_value);
                if mask != 0 {
                    bit_set.or_mask((*doc - offset) as usize, mask, count as usize);
                }
                *doc += count;
            }
            if *doc >= *max_doc {
                *doc = NO_MORE_DOCS;
            }
            return Ok(());
        }
        let mut doc = self.docs.doc_id();
        while doc < up_to {
            let value = self.long_value()?;
            if value >= min_value && value <= max_value {
                bit_set.set((doc - offset) as usize);
            }
            doc = self.docs.next_doc()?;
        }
        Ok(())
    }

    /// Reads one value per document, which is what the bulk path falls back to.
    ///
    /// Equivalent to the `super.longValues(...)` call each of Lucene's
    /// overrides makes when the fast path does not apply.
    fn long_values_one_by_one(
        &mut self,
        size: i32,
        docs: &[i32],
        docs_offset: i32,
        values: &mut [i64],
        values_offset: i32,
        default_value: i64,
    ) -> Result<()> {
        // `NumericDocValues.longValues(int, int[], int, long[], int, long)`:
        // `int` indices, which wrap, and Java's array accesses.
        let end = docs_offset.wrapping_add(size);
        let (mut di, mut vi) = (docs_offset, values_offset);
        while di < end {
            let value = if self.advance_exact(int_array_get(docs, di)?)? {
                self.long_value()?
            } else {
                default_value
            };
            *long_array_slot(values, vi)? = value;
            di += 1;
            vi = vi.wrapping_add(1);
        }
        Ok(())
    }
}

impl DocIdSetIterator for LazyNumericDocValues {
    fn java_to_string(&self) -> String {
        numeric_to_string(&self.docs, &self.values)
    }

    #[inline]
    fn doc_id(&self) -> i32 {
        self.docs.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.docs.next_doc()
    }

    #[inline]
    fn advance(&mut self, target: i32) -> Result<i32> {
        self.docs.advance(target)
    }

    fn cost(&self) -> i64 {
        self.docs.cost(self.cost)
    }

    fn into_bit_set(
        &mut self,
        up_to: i32,
        bit_set: &mut crate::util::FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        self.docs.into_bit_set(up_to, bit_set, offset)
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        self.docs.doc_id_run_end()
    }

    /// The concrete-type hook
    /// [`DocValuesRangeIterator`](crate::search::DocValuesRangeIterator) reads.
    fn disi_as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }

    /// See [`disi_as_any_mut`](Self::disi_as_any_mut).
    fn disi_into_any(self: Box<Self>) -> Option<Box<dyn std::any::Any>> {
        Some(self)
    }
}

impl DocValuesIterator for LazyNumericDocValues {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.docs.advance_exact(target)
    }
}

impl NumericDocValues for LazyNumericDocValues {
    /// Reads a run of documents' values in one go where the layout allows it.
    ///
    /// Equivalent to the `longValues` override each of Lucene's dense numeric
    /// views carries: when the values are byte-aligned and the documents form a
    /// contiguous run, the whole run is read as bytes and decoded in bulk, and
    /// the table or GCD is applied afterwards. Anything else falls back to the
    /// generic one-value-per-document path.
    fn long_values(
        &mut self,
        size: i32,
        docs: &[i32],
        docs_offset: i32,
        values: &mut [i64],
        values_offset: i32,
        default_value: i64,
    ) -> Result<()> {
        // The bulk path only applies to a dense field: a sparse one has no
        // value for every document in the run.
        if !self.docs.is_dense() {
            return self.long_values_one_by_one(
                size,
                docs,
                docs_offset,
                values,
                values_offset,
                default_value,
            );
        }
        let mut bulk_bytes = std::mem::take(&mut self.bulk_bytes);
        let decoded = match &self.values {
            NumericValueSource::Table {
                slice,
                bits_per_value,
                block_shift,
                table,
                reader: _,
            } => {
                let mut borrowed = lock_random_access_input(slice);
                let done = Lucene90DocValuesProducer::bulk_decode_byte_aligned_values(
                    borrowed.as_mut(),
                    *bits_per_value,
                    *block_shift,
                    size,
                    docs,
                    docs_offset,
                    values,
                    values_offset,
                    &mut bulk_bytes,
                )?;
                if done {
                    Lucene90DocValuesProducer::apply_table(values, values_offset, table, size)?;
                }
                done
            }
            NumericValueSource::Packed {
                slice,
                bits_per_value,
                block_shift,
                min,
                gcd,
                reader: _,
            } => {
                let mut borrowed = lock_random_access_input(slice);
                let done = Lucene90DocValuesProducer::bulk_decode_byte_aligned_values(
                    borrowed.as_mut(),
                    *bits_per_value,
                    *block_shift,
                    size,
                    docs,
                    docs_offset,
                    values,
                    values_offset,
                    &mut bulk_bytes,
                )?;
                if done && !(*gcd == 1 && *min == 0) {
                    Lucene90DocValuesProducer::apply_gcd_delta(
                        values,
                        values_offset,
                        *gcd,
                        *min,
                        size,
                    )?;
                }
                done
            }
            NumericValueSource::Constant(_) | NumericValueSource::Varying(_) => false,
        };
        self.bulk_bytes = bulk_bytes;
        if decoded {
            if size != 0 {
                // The cursor is left on the last document of the run, as
                // Lucene's override leaves it: `doc = docs[docsOffset + size - 1]`.
                self.docs.set_doc_id(int_array_get(
                    docs,
                    docs_offset.wrapping_add(size).wrapping_sub(1),
                )?);
            }
            return Ok(());
        }
        self.long_values_one_by_one(
            size,
            docs,
            docs_offset,
            values,
            values_offset,
            default_value,
        )
    }

    /// Equivalent to the `rangeIntoBitSet` overrides of Lucene's dense,
    /// single-block, untabled numeric views
    /// (`Lucene90DocValuesProducer.java:1003-1014, 1051-1085`): the values are
    /// read by document number, through the producer's `rangeIntoBitSet`,
    /// without moving the iterator. With a GCD or a delta the raw values are
    /// compared with the translated bounds (`rangeGcdDeltaIntoBitSet`), or the
    /// decoded ones with the original bounds when the translation could
    /// overflow. Every other layout keeps `NumericDocValues.rangeIntoBitSet`,
    /// as in Java.
    fn range_into_bit_set(
        &mut self,
        from_doc: i32,
        to_doc: i32,
        min_value: i64,
        max_value: i64,
        bit_set: &mut crate::util::FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        if self.docs.is_dense() && matches!(self.values, NumericValueSource::Packed { .. }) {
            let values = &self.values;
            return match values.encoded_range(min_value, max_value)? {
                EncodedRange::Empty => Ok(()),
                EncodedRange::Raw { reader, lo, hi } => {
                    Lucene90DocValuesProducer::range_into_bit_set(
                        reader, from_doc, to_doc, lo, hi, bit_set, offset,
                    )
                }
                EncodedRange::Decoded => Lucene90DocValuesProducer::range_into_bit_set(
                    values, from_doc, to_doc, min_value, max_value, bit_set, offset,
                ),
            };
        }
        // `NumericDocValues.rangeIntoBitSet`.
        for d in from_doc..to_doc {
            if self.advance_exact(d)? {
                let v = self.long_value()?;
                if v >= min_value && v <= max_value {
                    bit_set.set((d - offset) as usize);
                }
            }
        }
        Ok(())
    }

    #[inline]
    fn long_value(&self) -> Result<i64> {
        // No positioning check, for the reason given on `DocsCursor::index`:
        // Lucene reads at whatever the cursor holds, and a constant field
        // answers with its constant whether or not the iterator is positioned.
        // A packed or table-encoded field instead reaches `get_checked`, which
        // reports the out-of-range read exactly where Java throws.
        self.values.value(self.docs.index())
    }
}

/// A `BINARY` field, whose values are cut out of the data region on demand.
struct LazyBinaryDocValues {
    docs: DocsCursor,
    bytes: RefCell<Box<dyn RandomAccessInput>>,
    addresses: Option<DirectMonotonicReader>,
    fixed_length: i32,
    /// `bytes.bytes`: the `new byte[entry.maxLength]` each of Java's binary
    /// views reads its values into.
    buffer: RefCell<Vec<u8>>,
    cost: i64,
}

impl LazyBinaryDocValues {
    fn new(
        data: &dyn IndexInput,
        disi_data: Option<&dyn IndexInput>,
        max_doc: i32,
        entry: &BinaryEntry,
    ) -> Result<Self> {
        let docs = DocsCursor::new(
            data,
            disi_data,
            max_doc,
            entry.docs_with_field_offset,
            entry.docs_with_field_length,
            entry.jump_table_entry_count,
            entry.dense_rank_power,
            i64::from(entry.num_docs_with_field),
        )?;
        let bytes = data.random_access_slice(entry.data_offset, entry.data_length)?;
        let addresses = match entry.addresses_meta {
            Some(ref meta) => {
                let slice =
                    shared_random_access(data, entry.addresses_offset, entry.addresses_length)?;
                Some(DirectMonotonicReader::with_random_access(
                    meta.clone(),
                    slice,
                )?)
            }
            None => None,
        };
        // `new BytesRef(new byte[length], 0, length)` for a fixed length,
        // `new byte[entry.maxLength]` otherwise; the two lengths are equal in
        // the former case.
        let buffer = RefCell::new(new_byte_array(entry.max_length)?);
        Ok(Self {
            docs,
            bytes: RefCell::new(bytes),
            addresses,
            fixed_length: entry.min_length,
            buffer,
            cost: i64::from(entry.num_docs_with_field),
        })
    }
}

impl DocIdSetIterator for LazyBinaryDocValues {
    /// The anonymous class `getBinary` returns
    /// (`Lucene90DocValuesProducer.java:1320-1470`): `$16`/`$17` dense fixed
    /// and variable length, `$18`/`$19` sparse; an empty entry is
    /// `DocValues.emptyBinary()`.
    fn java_to_string(&self) -> String {
        let n = match (&self.docs, self.addresses.is_none()) {
            (DocsCursor::Empty { .. }, _) => {
                return crate::index::index_reader::java_object_to_string_stand_in(
                    "org.apache.lucene.index.DocValues$1",
                )
            }
            (DocsCursor::Dense { .. }, true) => 16,
            (DocsCursor::Dense { .. }, false) => 17,
            (DocsCursor::Sparse { .. }, true) => 18,
            (DocsCursor::Sparse { .. }, false) => 19,
        };
        producer_anonymous_to_string(n)
    }

    fn doc_id(&self) -> i32 {
        self.docs.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.docs.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.docs.advance(target)
    }

    fn cost(&self) -> i64 {
        self.docs.cost(self.cost)
    }

    fn into_bit_set(
        &mut self,
        up_to: i32,
        bit_set: &mut crate::util::FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        self.docs.into_bit_set(up_to, bit_set, offset)
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        self.docs.doc_id_run_end()
    }
}

impl DocValuesIterator for LazyBinaryDocValues {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.docs.advance_exact(target)
    }
}

impl BinaryDocValues for LazyBinaryDocValues {
    /// Equivalent to the `binaryValue()` of the four binary views of
    /// `getBinary` (`Lucene90DocValuesProducer.java:1343-1470`): a fixed
    /// length reads `length` bytes at `(long) index * length`, a variable one
    /// reads `(int) (addresses.get(index + 1) - start)` bytes at
    /// `start = addresses.get(index)`, both into the `byte[maxLength]` buffer
    /// through `RandomAccessInput.readBytes`, which raises what Java raises for
    /// a region the slice or the buffer does not hold.
    fn binary_value(&self) -> Result<BytesRef> {
        let index = self.docs.index();
        let (start, length) = match self.addresses {
            Some(ref addresses) => {
                let start = addresses.get_checked(index)?;
                let end = addresses.get_checked(index.wrapping_add(1))?;
                (start, end.wrapping_sub(start) as i32)
            }
            None => (
                index.wrapping_mul(i64::from(self.fixed_length)),
                self.fixed_length,
            ),
        };
        let mut buffer = self.buffer.borrow_mut();
        // A negative `int` length reaches the read as Java passes it; the
        // input rejects the range it does not hold.
        self.bytes
            .borrow_mut()
            .read_bytes_at(start, &mut buffer, 0, length as usize)?;
        Ok(BytesRef::new(buffer[..length as usize].to_vec()))
    }

    /// Equivalent to the `binaryValues` overrides of the two dense views of
    /// `getBinary` (`Lucene90DocValuesProducer.java:1348-1367, 1391-1424`): a
    /// run of consecutive documents takes one read of the data, any other batch
    /// one read per document. The sparse views keep the default.
    ///
    /// Java's results are slices of one `byte[]`; a [`BytesRef`] owns its bytes
    /// here, so each one is copied out of the bulk read.
    fn binary_values(
        &mut self,
        size: i32,
        docs: &[i32],
        docs_offset: i32,
        values: &mut [Option<BytesRef>],
        values_offset: i32,
    ) -> Result<()> {
        if !self.docs.is_dense() {
            return binary_values_one_by_one(self, size, docs, docs_offset, values, values_offset);
        }
        if size == 0 {
            return Ok(());
        }
        let contiguous = Lucene90DocValuesProducer::is_contiguous(size, docs, docs_offset);
        let mut bytes = self.bytes.borrow_mut();
        match self.addresses {
            None => {
                let length = self.fixed_length;
                let mut bulk = new_byte_array(size.wrapping_mul(length))?;
                if contiguous? {
                    let first = i64::from(int_array_get(docs, docs_offset)?);
                    let total = bulk.len();
                    bytes.read_bytes_at(
                        first.wrapping_mul(i64::from(length)),
                        &mut bulk,
                        0,
                        total,
                    )?;
                } else {
                    for i in 0..size {
                        let doc = i64::from(int_array_get(docs, docs_offset.wrapping_add(i))?);
                        bytes.read_bytes_at(
                            doc.wrapping_mul(i64::from(length)),
                            &mut bulk,
                            i.wrapping_mul(length) as usize,
                            length as usize,
                        )?;
                    }
                }
                for i in 0..size {
                    *binary_slot(values, values_offset.wrapping_add(i))? =
                        Some(bulk_slice(&bulk, i.wrapping_mul(length), length)?);
                }
            }
            Some(ref addresses) => {
                // `(startOffset, (int) (addresses.get(doc + 1L) - startOffset))`.
                let bounds = |doc: i32| -> Result<(i64, i32)> {
                    let start = addresses.get_checked(i64::from(doc))?;
                    let end = addresses.get_checked(i64::from(doc) + 1)?;
                    Ok((start, end.wrapping_sub(start) as i32))
                };
                if contiguous? {
                    let first_doc = int_array_get(docs, docs_offset)?;
                    let last_doc =
                        int_array_get(docs, docs_offset.wrapping_add(size).wrapping_sub(1))?;
                    let first_start = addresses.get_checked(i64::from(first_doc))?;
                    let last_end = addresses.get_checked(i64::from(last_doc) + 1)?;
                    let mut bulk = new_byte_array(last_end.wrapping_sub(first_start) as i32)?;
                    let total = bulk.len();
                    bytes.read_bytes_at(first_start, &mut bulk, 0, total)?;
                    for i in 0..size {
                        let (start, length) =
                            bounds(int_array_get(docs, docs_offset.wrapping_add(i))?)?;
                        *binary_slot(values, values_offset.wrapping_add(i))? = Some(bulk_slice(
                            &bulk,
                            start.wrapping_sub(first_start) as i32,
                            length,
                        )?);
                    }
                } else {
                    for i in 0..size {
                        let (start, length) =
                            bounds(int_array_get(docs, docs_offset.wrapping_add(i))?)?;
                        let mut value = new_byte_array(length)?;
                        let total = value.len();
                        bytes.read_bytes_at(start, &mut value, 0, total)?;
                        *binary_slot(values, values_offset.wrapping_add(i))? =
                            Some(BytesRef::new(value));
                    }
                }
            }
        }
        drop(bytes);
        self.docs.set_doc_id(int_array_get(
            docs,
            docs_offset.wrapping_add(size).wrapping_sub(1),
        )?);
        Ok(())
    }
}

/// Java's `array[index]` slot on a `BytesRef[]`, for a store.
fn binary_slot(array: &mut [Option<BytesRef>], index: i32) -> Result<&mut Option<BytesRef>> {
    let length = array.len();
    usize::try_from(index)
        .ok()
        .and_then(|i| array.get_mut(i))
        .ok_or_else(|| array_index_out_of_bounds(i64::from(index), length))
}

/// `new BytesRef(bulk, offset, length)`, copied. The constructor asserts
/// `isValid()`, whose `IllegalStateException` a slice outside `bulk` raises.
fn bulk_slice(bulk: &[u8], offset: i32, length: i32) -> Result<BytesRef> {
    usize::try_from(offset)
        .ok()
        .zip(usize::try_from(length).ok())
        .and_then(|(start, len)| bulk.get(start..start.checked_add(len)?))
        .map(|slice| BytesRef::new(slice.to_vec()))
        .ok_or_else(|| {
            LuceneError::illegal_state(format!(
                "offset+length out of bounds: offset={offset},length={length},bytes.length={}",
                bulk.len()
            ))
        })
}

/// A terms enum over one term dictionary.
///
/// Ports `Lucene90DocValuesProducer.TermsDict`: the terms of each 64-term block
/// are LZ4-compressed against the block's first term, which is stored raw, so
/// reaching an ordinal means seeking to its block, decompressing it once, and
/// walking forward. Only the block a lookup lands in is ever decompressed. A
/// term is sought through the reverse index — every `2^termsDictIndexShift`-th
/// term, stored raw — which narrows the search to one run of blocks before
/// their first terms are binary-searched (`seekTermsIndex`, `seekBlock`).
struct TermsDict {
    bytes: Box<dyn IndexInput>,
    block_addresses: DirectMonotonicReader,
    /// `indexAddresses`: where each term of the reverse index starts.
    index_addresses: DirectMonotonicReader,
    /// `indexBytes`: the terms of the reverse index.
    index_bytes: SharedRandomAccess,
    index_shift: i32,
    size: i64,
    data_length: i64,
    ord: i64,
    /// `term`: `new BytesRef(entry.maxTermLength)`
    /// (`Lucene90DocValuesProducer.java:1785`), a buffer of `maxTermLength`
    /// bytes whose `length` is the current term's, which
    /// [`TermsEnum::term`](crate::index::TermsEnum::term) and
    /// [`TermsEnum::next`](crate::index::TermsEnum::next) lend as Java returns
    /// `term` (`Lucene90DocValuesProducer.java:1795-1816, 1972-1974`).
    term: BytesRef,
    /// `blockBuffer.bytes`: `entry.maxBlockLength + entry.maxTermLength +
    /// LZ4_DECOMPRESSOR_PADDING` bytes.
    block_buffer: Vec<u8>,
    /// `blockBuffer.offset`.
    block_offset: i32,
    /// `blockBuffer.length`.
    block_length: i32,
    /// `blockInput.pos`.
    block_pos: i32,
    /// Whether `blockInput` reads `blockBuffer.bytes`; until its first
    /// `reset` it reads `BytesRef.EMPTY_BYTES`, as `new ByteArrayDataInput()`
    /// does.
    block_input_reset: bool,
    current_compressed_block_start: i64,
    current_compressed_block_end: i64,
    /// `BaseTermsEnum`'s attribute source.
    atts: crate::util::AttributeSource,
}

impl TermsDict {
    /// `TermsDict.LZ4_DECOMPRESSOR_PADDING`.
    const LZ4_DECOMPRESSOR_PADDING: i32 = 7;

    /// Equivalent to `TermsDict(TermsDictEntry, IndexInput)`
    /// (`Lucene90DocValuesProducer.java:1771-1791`).
    fn new(data: &dyn IndexInput, entry: &TermsDictEntry) -> Result<Self> {
        let addresses = shared_random_access(
            data,
            entry.terms_addresses_offset,
            entry.terms_addresses_length,
        )?;
        let block_addresses = DirectMonotonicReader::with_random_access(
            Arc::clone(&entry.terms_addresses_meta),
            addresses,
        )?;
        let bytes = data.slice("terms", entry.terms_data_offset, entry.terms_data_length)?;
        let index_addresses_slice = shared_random_access(
            data,
            entry.terms_index_addresses_offset,
            entry.terms_index_addresses_length,
        )?;
        let index_addresses = DirectMonotonicReader::with_random_access(
            Arc::clone(&entry.terms_index_addresses_meta),
            index_addresses_slice,
        )?;
        let index_bytes =
            shared_random_access(data, entry.terms_index_offset, entry.terms_index_length)?;
        let term = new_byte_array(entry.max_term_length)?;
        // `int` arithmetic, which wraps.
        let buffer_size = entry
            .max_block_length
            .wrapping_add(entry.max_term_length)
            .wrapping_add(Self::LZ4_DECOMPRESSOR_PADDING);
        let block_buffer = new_byte_array(buffer_size)?;
        Ok(Self {
            bytes,
            block_addresses,
            index_addresses,
            index_bytes,
            index_shift: entry.terms_dict_index_shift,
            size: entry.terms_dict_size,
            data_length: entry.terms_data_length,
            ord: -1,
            term: BytesRef {
                bytes: term,
                offset: 0,
                length: 0,
            },
            block_buffer,
            block_offset: 0,
            block_length: buffer_size,
            block_pos: 0,
            block_input_reset: false,
            current_compressed_block_start: -1,
            current_compressed_block_end: -1,
            atts: crate::util::AttributeSource::new(),
        })
    }

    /// The current term: `term.bytes[0, term.length)`.
    fn term_bytes(&self) -> &[u8] {
        &self.term.bytes[..self.term.length]
    }

    /// Reads `length` bytes from `bytes` into `term.bytes[0, length)` and
    /// makes them the term: `term.length = length; bytes.readBytes(term.bytes,
    /// 0, term.length)`. The input rejects a length the buffer does not hold.
    fn read_term_from_bytes(&mut self, length: i32) -> Result<()> {
        self.bytes
            .read_bytes(Some(&mut self.term.bytes), 0, length as usize)?;
        // Non-negative: the read rejected a negative `length`.
        self.term.length = length as usize;
        Ok(())
    }

    /// `blockInput.readByte()`: `bytes[pos++]`, which raises the JVM's
    /// `ArrayIndexOutOfBoundsException` past the end of the array (not of the
    /// input's limit, which `ByteArrayDataInput.readByte` does not check).
    fn block_read_byte(&mut self) -> Result<u8> {
        let pos = self.block_pos;
        self.block_pos = pos.wrapping_add(1);
        let array: &[u8] = if self.block_input_reset {
            &self.block_buffer
        } else {
            &[]
        };
        usize::try_from(pos)
            .ok()
            .and_then(|i| array.get(i).copied())
            .ok_or_else(|| array_index_out_of_bounds(i64::from(pos), array.len()))
    }

    /// `blockInput.readVInt()`: `DataInput.readVInt`, whose shifts are Java's
    /// `int` shifts.
    fn block_read_v_int(&mut self) -> Result<i32> {
        let mut b = self.block_read_byte()?;
        let mut i = i32::from(b & 0x7F);
        let mut shift = 7u32;
        while b & 0x80 != 0 {
            b = self.block_read_byte()?;
            i |= i32::from(b & 0x7F).wrapping_shl(shift);
            shift = shift.wrapping_add(7);
        }
        Ok(i)
    }

    /// Reads the `index`-th term of the reverse index into `term`.
    ///
    /// Equivalent to `TermsDict.getTermFromIndex(long)`
    /// (`Lucene90DocValuesProducer.java:1842-1848`).
    fn get_term_from_index(&mut self, index: i64) -> Result<()> {
        debug_assert!(
            index >= 0
                && index
                    <= (self.size.wrapping_sub(1) as u64).wrapping_shr(self.index_shift as u32)
                        as i64
        );
        let start = self.index_addresses.get_checked(index)?;
        let end = self.index_addresses.get_checked(index.wrapping_add(1))?;
        // `term.length = (int) (indexAddresses.get(index + 1) - start)`.
        let length = end.wrapping_sub(start) as i32;
        lock_random_access_input(&self.index_bytes).read_bytes_at(
            start,
            &mut self.term.bytes,
            0,
            length as usize,
        )?;
        // Non-negative: the read rejected a negative `length`.
        self.term.length = length as usize;
        Ok(())
    }

    /// Finds the last term of the reverse index that is at most `text`, or
    /// -1 when there is none.
    ///
    /// Equivalent to `TermsDict.seekTermsIndex(BytesRef)`
    /// (`Lucene90DocValuesProducer.java:1850-1870`).
    fn seek_terms_index(&mut self, text: &[u8]) -> Result<i64> {
        let mut lo = 0i64;
        let mut hi = self
            .size
            .wrapping_sub(1)
            .wrapping_shr(self.index_shift as u32);
        while lo <= hi {
            let mid = ((lo.wrapping_add(hi) as u64) >> 1) as i64;
            self.get_term_from_index(mid)?;
            if self.term_bytes() <= text {
                lo = mid + 1;
            } else {
                hi = mid - 1;
            }
        }

        // Java's asserts read the index terms into `term`, as they do here.
        debug_assert!(
            hi < 0 || {
                self.get_term_from_index(hi)?;
                self.term_bytes() <= text
            }
        );
        debug_assert!(
            hi == self
                .size
                .wrapping_sub(1)
                .wrapping_shr(self.index_shift as u32)
                || {
                    self.get_term_from_index(hi + 1)?;
                    self.term_bytes() > text
                }
        );
        debug_assert!((hi < 0) ^ (self.size > 0)); // return -1 iff empty term dict
        Ok(hi)
    }

    /// Reads the first term of `block` into `term`, leaving `ord` alone.
    ///
    /// Equivalent to `TermsDict.getFirstTermFromBlock(long)`
    /// (`Lucene90DocValuesProducer.java:1872-1879`).
    fn get_first_term_from_block(&mut self, block: i64) -> Result<()> {
        debug_assert!(
            block >= 0
                && block
                    <= ((self.size.wrapping_sub(1) as u64) >> TERMS_DICT_BLOCK_LZ4_SHIFT) as i64
        );
        let block_address = self.block_addresses.get_checked(block)?;
        self.bytes.seek(block_address)?;
        let length = self.bytes.read_v_int()?;
        self.read_term_from_bytes(length)
    }

    /// Positions the enum on the first term of the block whose first term is
    /// the last one at most `text` — the first block when `text` sorts before
    /// every term — and returns that block, which is -1 in the latter case
    /// and -2 for an empty dictionary.
    ///
    /// Equivalent to `TermsDict.seekBlock(BytesRef)`
    /// (`Lucene90DocValuesProducer.java:1881-1919`).
    fn seek_block(&mut self, text: &[u8]) -> Result<i64> {
        let index = self.seek_terms_index(text)?;
        if index == -1 {
            // empty terms dict
            self.ord = 0;
            return Ok(-2);
        }

        let ord_lo = index.wrapping_shl(self.index_shift as u32);
        // `Math.min(entry.termsDictSize, ordLo + (1L << entry.termsDictIndexShift))
        // - 1L` (`Lucene90DocValuesProducer.java:1887`): `long` arithmetic, which
        // wraps, and `termsDictSize` comes off disk.
        let ord_hi = std::cmp::min(
            self.size,
            ord_lo.wrapping_add(1i64.wrapping_shl(self.index_shift as u32)),
        )
        .wrapping_sub(1);

        let mut block_lo = ((ord_lo as u64) >> TERMS_DICT_BLOCK_LZ4_SHIFT) as i64;
        let mut block_hi = ((ord_hi as u64) >> TERMS_DICT_BLOCK_LZ4_SHIFT) as i64;

        while block_lo <= block_hi {
            let block_mid = ((block_lo.wrapping_add(block_hi) as u64) >> 1) as i64;
            self.get_first_term_from_block(block_mid)?;
            if self.term_bytes() <= text {
                block_lo = block_mid + 1;
            } else {
                block_hi = block_mid - 1;
            }
        }

        // Java's asserts read the first terms of the blocks into `term`, as
        // they do here.
        debug_assert!(
            block_hi < 0 || {
                self.get_first_term_from_block(block_hi)?;
                self.term_bytes() <= text
            }
        );
        debug_assert!(
            block_hi == ((self.size.wrapping_sub(1) as u64) >> TERMS_DICT_BLOCK_LZ4_SHIFT) as i64
                || {
                    self.get_first_term_from_block(block_hi + 1)?;
                    self.term_bytes() > text
                }
        );

        // read the block only if term dict is not empty
        debug_assert!(self.size > 0);

        // reset ord and bytes to the ceiling block even if
        // text is before the first term (blockHi == -1)
        let block = std::cmp::max(block_hi, 0);
        let block_address = self.block_addresses.get_checked(block)?;
        self.ord = block << TERMS_DICT_BLOCK_LZ4_SHIFT;
        self.bytes.seek(block_address)?;
        self.decompress_block()?;

        Ok(block_hi)
    }

    /// Positions the enum on the smallest term at least `text`.
    ///
    /// Equivalent to `TermsDict.seekCeil(BytesRef)`
    /// (`Lucene90DocValuesProducer.java:1921-1943`).
    fn seek_ceil_term(&mut self, text: &[u8]) -> Result<crate::index::SeekStatus> {
        use crate::index::SeekStatus;
        let block = self.seek_block(text)?;
        if block == -2 {
            // empty terms dict
            debug_assert!(self.size == 0);
            return Ok(SeekStatus::END);
        } else if block == -1 {
            // before the first term
            return Ok(SeekStatus::NOT_FOUND);
        }

        loop {
            match self.term_bytes().cmp(text) {
                std::cmp::Ordering::Equal => return Ok(SeekStatus::FOUND),
                std::cmp::Ordering::Greater => return Ok(SeekStatus::NOT_FOUND),
                std::cmp::Ordering::Less => {}
            }
            if !self.next()? {
                return Ok(SeekStatus::END);
            }
        }
    }

    /// Reads the first term of the block the cursor sits on and decompresses
    /// the rest of it against that term.
    ///
    /// Equivalent to `TermsDict.decompressBlock()`
    /// (`Lucene90DocValuesProducer.java:1945-1969`).
    fn decompress_block(&mut self) -> Result<()> {
        // The first term is kept uncompressed, so no need to decompress block if only
        // look up the first term when doing seek block.
        let length = self.bytes.read_v_int()?;
        self.read_term_from_bytes(length)?;
        let offset = self.bytes.file_pointer()?;
        if offset < self.data_length.wrapping_sub(1) {
            // Avoid decompress again if we are reading a same block.
            if self.current_compressed_block_start != offset {
                self.block_offset = self.term.length as i32;
                self.block_length = self.bytes.read_v_int()?;
                // Decompress the remaining of current block, using the first term as a dictionary
                crate::util::java_byte_arraycopy(
                    &self.term.bytes,
                    0,
                    &mut self.block_buffer,
                    0,
                    self.block_offset,
                )?;
                Lz4::decompress(
                    &mut *self.bytes,
                    self.block_length as usize,
                    &mut self.block_buffer,
                    self.block_offset as usize,
                )?;
                self.current_compressed_block_start = offset;
                self.current_compressed_block_end = self.bytes.file_pointer()?;
            } else {
                // Skip decompression but need to re-seek to block end.
                self.bytes.seek(self.current_compressed_block_end)?;
            }

            // Reset the buffer.
            self.block_input_reset = true;
            self.block_pos = self.block_offset;
        }
        Ok(())
    }

    /// Advances to the next term, exactly as `TermsDict.next` does, and
    /// returns `false` — Java's `null` — once past the last one.
    fn next(&mut self) -> Result<bool> {
        self.ord = self.ord.wrapping_add(1);
        if self.ord >= self.size {
            return Ok(false);
        }
        if self.ord & TERMS_DICT_BLOCK_LZ4_MASK as i64 == 0 {
            self.decompress_block()?;
            return Ok(true);
        }
        let token = i32::from(self.block_read_byte()?);
        let mut prefix_length = token & 0x0F;
        let mut suffix_length = 1 + (token >> 4);
        if prefix_length == 15 {
            prefix_length = prefix_length.wrapping_add(self.block_read_v_int()?);
        }
        if suffix_length == 16 {
            suffix_length = suffix_length.wrapping_add(self.block_read_v_int()?);
        }
        // `input.readBytes(term.bytes, prefixLength, suffixLength)`:
        // `ByteArrayDataInput.readBytes`, a `System.arraycopy` from the block.
        let array: &[u8] = if self.block_input_reset {
            &self.block_buffer
        } else {
            &[]
        };
        crate::util::java_byte_arraycopy(
            array,
            self.block_pos,
            &mut self.term.bytes,
            prefix_length,
            suffix_length,
        )?;
        self.block_pos = self.block_pos.wrapping_add(suffix_length);
        // Non-negative and within the buffer: the copy checked both lengths
        // against it.
        self.term.length = prefix_length.wrapping_add(suffix_length) as usize;
        Ok(true)
    }

    /// Positions the enum on the term of ordinal `ord`.
    ///
    /// Equivalent to `TermsDict.seekExact(long)`
    /// (`Lucene90DocValuesProducer.java:1819-1838`), whose out-of-range
    /// ordinal is `throw new IndexOutOfBoundsException()`: no message, carried
    /// by [`LuceneErrorKind::IllegalArgument`] as this crate carries every
    /// `IndexOutOfBoundsException`.
    fn seek_exact(&mut self, ord: i64) -> Result<&[u8]> {
        if ord < 0 || ord >= self.size {
            return Err(LuceneError::unchecked_with_message(
                "java.lang.IndexOutOfBoundsException",
                None,
            ));
        }
        // Signed shift, because `ord` is -1 while the cursor is unpositioned.
        let current_block = self.ord >> TERMS_DICT_BLOCK_LZ4_SHIFT;
        let block = ord >> TERMS_DICT_BLOCK_LZ4_SHIFT;
        if ord < self.ord || block != current_block {
            // The looked up ord is before the current ord or belongs to a different block, seek again
            let block_address = self.block_addresses.get_checked(block)?;
            self.bytes.seek(block_address)?;
            self.ord = (block << TERMS_DICT_BLOCK_LZ4_SHIFT) - 1;
        }
        while self.ord < ord {
            self.next()?;
        }
        Ok(self.term_bytes())
    }
}

impl fmt::Display for TermsDict {
    /// `Lucene90DocValuesProducer.TermsDict` declares no `toString()`, so
    /// `java.lang.Object`'s applies.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&crate::index::index_reader::java_object_to_string(
            "org.apache.lucene.codecs.lucene90.Lucene90DocValuesProducer$TermsDict",
            self,
        ))
    }
}

/// `TermsDict extends BaseTermsEnum` (`Lucene90DocValuesProducer.java:1755-1999`):
/// the enum `BaseSortedDocValues.termsEnum()` returns. It enumerates terms
/// and ordinals only; the per-term statistics and postings a doc-values
/// dictionary does not have are unsupported, and `totalTermFreq()` is -1.
impl crate::index::TermsEnum for TermsDict {
    fn attributes(&mut self) -> &mut crate::util::AttributeSource {
        &mut self.atts
    }

    fn seek_ceil(&mut self, text: &BytesRef) -> Result<crate::index::SeekStatus> {
        self.seek_ceil_term(text.slice())
    }

    fn seek_ord(&mut self, ord: i64) -> Result<()> {
        self.seek_exact(ord).map(|_| ())
    }

    /// `TermsDict.term()` (`Lucene90DocValuesProducer.java:1972-1974`): the
    /// enum's own `term`.
    fn term(&self) -> Result<Option<&BytesRef>> {
        Ok(Some(&self.term))
    }

    fn ord(&self) -> Result<i64> {
        Ok(self.ord)
    }

    fn doc_freq(&mut self) -> Result<i32> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn total_term_freq(&mut self) -> Result<i64> {
        Ok(-1)
    }

    fn postings(
        &mut self,
        _reuse: Option<Box<dyn crate::index::PostingsEnum>>,
        _flags: i32,
    ) -> Result<Option<Box<dyn crate::index::PostingsEnum>>> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn impacts(&mut self, _flags: i32) -> Result<Box<dyn crate::index::ImpactsEnum>> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn next(&mut self) -> Result<Option<&BytesRef>> {
        if TermsDict::next(self)? {
            Ok(Some(&self.term))
        } else {
            Ok(None)
        }
    }
}

/// A `SORTED` field: an ordinal per document, plus the dictionary they index.
/// Rejects an ordinals entry that a single packed block encodes with a GCD, an
/// offset or a table, none of which an ordinal stream may use.
///
/// Equivalent to the check `getSorted` and `getSortedSet` make before
/// specialising "the common case for ordinals: single block of packed
/// integers" (`Lucene90DocValuesProducer.java:1484-1489, 2304-2307`).
///
/// # Errors
///
/// Returns [`LuceneErrorKind::IllegalState`] with Java's message.
fn check_ordinals_entry(ords: &NumericEntry) -> Result<()> {
    if ords.block_shift < 0
        && ords.bits_per_value > 0
        && (ords.gcd != 1 || ords.min_value != 0 || ords.table.is_some())
    {
        return Err(LuceneError::illegal_state(
            "Ordinals shouldn't use GCD, offset or table compression".to_string(),
        ));
    }
    Ok(())
}

/// Equivalent to the `BaseSortedDocValues` `getSorted` returns
/// (`Lucene90DocValuesProducer.java:1673-1711`), over a lazily read ordinals
/// stream.
struct LazySortedDocValues {
    ords: LazyNumericDocValues,
    /// `BaseSortedDocValues.termsEnum`, the dictionary `lookupOrd` and
    /// `lookupTerm` both position; `lookupOrd` lends its term.
    terms: TermsDict,
    value_count: i64,
    /// The data file and the dictionary's entry, from which `termsEnum()`
    /// opens a dictionary of its own (`new TermsDict(entry.termsDictEntry,
    /// data)`).
    data: Box<dyn IndexInput>,
    terms_dict_entry: TermsDictEntry,
}

impl LazySortedDocValues {
    fn new(
        data: &dyn IndexInput,
        disi_data: Option<&dyn IndexInput>,
        max_doc: i32,
        entry: &SortedEntry,
        merging: bool,
    ) -> Result<Self> {
        check_ordinals_entry(&entry.ords)?;
        Ok(Self {
            ords: LazyNumericDocValues::new(data, disi_data, max_doc, &entry.ords, merging)?,
            terms: TermsDict::new(data, &entry.terms_dict)?,
            value_count: entry.terms_dict.terms_dict_size,
            data: data.clone_input()?,
            terms_dict_entry: entry.terms_dict.clone(),
        })
    }
}

impl DocIdSetIterator for LazySortedDocValues {
    fn java_to_string(&self) -> String {
        sorted_to_string(&self.ords.docs, &self.ords.values)
    }

    fn doc_id(&self) -> i32 {
        self.ords.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.ords.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.ords.advance(target)
    }

    fn cost(&self) -> i64 {
        self.ords.cost()
    }

    fn into_bit_set(
        &mut self,
        up_to: i32,
        bit_set: &mut crate::util::FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        self.ords.into_bit_set(up_to, bit_set, offset)
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        self.ords.doc_id_run_end()
    }
}

impl DocValuesIterator for LazySortedDocValues {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.ords.advance_exact(target)
    }
}

impl SortedDocValues for LazySortedDocValues {
    fn ord_value(&self) -> Result<i32> {
        Ok(self.ords.long_value()? as i32)
    }

    /// Equivalent to the `ordinalRangeIntoBitSet` of the three views of
    /// `getSorted` (`Lucene90DocValuesProducer.java:1556-1563, 1662-1669`):
    /// dense single-block ordinals are evaluated in bulk without moving the
    /// iterator, sparse single-block ones keep the default, and every other
    /// layout delegates to the `rangeIntoBitSet` of its ordinals.
    fn ordinal_range_into_bit_set(
        &mut self,
        from_doc: i32,
        to_doc: i32,
        min_ord: i64,
        max_ord: i64,
        bit_set: &mut crate::util::FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        if single_block_ordinals(&self.ords.values) {
            if self.ords.docs.is_dense() {
                let values = &self.ords.values;
                return Lucene90DocValuesProducer::range_into_bit_set(
                    values, from_doc, to_doc, min_ord, max_ord, bit_set, offset,
                );
            }
            if matches!(self.ords.docs, DocsCursor::Sparse { .. }) {
                return ordinal_range_one_by_one(
                    self, from_doc, to_doc, min_ord, max_ord, bit_set, offset,
                );
            }
        }
        self.ords
            .range_into_bit_set(from_doc, to_doc, min_ord, max_ord, bit_set, offset)
    }

    /// `Math.toIntExact(entry.termsDictEntry.termsDictSize)`
    /// (`Lucene90DocValuesProducer.java:1684-1686`): a terms dictionary larger
    /// than an `int` fails with `ArithmeticException("integer overflow")`.
    fn get_value_count(&self) -> Result<i32> {
        crate::error::to_int_exact(self.value_count)
    }

    /// `BaseSortedDocValues.lookupOrd(int)`
    /// (`Lucene90DocValuesProducer.java:1688-1692`): `termsEnum.seekExact(ord);
    /// return termsEnum.term()`, the dictionary's own term, lent.
    fn lookup_ord(&mut self, ord: i32) -> Result<&BytesRef> {
        self.terms.seek_exact(i64::from(ord))?;
        Ok(&self.terms.term)
    }

    /// `BaseSortedDocValues.lookupTerm(BytesRef)`
    /// (`Lucene90DocValuesProducer.java:1695-1705`): a `seekCeil` on the
    /// dictionary, whose ordinal — or `-1 - ord` when the term is absent — is
    /// narrowed with `Math.toIntExact`.
    fn lookup_term(&mut self, key: &BytesRef) -> Result<i32> {
        let terms = &mut self.terms;
        match terms.seek_ceil_term(key.slice())? {
            crate::index::SeekStatus::FOUND => crate::error::to_int_exact(terms.ord),
            crate::index::SeekStatus::NOT_FOUND | crate::index::SeekStatus::END => {
                crate::error::to_int_exact((-1i64).wrapping_sub(terms.ord))
            }
        }
    }

    /// `BaseSortedDocValues.termsEnum()`
    /// (`Lucene90DocValuesProducer.java:1707-1710`): a dictionary of its own
    /// over the same entry, not a view over `lookupOrd`.
    fn terms_enum(&mut self) -> Result<Box<dyn crate::index::TermsEnum + '_>> {
        Ok(Box::new(TermsDict::new(
            &*self.data,
            &self.terms_dict_entry,
        )?))
    }

    /// The same `new TermsDict(entry.termsDictEntry, data)`, which reads only
    /// the entry and a clone of the data input.
    fn independent_terms_enum(&self) -> Result<Option<Box<dyn crate::index::TermsEnum>>> {
        Ok(Some(Box::new(TermsDict::new(
            &*self.data,
            &self.terms_dict_entry,
        )?)))
    }
}

/// A `SORTED_NUMERIC` field, or the ordinals of a multi-valued `SORTED_SET`.
///
/// When `numValues == numDocsWithField` the consumer writes no address table
/// and Lucene serves the entry through `DocValues.singleton`
/// (`Lucene90DocValuesProducer.java:498-511`); that is the `addresses == None`
/// case here, where a document's single value sits at its own index.
struct LazySortedNumericDocValues {
    docs: DocsCursor,
    values: NumericValueSource,
    addresses: Option<DirectMonotonicReader>,
    max_doc: i32,
    /// The fixed number of values every document holds, or `-1`.
    ///
    /// Equivalent to the `denseFixedCardinality` local of `getSortedNumeric`
    /// (`Lucene90DocValuesProducer.java:2025`).
    dense_fixed_cardinality: i32,
    cost: i64,
    start: i64,
    end: i64,
    cursor: i64,
}

impl LazySortedNumericDocValues {
    fn new(
        data: &dyn IndexInput,
        disi_data: Option<&dyn IndexInput>,
        max_doc: i32,
        entry: &SortedNumericEntry,
        dense_fixed_cardinality: i32,
        merging: bool,
    ) -> Result<Self> {
        let docs = DocsCursor::new(
            data,
            disi_data,
            max_doc,
            entry.numeric.docs_with_field_offset,
            entry.numeric.docs_with_field_length,
            entry.numeric.jump_table_entry_count,
            entry.numeric.dense_rank_power,
            i64::from(entry.num_docs_with_field),
        )?;
        let addresses = match entry.addresses_meta {
            Some(ref meta) => {
                let slice =
                    shared_random_access(data, entry.addresses_offset, entry.addresses_length)?;
                Some(DirectMonotonicReader::with_random_access(
                    meta.clone(),
                    slice,
                )?)
            }
            None => None,
        };
        Ok(Self {
            docs,
            values: NumericValueSource::new(data, &entry.numeric, merging)?,
            addresses,
            max_doc,
            dense_fixed_cardinality,
            cost: i64::from(entry.num_docs_with_field),
            start: 0,
            end: 0,
            cursor: 0,
        })
    }

    /// Positions the value window on the document the cursor just reached.
    fn position(&mut self) -> Result<()> {
        let index = self.docs.index();
        if index < 0 {
            self.start = 0;
            self.end = 0;
            self.cursor = 0;
            return Ok(());
        }
        match self.addresses {
            Some(ref addresses) => {
                self.start = addresses.get_checked(index)?;
                self.end = addresses.get_checked(index.wrapping_add(1))?;
            }
            None => {
                self.start = index;
                self.end = index.wrapping_add(1);
            }
        }
        self.cursor = self.start;
        Ok(())
    }

    /// The part of the dense `rangeIntoBitSet` that reads values: `values` and
    /// the bounds are the raw or the decoded ones.
    #[allow(clippy::too_many_arguments)]
    fn dense_range_into_bit_set(
        values: impl Fn(i64) -> Result<i64>,
        addresses: &DirectMonotonicReader,
        cardinality: i32,
        from_doc: i32,
        end_doc: i32,
        lo: i64,
        hi: i64,
        bit_set: &mut crate::util::FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        if cardinality > 1 {
            #[cfg(test)]
            RANGE_SUPPORT_CALLS.with_borrow_mut(|calls| calls.push(("sorted-numeric", lo, hi)));
            return Lucene90DocValuesProducer::with_fallible_values(&values, |values| {
                DOC_VALUES_RANGE_SUPPORT.sorted_numeric_range_into_bit_set(
                    values,
                    from_doc,
                    end_doc,
                    cardinality,
                    lo,
                    hi,
                    bit_set,
                    offset,
                );
            });
        }
        let mut start_offset = addresses.get_checked(i64::from(from_doc))?;
        for current_doc in from_doc..end_doc {
            let end_offset = addresses.get_checked(i64::from(current_doc) + 1)?;
            if Lucene90DocValuesProducer::sorted_numeric_matches_range(
                &values,
                start_offset,
                end_offset,
                lo,
                hi,
            )? {
                bit_set.set((current_doc - offset) as usize);
            }
            start_offset = end_offset;
        }
        Ok(())
    }

    /// The part of the sparse `rangeIntoBitSet` that reads values, from the
    /// document `disi` is on.
    #[allow(clippy::too_many_arguments)]
    fn sparse_range_into_bit_set(
        values: impl Fn(i64) -> Result<i64>,
        addresses: &DirectMonotonicReader,
        disi: &mut IndexedDISI,
        end_doc: i32,
        lo: i64,
        hi: i64,
        bit_set: &mut crate::util::FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        let mut current_doc = disi.doc_id();
        while current_doc < end_doc {
            let index = i64::from(disi.index());
            let start_offset = addresses.get_checked(index)?;
            let end_offset = addresses.get_checked(index + 1)?;
            if Lucene90DocValuesProducer::sorted_numeric_matches_range(
                &values,
                start_offset,
                end_offset,
                lo,
                hi,
            )? {
                bit_set.set((current_doc - offset) as usize);
            }
            current_doc = disi.next_doc()?;
        }
        Ok(())
    }
}

impl DocIdSetIterator for LazySortedNumericDocValues {
    /// The anonymous `SortedNumericDocValues` `getSortedNumeric` returns
    /// (`$23` dense, `$24` sparse), or — for a single-valued entry, which Java
    /// serves through `DocValues.singleton(getNumeric(entry))` and every
    /// wrapper unwraps — the numeric view's class.
    fn java_to_string(&self) -> String {
        if self.addresses.is_none() {
            return numeric_to_string(&self.docs, &self.values);
        }
        producer_anonymous_to_string(match self.docs {
            DocsCursor::Dense { .. } => 23,
            _ => 24,
        })
    }

    fn doc_id(&self) -> i32 {
        self.docs.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        let doc = self.docs.next_doc()?;
        if doc != NO_MORE_DOCS {
            self.position()?;
        }
        Ok(doc)
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        let doc = self.docs.advance(target)?;
        if doc != NO_MORE_DOCS {
            self.position()?;
        }
        Ok(doc)
    }

    fn cost(&self) -> i64 {
        self.docs.cost(self.cost)
    }

    fn into_bit_set(
        &mut self,
        up_to: i32,
        bit_set: &mut crate::util::FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        let doc = self.docs.doc_id();
        self.docs.into_bit_set(up_to, bit_set, offset)?;
        // Java locates the values of the document reached: in `advance` for a
        // dense field, on the next read (`set = false`) for a sparse one, whose
        // values are then read from the first again even if it did not move.
        if self.docs.doc_id() == doc {
            if !self.docs.is_dense() {
                self.cursor = self.start;
            }
        } else if self.docs.doc_id() != NO_MORE_DOCS {
            self.position()?;
        }
        Ok(())
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        self.docs.doc_id_run_end()
    }
}

impl DocValuesIterator for LazySortedNumericDocValues {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        let found = self.docs.advance_exact(target)?;
        if found {
            self.position()?;
        }
        Ok(found)
    }
}

impl SortedNumericDocValues for LazySortedNumericDocValues {
    /// `values.get(start++)`: Java reads past the document's values, without a
    /// check, when called more than `docValueCount()` times.
    fn next_value(&mut self) -> Result<i64> {
        let value = self.values.value(self.cursor)?;
        self.cursor = self.cursor.wrapping_add(1);
        Ok(value)
    }

    fn doc_value_count(&self) -> Result<i32> {
        // Java computes `(int) (end - start)` and lets both the subtraction and
        // the narrowing wrap; a corrupt address table has to produce the value
        // Java produces, not an overflow panic.
        Ok(self.end.wrapping_sub(self.start) as i32)
    }

    /// Equivalent to the `rangeIntoBitSet` overrides of the multi-valued
    /// views `getSortedNumeric` returns (`Lucene90DocValuesProducer.java:2087-2139`
    /// dense, `2211-2270` sparse): a constant field sets the whole run, a dense
    /// field of fixed cardinality goes to the `DocValuesRangeSupport`, and
    /// every other document is decided by its first value at or above
    /// `min_value`. A GCD or delta encoded field is evaluated on its raw values
    /// with translated bounds whenever the translation cannot overflow. A
    /// single-valued field is served by `DocValues.singleton`, which keeps `SortedNumericDocValues.rangeIntoBitSet`.
    fn range_into_bit_set(
        &mut self,
        from_doc: i32,
        to_doc: i32,
        min_value: i64,
        max_value: i64,
        bit_set: &mut crate::util::FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        let Some(addresses) = self.addresses.as_ref() else {
            // `SortedNumericDocValues.rangeIntoBitSet`.
            for doc in from_doc..to_doc {
                if self.advance_exact(doc)? {
                    let count = self.doc_value_count()?;
                    for _ in 0..count {
                        let value = self.next_value()?;
                        if value >= min_value {
                            if value <= max_value {
                                bit_set.set((doc - offset) as usize);
                            }
                            break;
                        }
                    }
                }
            }
            return Ok(());
        };
        let end_doc = to_doc.min(self.max_doc);
        if from_doc >= end_doc {
            return Ok(());
        }
        let values = &self.values;
        match &mut self.docs {
            DocsCursor::Dense { .. } => {
                if let NumericValueSource::Constant(constant) = values {
                    if *constant >= min_value && *constant <= max_value {
                        bit_set
                            .set_range((from_doc - offset) as usize, (end_doc - offset) as usize);
                    }
                    return Ok(());
                }
                let cardinality = self.dense_fixed_cardinality;
                match values.encoded_range(min_value, max_value)? {
                    EncodedRange::Empty => Ok(()),
                    EncodedRange::Raw { reader, lo, hi } => Self::dense_range_into_bit_set(
                        |index| reader.get_checked(index),
                        addresses,
                        cardinality,
                        from_doc,
                        end_doc,
                        lo,
                        hi,
                        bit_set,
                        offset,
                    ),
                    EncodedRange::Decoded => Self::dense_range_into_bit_set(
                        |index| values.value(index),
                        addresses,
                        cardinality,
                        from_doc,
                        end_doc,
                        min_value,
                        max_value,
                        bit_set,
                        offset,
                    ),
                }
            }
            DocsCursor::Sparse { disi } => {
                let mut current_doc = disi.doc_id();
                if current_doc < from_doc {
                    current_doc = disi.advance(from_doc)?;
                }
                if current_doc < end_doc {
                    if let NumericValueSource::Constant(constant) = values {
                        if *constant >= min_value && *constant <= max_value {
                            disi.into_bit_set(end_doc, bit_set, offset)?;
                        }
                    } else {
                        match values.encoded_range(min_value, max_value)? {
                            EncodedRange::Empty => {}
                            EncodedRange::Raw { reader, lo, hi } => {
                                Self::sparse_range_into_bit_set(
                                    |index| reader.get_checked(index),
                                    addresses,
                                    disi,
                                    end_doc,
                                    lo,
                                    hi,
                                    bit_set,
                                    offset,
                                )?;
                            }
                            EncodedRange::Decoded => Self::sparse_range_into_bit_set(
                                |index| values.value(index),
                                addresses,
                                disi,
                                end_doc,
                                min_value,
                                max_value,
                                bit_set,
                                offset,
                            )?,
                        }
                    }
                }
                // Java resets `set`, so the value window follows the iterator
                // the next time it is read; this port positions eagerly.
                if self.docs.doc_id() != NO_MORE_DOCS {
                    self.position()?;
                }
                Ok(())
            }
            DocsCursor::Empty { .. } => Ok(()),
        }
    }
}

/// A `SORTED_SET` field, in either of its two layouts.
///
/// The single-valued one is a `SORTED` entry behind a `multiValued == 0` byte,
/// which Lucene serves through `DocValues.singleton`; both are driven here by
/// the same ordinal cursor, so only the construction differs.
struct LazySortedSetDocValues {
    ords: LazySortedNumericDocValues,
    /// `BaseSortedSetDocValues.termsEnum` — or, for a single-valued entry,
    /// the `BaseSortedDocValues.termsEnum` `DocValues.singleton` wraps — the
    /// dictionary `lookupOrd` and `lookupTerm` position; `lookupOrd` lends
    /// its term.
    terms: TermsDict,
    value_count: i64,
    /// The data file and the dictionary's entry, from which `termsEnum()`
    /// opens a dictionary of its own (`new TermsDict(entry.termsDictEntry,
    /// data)`).
    data: Box<dyn IndexInput>,
    terms_dict_entry: TermsDictEntry,
    /// The entry is single-valued, served by Java through
    /// `DocValues.singleton(getSorted(...))`, whose `lookupTerm` is
    /// `BaseSortedDocValues.lookupTerm` and so narrows with `Math.toIntExact`.
    single: bool,
}

impl LazySortedSetDocValues {
    fn new(
        data: &dyn IndexInput,
        disi_data: Option<&dyn IndexInput>,
        max_doc: i32,
        entry: &SortedSetEntry,
        merging: bool,
    ) -> Result<Self> {
        // `getSortedSet` checks the single-valued entry through `getSorted`
        // and the multi-valued one itself (`Lucene90DocValuesProducer.java:2299-2307`).
        match entry {
            SortedSetEntry::Single(single) => check_ordinals_entry(&single.ords)?,
            SortedSetEntry::Multi { ords, .. } => check_ordinals_entry(&ords.numeric)?,
        }
        let (ords_entry, terms_dict) = match entry {
            SortedSetEntry::Single(single) => (
                SortedNumericEntry {
                    numeric: single.ords.clone(),
                    // No address table: one ordinal per document, at its own
                    // index, which is what `numValues == numDocsWithField`
                    // means for the shared cursor.
                    num_docs_with_field: single.ords.num_values as i32,
                    addresses_offset: 0,
                    addresses_meta: None,
                    addresses_length: 0,
                },
                &single.terms_dict,
            ),
            SortedSetEntry::Multi { ords, terms_dict } => (ords.clone(), terms_dict),
        };
        let mut ords =
            LazySortedNumericDocValues::new(data, disi_data, max_doc, &ords_entry, -1, merging)?;
        if single_block_ordinals(&ords.values) {
            // The sparse single-block view costs what its `IndexedDISI` was
            // built with, `ordsEntry.numValues`
            // (`Lucene90DocValuesProducer.java:2396-2403`).
            ords.cost = ords_entry.numeric.num_values;
        }
        Ok(Self {
            ords,
            terms: TermsDict::new(data, terms_dict)?,
            value_count: terms_dict.terms_dict_size,
            data: data.clone_input()?,
            terms_dict_entry: terms_dict.clone(),
            single: matches!(entry, SortedSetEntry::Single(_)),
        })
    }
}

impl DocIdSetIterator for LazySortedSetDocValues {
    /// The anonymous `BaseSortedSetDocValues` `getSortedSet` returns (`$25`
    /// dense and `$26` sparse on the single-block path, `$27` otherwise), or —
    /// for a single-valued entry, served through
    /// `DocValues.singleton(getSorted(...))` and unwrapped by every wrapper —
    /// the sorted view's class.
    fn java_to_string(&self) -> String {
        if self.single {
            return sorted_to_string(&self.ords.docs, &self.ords.values);
        }
        producer_anonymous_to_string(match self.ords.docs {
            DocsCursor::Dense { .. } if single_block_ordinals(&self.ords.values) => 25,
            DocsCursor::Sparse { .. } if single_block_ordinals(&self.ords.values) => 26,
            _ => 27,
        })
    }

    fn doc_id(&self) -> i32 {
        self.ords.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.ords.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.ords.advance(target)
    }

    fn cost(&self) -> i64 {
        self.ords.cost()
    }

    fn into_bit_set(
        &mut self,
        up_to: i32,
        bit_set: &mut crate::util::FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        self.ords.into_bit_set(up_to, bit_set, offset)
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        self.ords.doc_id_run_end()
    }
}

impl DocValuesIterator for LazySortedSetDocValues {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.ords.advance_exact(target)
    }
}

impl SortedSetDocValues for LazySortedSetDocValues {
    fn next_ord(&mut self) -> Result<i64> {
        self.ords.next_value()
    }

    fn doc_value_count(&self) -> Result<i32> {
        self.ords.doc_value_count()
    }

    /// `BaseSortedSetDocValues.lookupOrd(long)`
    /// (`Lucene90DocValuesProducer.java:1730-1734`): `termsEnum.seekExact(ord);
    /// return termsEnum.term()`, the dictionary's own term, lent.
    fn lookup_ord(&mut self, ord: i64) -> Result<&BytesRef> {
        self.terms.seek_exact(ord)?;
        Ok(&self.terms.term)
    }

    fn get_value_count(&self) -> Result<i64> {
        Ok(self.value_count)
    }

    /// `BaseSortedSetDocValues.lookupTerm(BytesRef)`
    /// (`Lucene90DocValuesProducer.java:1736-1747`): a `seekCeil` on the
    /// dictionary, answering its ordinal or `-1 - ord`. For a single-valued
    /// entry it is `BaseSortedDocValues.lookupTerm` (`:1695-1705`), whose
    /// result `Math.toIntExact` narrows first.
    fn lookup_term(&mut self, key: &BytesRef) -> Result<i64> {
        let terms = &mut self.terms;
        let ord = match terms.seek_ceil_term(key.slice())? {
            crate::index::SeekStatus::FOUND => terms.ord,
            crate::index::SeekStatus::NOT_FOUND | crate::index::SeekStatus::END => {
                (-1i64).wrapping_sub(terms.ord)
            }
        };
        if self.single {
            Ok(i64::from(crate::error::to_int_exact(ord)?))
        } else {
            Ok(ord)
        }
    }

    /// `BaseSortedSetDocValues.termsEnum()`
    /// (`Lucene90DocValuesProducer.java:1749-1752`): a dictionary of its own
    /// over the same entry.
    fn terms_enum(&mut self) -> Result<Box<dyn crate::index::TermsEnum + '_>> {
        Ok(Box::new(TermsDict::new(
            &*self.data,
            &self.terms_dict_entry,
        )?))
    }

    /// The same `new TermsDict(entry.termsDictEntry, data)`, which reads only
    /// the entry and a clone of the data input.
    fn independent_terms_enum(&self) -> Result<Option<Box<dyn crate::index::TermsEnum>>> {
        Ok(Some(Box::new(TermsDict::new(
            &*self.data,
            &self.terms_dict_entry,
        )?)))
    }
}

// -----------------------------------------------------------------------------
// The producer's public surface
// -----------------------------------------------------------------------------

/// The JDK's `NullPointerException` for reading `field` off the `null` entry
/// a type-specific map answers for a field it does not hold.
fn null_entry(field: &str) -> LuceneError {
    LuceneError::null_pointer_with_message(format!(
        "Cannot read field \"{field}\" because \"entry\" is null"
    ))
}

impl DocValuesProducer for Lucene90DocValuesProducer {
    fn get_numeric(&self, field: &FieldInfo) -> Result<Option<Box<dyn NumericDocValues>>> {
        let disi_data = self.disi_data.as_ref().map(SharedIndexInput::read);
        let values: Result<Box<dyn NumericDocValues>> = {
            match self.entries.numerics.get(&field.number) {
                Some(entry) => Ok(Box::new(LazyNumericDocValues::new(
                    &**self.data.read(),
                    disi_data.as_ref().map(|disi| &***disi),
                    self.max_doc,
                    entry,
                    self.merging,
                )?)),
                // `numerics.get(field.number)` is `null` for a field without
                // a numeric entry, and `getNumeric(entry)` dereferences it
                // (`Lucene90DocValuesProducer.java:763-766, 875-876`).
                _ => Err(null_entry("docsWithFieldOffset")),
            }
        };
        Ok(Some(values?))
    }

    fn get_binary(&self, field: &FieldInfo) -> Result<Option<Box<dyn BinaryDocValues>>> {
        let disi_data = self.disi_data.as_ref().map(SharedIndexInput::read);
        let values: Result<Box<dyn BinaryDocValues>> = {
            match self.entries.binaries.get(&field.number) {
                // A field no document has a value for: `DocValues.emptyBinary()`,
                // before anything else of the entry is looked at
                // (`Lucene90DocValuesProducer.java:1320-1325`). Its lengths are
                // the consumer's initial `Integer.MAX_VALUE` and `0`
                // (`Lucene90DocValuesConsumer.java:639-640, 668-669`), which describe
                // no value.
                Some(entry) if entry.docs_with_field_offset == -2 => {
                    Ok(Box::new(EmptyBinaryDocValues::new()))
                }
                Some(entry) => Ok(Box::new(LazyBinaryDocValues::new(
                    &**self.data.read(),
                    disi_data.as_ref().map(|disi| &***disi),
                    self.max_doc,
                    entry,
                )?)),
                // `binaries.get(field.number)` is `null`
                // (`Lucene90DocValuesProducer.java:1320-1323`).
                _ => Err(null_entry("docsWithFieldOffset")),
            }
        };
        Ok(Some(values?))
    }

    fn get_sorted(&self, field: &FieldInfo) -> Result<Option<Box<dyn SortedDocValues>>> {
        let disi_data = self.disi_data.as_ref().map(SharedIndexInput::read);
        let values: Result<Box<dyn SortedDocValues>> = {
            match self.entries.sorted.get(&field.number) {
                Some(entry) => Ok(Box::new(LazySortedDocValues::new(
                    &**self.data.read(),
                    disi_data.as_ref().map(|disi| &***disi),
                    self.max_doc,
                    entry,
                    self.merging,
                )?)),
                // `sorted.get(field.number)` is `null`, and `getSorted(entry)`
                // reads `entry.ordsEntry` (`Lucene90DocValuesProducer.java:1476-1483`).
                _ => Err(null_entry("ordsEntry")),
            }
        };
        Ok(Some(values?))
    }

    fn get_sorted_numeric(
        &self,
        field: &FieldInfo,
    ) -> Result<Option<Box<dyn SortedNumericDocValues>>> {
        let disi_data = self.disi_data.as_ref().map(SharedIndexInput::read);
        let values: Result<Box<dyn SortedNumericDocValues>> = {
            match self.entries.sorted_numerics.get(&field.number) {
                // `if (entry.numValues == entry.numDocsWithField) return
                // DocValues.singleton(getNumeric(entry));`
                // (`Lucene90DocValuesProducer.java:2010-2012`), so that
                // `DocValues.unwrapSingleton` answers the numeric view.
                Some(entry) if entry.numeric.num_values == i64::from(entry.num_docs_with_field) => {
                    Ok(Box::new(crate::index::DocValues::singleton_numeric(
                        Box::new(LazyNumericDocValues::new(
                            &**self.data.read(),
                            disi_data.as_ref().map(|disi| &***disi),
                            self.max_doc,
                            &entry.numeric,
                            self.merging,
                        )?),
                    )?))
                }
                Some(entry) => {
                    // `Lucene90DocValuesProducer.java:2005,2025`.
                    let dense_fixed_cardinality = Self::fixed_cardinality(
                        entry.numeric.num_values,
                        entry.num_docs_with_field,
                        self.entries
                            .skippers
                            .get(&field.number)
                            .map(|skipper| skipper.max_value_count),
                    );
                    Ok(Box::new(LazySortedNumericDocValues::new(
                        &**self.data.read(),
                        disi_data.as_ref().map(|disi| &***disi),
                        self.max_doc,
                        entry,
                        dense_fixed_cardinality,
                        self.merging,
                    )?))
                }
                // `sortedNumerics.get(field.number)` is `null`, and
                // `getSortedNumeric(entry, ...)` reads `entry.numValues`
                // (`Lucene90DocValuesProducer.java:2003-2010`).
                _ => Err(null_entry("numValues")),
            }
        };
        Ok(Some(values?))
    }

    fn get_sorted_set(&self, field: &FieldInfo) -> Result<Option<Box<dyn SortedSetDocValues>>> {
        let disi_data = self.disi_data.as_ref().map(SharedIndexInput::read);
        let values: Result<Box<dyn SortedSetDocValues>> = {
            match self.entries.sorted_sets.get(&field.number) {
                // `if (entry.singleValueEntry != null) return
                // DocValues.singleton(getSorted(entry.singleValueEntry));`
                // (`Lucene90DocValuesProducer.java:2299-2302`), so that
                // `DocValues.unwrapSingleton` answers the sorted view.
                Some(SortedSetEntry::Single(single)) => Ok(Box::new(
                    crate::index::DocValues::singleton_sorted(Box::new(LazySortedDocValues::new(
                        &**self.data.read(),
                        disi_data.as_ref().map(|disi| &***disi),
                        self.max_doc,
                        single,
                        self.merging,
                    )?))?,
                )),
                Some(entry) => Ok(Box::new(LazySortedSetDocValues::new(
                    &**self.data.read(),
                    disi_data.as_ref().map(|disi| &***disi),
                    self.max_doc,
                    entry,
                    self.merging,
                )?)),
                // `sortedSets.get(field.number)` is `null`
                // (`Lucene90DocValuesProducer.java:2296-2298`).
                _ => Err(null_entry("singleValueEntry")),
            }
        };
        Ok(Some(values?))
    }

    /// Equivalent to `Lucene90DocValuesProducer.getSkipper(FieldInfo)`
    /// (`Lucene90DocValuesProducer.java:2610-2712`): a cursor over the field's
    /// slice of the skip-index file (or of the data file, for a segment written
    /// before `VERSION_SKIPPER_SEPARATE_FILE`).
    ///
    /// # Errors
    ///
    /// A field with no skip-index entry returns Java's `NullPointerException`.
    /// Java reads `skippers.get(field.number)` and dereferences the result
    /// unchecked (`Lucene90DocValuesProducer.java:2612-2615`), so it throws
    /// `NullPointerException`; its callers never reach that case, because
    /// `CodecReader.getDocValuesSkipper` returns `null` first when the field's
    /// `docValuesSkipIndexType()` is `NONE` (`index/CodecReader.java:200-207`).
    /// The port fails the same call, with an error instead of a panic.
    fn get_skipper(&self, field: &FieldInfo) -> Result<Option<Box<dyn DocValuesSkipper>>> {
        let Some(entry) = self.entries.skippers.get(&field.number).copied() else {
            return Err(LuceneError::null_pointer_with_message(
                "Cannot read field \"offset\" because \"entry\" is null",
            ));
        };
        let input = match &self.skip_index_data {
            Some(skip_index_data) => {
                skip_index_data
                    .read()
                    .slice("doc value skipper", entry.offset, entry.length)?
            }
            None => self
                .data
                .read()
                .slice("doc value skipper", entry.offset, entry.length)?,
        };
        Ok(Some(Box::new(Lucene90DocValuesSkipper::new(entry, input))))
    }

    fn check_integrity(&self) -> Result<()> {
        // `Lucene90DocValuesProducer.java:2525-2533`.
        let mut data = self.data.clone_input()?;
        checksum_entire_file(&mut *data)?;
        if let Some(skip_index_data) = &self.skip_index_data {
            let mut skip = skip_index_data.clone_input()?;
            checksum_entire_file(&mut *skip)?;
        }
        if let Some(disi_data) = &self.disi_data {
            let mut disi = disi_data.clone_input()?;
            checksum_entire_file(&mut *disi)?;
        }
        Ok(())
    }

    fn get_merge_instance(&self) -> Result<Box<dyn DocValuesProducer>> {
        Ok(Box::new(Self {
            data: SharedIndexInput::new(self.data.clone_input()?),
            max_doc: self.max_doc,
            entries: Arc::clone(&self.entries),
            skip_index_data: match &self.skip_index_data {
                Some(skip_index_data) => {
                    Some(SharedIndexInput::new(skip_index_data.clone_input()?))
                }
                None => None,
            },
            disi_data: match &self.disi_data {
                Some(disi_data) => Some(SharedIndexInput::new(disi_data.clone_input()?)),
                None => None,
            },
            merging: true,
        }))
    }

    /// Equivalent to `IOUtils.close(data, skipIndexData, disiData)`: all are closed,
    /// and the first error is reported, whoever else shares the producer.
    fn close(&self) -> Result<()> {
        IOUtils::close(
            [
                Some(&self.data),
                self.skip_index_data.as_ref(),
                self.disi_data.as_ref(),
            ]
            .map(|i| i.map(|i| move || i.close())),
        )
    }
}
#[cfg(test)]
mod tests {
    /// Round 2, item 1: `getSorted`/`getSortedSet` refuse a single-block
    /// ordinals entry with a GCD, an offset or a table
    /// (`Lucene90DocValuesProducer.java:1484-1489, 2304-2307`), and accept
    /// the other shapes untouched.
    #[test]
    fn ordinals_entries_refuse_gcd_offset_or_table() {
        let base = NumericEntry {
            docs_with_field_offset: -1,
            docs_with_field_length: 0,
            jump_table_entry_count: -1,
            dense_rank_power: -1,
            num_values: 4,
            table: None,
            block_shift: -1,
            bits_per_value: 2,
            min_value: 0,
            gcd: 1,
            values_offset: 0,
            values_length: 1,
            value_jump_table_offset: -1,
        };
        assert!(super::check_ordinals_entry(&base).is_ok());
        let refused = [
            NumericEntry {
                gcd: 2,
                ..base.clone()
            },
            NumericEntry {
                min_value: 1,
                ..base.clone()
            },
            NumericEntry {
                table: Some(vec![0, 1]),
                ..base.clone()
            },
        ];
        for entry in refused {
            match super::check_ordinals_entry(&entry) {
                Err(ref __lerr)
                    if let LuceneErrorKind::IllegalState { message, .. } = &__lerr.kind =>
                {
                    assert_eq!(
                        message,
                        "Ordinals shouldn't use GCD, offset or table compression"
                    )
                }
                other => panic!("expected Java's IllegalStateException, got {other:?}"),
            }
        }
        // A constant (width 0) or per-block entry takes the general path.
        assert!(super::check_ordinals_entry(&NumericEntry {
            gcd: 0,
            bits_per_value: 0,
            ..base.clone()
        })
        .is_ok());
        assert!(super::check_ordinals_entry(&NumericEntry {
            gcd: 2,
            block_shift: 14,
            ..base
        })
        .is_ok());
    }

    use super::*;
    use crate::codecs::doc_values::{DocValues, EmptyNumericDocValues, EmptySortedDocValues};

    /// An empty field's iterator stands on the target after `advanceExact`,
    /// as `DocValues.emptyNumeric().advanceExact` sets `doc = target`
    /// (`DocValues.java:79-82`); `CheckIndex.checkBulkFetch` (through
    /// `AssertingNumericDocValues`) asserts `docID() == target`.
    #[test]
    fn empty_cursor_advance_exact_moves_to_the_target() {
        let mut cursor = DocsCursor::Empty { doc: -1 };
        assert!(!cursor.advance_exact(3).unwrap());
        assert_eq!(cursor.doc_id(), 3);
        assert!(!cursor.advance_exact(7).unwrap());
        assert_eq!(cursor.doc_id(), 7);
    }
    use crate::codecs::stub::{BufferedUpdates, SegmentInfo};
    use crate::codecs::tests::DummyCodec;
    use crate::index::FieldInfos;

    use crate::store::{ByteBuffersDirectory, Directory, DEFAULT_IO_CONTEXT};
    use crate::util::string_helper::ID_LENGTH;
    use crate::util::Version;
    use std::collections::HashMap;
    use std::sync::Arc;

    type NumericDocsValues = (Vec<i32>, Vec<i64>);
    type BinaryDocsValues = (Vec<i32>, Vec<Vec<u8>>);
    type SortedDocsValues = (Vec<i32>, Vec<i32>, Vec<Vec<u8>>);
    type SortedNumericDocsValues = (Vec<i32>, Vec<Vec<i64>>);
    type SortedSetDocsValues = (Vec<i32>, Vec<Vec<i64>>, Vec<Vec<u8>>);

    /// Indexes `docs` with an `IndexWriter` into one segment without a
    /// compound file, and returns the directory.
    fn indexed_segment(docs: Vec<crate::document::Document>) -> Arc<dyn Directory> {
        use crate::codecs::{register_codec, Lucene104Codec};
        use crate::index::index_writer::IndexWriter;
        use crate::index::index_writer_config::IndexWriterConfig;
        let _ = register_codec("Lucene104", Lucene104Codec::new());
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let config = IndexWriterConfig::new();
        config.set_use_compound_file(false).unwrap();
        let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
        for doc in &docs {
            writer.add_document(doc).unwrap();
        }
        writer.force_merge(1).unwrap();
        writer.close().unwrap();
        dir
    }

    /// Regression for rmp #662: merging sorted and sorted-set doc values
    /// writes the same `.dvd` and `.dvm` bytes now that the merged values
    /// answer `termsEnum()` with `DocValuesConsumer.MergedTermsEnum`. The
    /// lengths and CRC-32s below were measured on the tree before the change
    /// (`c4aaadc5`), over each file without its index header (which carries
    /// the random segment id) and its footer (whose checksum covers that
    /// header).
    #[test]
    fn merged_sorted_doc_values_files_are_unchanged() {
        use crate::codecs::{register_codec, Lucene104Codec};
        use crate::document::{
            Document, SortedDocValuesField, SortedSetDocValuesField, Store, StringField,
        };
        use crate::index::index_writer::IndexWriter;
        use crate::index::index_writer_config::IndexWriterConfig;
        use crate::index::Term;

        let _ = register_codec("Lucene104", Lucene104Codec::new());
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let config = IndexWriterConfig::new();
        config.set_use_compound_file(false).unwrap();
        let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
        let term = |s: String| BytesRef::new(s.into_bytes());
        for segment in 0..3 {
            for i in 0..400 {
                let n = segment * 250 + i * 7 % 397;
                let mut doc = Document::new();
                doc.add(StringField::new("id", format!("{segment}-{i}"), Store::NO).unwrap());
                doc.add(SortedDocValuesField::new("s", term(format!("s{n:05}"))));
                doc.add(SortedSetDocValuesField::new("ss", term(format!("a{n:05}"))));
                doc.add(SortedSetDocValuesField::new(
                    "ss",
                    term(format!("b{:05}", n / 3)),
                ));
                doc.add(SortedSetDocValuesField::new(
                    "ss1",
                    term(format!("c{n:05}")),
                ));
                writer.add_document(&doc).unwrap();
            }
            if segment == 1 {
                let deleted = (0..400)
                    .step_by(5)
                    .map(|i| Term::from_text("id", &format!("1-{i}")))
                    .collect();
                writer.delete_documents_by_terms(deleted).unwrap();
            }
            writer.commit().unwrap();
        }
        writer.force_merge(1).unwrap();
        writer.close().unwrap();

        let mut names: Vec<String> = dir
            .list_all()
            .unwrap()
            .into_iter()
            .filter(|name| name.ends_with(".dvd") || name.ends_with(".dvm"))
            .collect();
        names.sort();
        let digests: Vec<(String, usize, u32)> = names
            .iter()
            .map(|name| {
                let mut input = dir.open_input(name, &*DEFAULT_IO_CONTEXT).unwrap();
                let mut bytes = vec![0u8; input.length() as usize];
                let len = bytes.len();
                input.read_bytes(Some(&mut bytes), 0, len).unwrap();
                // Index header: magic, codec name, version, id, suffix.
                let codec_end = 4 + 1 + bytes[4] as usize;
                let suffix_at = codec_end + 4 + ID_LENGTH;
                let header_end = suffix_at + 1 + bytes[suffix_at] as usize;
                let body = &bytes[header_end..len - 16];
                let mut hasher = crc32fast::Hasher::new();
                hasher.update(body);
                let extension = name.rsplit('.').next().unwrap().to_string();
                (extension, body.len(), hasher.finalize())
            })
            .collect();
        assert_eq!(
            digests,
            vec![
                ("dvd".to_string(), 9849, 1_337_433_128),
                ("dvm".to_string(), 651, 3_264_793_810),
            ]
        );
    }

    /// `writeSkipIndex` widens the open interval through the list that holds
    /// it (`accumulator` is the last element of `accumulators`,
    /// `Lucene90DocValuesConsumer.java:305-340`), the interval that fills the
    /// list to `maxAccumulators` (512) included: every interval's level-0
    /// `docCount` adds up to the field's `docCount`, the check
    /// `CheckIndex.checkDocValueSkipper` makes (`CheckIndex.java:3448-3508`).
    /// 1 200 documents with distinct values under an interval of 2 make 600
    /// intervals, past one full list.
    #[test]
    fn skip_index_intervals_add_up_to_the_doc_count() {
        use crate::codecs::{register_codec, FilterCodec, Lucene104Codec};
        use crate::document::{Document, NumericDocValuesField};
        use crate::index::index_writer::IndexWriter;
        use crate::index::index_writer_config::IndexWriterConfig;
        let _ = register_codec("Lucene104", Lucene104Codec::new());
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let config = IndexWriterConfig::new();
        config
            .set_codec(Arc::new(
                FilterCodec::new("Lucene104".to_string(), Arc::new(Lucene104Codec::new()))
                    .with_doc_values_format(Lucene90DocValuesFormat::with_interval(2)),
            ))
            .unwrap();
        let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
        for i in 0..1200 {
            let mut doc = Document::new();
            doc.add(NumericDocValuesField::indexed_field("f", i));
            writer.add_document(&doc).unwrap();
        }
        writer.force_merge(1).unwrap();
        let reader = crate::index::directory_reader::open_with_writer(&*writer).unwrap();
        let leaves = Arc::clone(&reader).leaves().unwrap();
        let leaf = leaves[0].leaf_reader();
        let mut skipper = leaf.get_doc_values_skipper("f").unwrap().unwrap();
        assert_eq!(skipper.global_doc_count(), 1200);
        let mut doc_count = 0;
        let mut intervals = 0;
        loop {
            let target = skipper.max_doc_id(0) + 1;
            skipper.advance(target).unwrap();
            if skipper.max_doc_id(0) == crate::search::NO_MORE_DOCS {
                break;
            }
            doc_count += skipper.doc_count(0);
            intervals += 1;
        }
        assert_eq!(intervals, 600);
        assert_eq!(doc_count, skipper.global_doc_count());
        drop((skipper, leaves));
        reader.close().unwrap();
        writer.close().unwrap();
    }

    /// `BaseSortedDocValues.lookupTerm` seeks the dictionary with `seekCeil`
    /// — through the reverse index and the blocks' first terms — and
    /// `termsEnum()` returns the dictionary itself, a `TermsDict`
    /// (`Lucene90DocValuesProducer.java:1695-1710, 1755-1999`). Measured
    /// against `lucene-core-10.5.0.jar` (`oracle/fix/SortedDict.java`) over
    /// the 3 000 values `t0000`..`t2999`, which span 47 blocks of 64 terms
    /// and three reverse-index entries.
    #[test]
    fn sorted_lookup_term_and_terms_enum_match_lucene() {
        use crate::document::{Document, SortedDocValuesField};
        let docs = (0..3000)
            .map(|i| {
                let mut doc = Document::new();
                doc.add(SortedDocValuesField::new(
                    "s",
                    BytesRef::new(format!("t{i:04}").into_bytes()),
                ));
                doc
            })
            .collect();
        let dir = indexed_segment(docs);
        let reader = crate::index::directory_reader::open(dir).unwrap();
        let leaves = Arc::clone(&reader).leaves().unwrap();
        let leaf = leaves[0].leaf_reader();
        let mut values = leaf.get_sorted_doc_values("s").unwrap().unwrap();

        let keys = [
            "t0000", "t0063", "t0064", "t1023", "t1024", "t1500", "t15005", "t2999", "a", "z", "t",
        ];
        let looked_up: Vec<i32> = keys
            .iter()
            .map(|key| {
                values
                    .lookup_term(&BytesRef::new(key.as_bytes().to_vec()))
                    .unwrap()
            })
            .collect();
        // `lookupTerm t0000=0 t0063=63 t0064=64 t1023=1023 t1024=1024
        // t1500=1500 t15005=-1502 t2999=2999 a=-1 z=-3001 t=-1`
        assert_eq!(
            looked_up,
            vec![0, 63, 64, 1023, 1024, 1500, -1502, 2999, -1, -3001, -1]
        );
        assert_eq!(values.get_value_count().unwrap(), 3000);
        assert_eq!(values.lookup_ord(2047).unwrap().slice(), b"t2047");

        let mut terms = values.terms_enum().unwrap();
        // `totalTermFreq=-1`, `docFreq=java.lang.UnsupportedOperationException`.
        assert_eq!(terms.total_term_freq().unwrap(), -1);
        assert!(
            matches!(terms.doc_freq(), Err(ref __lerr) if matches!(&__lerr.kind, LuceneErrorKind::UnsupportedOperation { ref message, .. } if message.is_empty()))
        );
        let mut seeks = Vec::new();
        for key in ["t15005", "t1024", "a", "z", "t0064"] {
            let status = terms
                .seek_ceil(&BytesRef::new(key.as_bytes().to_vec()))
                .unwrap();
            let term = String::from_utf8(terms.term().unwrap().unwrap().slice().to_vec()).unwrap();
            seeks.push(format!(
                "{key} -> {status:?} term={term} ord={}",
                terms.ord().unwrap()
            ));
        }
        assert_eq!(
            seeks,
            vec![
                "t15005 -> NOT_FOUND term=t1501 ord=1501",
                "t1024 -> FOUND term=t1024 ord=1024",
                "a -> NOT_FOUND term=t0000 ord=0",
                "z -> END term=t2999 ord=3000",
                "t0064 -> FOUND term=t0064 ord=64",
            ]
        );
        terms.seek_ord(100).unwrap();
        // `seekExact(100) then next=t0101 ord=101`
        assert_eq!(terms.next().unwrap().unwrap().slice(), b"t0101");
        assert_eq!(terms.ord().unwrap(), 101);
        // `next after last=null ord=3000`
        terms.seek_ord(2999).unwrap();
        assert_eq!(terms.next().unwrap(), None);
        assert_eq!(terms.ord().unwrap(), 3000);
        drop(leaves);
        drop(reader);
    }

    /// `lookupOrd` is `termsEnum.seekExact(ord); return termsEnum.term()`
    /// (`Lucene90DocValuesProducer.java:1688-1692, 1730-1734`): the sorted
    /// and sorted-set values lend every value from their dictionary's one
    /// term buffer, `new BytesRef(entry.maxTermLength)` (`:1785`), whatever
    /// the order of the lookups (forwards, backwards across blocks), so a
    /// lookup allocates nothing.
    #[test]
    fn lookup_ord_lends_the_dictionarys_one_term_buffer() {
        use crate::document::{Document, SortedDocValuesField, SortedSetDocValuesField};
        // 200 distinct values of 2 to 10 bytes: more than three 64-term blocks.
        let value = |i: usize| format!("v{i:0width$}", width = 1 + i % 9);
        let docs = (0..200)
            .map(|i| {
                let mut doc = Document::new();
                doc.add(SortedDocValuesField::new(
                    "s",
                    BytesRef::new(value(i).into_bytes()),
                ));
                for k in [i, (i + 1) % 200] {
                    doc.add(SortedSetDocValuesField::new(
                        "ss",
                        BytesRef::new(value(k).into_bytes()),
                    ));
                }
                doc
            })
            .collect();
        let mut sorted: Vec<Vec<u8>> = (0..200).map(|i| value(i).into_bytes()).collect();
        sorted.sort();
        let max_term_length = sorted.iter().map(Vec::len).max().unwrap();
        let ords: Vec<usize> = (0..200).chain((0..200).rev()).collect();

        let dir = indexed_segment(docs);
        let reader = crate::index::directory_reader::open(dir).unwrap();
        let leaves = Arc::clone(&reader).leaves().unwrap();
        let leaf = leaves[0].leaf_reader();

        let mut single = leaf.get_sorted_doc_values("s").unwrap().unwrap();
        let buffer = single.lookup_ord(0).unwrap().bytes.as_ptr();
        for &ord in &ords {
            let lent = single.lookup_ord(ord as i32).unwrap();
            assert_eq!(lent.slice(), sorted[ord].as_slice(), "sorted ord {ord}");
            assert_eq!(lent.bytes.as_ptr(), buffer, "sorted ord {ord}");
            assert_eq!(lent.bytes.len(), max_term_length);
        }

        let mut set = leaf.get_sorted_set_doc_values("ss").unwrap().unwrap();
        let buffer = set.lookup_ord(0).unwrap().bytes.as_ptr();
        for &ord in &ords {
            let lent = set.lookup_ord(ord as i64).unwrap();
            assert_eq!(lent.slice(), sorted[ord].as_slice(), "sorted-set ord {ord}");
            assert_eq!(lent.bytes.as_ptr(), buffer, "sorted-set ord {ord}");
            assert_eq!(lent.bytes.len(), max_term_length);
        }
        drop((single, set, leaves));
        drop(reader);
    }

    /// `BaseSortedSetDocValues.lookupTerm` and `termsEnum`
    /// (`Lucene90DocValuesProducer.java:1736-1752`). Measured against
    /// `lucene-core-10.5.0.jar` (`oracle/fix/LastPass.java`, case C4) over a
    /// multi-valued field holding `t0000`..`t2999`, two per document:
    /// `lookupTerm t0000=0 t0064=64 t1024=1024 t15005=-1502 t2999=2999 a=-1
    /// z=-3001`, a `TermsDict` whose `totalTermFreq` is -1, and `seekCeil
    /// t15005 -> NOT_FOUND term=t1501 ord=1501`.
    #[test]
    fn sorted_set_lookup_term_and_terms_enum_match_lucene() {
        use crate::document::{Document, SortedSetDocValuesField};
        let docs = (0..1500)
            .map(|i| {
                let mut doc = Document::new();
                for k in [2 * i, 2 * i + 1] {
                    doc.add(SortedSetDocValuesField::new(
                        "s",
                        BytesRef::new(format!("t{k:04}").into_bytes()),
                    ));
                }
                doc
            })
            .collect();
        let dir = indexed_segment(docs);
        let reader = crate::index::directory_reader::open(dir).unwrap();
        let leaves = Arc::clone(&reader).leaves().unwrap();
        let mut values = leaves[0]
            .leaf_reader()
            .get_sorted_set_doc_values("s")
            .unwrap()
            .unwrap();
        let looked_up: Vec<i64> = ["t0000", "t0064", "t1024", "t15005", "t2999", "a", "z"]
            .iter()
            .map(|key| {
                values
                    .lookup_term(&BytesRef::new(key.as_bytes().to_vec()))
                    .unwrap()
            })
            .collect();
        assert_eq!(looked_up, vec![0, 64, 1024, -1502, 2999, -1, -3001]);
        let mut terms = values.terms_enum().unwrap();
        assert_eq!(terms.total_term_freq().unwrap(), -1);
        let status = terms.seek_ceil(&BytesRef::new(b"t15005".to_vec())).unwrap();
        assert_eq!(
            (
                status,
                terms.term().unwrap().unwrap().slice().to_vec(),
                terms.ord().unwrap()
            ),
            (crate::index::SeekStatus::NOT_FOUND, b"t1501".to_vec(), 1501)
        );
        drop(leaves);
        drop(reader);
    }

    /// `TermsDict.seekExact(long)` refuses an ordinal outside the dictionary
    /// with `new IndexOutOfBoundsException()`, which has no message
    /// (`Lucene90DocValuesProducer.java:1819-1823`). Measured against
    /// `lucene-core-10.5.0.jar` (`oracle/fix/LastPass.java`, case C11):
    /// `lookupOrd(3000)` and `termsEnum().seekExact(-1)` both throw
    /// `IndexOutOfBoundsException: null`.
    #[test]
    fn an_ordinal_outside_the_dictionary_is_an_index_out_of_bounds() {
        use crate::document::{Document, SortedDocValuesField};
        let docs = (0..3000)
            .map(|i| {
                let mut doc = Document::new();
                doc.add(SortedDocValuesField::new(
                    "s",
                    BytesRef::new(format!("t{i:04}").into_bytes()),
                ));
                doc
            })
            .collect();
        let dir = indexed_segment(docs);
        let reader = crate::index::directory_reader::open(dir).unwrap();
        let leaves = Arc::clone(&reader).leaves().unwrap();
        let mut values = leaves[0]
            .leaf_reader()
            .get_sorted_doc_values("s")
            .unwrap()
            .unwrap();
        assert!(
            matches!(values.lookup_ord(3000), Err(ref __lerr) if matches!(&__lerr.kind, LuceneErrorKind::Unchecked { class: "java.lang.IndexOutOfBoundsException", message: None, .. }))
        );
        let mut terms = values.terms_enum().unwrap();
        assert!(
            matches!(terms.seek_ord(-1), Err(ref __lerr) if matches!(&__lerr.kind, LuceneErrorKind::Unchecked { class: "java.lang.IndexOutOfBoundsException", message: None, .. }))
        );
        drop(leaves);
        drop(reader);
    }

    /// A single-block packed numeric entry is read through
    /// `getDirectReaderInstance(slice, entry.bitsPerValue, 0L, entry.numValues)`
    /// (`Lucene90DocValuesProducer.java:866-873, 1126`): a merge instance
    /// decodes it with `DirectReader.getMergeInstance`. With the entry's width
    /// patched from 4 to 3 in the metadata (and its checksum rewritten), the
    /// plain reader refuses the width while the merge instance decodes 126
    /// values through its 1/2/4-bit branch. Measured against
    /// `lucene-core-10.5.0.jar` (`oracle/fix/LastPass.java`, case C12, the
    /// same with and without `-ea`): `bpv@97=4`, `plain
    /// java.lang.IllegalArgumentException: unsupported bitsPerValue: 3`, and
    /// the merge values below.
    #[test]
    fn single_block_packed_values_are_read_through_the_merge_instance_when_merging() {
        use crate::document::{Document, NumericDocValuesField};
        use crate::index::leaf_reader::LeafReader;
        let docs = (0..1000i64)
            .map(|i| {
                let mut doc = Document::new();
                doc.add(NumericDocValuesField::new("n", i % 16));
                doc
            })
            .collect();
        let dir = indexed_segment(docs);
        let dvm = dir
            .list_all()
            .unwrap()
            .into_iter()
            .find(|name| name.ends_with(".dvm"))
            .unwrap();
        let mut bytes = {
            let mut input = dir
                .open_input(&dvm, &*crate::store::READONCE_IO_CONTEXT)
                .unwrap();
            let mut bytes = vec![0u8; input.length() as usize];
            let length = bytes.len();
            input.read_bytes(Some(&mut bytes), 0, length).unwrap();
            bytes
        };
        let at =
            crate::codecs::codec_util::index_header_length(META_CODEC, "Lucene90_0") as usize + 36;
        assert_eq!((at, bytes[at]), (97, 4));
        bytes[at] = 3;
        let crc_end = bytes.len() - 8;
        let mut crc = crc32fast::Hasher::new();
        crc.update(&bytes[..crc_end]);
        let checksum = u64::from(crc.finalize());
        bytes[crc_end..].copy_from_slice(&checksum.to_be_bytes());
        dir.delete_file(&dvm).unwrap();
        let mut output = dir.create_output(&dvm, &*DEFAULT_IO_CONTEXT).unwrap();
        output.write_bytes(&bytes, 0, bytes.len()).unwrap();
        output.close().unwrap();

        let reader = crate::index::directory_reader::open(Arc::clone(&dir)).unwrap();
        let leaves = Arc::clone(&reader).leaves().unwrap();
        let leaf = leaves[0].leaf_reader();
        let segment = leaf.as_segment_reader().unwrap();
        let infos = segment.get_field_infos();
        let field = infos.field_info("n").unwrap();
        let producer = segment.get_doc_values_reader().unwrap().unwrap();
        assert!(
            matches!(producer.get_numeric(field), Err(ref __lerr) if matches!(&__lerr.kind, LuceneErrorKind::IllegalArgument { .. })),
            "the plain reader refuses a width of 3"
        );
        let merge = producer.get_merge_instance().unwrap();
        let mut values = merge.get_numeric(field).unwrap().unwrap();
        let mut decoded = Vec::new();
        for _ in 0..130 {
            values.next_doc().unwrap();
            decoded.push(values.long_value().unwrap());
        }
        let period = [
            0, 2, 0, 1, 3, 0, 5, 2, 6, 6, 1, 4, 1, 5, 6, 5, 4, 3, 3, 7, 7,
        ];
        let mut expected: Vec<i64> = period.iter().copied().cycle().take(126).collect();
        expected.extend([0, 0, 0, 2]);
        assert_eq!(decoded, expected);
        drop(leaves);
        drop(reader);
    }

    /// `VaryingBPVReader.getLongValue` reads a block through
    /// `getDirectReaderInstance(slice, bitsPerValue, offset, numValues)`
    /// (`Lucene90DocValuesProducer.java:2599-2604, 866-873`): a merge instance
    /// decodes it with `DirectReader.getMergeInstance`, sized to the block.
    /// With the first block's width byte patched from 4 to 3, the plain
    /// reader refuses the width while the merge instance decodes 126 values
    /// through its 1/2/4-bit branch and leaves the last two of its buffer at
    /// zero. Measured against `lucene-core-10.5.0.jar`
    /// (`oracle/fix/VaryingMerge.java`, the same with and without `-ea`):
    /// `plain thrown=java.lang.IllegalArgumentException: unsupported
    /// bitsPerValue: 3`, and the merge values below.
    #[test]
    fn varying_bpv_blocks_are_read_through_the_merge_instance_when_merging() {
        use crate::document::{Document, NumericDocValuesField};
        use crate::index::leaf_reader::LeafReader;
        let docs = (0..32768i64)
            .map(|i| {
                let value = if i < 16384 {
                    i % 16
                } else {
                    1_000_000_000_000 + (i % 1000)
                };
                let mut doc = Document::new();
                doc.add(NumericDocValuesField::new("n", value));
                doc
            })
            .collect();
        let dir = indexed_segment(docs);
        let dvd = dir
            .list_all()
            .unwrap()
            .into_iter()
            .find(|name| name.ends_with(".dvd"))
            .unwrap();
        let mut bytes = {
            let mut input = dir
                .open_input(&dvd, &*crate::store::READONCE_IO_CONTEXT)
                .unwrap();
            let mut bytes = vec![0u8; input.length() as usize];
            let length = bytes.len();
            input.read_bytes(Some(&mut bytes), 0, length).unwrap();
            bytes
        };
        let read_long = |offset: usize| {
            i64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap()) as usize
        };
        let origo = read_long(bytes.len() - 16 - 8);
        let block0 = read_long(origo);
        // `origo=32852 block0=57 bpv=4`
        assert_eq!((origo, block0, bytes[block0]), (32852, 57, 4));
        bytes[block0] = 3;
        dir.delete_file(&dvd).unwrap();
        let mut output = dir.create_output(&dvd, &*DEFAULT_IO_CONTEXT).unwrap();
        output.write_bytes(&bytes, 0, bytes.len()).unwrap();
        output.close().unwrap();

        let reader = crate::index::directory_reader::open(Arc::clone(&dir)).unwrap();
        let leaves = Arc::clone(&reader).leaves().unwrap();
        let leaf = leaves[0].leaf_reader();
        let segment = leaf.as_segment_reader().unwrap();
        let infos = segment.get_field_infos();
        let field = infos.field_info("n").unwrap();
        let producer = segment.get_doc_values_reader().unwrap().unwrap();

        let mut plain = producer.get_numeric(field).unwrap().unwrap();
        plain.next_doc().unwrap();
        assert!(
            matches!(plain.long_value(), Err(ref __lerr) if matches!(&__lerr.kind, LuceneErrorKind::IllegalArgument { .. })),
            "the plain reader refuses a width of 3"
        );

        let merge = producer.get_merge_instance().unwrap();
        let mut values = merge.get_numeric(field).unwrap().unwrap();
        let mut decoded = Vec::new();
        for _ in 0..130 {
            values.next_doc().unwrap();
            decoded.push(values.long_value().unwrap());
        }
        let period = [
            0, 2, 0, 1, 3, 0, 5, 2, 6, 6, 1, 4, 1, 5, 6, 5, 4, 3, 3, 7, 7,
        ];
        let mut expected: Vec<i64> = period.iter().copied().cycle().take(126).collect();
        expected.extend([0, 0, 0, 2]);
        assert_eq!(decoded, expected);
        drop(leaves);
        drop(reader);
    }

    #[derive(Debug, Default, Clone)]
    struct TestDocValuesProducer {
        numeric: HashMap<i32, NumericDocsValues>,
        binary: HashMap<i32, BinaryDocsValues>,
        sorted: HashMap<i32, SortedDocsValues>,
        sorted_numeric: HashMap<i32, SortedNumericDocsValues>,
        sorted_set: HashMap<i32, SortedSetDocsValues>,
        /// How many sorted-set values `getSortedSet` handed out.
        sorted_set_instances: Arc<std::sync::atomic::AtomicUsize>,
        /// The instance of every `termsEnum()` call made on them.
        sorted_set_terms_enums: Arc<std::sync::Mutex<Vec<usize>>>,
    }

    impl TestDocValuesProducer {
        fn with_numeric(field: i32, docs: Vec<i32>, values: Vec<i64>) -> Self {
            let mut this = Self::default();
            this.numeric.insert(field, (docs, values));
            this
        }

        fn with_binary(field: i32, docs: Vec<i32>, values: Vec<Vec<u8>>) -> Self {
            let mut this = Self::default();
            this.binary.insert(field, (docs, values));
            this
        }

        fn with_sorted(field: i32, docs: Vec<i32>, ords: Vec<i32>, terms: Vec<Vec<u8>>) -> Self {
            let mut this = Self::default();
            this.sorted.insert(field, (docs, ords, terms));
            this
        }

        fn with_sorted_numeric(field: i32, docs: Vec<i32>, values: Vec<Vec<i64>>) -> Self {
            let mut this = Self::default();
            this.sorted_numeric.insert(field, (docs, values));
            this
        }

        fn with_sorted_set(
            field: i32,
            docs: Vec<i32>,
            ords: Vec<Vec<i64>>,
            terms: Vec<Vec<u8>>,
        ) -> Self {
            let mut this = Self::default();
            this.sorted_set.insert(field, (docs, ords, terms));
            this
        }
    }

    // -------------------------------------------------------------------------
    // In-memory doc values, used only to feed the consumer in these tests
    // -------------------------------------------------------------------------

    /// Walks a fixed document list, exposing the ordinal of the current one.
    #[derive(Debug, Clone, Default)]
    struct DocCursor {
        docs: Vec<i32>,
        pos: usize,
        doc: i32,
    }

    impl DocCursor {
        fn new(docs: Vec<i32>) -> Self {
            Self {
                docs,
                pos: usize::MAX,
                doc: -1,
            }
        }

        fn next_doc(&mut self) -> i32 {
            let next = self.pos.wrapping_add(1);
            self.doc = if next < self.docs.len() {
                self.pos = next;
                self.docs[next]
            } else {
                NO_MORE_DOCS
            };
            self.doc
        }

        fn advance(&mut self, target: i32) -> i32 {
            let from = self.pos.wrapping_add(1).min(self.docs.len());
            let found = self.docs[from..].iter().position(|doc| *doc >= target);
            self.doc = match found {
                Some(offset) => {
                    self.pos = from + offset;
                    self.docs[self.pos]
                }
                None => {
                    self.pos = self.docs.len();
                    NO_MORE_DOCS
                }
            };
            self.doc
        }

        fn advance_exact(&mut self, target: i32) -> bool {
            match self.docs.binary_search(&target) {
                Ok(pos) => {
                    self.pos = pos;
                    self.doc = target;
                    true
                }
                Err(_) => false,
            }
        }
    }

    macro_rules! delegate_cursor {
        ($ty:ty) => {
            impl DocIdSetIterator for $ty {
                fn doc_id(&self) -> i32 {
                    self.cursor.doc
                }

                fn next_doc(&mut self) -> Result<i32> {
                    Ok(self.cursor.next_doc())
                }

                fn advance(&mut self, target: i32) -> Result<i32> {
                    Ok(self.cursor.advance(target))
                }

                fn cost(&self) -> i64 {
                    self.cursor.docs.len() as i64
                }
            }

            impl DocValuesIterator for $ty {
                fn advance_exact(&mut self, target: i32) -> Result<bool> {
                    Ok(self.cursor.advance_exact(target))
                }
            }
        };
    }

    struct VecNumeric {
        cursor: DocCursor,
        values: Vec<i64>,
    }
    delegate_cursor!(VecNumeric);
    impl NumericDocValues for VecNumeric {
        fn long_value(&self) -> Result<i64> {
            Ok(self.values[self.cursor.pos])
        }
    }

    struct VecBinary {
        cursor: DocCursor,
        values: Vec<Vec<u8>>,
    }
    delegate_cursor!(VecBinary);
    impl BinaryDocValues for VecBinary {
        fn binary_value(&self) -> Result<BytesRef> {
            Ok(BytesRef::new(self.values[self.cursor.pos].clone()))
        }
    }

    struct VecSorted {
        cursor: DocCursor,
        ords: Vec<i32>,
        terms: Vec<BytesRef>,
    }
    delegate_cursor!(VecSorted);
    impl SortedDocValues for VecSorted {
        fn ord_value(&self) -> Result<i32> {
            Ok(self.ords[self.cursor.pos])
        }

        fn get_value_count(&self) -> Result<i32> {
            Ok(self.terms.len() as i32)
        }

        fn lookup_ord(&mut self, ord: i32) -> Result<&BytesRef> {
            Ok(&self.terms[ord as usize])
        }
    }

    struct VecSortedNumeric {
        cursor: DocCursor,
        values: Vec<Vec<i64>>,
        index: usize,
    }
    impl DocIdSetIterator for VecSortedNumeric {
        fn doc_id(&self) -> i32 {
            self.cursor.doc
        }

        fn next_doc(&mut self) -> Result<i32> {
            self.index = 0;
            Ok(self.cursor.next_doc())
        }

        fn advance(&mut self, target: i32) -> Result<i32> {
            self.index = 0;
            Ok(self.cursor.advance(target))
        }

        fn cost(&self) -> i64 {
            self.cursor.docs.len() as i64
        }
    }
    impl DocValuesIterator for VecSortedNumeric {
        fn advance_exact(&mut self, target: i32) -> Result<bool> {
            self.index = 0;
            Ok(self.cursor.advance_exact(target))
        }
    }
    impl SortedNumericDocValues for VecSortedNumeric {
        fn next_value(&mut self) -> Result<i64> {
            let value = self.values[self.cursor.pos][self.index];
            self.index += 1;
            Ok(value)
        }

        fn doc_value_count(&self) -> Result<i32> {
            Ok(self.values[self.cursor.pos].len() as i32)
        }
    }

    struct VecSortedSet {
        cursor: DocCursor,
        ords: Vec<Vec<i64>>,
        terms: Vec<BytesRef>,
        index: usize,
        /// Which instance of the producer's sorted-set values these are.
        instance: usize,
        /// The instance of every `termsEnum()` call made on the values.
        terms_enums: Arc<std::sync::Mutex<Vec<usize>>>,
    }
    impl DocIdSetIterator for VecSortedSet {
        fn doc_id(&self) -> i32 {
            self.cursor.doc
        }

        fn next_doc(&mut self) -> Result<i32> {
            self.index = 0;
            Ok(self.cursor.next_doc())
        }

        fn advance(&mut self, target: i32) -> Result<i32> {
            self.index = 0;
            Ok(self.cursor.advance(target))
        }

        fn cost(&self) -> i64 {
            self.cursor.docs.len() as i64
        }
    }
    impl DocValuesIterator for VecSortedSet {
        fn advance_exact(&mut self, target: i32) -> Result<bool> {
            self.index = 0;
            Ok(self.cursor.advance_exact(target))
        }
    }
    impl SortedSetDocValues for VecSortedSet {
        fn next_ord(&mut self) -> Result<i64> {
            let ord = self.ords[self.cursor.pos][self.index];
            self.index += 1;
            Ok(ord)
        }

        fn doc_value_count(&self) -> Result<i32> {
            Ok(self.ords[self.cursor.pos].len() as i32)
        }

        fn lookup_ord(&mut self, ord: i64) -> Result<&BytesRef> {
            Ok(&self.terms[ord as usize])
        }

        fn get_value_count(&self) -> Result<i64> {
            Ok(self.terms.len() as i64)
        }

        /// The default `SortedSetDocValues.termsEnum()`, recorded.
        fn terms_enum(&mut self) -> Result<Box<dyn crate::index::terms::TermsEnum + '_>> {
            self.terms_enums.lock().unwrap().push(self.instance);
            Ok(crate::index::doc_values::SortedSetDocValuesTermsEnum::new(
                self,
            ))
        }
    }

    impl DocValuesProducer for TestDocValuesProducer {
        fn get_numeric(&self, field: &FieldInfo) -> Result<Option<Box<dyn NumericDocValues>>> {
            let values: Result<Box<dyn NumericDocValues>> = {
                match self.numeric.get(&field.number) {
                    Some((docs, values)) => Ok(Box::new(VecNumeric {
                        cursor: DocCursor::new(docs.clone()),
                        values: values.clone(),
                    })),
                    None => Ok(Box::new(EmptyNumericDocValues::new())),
                }
            };
            Ok(Some(values?))
        }

        fn get_binary(&self, field: &FieldInfo) -> Result<Option<Box<dyn BinaryDocValues>>> {
            let values: Result<Box<dyn BinaryDocValues>> = {
                match self.binary.get(&field.number) {
                    Some((docs, values)) => Ok(Box::new(VecBinary {
                        cursor: DocCursor::new(docs.clone()),
                        values: values.clone(),
                    })),
                    None => Ok(Box::new(EmptyBinaryDocValues::new())),
                }
            };
            Ok(Some(values?))
        }

        fn get_sorted(&self, field: &FieldInfo) -> Result<Option<Box<dyn SortedDocValues>>> {
            let values: Result<Box<dyn SortedDocValues>> = {
                match self.sorted.get(&field.number) {
                    Some((docs, ords, terms)) => Ok(Box::new(VecSorted {
                        cursor: DocCursor::new(docs.clone()),
                        ords: ords.clone(),
                        terms: terms.iter().cloned().map(BytesRef::new).collect(),
                    })),
                    None => Ok(Box::new(EmptySortedDocValues::new())),
                }
            };
            Ok(Some(values?))
        }

        fn get_sorted_numeric(
            &self,
            field: &FieldInfo,
        ) -> Result<Option<Box<dyn SortedNumericDocValues>>> {
            let values: Result<Box<dyn SortedNumericDocValues>> = {
                match self.sorted_numeric.get(&field.number) {
                    Some((docs, values)) => Ok(Box::new(VecSortedNumeric {
                        cursor: DocCursor::new(docs.clone()),
                        values: values.clone(),
                        index: 0,
                    })),
                    None => Ok(Box::new(DocValues::empty_sorted_numeric())),
                }
            };
            Ok(Some(values?))
        }

        fn get_sorted_set(&self, field: &FieldInfo) -> Result<Option<Box<dyn SortedSetDocValues>>> {
            let values: Result<Box<dyn SortedSetDocValues>> = {
                match self.sorted_set.get(&field.number) {
                    Some((docs, ords, terms)) => Ok(Box::new(VecSortedSet {
                        cursor: DocCursor::new(docs.clone()),
                        ords: ords.clone(),
                        terms: terms.iter().cloned().map(BytesRef::new).collect(),
                        index: 0,
                        instance: self
                            .sorted_set_instances
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst),
                        terms_enums: Arc::clone(&self.sorted_set_terms_enums),
                    })),
                    None => Ok(Box::new(DocValues::empty_sorted_set())),
                }
            };
            Ok(Some(values?))
        }

        fn get_skipper(&self, _field: &FieldInfo) -> Result<Option<Box<dyn DocValuesSkipper>>> {
            Err(LuceneError::unsupported_operation(
                "the test producer does not provide a doc-values skipper".to_string(),
            ))
        }

        fn check_integrity(&self) -> Result<()> {
            Ok(())
        }

        fn get_merge_instance(&self) -> Result<Box<dyn DocValuesProducer>> {
            Ok(Box::new(self.clone()))
        }

        fn close(&self) -> Result<()> {
            Ok(())
        }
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
            Arc::new(DummyCodec::new("Dummy")),
            HashMap::new(),
            [0u8; ID_LENGTH],
            HashMap::new(),
            None,
        )
        .unwrap()
    }

    fn write_only<F>(
        max_doc: i32,
        field: &FieldInfo,
        write_field: F,
    ) -> (Arc<dyn Directory>, SegmentInfo, FieldInfos)
    where
        F: FnOnce(&mut dyn DocValuesConsumer),
    {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let field_infos = FieldInfos::new(vec![field.clone()]).unwrap();
        let segment_info = make_segment_info(Arc::clone(&dir), "_0", max_doc);
        let seg_updates = BufferedUpdates::default();
        let write_state = SegmentWriteState::new(
            &crate::util::NoOutputInfoStream,
            Arc::clone(&dir),
            &segment_info,
            &field_infos,
            &seg_updates,
            &*DEFAULT_IO_CONTEXT,
        );
        let format = Lucene90DocValuesFormat::new();
        {
            let mut consumer = format.fields_consumer(&write_state).unwrap();
            write_field(consumer.as_mut());
            consumer.close().unwrap();
        }
        (dir, segment_info, field_infos)
    }

    /// Round 2, item 5: the consumer opens its three outputs in the segment's
    /// directory when it is created and writes through them, as Java's
    /// constructor does (`Lucene90DocValuesConsumer.java:73-137`), instead of
    /// buffering the files until `close`.
    #[test]
    fn the_consumer_creates_its_files_when_it_opens() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let field_infos = FieldInfos::default();
        let segment_info = make_segment_info(Arc::clone(&dir), "_0", 1);
        let write_state = SegmentWriteState::new(
            &crate::util::NoOutputInfoStream,
            Arc::clone(&dir),
            &segment_info,
            &field_infos,
            Box::leak(Box::new(BufferedUpdates::default())),
            &*DEFAULT_IO_CONTEXT,
        );
        let mut consumer = Lucene90DocValuesFormat::new()
            .fields_consumer(&write_state)
            .unwrap();
        let mut files = dir.list_all().unwrap();
        files.sort();
        assert_eq!(files, vec!["_0.dvd", "_0.dvm", "_0.dvp", "_0.dvs"]);
        // Still being written: listed, but empty, as `ByteBuffersDirectory`
        // reports it.
        assert_eq!(dir.file_length("_0.dvm").unwrap(), 0);
        consumer.close().unwrap();
        // Closing twice is a no-op, as Java's nulled outputs make it.
        consumer.close().unwrap();
        let meta = dir.file_length("_0.dvm").unwrap();
        assert!(meta > 0);
    }

    fn write_and_read<F>(
        max_doc: i32,
        field: &FieldInfo,
        write_field: F,
    ) -> Lucene90DocValuesProducer
    where
        F: FnOnce(&mut dyn DocValuesConsumer),
    {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let field_infos = FieldInfos::new(vec![field.clone()]).unwrap();
        let segment_info = make_segment_info(Arc::clone(&dir), "_0", max_doc);
        let seg_updates = BufferedUpdates::default();
        let write_state = SegmentWriteState::new(
            &crate::util::NoOutputInfoStream,
            Arc::clone(&dir),
            &segment_info,
            &field_infos,
            &seg_updates,
            &*DEFAULT_IO_CONTEXT,
        );
        let format = Lucene90DocValuesFormat::new();
        {
            let mut consumer = format.fields_consumer(&write_state).unwrap();
            write_field(consumer.as_mut());
            consumer.close().unwrap();
        }
        let read_state = SegmentReadState::new(
            dir.clone(),
            &segment_info,
            &field_infos,
            &*DEFAULT_IO_CONTEXT,
        );
        Lucene90DocValuesProducer::new(&read_state).unwrap()
    }

    #[test]
    fn format_name_is_lucene90() {
        assert_eq!(Lucene90DocValuesFormat::new().name(), "Lucene90");
    }

    #[test]
    fn round_trip_numeric_sparse() {
        let field = FieldInfo::new("num", 0);
        let producer = write_and_read(5, &field, |consumer| {
            let values = TestDocValuesProducer::with_numeric(0, vec![0, 2, 4], vec![1, 3, 5]);
            consumer.add_numeric_field(&field, &values).unwrap();
        });
        let mut numeric = producer.get_numeric(&field).unwrap().unwrap();
        assert_eq!(numeric.next_doc().unwrap(), 0);
        assert_eq!(numeric.long_value().unwrap(), 1);
        assert_eq!(numeric.next_doc().unwrap(), 2);
        assert_eq!(numeric.long_value().unwrap(), 3);
        assert_eq!(numeric.next_doc().unwrap(), 4);
        assert_eq!(numeric.long_value().unwrap(), 5);
        assert_eq!(numeric.next_doc().unwrap(), NO_MORE_DOCS);
    }

    /// Counts the iterators a consumer asks a [`TestDocValuesProducer`] for.
    #[derive(Debug)]
    struct CountingProducer {
        inner: TestDocValuesProducer,
        iterators: std::sync::atomic::AtomicUsize,
    }

    impl CountingProducer {
        fn new(inner: TestDocValuesProducer) -> Self {
            Self {
                inner,
                iterators: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn count(&self) {
            self.iterators
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        fn iterators(&self) -> usize {
            self.iterators.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    impl DocValuesProducer for CountingProducer {
        fn get_numeric(&self, field: &FieldInfo) -> Result<Option<Box<dyn NumericDocValues>>> {
            self.count();
            self.inner.get_numeric(field)
        }

        fn get_binary(&self, field: &FieldInfo) -> Result<Option<Box<dyn BinaryDocValues>>> {
            self.count();
            self.inner.get_binary(field)
        }

        fn get_sorted(&self, field: &FieldInfo) -> Result<Option<Box<dyn SortedDocValues>>> {
            self.count();
            self.inner.get_sorted(field)
        }

        fn get_sorted_numeric(
            &self,
            field: &FieldInfo,
        ) -> Result<Option<Box<dyn SortedNumericDocValues>>> {
            self.count();
            self.inner.get_sorted_numeric(field)
        }

        fn get_sorted_set(&self, field: &FieldInfo) -> Result<Option<Box<dyn SortedSetDocValues>>> {
            self.count();
            self.inner.get_sorted_set(field)
        }

        fn get_skipper(&self, field: &FieldInfo) -> Result<Option<Box<dyn DocValuesSkipper>>> {
            self.inner.get_skipper(field)
        }

        fn check_integrity(&self) -> Result<()> {
            Ok(())
        }

        fn get_merge_instance(&self) -> Result<Box<dyn DocValuesProducer>> {
            self.inner.get_merge_instance()
        }

        fn close(&self) -> Result<()> {
            Ok(())
        }
    }

    /// The consumer streams the producer pass by pass, as Java does, and
    /// keeps no copy of a field's documents or values: one iterator per pass
    /// of `writeValues` — first value, statistics, docs-with-field, values
    /// (`Lucene90DocValuesConsumer.java:404, 411, 477, 537`) — plus the
    /// addresses of a multi-valued field (`:947`), and the data,
    /// docs-with-field and addresses passes of a variable-length binary field
    /// (`:635, 663, 680`). The values still round-trip.
    #[test]
    fn the_consumer_streams_each_field_pass_by_pass() {
        let field = FieldInfo::new("num", 0);
        let values = CountingProducer::new(TestDocValuesProducer::with_numeric(
            0,
            vec![0, 2, 4],
            vec![1, 3, 5],
        ));
        let producer = write_and_read(5, &field, |consumer| {
            consumer.add_numeric_field(&field, &values).unwrap();
        });
        assert_eq!(values.iterators(), 4);
        let mut numeric = producer.get_numeric(&field).unwrap().unwrap();
        let mut read = Vec::new();
        while numeric.next_doc().unwrap() != NO_MORE_DOCS {
            read.push((numeric.doc_id(), numeric.long_value().unwrap()));
        }
        assert_eq!(read, vec![(0, 1), (2, 3), (4, 5)]);

        let field = FieldInfo::new("sorted_num", 0);
        let values = CountingProducer::new(TestDocValuesProducer::with_sorted_numeric(
            0,
            vec![0, 1, 3],
            vec![vec![1, 2], vec![3], vec![4, 5, 6]],
        ));
        let producer = write_and_read(5, &field, |consumer| {
            consumer.add_sorted_numeric_field(&field, &values).unwrap();
        });
        assert_eq!(values.iterators(), 5);
        let mut sorted_numeric = producer.get_sorted_numeric(&field).unwrap().unwrap();
        let mut read = Vec::new();
        while sorted_numeric.next_doc().unwrap() != NO_MORE_DOCS {
            for _ in 0..sorted_numeric.doc_value_count().unwrap() {
                read.push((
                    sorted_numeric.doc_id(),
                    sorted_numeric.next_value().unwrap(),
                ));
            }
        }
        assert_eq!(read, vec![(0, 1), (0, 2), (1, 3), (3, 4), (3, 5), (3, 6)]);

        let field = FieldInfo::new("bin", 0);
        let values = CountingProducer::new(TestDocValuesProducer::with_binary(
            0,
            vec![0, 2, 4],
            vec![b"alpha".to_vec(), b"beta".to_vec(), b"gamma".to_vec()],
        ));
        let producer = write_and_read(5, &field, |consumer| {
            consumer.add_binary_field(&field, &values).unwrap();
        });
        assert_eq!(values.iterators(), 3);
        let mut binary = producer.get_binary(&field).unwrap().unwrap();
        let mut read = Vec::new();
        while binary.next_doc().unwrap() != NO_MORE_DOCS {
            read.push((
                binary.doc_id(),
                binary.binary_value().unwrap().slice().to_vec(),
            ));
        }
        assert_eq!(
            read,
            vec![
                (0, b"alpha".to_vec()),
                (2, b"beta".to_vec()),
                (4, b"gamma".to_vec())
            ]
        );
    }

    #[test]
    fn round_trip_numeric_table_compression() {
        let field = FieldInfo::new("num", 0);
        let producer = write_and_read(4, &field, |consumer| {
            let values =
                TestDocValuesProducer::with_numeric(0, vec![0, 1, 2, 3], vec![0, 1, 2, 100]);
            consumer.add_numeric_field(&field, &values).unwrap();
        });
        let mut numeric = producer.get_numeric(&field).unwrap().unwrap();
        assert_eq!(numeric.next_doc().unwrap(), 0);
        assert_eq!(numeric.long_value().unwrap(), 0);
        assert_eq!(numeric.next_doc().unwrap(), 1);
        assert_eq!(numeric.long_value().unwrap(), 1);
        assert_eq!(numeric.next_doc().unwrap(), 2);
        assert_eq!(numeric.long_value().unwrap(), 2);
        assert_eq!(numeric.next_doc().unwrap(), 3);
        assert_eq!(numeric.long_value().unwrap(), 100);
        assert_eq!(numeric.next_doc().unwrap(), NO_MORE_DOCS);
    }

    #[test]
    fn round_trip_binary_fixed() {
        let field = FieldInfo::new("bin", 0);
        let producer = write_and_read(5, &field, |consumer| {
            let values = TestDocValuesProducer::with_binary(
                0,
                vec![0, 2, 4],
                vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()],
            );
            consumer.add_binary_field(&field, &values).unwrap();
        });
        let mut binary = producer.get_binary(&field).unwrap().unwrap();
        assert_eq!(binary.next_doc().unwrap(), 0);
        assert_eq!(binary.binary_value().unwrap().bytes, b"a");
        assert_eq!(binary.next_doc().unwrap(), 2);
        assert_eq!(binary.binary_value().unwrap().bytes, b"b");
        assert_eq!(binary.next_doc().unwrap(), 4);
        assert_eq!(binary.binary_value().unwrap().bytes, b"c");
        assert_eq!(binary.next_doc().unwrap(), NO_MORE_DOCS);
    }

    #[test]
    fn round_trip_binary_variable() {
        let field = FieldInfo::new("bin", 0);
        let producer = write_and_read(5, &field, |consumer| {
            let values = TestDocValuesProducer::with_binary(
                0,
                vec![0, 2, 4],
                vec![b"alpha".to_vec(), b"beta".to_vec(), b"gamma".to_vec()],
            );
            consumer.add_binary_field(&field, &values).unwrap();
        });
        let mut binary = producer.get_binary(&field).unwrap().unwrap();
        assert_eq!(binary.next_doc().unwrap(), 0);
        assert_eq!(binary.binary_value().unwrap().bytes, b"alpha");
        assert_eq!(binary.next_doc().unwrap(), 2);
        assert_eq!(binary.binary_value().unwrap().bytes, b"beta");
        assert_eq!(binary.next_doc().unwrap(), 4);
        assert_eq!(binary.binary_value().unwrap().bytes, b"gamma");
        assert_eq!(binary.next_doc().unwrap(), NO_MORE_DOCS);
    }

    #[test]
    fn round_trip_sorted() {
        let field = FieldInfo::new("sorted", 0);
        let producer = write_and_read(5, &field, |consumer| {
            let values = TestDocValuesProducer::with_sorted(
                0,
                vec![0, 1, 2, 4],
                vec![2, 0, 1, 2],
                vec![b"bar".to_vec(), b"baz".to_vec(), b"foo".to_vec()],
            );
            consumer.add_sorted_field(&field, &values).unwrap();
        });
        let mut sorted = producer.get_sorted(&field).unwrap().unwrap();
        assert_eq!(sorted.next_doc().unwrap(), 0);
        assert_eq!(sorted.ord_value().unwrap(), 2);
        assert_eq!(sorted.next_doc().unwrap(), 1);
        assert_eq!(sorted.ord_value().unwrap(), 0);
        assert_eq!(sorted.next_doc().unwrap(), 2);
        assert_eq!(sorted.ord_value().unwrap(), 1);
        assert_eq!(sorted.next_doc().unwrap(), 4);
        assert_eq!(sorted.ord_value().unwrap(), 2);
        assert_eq!(sorted.next_doc().unwrap(), NO_MORE_DOCS);

        assert_eq!(sorted.get_value_count().unwrap(), 3);
        assert_eq!(sorted.lookup_ord(0).unwrap().slice(), b"bar");
        assert_eq!(sorted.lookup_ord(1).unwrap().slice(), b"baz");
        assert_eq!(sorted.lookup_ord(2).unwrap().slice(), b"foo");
    }

    #[test]
    fn round_trip_sorted_numeric() {
        let field = FieldInfo::new("sorted_num", 0);
        let producer = write_and_read(5, &field, |consumer| {
            let values = TestDocValuesProducer::with_sorted_numeric(
                0,
                vec![0, 1, 3],
                vec![vec![1, 2], vec![3], vec![4, 5, 6]],
            );
            consumer.add_sorted_numeric_field(&field, &values).unwrap();
        });
        let mut sorted_numeric = producer.get_sorted_numeric(&field).unwrap().unwrap();
        assert_eq!(sorted_numeric.next_doc().unwrap(), 0);
        assert_eq!(sorted_numeric.doc_value_count().unwrap(), 2);
        assert_eq!(sorted_numeric.next_value().unwrap(), 1);
        assert_eq!(sorted_numeric.next_value().unwrap(), 2);
        assert_eq!(sorted_numeric.next_doc().unwrap(), 1);
        assert_eq!(sorted_numeric.doc_value_count().unwrap(), 1);
        assert_eq!(sorted_numeric.next_value().unwrap(), 3);
        assert_eq!(sorted_numeric.next_doc().unwrap(), 3);
        assert_eq!(sorted_numeric.doc_value_count().unwrap(), 3);
        assert_eq!(sorted_numeric.next_value().unwrap(), 4);
        assert_eq!(sorted_numeric.next_value().unwrap(), 5);
        assert_eq!(sorted_numeric.next_value().unwrap(), 6);
        assert_eq!(sorted_numeric.next_doc().unwrap(), NO_MORE_DOCS);
    }

    /// Regression for rmp #662: `addTermsDict` and `writeTermsIndex` walk
    /// `values.termsEnum()` (`Lucene90DocValuesConsumer.java:782, 882`), once
    /// each, on the one values object `addTermsDict(valuesProducer
    /// .getSortedSet(field))` hands them (`:1065`), rather than `lookupOrd`
    /// per term.
    #[test]
    fn the_terms_dictionary_is_written_through_the_terms_enum() {
        let field = FieldInfo::new("sorted_set", 0);
        let values = TestDocValuesProducer::with_sorted_set(
            0,
            vec![0, 2],
            vec![vec![0, 2], vec![1]],
            vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()],
        );
        let terms_enums = Arc::clone(&values.sorted_set_terms_enums);
        let instances = Arc::clone(&values.sorted_set_instances);
        let producer = write_and_read(5, &field, |consumer| {
            consumer.add_sorted_set_field(&field, &values).unwrap();
        });
        // The last `getSortedSet` is the terms dictionary's; both enums come
        // from it.
        let last = instances.load(std::sync::atomic::Ordering::SeqCst) - 1;
        assert_eq!(*terms_enums.lock().unwrap(), vec![last, last]);
        let mut sorted_set = producer.get_sorted_set(&field).unwrap().unwrap();
        assert_eq!(sorted_set.get_value_count().unwrap(), 3);
        assert_eq!(sorted_set.lookup_ord(0).unwrap().slice(), b"a");
        assert_eq!(sorted_set.lookup_ord(2).unwrap().slice(), b"c");
    }

    #[test]
    fn round_trip_sorted_set() {
        let field = FieldInfo::new("sorted_set", 0);
        let producer = write_and_read(5, &field, |consumer| {
            let values = TestDocValuesProducer::with_sorted_set(
                0,
                vec![0, 2],
                vec![vec![0, 2], vec![1]],
                vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()],
            );
            consumer.add_sorted_set_field(&field, &values).unwrap();
        });
        let mut sorted_set = producer.get_sorted_set(&field).unwrap().unwrap();
        assert_eq!(sorted_set.next_doc().unwrap(), 0);
        assert_eq!(sorted_set.doc_value_count().unwrap(), 2);
        assert_eq!(sorted_set.next_ord().unwrap(), 0);
        assert_eq!(sorted_set.next_ord().unwrap(), 2);
        assert_eq!(sorted_set.next_doc().unwrap(), 2);
        assert_eq!(sorted_set.doc_value_count().unwrap(), 1);
        assert_eq!(sorted_set.next_ord().unwrap(), 1);
        assert_eq!(sorted_set.next_doc().unwrap(), NO_MORE_DOCS);

        assert_eq!(sorted_set.get_value_count().unwrap(), 3);
        assert_eq!(sorted_set.lookup_ord(0).unwrap().slice(), b"a");
        assert_eq!(sorted_set.lookup_ord(1).unwrap().slice(), b"b");
        assert_eq!(sorted_set.lookup_ord(2).unwrap().slice(), b"c");
    }

    fn capture_doc_values_bytes(
        max_doc: i32,
        field: &FieldInfo,
        write_field: &dyn Fn(&mut dyn DocValuesConsumer),
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let (dir, _segment_info, _field_infos) = write_only(max_doc, field, |consumer| {
            write_field(consumer);
        });
        let mut dvd = vec![];
        let mut dvm = vec![];
        let mut dvs = vec![];
        {
            let mut input = dir.open_input("_0.dvd", &*DEFAULT_IO_CONTEXT).unwrap();
            let len = input.length() as usize;
            dvd.resize(len, 0);
            input.read_bytes(Some(&mut dvd), 0, len).unwrap();
        }
        {
            let mut input = dir.open_input("_0.dvm", &*DEFAULT_IO_CONTEXT).unwrap();
            let len = input.length() as usize;
            dvm.resize(len, 0);
            input.read_bytes(Some(&mut dvm), 0, len).unwrap();
        }
        {
            let mut input = dir.open_input("_0.dvs", &*DEFAULT_IO_CONTEXT).unwrap();
            let len = input.length() as usize;
            dvs.resize(len, 0);
            input.read_bytes(Some(&mut dvs), 0, len).unwrap();
        }
        (dvd, dvm, dvs)
    }

    #[test]
    fn deterministic_bytes_numeric() {
        let field = FieldInfo::new("num", 0);
        let write = |consumer: &mut dyn DocValuesConsumer| {
            let values = TestDocValuesProducer::with_numeric(0, vec![0, 2, 4], vec![1, 3, 5]);
            consumer.add_numeric_field(&field, &values).unwrap();
        };
        let (dvd1, dvm1, dvs1) = capture_doc_values_bytes(5, &field, &write);
        let (dvd2, dvm2, dvs2) = capture_doc_values_bytes(5, &field, &write);
        assert_eq!(dvd1, dvd2);
        assert_eq!(dvm1, dvm2);
        assert_eq!(dvs1, dvs2);
    }

    #[test]
    fn deterministic_bytes_sorted_set() {
        let field = FieldInfo::new("sorted_set", 0);
        let write = |consumer: &mut dyn DocValuesConsumer| {
            let values = TestDocValuesProducer::with_sorted_set(
                0,
                vec![0, 2],
                vec![vec![0, 2], vec![1]],
                vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()],
            );
            consumer.add_sorted_set_field(&field, &values).unwrap();
        };
        let (dvd1, dvm1, dvs1) = capture_doc_values_bytes(5, &field, &write);
        let (dvd2, dvm2, dvs2) = capture_doc_values_bytes(5, &field, &write);
        assert_eq!(dvd1, dvd2);
        assert_eq!(dvm1, dvm2);
        assert_eq!(dvs1, dvs2);
    }

    #[test]
    fn deterministic_bytes_binary_variable() {
        let field = FieldInfo::new("bin", 0);
        let write = |consumer: &mut dyn DocValuesConsumer| {
            let values = TestDocValuesProducer::with_binary(
                0,
                vec![0, 2, 4],
                vec![b"alpha".to_vec(), b"beta".to_vec(), b"gamma".to_vec()],
            );
            consumer.add_binary_field(&field, &values).unwrap();
        };
        let (dvd1, dvm1, dvs1) = capture_doc_values_bytes(5, &field, &write);
        let (dvd2, dvm2, dvs2) = capture_doc_values_bytes(5, &field, &write);
        assert_eq!(dvd1, dvd2);
        assert_eq!(dvm1, dvm2);
        assert_eq!(dvs1, dvs2);
    }

    #[test]
    fn deterministic_bytes_sorted_numeric() {
        let field = FieldInfo::new("sorted_num", 0);
        let write = |consumer: &mut dyn DocValuesConsumer| {
            let values = TestDocValuesProducer::with_sorted_numeric(
                0,
                vec![0, 1, 3],
                vec![vec![1, 2], vec![3], vec![4, 5, 6]],
            );
            consumer.add_sorted_numeric_field(&field, &values).unwrap();
        };
        let (dvd1, dvm1, dvs1) = capture_doc_values_bytes(5, &field, &write);
        let (dvd2, dvm2, dvs2) = capture_doc_values_bytes(5, &field, &write);
        assert_eq!(dvd1, dvd2);
        assert_eq!(dvm1, dvm2);
        assert_eq!(dvs1, dvs2);
    }

    /// A `.dvs` interval whose level byte is outside `[0, 4]` fails as Java
    /// fails (`Lucene90DocValuesProducer.java:2644-2662`): above the maximum,
    /// `maxDocID[levels - 1]` is out of bounds; below zero, the level
    /// adjustment's `maxDocID[levels]` is. The port reports a corrupt index.
    #[test]
    fn skipper_refuses_out_of_range_level_byte() {
        for level in [5u8, 0x7f, 0xff, 0x80] {
            let dir = ByteBuffersDirectory::new();
            {
                let mut out = dir
                    .create_output("crafted.dvs", &*DEFAULT_IO_CONTEXT)
                    .unwrap();
                out.write_byte(level).unwrap();
                // Enough bytes for any interval the level could claim.
                for _ in 0..(4 * SKIP_INDEX_INTERVAL_BYTES) {
                    out.write_byte(0).unwrap();
                }
                out.close().unwrap();
            }
            let input = dir.open_input("crafted.dvs", &*DEFAULT_IO_CONTEXT).unwrap();
            let length = input.length();
            let entry = DocValuesSkipperEntry {
                offset: 0,
                length,
                min_value: 0,
                max_value: 0,
                doc_count: 1,
                max_doc_id: 10,
                max_value_count: 1,
            };
            let mut skipper = Lucene90DocValuesSkipper::new(entry, input);
            match skipper.advance(0) {
                Err(ref __lerr)
                    if let LuceneErrorKind::CorruptIndex { message, .. } = &__lerr.kind =>
                {
                    assert!(
                        message.contains(&format!("level out of range [{}]", level as i8)),
                        "{message}"
                    )
                }
                other => panic!("level byte {level:#x}: expected a corrupt index, got {other:?}"),
            }
        }
    }

    /// Port of `TestLucene90DocValuesProducer.testCanTransformGcdBounds`.
    #[test]
    fn can_transform_gcd_bounds() {
        let can = Lucene90DocValuesProducer::can_transform_gcd_bounds;
        assert!(can(i64::MIN, 9, 10, 64));
        assert!(can(11, i64::MAX, 10, 64));

        let delta = -10;
        let highest_safe_bound = i64::MAX + delta;
        assert!(can(delta, highest_safe_bound, delta, 64));
        assert!(!can(delta, highest_safe_bound + 1, delta, 64));
        assert!(!can(
            highest_safe_bound + 1,
            highest_safe_bound + 1,
            delta,
            64
        ));
        assert!(can(delta, i64::MAX, delta, 56));
        assert!(!can(delta, i64::MAX, delta, 64));

        assert!(can(i64::MIN, -1, i64::MIN, 64));
        assert!(!can(0, 0, i64::MIN, 64));
    }

    /// Port of `TestLucene90DocValuesProducer.testTransformGcdBounds`.
    #[test]
    fn transform_gcd_bounds() {
        let can = Lucene90DocValuesProducer::can_transform_gcd_bounds;
        // (min, max, mul, delta, bitsPerValue), then the encoded bounds.
        for ((min, max, mul, delta, bits), expected) in [
            ((-3, 0, 2, -4, 4), Some((1, 2))),
            ((i64::MIN, -2, 2, -4, 4), Some((0, 1))),
            ((1, i64::MAX, 2, -4, 4), Some((3, i64::MAX))),
            ((i64::MIN, -5, 2, -4, 4), None),
            ((11, 14, 5, 10, 64), None),
            ((i64::MIN, 10, 5, 10, 64), Some((0, 0))),
            ((i64::MIN, -1, 1, i64::MIN, 64), Some((0, i64::MAX))),
            ((-10, i64::MAX - 10, 1, -10, 64), Some((0, i64::MAX))),
        ] {
            assert!(can(min, max, delta, bits), "[{min}, {max}] over {delta}");
            assert_eq!(
                Lucene90DocValuesProducer::transform_gcd_bounds(min, max, mul, delta, bits)
                    .unwrap(),
                expected,
                "[{min}, {max}] over {delta} + {mul} * raw"
            );
        }
    }

    /// The documents of `0..count` whose values, `per_doc` of them starting at
    /// `i * 10 - 10`, hold one in `[min, max]`.
    fn gcd_matches(count: i32, per_doc: i64, min: i64, max: i64) -> Vec<usize> {
        (0..i64::from(count))
            .filter(|i| (0..per_doc).any(|k| (min..=max).contains(&((i + k) * 10 - 10))))
            .map(|i| i as usize)
            .collect()
    }

    fn set_bits(bits: &crate::util::FixedBitSet, length: usize) -> Vec<usize> {
        (0..length)
            .filter(|&i| crate::util::Bits::get(bits, i))
            .collect()
    }

    /// #756: a GCD-encoded dense column with a minimum of -10 is evaluated on
    /// its raw values, whose bounds are the translated ones, when the
    /// translation cannot overflow, and on decoded values, whose bounds are the
    /// query's, for an upper bound of `Long.MAX_VALUE - 1`. The support method
    /// runs once per call (#757).
    #[test]
    fn gcd_ranges_compare_raw_values_when_the_bounds_translate() {
        let count = 1000;
        let docs: Vec<i32> = (0..count).collect();
        let max = i64::MAX - 1;
        for (range, call) in [
            ((5, 95), (2, 10)),
            ((i64::MIN, 0), (0, 1)),
            ((9000, i64::MAX), (901, i64::MAX)),
            ((5, max), (5, max)),
        ] {
            let field = FieldInfo::new("num", 0);
            let producer = write_and_read(count, &field, |consumer| {
                let values = (0..i64::from(count)).map(|i| i * 10 - 10).collect();
                let values = TestDocValuesProducer::with_numeric(0, docs.clone(), values);
                consumer.add_numeric_field(&field, &values).unwrap();
            });
            let mut numeric = producer.get_numeric(&field).unwrap().unwrap();
            let mut bits = crate::util::FixedBitSet::new(count as usize);
            RANGE_SUPPORT_CALLS.with_borrow_mut(Vec::clear);
            numeric
                .range_into_bit_set(0, count, range.0, range.1, &mut bits, 0)
                .unwrap();
            assert_eq!(
                RANGE_SUPPORT_CALLS.with_borrow(Vec::clone),
                [("range", call.0, call.1)],
                "numeric {range:?}"
            );
            assert_eq!(
                set_bits(&bits, count as usize),
                gcd_matches(count, 1, range.0, range.1)
            );

            let producer = write_and_read(count, &field, |consumer| {
                let values = (0..i64::from(count))
                    .map(|i| vec![i * 10 - 10, i * 10])
                    .collect();
                let values = TestDocValuesProducer::with_sorted_numeric(0, docs.clone(), values);
                consumer.add_sorted_numeric_field(&field, &values).unwrap();
            });
            // `fixedCardinality` needs the skipper's maximum value count.
            let entry = producer.entries.sorted_numerics.get(&0).unwrap();
            let mut sorted_numeric = LazySortedNumericDocValues::new(
                &**producer.data.read(),
                None,
                count,
                entry,
                2,
                false,
            )
            .unwrap();
            let mut bits = crate::util::FixedBitSet::new(count as usize);
            RANGE_SUPPORT_CALLS.with_borrow_mut(Vec::clear);
            sorted_numeric
                .range_into_bit_set(0, count, range.0, range.1, &mut bits, 0)
                .unwrap();
            assert_eq!(
                RANGE_SUPPORT_CALLS.with_borrow(Vec::clone),
                [("sorted-numeric", call.0, call.1)],
                "sorted-numeric {range:?}"
            );
            assert_eq!(
                set_bits(&bits, count as usize),
                gcd_matches(count, 2, range.0, range.1)
            );
        }
    }

    /// #786: without a skip index, the range iterator over the codec's numeric
    /// values, held by their concrete type, confirms the documents the walk of
    /// `TwoPhaseIterator.intoBitSet` over the same values confirms, and stops on
    /// the same document, for every layout of the values: dense and sparse,
    /// constant, table, packed, GCD and delta, and blocks of varying widths.
    #[test]
    fn a_range_without_skipper_confirms_the_documents_of_the_default_walk() {
        use crate::search::max_score_bulk_scorer::LeapFrogFilter;
        use crate::search::{DocValuesRangeIterator, TwoPhaseIterator};

        /// The values without the concrete-type hook.
        struct Hidden(Box<dyn NumericDocValues>);
        impl DocIdSetIterator for Hidden {
            fn doc_id(&self) -> i32 {
                self.0.doc_id()
            }
            fn next_doc(&mut self) -> Result<i32> {
                self.0.next_doc()
            }
            fn advance(&mut self, target: i32) -> Result<i32> {
                self.0.advance(target)
            }
            fn cost(&self) -> i64 {
                self.0.cost()
            }
        }
        impl DocValuesIterator for Hidden {
            fn advance_exact(&mut self, target: i32) -> Result<bool> {
                self.0.advance_exact(target)
            }
        }
        impl NumericDocValues for Hidden {
            fn long_value(&self) -> Result<i64> {
                self.0.long_value()
            }
        }

        type Value = fn(i64) -> i64;
        let layouts: [(&str, Value); 6] = [
            ("constant", |_| 42),
            ("table", |i| [3, 1_000_003, 77_777][i as usize % 3]),
            ("packed", |i| i * 7919 % 1000),
            ("gcd", |i| (i * 7919 % 1000) * 10 - 500),
            ("full range", |i| {
                i.wrapping_mul(0x9E37_79B9_7F4A_7C15_u64 as i64)
            }),
            // Blocks of 16384 values: small, then wide ones.
            ("blocks", |i| {
                if i < 16_384 {
                    i % 4
                } else {
                    i * 1_000_003 % 100_000_007
                }
            }),
        ];
        let field = FieldInfo::new("num", 0);
        for (name, value) in layouts {
            let max_doc = if name == "blocks" { 40_000 } else { 700 };
            for step in [1, 3] {
                let docs: Vec<i32> = (0..max_doc).step_by(step).collect();
                let values: Vec<i64> = docs.iter().map(|&d| value(i64::from(d))).collect();
                let producer = write_and_read(max_doc, &field, |consumer| {
                    let values =
                        TestDocValuesProducer::with_numeric(0, docs.clone(), values.clone());
                    consumer.add_numeric_field(&field, &values).unwrap();
                });
                for (min, max) in [(0, 500), (i64::MIN, i64::MAX), (42, 42), (9, 3)] {
                    let case = format!("{name} step {step} [{min}, {max}]");
                    let typed = producer.get_numeric(&field).unwrap().unwrap();
                    let hidden = Hidden(producer.get_numeric(&field).unwrap().unwrap());
                    let mut typed = DocValuesRangeIterator::for_range(typed, None, min, max);
                    let mut hidden =
                        DocValuesRangeIterator::for_range(Box::new(hidden), None, min, max);
                    assert_eq!(typed.approximation_ref().doc_id(), -1);
                    let mut from = 0;
                    // Windows of several sizes, each entered by an advance.
                    for up_to in [1, 60, 64, 257, 600, max_doc, max_doc + 300] {
                        for it in [&mut typed, &mut hidden] {
                            if it.approximation_ref().doc_id() < from {
                                it.advance_approximation(from).unwrap();
                            }
                        }
                        let doc = typed.approximation_ref().doc_id();
                        assert_eq!(doc, hidden.approximation_ref().doc_id(), "{case}");
                        if doc < up_to {
                            assert_eq!(typed.matches().unwrap(), hidden.matches().unwrap());
                        }
                        let length = (max_doc + 300) as usize;
                        let mut actual = crate::util::FixedBitSet::new(length);
                        let mut expected = crate::util::FixedBitSet::new(length);
                        typed.into_bit_set(up_to, &mut actual, from).unwrap();
                        hidden.into_bit_set(up_to, &mut expected, from).unwrap();
                        assert!(actual == expected, "{case} [{from}, {up_to})");
                        let oracle = docs
                            .iter()
                            .zip(&values)
                            .filter(|(d, v)| (from..up_to).contains(*d) && (min..=max).contains(*v))
                            .count();
                        assert_eq!(actual.cardinality(), oracle, "{case} [{from}, {up_to})");
                        assert_eq!(
                            typed.approximation_ref().doc_id(),
                            hidden.approximation_ref().doc_id(),
                            "{case} [{from}, {up_to})"
                        );
                        from = up_to + 7;
                    }

                    // The view the leap-frog loop of `MaxScoreBulkScorer`
                    // confirms with, document by document.
                    let typed = producer.get_numeric(&field).unwrap().unwrap();
                    let plain = Hidden(producer.get_numeric(&field).unwrap().unwrap());
                    let mut typed = DocValuesRangeIterator::for_range(typed, None, min, max);
                    let mut plain =
                        DocValuesRangeIterator::for_range(Box::new(plain), None, min, max);
                    assert!(plain.numeric_range_filter().is_none());
                    let mut view = typed.numeric_range_filter().expect("the codec's values");
                    let mut target = 0;
                    loop {
                        let doc = plain.advance_approximation(target).unwrap();
                        assert_eq!(view.advance(target).unwrap(), doc, "{case} {target}");
                        if doc == crate::search::NO_MORE_DOCS {
                            break;
                        }
                        let expected = plain.matches().unwrap();
                        assert_eq!(view.matches().unwrap(), expected, "{case} {doc}");
                        target = doc + 1 + doc % 3;
                    }
                }
            }
        }
    }

    /// #758: the range iterator hands a partially matching block of a `SORTED`
    /// column with a skip index to one `ordinal_range_into_bit_set`, which
    /// reads no ordinal one by one in the dense packed layout.
    #[test]
    fn a_partially_matching_block_is_one_ordinal_range_call() {
        use crate::search::{DocValuesRangeIterator, TwoPhaseIterator};
        use std::sync::atomic::{AtomicUsize, Ordering};

        /// Counts the calls that reach the values.
        struct Counting {
            inner: Box<dyn SortedDocValues>,
            ords: Arc<AtomicUsize>,
            ranges: Arc<AtomicUsize>,
        }

        impl DocIdSetIterator for Counting {
            fn doc_id(&self) -> i32 {
                self.inner.doc_id()
            }

            fn next_doc(&mut self) -> Result<i32> {
                self.inner.next_doc()
            }

            fn advance(&mut self, target: i32) -> Result<i32> {
                self.inner.advance(target)
            }

            fn cost(&self) -> i64 {
                self.inner.cost()
            }
        }

        impl DocValuesIterator for Counting {
            fn advance_exact(&mut self, target: i32) -> Result<bool> {
                self.inner.advance_exact(target)
            }
        }

        impl SortedDocValues for Counting {
            fn ord_value(&self) -> Result<i32> {
                self.ords.fetch_add(1, Ordering::Relaxed);
                self.inner.ord_value()
            }

            fn get_value_count(&self) -> Result<i32> {
                self.inner.get_value_count()
            }

            fn lookup_ord(&mut self, ord: i32) -> Result<&BytesRef> {
                self.inner.lookup_ord(ord)
            }

            fn ordinal_range_into_bit_set(
                &mut self,
                from_doc: i32,
                to_doc: i32,
                min_ord: i64,
                max_ord: i64,
                bit_set: &mut crate::util::FixedBitSet,
                offset: i32,
            ) -> Result<()> {
                self.ranges.fetch_add(1, Ordering::Relaxed);
                self.inner
                    .ordinal_range_into_bit_set(from_doc, to_doc, min_ord, max_ord, bit_set, offset)
            }
        }

        let count = 300;
        let mut field = FieldInfo::new("sorted", 0);
        field.doc_values_skip_index_type = crate::index::DocValuesSkipIndexType::RANGE;
        let producer = write_and_read(count, &field, |consumer| {
            let values = TestDocValuesProducer::with_sorted(
                0,
                (0..count).collect(),
                (0..count).map(|i| i % 7).collect(),
                (0..7u8).map(|t| vec![b'a' + t]).collect(),
            );
            consumer.add_sorted_field(&field, &values).unwrap();
        });
        let (ords, ranges) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let mut iterator = DocValuesRangeIterator::for_ordinal_range(
            Box::new(Counting {
                inner: producer.get_sorted(&field).unwrap().unwrap(),
                ords: Arc::clone(&ords),
                ranges: Arc::clone(&ranges),
            }),
            Some(producer.get_skipper(&field).unwrap().unwrap()),
            2,
            4,
        );
        assert_eq!(iterator.approximation().next_doc().unwrap(), 0);
        let mut bits = crate::util::FixedBitSet::new(count as usize);
        RANGE_SUPPORT_CALLS.with_borrow_mut(Vec::clear);
        iterator.into_bit_set(count, &mut bits, 0).unwrap();
        assert_eq!(ranges.load(Ordering::Relaxed), 1);
        assert_eq!(ords.load(Ordering::Relaxed), 0);
        assert_eq!(
            RANGE_SUPPORT_CALLS.with_borrow(Vec::clone),
            [("range", 2, 4)]
        );
        let expected: Vec<usize> = (0..count as usize)
            .filter(|i| (2..=4).contains(&(i % 7)))
            .collect();
        assert_eq!(set_bits(&bits, count as usize), expected);
    }

    /// #758: a dense packed `SORTED` column evaluates an ordinal range with
    /// one call of the range support, over the ordinals of the block.
    #[test]
    fn dense_ordinal_ranges_call_the_range_support_once() {
        let count = 300;
        let field = FieldInfo::new("sorted", 0);
        let producer = write_and_read(count, &field, |consumer| {
            let values = TestDocValuesProducer::with_sorted(
                0,
                (0..count).collect(),
                (0..count).map(|i| i % 7).collect(),
                (0..7u8).map(|t| vec![b'a' + t]).collect(),
            );
            consumer.add_sorted_field(&field, &values).unwrap();
        });
        let mut sorted = producer.get_sorted(&field).unwrap().unwrap();
        let mut bits = crate::util::FixedBitSet::new(200);
        RANGE_SUPPORT_CALLS.with_borrow_mut(Vec::clear);
        sorted
            .ordinal_range_into_bit_set(50, 250, 2, 4, &mut bits, 50)
            .unwrap();
        assert_eq!(
            RANGE_SUPPORT_CALLS.with_borrow(Vec::clone),
            [("range", 2, 4)]
        );
        assert_eq!(sorted.doc_id(), -1, "the iterator does not move");
        let expected: Vec<usize> = (0..200)
            .filter(|i| (2..=4).contains(&((i + 50) % 7)))
            .collect();
        assert_eq!(set_bits(&bits, 200), expected);
    }

    /// An input that counts the random-access reads made through it and its
    /// slices, and fails those that touch a byte at or after `fail_from`.
    struct GatedInput {
        inner: Box<dyn IndexInput>,
        random: Option<Box<dyn RandomAccessInput>>,
        base: i64,
        fail_from: i64,
        reads: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl GatedInput {
        fn new(inner: Box<dyn IndexInput>, fail_from: i64) -> Self {
            GatedInput {
                inner,
                random: None,
                base: 0,
                fail_from,
                reads: Arc::default(),
            }
        }

        fn gate(&mut self, pos: i64, len: i64) -> Result<&mut dyn RandomAccessInput> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.base + pos + len > self.fail_from {
                return Err(LuceneError::from(LuceneErrorKind::Io(
                    std::io::Error::other("second page"),
                )));
            }
            Ok(&mut **self.random.as_mut().unwrap())
        }
    }

    impl crate::store::DataInput for GatedInput {
        fn read_byte(&mut self) -> Result<u8> {
            self.inner.read_byte()
        }
        fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
            self.inner.to_java_string()
        }
        fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
            self.inner.read_bytes(b, offset, len)
        }
        fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
            self.inner.skip_bytes(num_bytes)
        }
    }

    impl IndexInput for GatedInput {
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
            description: &str,
            offset: i64,
            length: i64,
        ) -> Result<Box<dyn IndexInput>> {
            self.inner.slice(description, offset, length)
        }
        fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
            self.inner.clone_input()
        }
        fn resource_description(&self) -> &str {
            self.inner.resource_description()
        }
        fn random_access_slice(
            &self,
            offset: i64,
            length: i64,
        ) -> Result<Box<dyn RandomAccessInput>> {
            Ok(Box::new(GatedInput {
                inner: self.inner.slice("gated", offset, length)?,
                random: Some(self.inner.random_access_slice(offset, length)?),
                base: self.base + offset,
                fail_from: self.fail_from,
                reads: Arc::clone(&self.reads),
            }))
        }
    }

    impl RandomAccessInput for GatedInput {
        fn read_byte_at(&mut self, pos: i64) -> Result<u8> {
            self.gate(pos, 1)?.read_byte_at(pos)
        }
        fn read_bytes_at(
            &mut self,
            pos: i64,
            bytes: &mut [u8],
            offset: usize,
            len: usize,
        ) -> Result<()> {
            self.gate(pos, len as i64)?
                .read_bytes_at(pos, bytes, offset, len)
        }
        fn read_short_at(&mut self, pos: i64) -> Result<i16> {
            self.gate(pos, 2)?.read_short_at(pos)
        }
        fn read_int_at(&mut self, pos: i64) -> Result<i32> {
            self.gate(pos, 4)?.read_int_at(pos)
        }
        fn read_long_at(&mut self, pos: i64) -> Result<i64> {
            self.gate(pos, 8)?.read_long_at(pos)
        }
    }

    /// #757: a read error raised while the range support evaluates a dense
    /// fixed-cardinality column is returned. The first page of the values is
    /// readable, the second is not.
    #[test]
    fn a_read_error_inside_a_sorted_numeric_range_is_returned() {
        let count = 5000;
        let field = FieldInfo::new("num", 0);
        let producer = write_and_read(count, &field, |consumer| {
            let values = (0..i64::from(count))
                .map(|i| vec![i * 3 + 1, i * 5 + 100_000])
                .collect();
            let values =
                TestDocValuesProducer::with_sorted_numeric(0, (0..count).collect(), values);
            consumer.add_sorted_numeric_field(&field, &values).unwrap();
        });
        let entry = producer.entries.sorted_numerics.get(&0).unwrap();
        assert!(entry.numeric.values_length > 8192, "several pages");
        assert!(entry.addresses_offset > entry.numeric.values_offset);
        let mut values =
            LazySortedNumericDocValues::new(&**producer.data.read(), None, count, entry, 2, false)
                .unwrap();
        let gated = GatedInput::new(
            producer.data.clone_input().unwrap(),
            entry.numeric.values_offset + 4096,
        );
        values.values = NumericValueSource::new(&gated, &entry.numeric, false).unwrap();
        let mut bits = crate::util::FixedBitSet::new(count as usize);
        values
            .range_into_bit_set(0, 64, 0, i64::MAX, &mut bits, 0)
            .expect("the first page is readable");
        assert_eq!(set_bits(&bits, 64).len(), 64);
        let error = values
            .range_into_bit_set(0, count, 0, i64::MAX, &mut bits, 0)
            .unwrap_err();
        assert!(error.to_string().contains("second page"), "{error}");
    }

    /// `(name, documents, values)` of a binary column.
    type BinaryColumn = (&'static str, Vec<i32>, Vec<Vec<u8>>);

    /// The values of the four kinds of binary column, dense or sparse, of a fixed or a variable length.
    fn binary_columns(count: i32) -> Vec<BinaryColumn> {
        let value = |doc: i32, fixed: bool| -> Vec<u8> {
            let length = if fixed { 5 } else { doc % 9 };
            (0..length).map(|k| (doc * 7 + k) as u8).collect()
        };
        let mut columns = Vec::new();
        for (name, step, fixed) in [
            ("dense fixed", 1, true),
            ("dense variable", 1, false),
            ("sparse fixed", 3, true),
            ("sparse variable", 3, false),
        ] {
            let docs: Vec<i32> = (0..count).step_by(step).collect();
            let values = docs.iter().map(|&doc| value(doc, fixed)).collect();
            columns.push((name, docs, values));
        }
        columns
    }

    /// #754: `binaryValues` answers what a loop over `advanceExact` and
    /// `binaryValue` answers, for every kind of column and of batch, with and
    /// without offsets, and leaves the iterator on the batch's last document.
    #[test]
    fn bulk_binary_values_equal_the_single_reads() {
        let count = 200;
        let batches: [&[i32]; 7] = [
            &[],
            &[0],
            &[199],
            &[6],
            &[3, 4, 5, 6, 7, 8],
            &[0, 1, 9, 10, 30, 31, 198],
            &[1, 2, 4, 5],
        ];
        for (name, docs, column) in binary_columns(count) {
            let field = FieldInfo::new("bin", 0);
            let producer = write_and_read(count, &field, |consumer| {
                let values = TestDocValuesProducer::with_binary(0, docs.clone(), column.clone());
                consumer.add_binary_field(&field, &values).unwrap();
            });
            for batch in batches {
                let mut single = producer.get_binary(&field).unwrap().unwrap();
                let expected: Vec<Option<Vec<u8>>> = batch
                    .iter()
                    .map(|&doc| {
                        single.advance_exact(doc).unwrap().then(|| {
                            let value = single.binary_value().unwrap();
                            assert_eq!(value.slice(), column[docs.binary_search(&doc).unwrap()]);
                            value.slice().to_vec()
                        })
                    })
                    .collect();
                let size = batch.len();

                let mut bulk = producer.get_binary(&field).unwrap().unwrap();
                let mut values = vec![Some(BytesRef::new(vec![9])); size];
                bulk.binary_values_no_offsets(size as i32, batch, &mut values)
                    .unwrap();
                let slices = |values: &[Option<BytesRef>]| -> Vec<Option<Vec<u8>>> {
                    values
                        .iter()
                        .map(|v| v.as_ref().map(|v| v.slice().to_vec()))
                        .collect()
                };
                assert_eq!(slices(&values), expected, "{name} {batch:?}");
                match batch.last() {
                    Some(&last) if name.starts_with("dense") => assert_eq!(bulk.doc_id(), last),
                    None => assert_eq!(bulk.doc_id(), -1),
                    _ => {}
                }

                // `binaryValues(size, docs, 2, values, 1)`.
                let shifted: Vec<i32> = [-7, -8].iter().chain(batch).copied().collect();
                let mut bulk = producer.get_binary(&field).unwrap().unwrap();
                let sentinel = Some(BytesRef::new(b"SENTINEL".to_vec()));
                let mut values = vec![sentinel.clone(); size + 2];
                bulk.binary_values(size as i32, &shifted, 2, &mut values, 1)
                    .unwrap();
                assert_eq!(slices(&values[1..=size]), expected, "{name} {batch:?}");
                assert_eq!(values[0], sentinel);
                assert_eq!(values[size + 1], sentinel);
            }
        }
    }

    /// #754: a dense column reads a run of consecutive documents with one
    /// read, whatever the length of its values, and scattered documents with
    /// one read each.
    #[test]
    fn a_consecutive_binary_batch_is_one_read() {
        let count = 200;
        for (name, docs, column) in binary_columns(count).into_iter().take(2) {
            let field = FieldInfo::new("bin", 0);
            let producer = write_and_read(count, &field, |consumer| {
                let values = TestDocValuesProducer::with_binary(0, docs, column);
                consumer.add_binary_field(&field, &values).unwrap();
            });
            let entry = producer.entries.binaries.get(&0).unwrap();
            let gated = GatedInput::new(producer.data.clone_input().unwrap(), i64::MAX);
            let mut values =
                LazyBinaryDocValues::new(&**producer.data.read(), None, count, entry).unwrap();
            values.bytes = RefCell::new(
                gated
                    .random_access_slice(entry.data_offset, entry.data_length)
                    .unwrap(),
            );
            let mut reads = |docs: Vec<i32>| {
                let before = gated.reads.load(std::sync::atomic::Ordering::SeqCst);
                let mut out = vec![None; docs.len()];
                values
                    .binary_values_no_offsets(docs.len() as i32, &docs, &mut out)
                    .unwrap();
                assert!(out.iter().all(Option::is_some));
                gated.reads.load(std::sync::atomic::Ordering::SeqCst) - before
            };
            assert_eq!(reads((10..74).collect()), 1, "{name}");
            assert_eq!(reads(vec![100, 102, 105]), 3, "{name}");
        }
    }

    /// #698: a damaged `.dvp` is refused when the producer opens it, and every
    /// input already opened is closed; a flipped byte in its body opens, as the
    /// other files do, and `checkIntegrity` finds it.
    #[test]
    fn a_damaged_disi_file_is_found_and_closes_every_input() {
        use crate::codecs::tests::{
            read_state, rewrite_file, test_segment_info, tracking_directory, write_state,
        };
        /// The offset of the version in the header of `.dvp`.
        const VERSION_AT: usize = 4 + 1 + DISI_CODEC.len();
        type Damage = fn(&mut Vec<u8>);
        let cases: [(&str, Damage, bool); 5] = [
            ("codec name", |bytes| bytes[6] ^= 0xff, false),
            ("segment id", |bytes| bytes[VERSION_AT + 4] ^= 0xff, false),
            (
                "version other than the metadata's",
                |bytes| {
                    bytes[VERSION_AT..VERSION_AT + 4]
                        .copy_from_slice(&(VERSION_CURRENT - 1).to_be_bytes());
                },
                false,
            ),
            ("truncated", |bytes| bytes.truncate(bytes.len() - 3), false),
            (
                "flipped byte",
                |bytes| {
                    let at = bytes.len() - 20;
                    bytes[at] ^= 1;
                },
                true,
            ),
        ];
        for (name, damage, opens) in cases {
            let (dir, tracking, log) = tracking_directory();
            let info = test_segment_info("_0", 10);
            let field = FieldInfo::new("num", 0);
            let fis = FieldInfos::new(vec![field.clone()]).unwrap();
            let mut consumer = Lucene90DocValuesConsumer::new(
                &write_state(&dir, &info, &fis),
                DEFAULT_SKIP_INDEX_INTERVAL_SIZE,
            )
            .unwrap();
            consumer
                .add_numeric_field(
                    &field,
                    &TestDocValuesProducer::with_numeric(0, vec![1, 4, 8], vec![1, 3, 5]),
                )
                .unwrap();
            consumer.close().unwrap();
            rewrite_file(&tracking, "_0.dvp", damage);
            let before = log.closed().len();
            let opened = Lucene90DocValuesProducer::new(&read_state(&dir, &info, &fis));
            if opens {
                let producer = opened.unwrap();
                let error = producer.check_integrity().unwrap_err();
                assert!(
                    matches!(&error.kind, LuceneErrorKind::CorruptIndex { .. }),
                    "{name}: {error:?}"
                );
                producer.close().unwrap();
                let mut closed = log.closed()[before..].to_vec();
                closed.sort();
                closed.dedup();
                assert_eq!(closed, ["_0.dvd", "_0.dvm", "_0.dvp", "_0.dvs"], "{name}");
            } else {
                opened.map(drop).expect_err(name);
                assert_eq!(
                    log.closed()[before..],
                    ["_0.dvm", "_0.dvd", "_0.dvs", "_0.dvp"],
                    "{name}"
                );
            }
        }
    }
}

/// Presents a numeric field as the single-valued sorted-numeric field the skip
/// index is built from.
///
/// Equivalent to the anonymous `EmptyDocValuesProducer` in
/// `Lucene90DocValuesConsumer.addNumericField`, whose `getSortedNumeric`
/// answers `DocValues.singleton(valuesProducer.getNumeric(field))`.
#[derive(Debug)]
struct SingletonNumericProducer<'a> {
    inner: &'a dyn DocValuesProducer,
}

impl DocValuesProducer for SingletonNumericProducer<'_> {
    fn get_numeric(&self, field: &FieldInfo) -> Result<Option<Box<dyn NumericDocValues>>> {
        self.inner.get_numeric(field)
    }

    fn get_binary(&self, _field: &FieldInfo) -> Result<Option<Box<dyn BinaryDocValues>>> {
        let values: Result<Box<dyn BinaryDocValues>> =
            { Err(LuceneError::unsupported_operation(String::new())) };
        Ok(Some(values?))
    }

    fn get_sorted(&self, _field: &FieldInfo) -> Result<Option<Box<dyn SortedDocValues>>> {
        let values: Result<Box<dyn SortedDocValues>> =
            { Err(LuceneError::unsupported_operation(String::new())) };
        Ok(Some(values?))
    }

    fn get_sorted_numeric(
        &self,
        field: &FieldInfo,
    ) -> Result<Option<Box<dyn SortedNumericDocValues>>> {
        let values: Result<Box<dyn SortedNumericDocValues>> = {
            Ok(Box::new(crate::index::DocValues::singleton_numeric(
                crate::codecs::doc_values::non_null(self.inner.get_numeric(field)?, field)?,
            )?))
        };
        Ok(Some(values?))
    }

    fn get_sorted_set(&self, _field: &FieldInfo) -> Result<Option<Box<dyn SortedSetDocValues>>> {
        let values: Result<Box<dyn SortedSetDocValues>> =
            { Err(LuceneError::unsupported_operation(String::new())) };
        Ok(Some(values?))
    }

    /// Inherited from `EmptyDocValuesProducer.getSkipper`
    /// (`index/EmptyDocValuesProducer.java:54-57`): unsupported.
    fn get_skipper(&self, _field: &FieldInfo) -> Result<Option<Box<dyn DocValuesSkipper>>> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn check_integrity(&self) -> Result<()> {
        Ok(())
    }

    fn get_merge_instance(&self) -> Result<Box<dyn DocValuesProducer>> {
        corrupt("a singleton numeric producer has no merge instance".to_string())
    }

    fn close(&self) -> Result<()> {
        Ok(())
    }
}

/// Presents a sorted-set field's ordinals as the sorted-numeric values the skip
/// index is built from.
///
/// Equivalent to the anonymous `EmptyDocValuesProducer` in
/// `Lucene90DocValuesConsumer.addSortedSetField`, whose `getSortedNumeric`
/// serves the ordinals of each document. A skip index over a dictionary field
/// bounds ordinals, not terms — which is what makes it comparable at all.
#[derive(Debug)]
struct OrdinalsAsSortedNumericProducer<'a> {
    inner: &'a dyn DocValuesProducer,
}

impl DocValuesProducer for OrdinalsAsSortedNumericProducer<'_> {
    fn get_numeric(&self, _field: &FieldInfo) -> Result<Option<Box<dyn NumericDocValues>>> {
        let values: Result<Box<dyn NumericDocValues>> =
            { Err(LuceneError::unsupported_operation(String::new())) };
        Ok(Some(values?))
    }

    fn get_binary(&self, _field: &FieldInfo) -> Result<Option<Box<dyn BinaryDocValues>>> {
        let values: Result<Box<dyn BinaryDocValues>> =
            { Err(LuceneError::unsupported_operation(String::new())) };
        Ok(Some(values?))
    }

    fn get_sorted(&self, _field: &FieldInfo) -> Result<Option<Box<dyn SortedDocValues>>> {
        let values: Result<Box<dyn SortedDocValues>> =
            { Err(LuceneError::unsupported_operation(String::new())) };
        Ok(Some(values?))
    }

    fn get_sorted_numeric(
        &self,
        field: &FieldInfo,
    ) -> Result<Option<Box<dyn SortedNumericDocValues>>> {
        let values: Result<Box<dyn SortedNumericDocValues>> = {
            Ok(Box::new(SortedSetOrdinals {
                values: crate::codecs::doc_values::non_null(
                    self.inner.get_sorted_set(field)?,
                    field,
                )?,
            }))
        };
        Ok(Some(values?))
    }

    fn get_sorted_set(&self, field: &FieldInfo) -> Result<Option<Box<dyn SortedSetDocValues>>> {
        self.inner.get_sorted_set(field)
    }

    /// Inherited from `EmptyDocValuesProducer.getSkipper`
    /// (`index/EmptyDocValuesProducer.java:54-57`): unsupported.
    fn get_skipper(&self, _field: &FieldInfo) -> Result<Option<Box<dyn DocValuesSkipper>>> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn check_integrity(&self) -> Result<()> {
        Ok(())
    }

    fn get_merge_instance(&self) -> Result<Box<dyn DocValuesProducer>> {
        corrupt("an ordinals producer has no merge instance".to_string())
    }

    fn close(&self) -> Result<()> {
        Ok(())
    }
}

/// Serves a sorted field's ordinals as single-valued sorted-numeric values.
///
/// Equivalent to the anonymous `EmptyDocValuesProducer` in
/// `Lucene90DocValuesConsumer.doAddSortedField`, whose `getSortedNumeric`
/// returns `DocValues.singleton` over a `NumericDocValues` view of the field's
/// `SortedDocValues.ordValue()` (`Lucene90DocValuesConsumer.java:701-750`).
#[derive(Debug)]
struct SortedOrdinalsProducer<'a> {
    inner: &'a dyn DocValuesProducer,
}

impl DocValuesProducer for SortedOrdinalsProducer<'_> {
    fn get_numeric(&self, field: &FieldInfo) -> Result<Option<Box<dyn NumericDocValues>>> {
        let values: Result<Box<dyn NumericDocValues>> = {
            Ok(Box::new(SortedOrdinals {
                values: crate::codecs::doc_values::non_null(self.inner.get_sorted(field)?, field)?,
            }))
        };
        Ok(Some(values?))
    }

    fn get_binary(&self, _field: &FieldInfo) -> Result<Option<Box<dyn BinaryDocValues>>> {
        let values: Result<Box<dyn BinaryDocValues>> =
            { Err(LuceneError::unsupported_operation(String::new())) };
        Ok(Some(values?))
    }

    fn get_sorted(&self, field: &FieldInfo) -> Result<Option<Box<dyn SortedDocValues>>> {
        self.inner.get_sorted(field)
    }

    fn get_sorted_numeric(
        &self,
        field: &FieldInfo,
    ) -> Result<Option<Box<dyn SortedNumericDocValues>>> {
        let values: Result<Box<dyn SortedNumericDocValues>> = {
            Ok(Box::new(
                crate::index::doc_values::DocValues::singleton_numeric(Box::new(SortedOrdinals {
                    values: crate::codecs::doc_values::non_null(
                        self.inner.get_sorted(field)?,
                        field,
                    )?,
                }))?,
            ))
        };
        Ok(Some(values?))
    }

    fn get_sorted_set(&self, _field: &FieldInfo) -> Result<Option<Box<dyn SortedSetDocValues>>> {
        let values: Result<Box<dyn SortedSetDocValues>> =
            { Err(LuceneError::unsupported_operation(String::new())) };
        Ok(Some(values?))
    }

    /// Inherited from `EmptyDocValuesProducer.getSkipper`
    /// (`index/EmptyDocValuesProducer.java:54-57`): unsupported.
    fn get_skipper(&self, _field: &FieldInfo) -> Result<Option<Box<dyn DocValuesSkipper>>> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn check_integrity(&self) -> Result<()> {
        Ok(())
    }

    fn get_merge_instance(&self) -> Result<Box<dyn DocValuesProducer>> {
        corrupt("a sorted-ordinals producer has no merge instance".to_string())
    }

    fn close(&self) -> Result<()> {
        Ok(())
    }
}

/// A sorted field's ordinals, seen as numeric values.
///
/// Equivalent to the anonymous `NumericDocValues` that
/// `Lucene90DocValuesConsumer.doAddSortedField` builds over the field's
/// `SortedDocValues` (`Lucene90DocValuesConsumer.java:704-748`).
struct SortedOrdinals {
    values: Box<dyn SortedDocValues>,
}

impl DocIdSetIterator for SortedOrdinals {
    /// `Lucene90DocValuesConsumer$2$1` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.codecs.lucene90.Lucene90DocValuesConsumer$2$1",
        )
    }
    fn doc_id(&self) -> i32 {
        self.values.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.values.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.values.advance(target)
    }

    fn cost(&self) -> i64 {
        self.values.cost()
    }
}

impl DocValuesIterator for SortedOrdinals {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.values.advance_exact(target)
    }
}

impl NumericDocValues for SortedOrdinals {
    fn long_value(&self) -> Result<i64> {
        Ok(i64::from(self.values.ord_value()?))
    }
}

/// Serves the minimum ordinal of every document of a sorted-set field as a
/// sorted field.
///
/// Equivalent to the anonymous `EmptyDocValuesProducer` in
/// `Lucene90DocValuesConsumer.addSortedSetField`, whose `getSorted` returns
/// `SortedSetSelector.wrap(valuesProducer.getSortedSet(field),
/// SortedSetSelector.Type.MIN)` (`Lucene90DocValuesConsumer.java:981-990`).
#[derive(Debug)]
struct MinOrdinalOfSortedSetProducer<'a> {
    inner: &'a dyn DocValuesProducer,
}

impl DocValuesProducer for MinOrdinalOfSortedSetProducer<'_> {
    fn get_numeric(&self, _field: &FieldInfo) -> Result<Option<Box<dyn NumericDocValues>>> {
        let values: Result<Box<dyn NumericDocValues>> =
            { Err(LuceneError::unsupported_operation(String::new())) };
        Ok(Some(values?))
    }

    fn get_binary(&self, _field: &FieldInfo) -> Result<Option<Box<dyn BinaryDocValues>>> {
        let values: Result<Box<dyn BinaryDocValues>> =
            { Err(LuceneError::unsupported_operation(String::new())) };
        Ok(Some(values?))
    }

    fn get_sorted(&self, field: &FieldInfo) -> Result<Option<Box<dyn SortedDocValues>>> {
        let values: Result<Box<dyn SortedDocValues>> = {
            SortedSetSelector::wrap(
                crate::codecs::doc_values::non_null(self.inner.get_sorted_set(field)?, field)?,
                SortedSetSelectorType::MIN,
            )
        };
        Ok(Some(values?))
    }

    fn get_sorted_numeric(
        &self,
        _field: &FieldInfo,
    ) -> Result<Option<Box<dyn SortedNumericDocValues>>> {
        let values: Result<Box<dyn SortedNumericDocValues>> =
            { Err(LuceneError::unsupported_operation(String::new())) };
        Ok(Some(values?))
    }

    fn get_sorted_set(&self, field: &FieldInfo) -> Result<Option<Box<dyn SortedSetDocValues>>> {
        self.inner.get_sorted_set(field)
    }

    /// Inherited from `EmptyDocValuesProducer.getSkipper`
    /// (`index/EmptyDocValuesProducer.java:54-57`): unsupported.
    fn get_skipper(&self, _field: &FieldInfo) -> Result<Option<Box<dyn DocValuesSkipper>>> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn check_integrity(&self) -> Result<()> {
        Ok(())
    }

    fn get_merge_instance(&self) -> Result<Box<dyn DocValuesProducer>> {
        corrupt("a minimum-ordinal producer has no merge instance".to_string())
    }

    fn close(&self) -> Result<()> {
        Ok(())
    }
}

/// A sorted-set field's ordinals, seen as sorted-numeric values.
struct SortedSetOrdinals {
    values: Box<dyn SortedSetDocValues>,
}

impl DocIdSetIterator for SortedSetOrdinals {
    /// `Lucene90DocValuesConsumer$4$1` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.codecs.lucene90.Lucene90DocValuesConsumer$4$1",
        )
    }
    fn doc_id(&self) -> i32 {
        self.values.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.values.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.values.advance(target)
    }

    fn cost(&self) -> i64 {
        self.values.cost()
    }
}

impl DocValuesIterator for SortedSetOrdinals {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.values.advance_exact(target)
    }
}

impl SortedNumericDocValues for SortedSetOrdinals {
    fn next_value(&mut self) -> Result<i64> {
        self.values.next_ord()
    }

    fn doc_value_count(&self) -> Result<i32> {
        self.values.doc_value_count()
    }
}

/// The `IOUtils` close family at the doc-values call sites (#308).
#[cfg(test)]
mod close_family_tests {
    use super::{
        Lucene90DocValuesConsumer, Lucene90DocValuesProducer, DEFAULT_SKIP_INDEX_INTERVAL_SIZE,
    };
    use crate::codecs::doc_values::DocValuesConsumer;
    use crate::codecs::tests::{
        read_state, rewrite_file, test_segment_info, tracking_directory, write_state,
    };
    use crate::index::FieldInfos;

    fn write_empty(
        dir: &std::sync::Arc<dyn crate::store::Directory>,
        info: &crate::index::SegmentInfo,
        fis: &FieldInfos,
    ) {
        let mut consumer = Lucene90DocValuesConsumer::new(
            &write_state(dir, info, fis),
            DEFAULT_SKIP_INDEX_INTERVAL_SIZE,
        )
        .unwrap();
        consumer.close().unwrap();
    }

    /// A constructor that fails runs `IOUtils.closeWhileHandlingException(this)`
    /// (`Lucene90DocValuesConsumer.java:131-135`): `close()` over the outputs
    /// already created closes the `.dvd`.
    #[test]
    fn a_failed_consumer_constructor_closes_the_outputs_it_created() {
        let (dir, _tracking, log) = tracking_directory();
        let info = test_segment_info("_0", 10);
        let fis = FieldInfos::default();
        log.fail_open("_0.dvm");
        Lucene90DocValuesConsumer::new(
            &write_state(&dir, &info, &fis),
            DEFAULT_SKIP_INDEX_INTERVAL_SIZE,
        )
        .unwrap_err();
        assert_eq!(log.closed(), ["_0.dvd"]);
    }

    /// A bad `.dvd` header closes the data input:
    /// `IOUtils.closeWhileHandlingException(this.data)`
    /// (`Lucene90DocValuesProducer.java:154-157`).
    #[test]
    fn a_bad_data_header_closes_the_data_input() {
        let (dir, tracking, log) = tracking_directory();
        let info = test_segment_info("_0", 10);
        let fis = FieldInfos::default();
        write_empty(&dir, &info, &fis);
        let before = log.closed().len();
        rewrite_file(&tracking, "_0.dvd", |bytes| bytes[6] ^= 0xff);
        Lucene90DocValuesProducer::new(&read_state(&dir, &info, &fis)).unwrap_err();
        // The metadata input is closed first, by its try-with-resources.
        assert_eq!(log.closed()[before..], ["_0.dvm", "_0.dvd"]);
    }

    /// A bad `.dvs` header closes the data and skip inputs and raises the
    /// header's failure: `IOUtils.closeWhileSuppressingExceptions(t, data,
    /// skipIn)` (`Lucene90DocValuesProducer.java:181-184`).
    #[test]
    fn a_bad_skip_index_header_closes_data_and_skip_inputs() {
        let (dir, tracking, log) = tracking_directory();
        let info = test_segment_info("_0", 10);
        let fis = FieldInfos::default();
        write_empty(&dir, &info, &fis);
        let before = log.closed().len();
        log.fail_close("_0.dvd");
        rewrite_file(&tracking, "_0.dvs", |bytes| bytes[6] ^= 0xff);
        let error = Lucene90DocValuesProducer::new(&read_state(&dir, &info, &fis)).unwrap_err();
        assert!(
            matches!(
                &error.kind,
                crate::error::LuceneErrorKind::CorruptIndex { .. }
            ),
            "{error:?}"
        );
        // The metadata input is closed first, by its try-with-resources.
        assert_eq!(log.closed()[before..], ["_0.dvm", "_0.dvd", "_0.dvs"]);
    }
}
