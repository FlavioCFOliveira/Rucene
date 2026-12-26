//! Block KD-tree utilities ported from `org.apache.lucene.util.bkd`.
//!
//! This module provides the building blocks for Lucene's dimensional point
//! indexing: configuration, point readers/writers, doc-id encoding, and the
//! BKD writer/reader pair. It is intended to be functionally equivalent to
//! Apache Lucene Core 10.6.1's `util.bkd` package while remaining fully safe
//! Rust.
//!
//! # Byte order
//!
//! The BKD on-disk format uses little-endian multi-byte primitives, matching
//! Lucene's `DataOutput`/`DataInput` byte order (low byte first, as documented
//! by `BitUtil#VH_LE_INT`). Rucene's store layer defaults to little-endian, so
//! the BKD path uses the native `write_int`/`write_long`/`write_short` and
//! `read_int`/`read_long`/`read_short` methods wherever the on-disk layout must
//! match the Java reference. This includes the doc-id encodings and the two
//! file pointers in the meta block. The only big-endian bytes in the format are
//! the codec header written by `CodecUtil.writeHeader` (magic and version),
//! which Rucene mirrors with `write_header`/`check_header` from `codec_util`.
//!
//! # Deviations from Java byte-for-byte layout
//!
//! - `DocIdsWriter` implements the full set of doc-id encodings from Lucene
//!   10.6.1, including the vectorized `BPV_24` layout and `BPV_21`, selected by
//!   the BKD format version exactly as the Java reference does.
//! - `BKDWriter` buffers the points [`BKDWriter::add`] receives in heap or, past
//!   its heap budget, in a temporary file of the directory it was given, and
//!   [`BKDWriter::finish`] partitions them with [`BKDRadixSelector`], spilling
//!   partitions that do not fit in heap, exactly as Lucene's `finish` and
//!   `build(…, PathSlice, …)` do (`BKDWriter.java:222-232, 930-1034,
//!   1922-2126`).
//!
//! | Rucene | Apache Lucene Core 10.6.1 |
//! | --- | --- |
//! | [`BKDConfig`] | `BKDConfig` |
//! | [`BKDRadixSelector`] | `BKDRadixSelector` |
//! | [`PathSlice`] | `BKDRadixSelector.PathSlice` |
//! | [`BKDReader`] | `BKDReader` |
//! | [`BKDUtil`] | `BKDUtil` |
//! | [`BKDWriter`] | `BKDWriter` |
//! | [`DocIdsWriter`] | `DocIdsWriter` |
//! | [`HeapPointReader`] | `HeapPointReader` |
//! | [`HeapPointWriter`] | `HeapPointWriter` |
//! | [`MutablePointTreeReaderUtils`] | `MutablePointTreeReaderUtils` |
//! | [`OfflinePointReader`] | `OfflinePointReader` |
//! | [`OfflinePointWriter`] | `OfflinePointWriter` |
//! | [`PointReader`] | `PointReader` |
//! | [`PointValue`] | `PointValue` |
//! | [`PointWriter`] | `PointWriter` |

#![deny(unsafe_code)]

pub mod bkd_radix_selector;
pub mod mutable_point_tree_reader_utils;

pub use bkd_radix_selector::{BKDRadixSelector, PathSlice};
pub use mutable_point_tree_reader_utils::MutablePointTreeReaderUtils;

use std::cmp::Ordering;
use std::sync::{Arc, Mutex};

use crate::index::documents_writer::SharedDirectory;
use crate::index::merge::DocMap;
use crate::index::point_values::MutablePointTree;
use crate::util::bytes_ref_array::{FixedLengthBytesRefArray, SortableBytesRefArray};
use crate::util::ByteArrayComparator;
use crate::util::BytesRef;
use crate::{
    codecs::codec_util::{
        check_footer, check_footer_with_thrown, check_header,
        footer_length as codec_util_footer_length, write_footer, write_header,
    },
    error::{LuceneError, LuceneErrorKind, Result},
    search::{DocIdSetIterator, NO_MORE_DOCS},
    store::{
        BufferedChecksumIndexInput, DataOutput, Directory, IndexInput, IndexOutput,
        SharedIndexInput, TrackingDirectoryWrapper, VecDataOutput, DEFAULT_IO_CONTEXT,
        READONCE_IO_CONTEXT,
    },
    util::{
        ArrayUtil, BitUtil, DocBaseBitSetIterator, FixedBitSet, IOUtils, IntsRef, MathUtil,
        NumericUtils, PriorityQueue, PriorityQueueComparator, Thrown,
    },
};

#[cfg(test)]
use crate::store::{ByteBuffersDirectory, MockIndexInput, MockIndexOutput};

// -----------------------------------------------------------------------------
// Constants
// -----------------------------------------------------------------------------

/// How many splits happen between two exact-bounds recomputations inside
/// `build`. `BKDWriter.SPLITS_BEFORE_EXACT_BOUNDS` (`BKDWriter.java:95`).
const SPLITS_BEFORE_EXACT_BOUNDS: i32 = 4;

/// Codec name written in the BKD meta header.
const CODEC_NAME: &str = "BKD";

/// Minimum supported BKD format version, written by Lucene 7.0.
const VERSION_START: i32 = 4;

/// Version that introduced storing the actual min/max bounds in leaf blocks.
const VERSION_LEAF_STORES_BOUNDS: i32 = 5;

/// Version that introduced indexing only a prefix of the data dimensions.
const VERSION_SELECTIVE_INDEXING: i32 = 6;

/// Version that introduced the low-cardinality leaf block encoding.
const VERSION_LOW_CARDINALITY_LEAVES: i32 = 7;

/// Version that introduced the separate meta file.
const VERSION_META_FILE: i32 = 9;

/// Version that introduced vectorized BPV_24 and BPV_21 doc-id encodings.
const VERSION_VECTORIZE_BPV24_AND_INTRODUCE_BPV21: i32 = 10;

/// Current format version used by this implementation.
const VERSION_CURRENT: i32 = VERSION_VECTORIZE_BPV24_AND_INTRODUCE_BPV21;

/// Sentinel written when all values in a leaf block are identical.
const ALL_VALUES_SAME: i8 = -1;

/// Sentinel written when a leaf block uses low-cardinality run encoding.
const LOW_CARDINALITY: i8 = -2;

// -----------------------------------------------------------------------------
// Doc-id encoding constants
// -----------------------------------------------------------------------------

const CONTINUOUS_IDS: i8 = -2;
const BITSET_IDS: i8 = -1;
const DELTA_BPV_16: i8 = 16;
const BPV_21: i8 = 21;
const BPV_24: i8 = 24;
const BPV_32: i8 = 32;
const LEGACY_DELTA_VINT: i8 = 0;

// -----------------------------------------------------------------------------
// BKDConfig
// -----------------------------------------------------------------------------

/// Configuration for a BKD tree.
///
/// Equivalent to `org.apache.lucene.util.bkd.BKDConfig`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BKDConfig {
    /// Number of data dimensions stored in leaf blocks.
    pub num_dims: i32,
    /// Number of dimensions indexed in internal nodes.
    pub num_index_dims: i32,
    /// Bytes per dimension value.
    pub bytes_per_dim: i32,
    /// Maximum number of points stored in a leaf node.
    pub max_points_in_leaf_node: i32,
}

impl BKDConfig {
    /// Default maximum number of points in each leaf block.
    pub const DEFAULT_MAX_POINTS_IN_LEAF_NODE: i32 = 512;

    /// Maximum number of data dimensions.
    pub const MAX_DIMS: i32 = 16;

    /// Maximum number of index dimensions.
    pub const MAX_INDEX_DIMS: i32 = 8;

    /// Creates a config, canonicalising the default configurations used by
    /// Lucene so that equality tests match the Java behaviour.
    ///
    /// # Errors
    ///
    /// Returns `LuceneErrorKind::IllegalArgument` if the parameters are out of
    /// bounds.
    pub fn of(
        num_dims: i32,
        num_index_dims: i32,
        bytes_per_dim: i32,
        max_points_in_leaf_node: i32,
    ) -> Result<Self> {
        let config = Self::new(
            num_dims,
            num_index_dims,
            bytes_per_dim,
            max_points_in_leaf_node,
        )?;
        for default in Self::default_configs() {
            if default == &config {
                return Ok(default.clone());
            }
        }
        Ok(config)
    }

    /// Creates a config without canonicalisation.
    ///
    /// # Errors
    ///
    /// Returns `LuceneErrorKind::IllegalArgument` if the parameters are out of
    /// bounds.
    pub fn new(
        num_dims: i32,
        num_index_dims: i32,
        bytes_per_dim: i32,
        max_points_in_leaf_node: i32,
    ) -> Result<Self> {
        if !(1..=Self::MAX_DIMS).contains(&num_dims) {
            return Err(LuceneError::illegal_argument(format!(
                "numDims must be 1 .. {} (got: {})",
                Self::MAX_DIMS,
                num_dims
            )));
        }
        if !(1..=Self::MAX_INDEX_DIMS).contains(&num_index_dims) {
            return Err(LuceneError::illegal_argument(format!(
                "numIndexDims must be 1 .. {} (got: {})",
                Self::MAX_INDEX_DIMS,
                num_index_dims
            )));
        }
        if num_index_dims > num_dims {
            return Err(LuceneError::illegal_argument(format!(
                "numIndexDims cannot exceed numDims ({}) (got: {})",
                num_dims, num_index_dims
            )));
        }
        if bytes_per_dim <= 0 {
            return Err(LuceneError::illegal_argument(format!(
                "bytesPerDim must be > 0; got {}",
                bytes_per_dim
            )));
        }
        if max_points_in_leaf_node <= 0 {
            return Err(LuceneError::illegal_argument(format!(
                "maxPointsInLeafNode must be > 0; got {}",
                max_points_in_leaf_node
            )));
        }
        // `BKDConfig.java:77-83`.
        let max_array_length = crate::util::ArrayUtil::MAX_ARRAY_LENGTH;
        if i64::from(max_points_in_leaf_node) > max_array_length as i64 {
            return Err(LuceneError::illegal_argument(format!(
                "maxPointsInLeafNode must be <= ArrayUtil.MAX_ARRAY_LENGTH (= {max_array_length}); got {max_points_in_leaf_node}"
            )));
        }
        Ok(Self {
            num_dims,
            num_index_dims,
            bytes_per_dim,
            max_points_in_leaf_node,
        })
    }

    fn default_configs() -> &'static [BKDConfig] {
        static CONFIGS: std::sync::LazyLock<Vec<BKDConfig>> = std::sync::LazyLock::new(|| {
            let make = |n, i, b| {
                BKDConfig::new(n, i, b, BKDConfig::DEFAULT_MAX_POINTS_IN_LEAF_NODE).unwrap()
            };
            vec![
                make(1, 1, 2),
                make(1, 1, 4),
                make(1, 1, 8),
                make(1, 1, 16),
                make(2, 2, 2),
                make(2, 2, 4),
                make(2, 2, 8),
                make(2, 2, 16),
                make(7, 4, 4),
            ]
        });
        &CONFIGS
    }

    /// Returns `numDims * bytesPerDim`.
    pub fn packed_bytes_length(&self) -> i32 {
        self.num_dims * self.bytes_per_dim
    }

    /// Returns `numIndexDims * bytesPerDim`.
    pub fn packed_index_bytes_length(&self) -> i32 {
        self.num_index_dims * self.bytes_per_dim
    }

    /// Returns the number of bytes needed to store one point and its doc id.
    pub fn bytes_per_doc(&self) -> i32 {
        self.packed_bytes_length() + 4
    }
}

// -----------------------------------------------------------------------------
// BKDUtil
// -----------------------------------------------------------------------------

/// Low-level helpers for building and comparing packed point values.
///
/// Equivalent to `org.apache.lucene.util.bkd.BKDUtil`.
pub struct BKDUtil;

/// The comparator `BKDUtil.getPrefixLengthComparator` returns (Java's
/// `ArrayUtil.ByteArrayComparator`, applied as a common-prefix length).
type PrefixLengthComparator = dyn Fn(&[u8], usize, &[u8], usize) -> usize + Send + Sync;

/// Equivalent to `BKDUtil.ByteArrayPredicate`, a functional interface.
/// Equivalent to `ByteArrayPredicate.test(byte[], int, byte[], int)` when
/// called: test bytes starting from the given offsets.
type ByteArrayPredicate = dyn Fn(&[u8], usize, &[u8], usize) -> bool + Send + Sync;
impl BKDUtil {
    /// Returns the length of the common prefix across the next `num_bytes`
    /// bytes of both arrays.
    pub fn common_prefix_length(
        a: &[u8],
        a_offset: usize,
        b: &[u8],
        b_offset: usize,
        num_bytes: usize,
    ) -> usize {
        match num_bytes {
            4 => Self::common_prefix_length4(a, a_offset, b, b_offset),
            8 => Self::common_prefix_length8(a, a_offset, b, b_offset),
            _ => Self::common_prefix_length_n(a, a_offset, b, b_offset, num_bytes),
        }
    }

    fn common_prefix_length_n(
        a: &[u8],
        a_offset: usize,
        b: &[u8],
        b_offset: usize,
        num_bytes: usize,
    ) -> usize {
        let mut i = 0;
        while i < num_bytes && a[a_offset + i] == b[b_offset + i] {
            i += 1;
        }
        i
    }

    /// Returns the length of the common prefix across the next 4 bytes of both
    /// arrays.
    ///
    /// Equivalent to `BKDUtil.commonPrefixLength4(byte[], int, byte[], int)`.
    pub fn common_prefix_length4(a: &[u8], a_offset: usize, b: &[u8], b_offset: usize) -> usize {
        let a_int = BitUtil::read_le_int(a, a_offset) as u32;
        let b_int = BitUtil::read_le_int(b, b_offset) as u32;
        let xor = a_int ^ b_int;
        let leading = xor.swap_bytes().leading_zeros();
        (leading / 8) as usize
    }

    /// Returns the length of the common prefix across the next 8 bytes of both
    /// arrays.
    ///
    /// Equivalent to `BKDUtil.commonPrefixLength8(byte[], int, byte[], int)`.
    pub fn common_prefix_length8(a: &[u8], a_offset: usize, b: &[u8], b_offset: usize) -> usize {
        let a_long = BitUtil::read_le_long(a, a_offset) as u64;
        let b_long = BitUtil::read_le_long(b, b_offset) as u64;
        let xor = a_long ^ b_long;
        let leading = xor.swap_bytes().leading_zeros();
        (leading / 8) as usize
    }

    /// Returns `true` when the next `num_bytes` bytes of `a` and `b` are
    /// identical.
    pub fn equals(a: &[u8], a_offset: usize, b: &[u8], b_offset: usize, num_bytes: usize) -> bool {
        match num_bytes {
            4 => Self::equals4(a, a_offset, b, b_offset),
            8 => Self::equals8(a, a_offset, b, b_offset),
            _ => a[a_offset..a_offset + num_bytes] == b[b_offset..b_offset + num_bytes],
        }
    }

    /// Returns whether the next 4 bytes are exactly the same in both arrays.
    ///
    /// Equivalent to `BKDUtil.equals4(byte[], int, byte[], int)`.
    pub fn equals4(a: &[u8], a_offset: usize, b: &[u8], b_offset: usize) -> bool {
        BitUtil::read_le_int(a, a_offset) == BitUtil::read_le_int(b, b_offset)
    }

    /// Returns whether the next 8 bytes are exactly the same in both arrays.
    ///
    /// Equivalent to `BKDUtil.equals8(byte[], int, byte[], int)`.
    pub fn equals8(a: &[u8], a_offset: usize, b: &[u8], b_offset: usize) -> bool {
        BitUtil::read_le_long(a, a_offset) == BitUtil::read_le_long(b, b_offset)
    }

    /// Returns the common-prefix comparator specialised for keys of `num_bytes`
    /// bytes.
    ///
    /// Equivalent to `BKDUtil.getPrefixLengthComparator(int)`, which
    /// specialises on the two widths that dominate — 8 and 4 — so a hot loop
    /// binds the comparison once instead of branching on the width per call.
    pub fn get_prefix_length_comparator(num_bytes: usize) -> Box<PrefixLengthComparator> {
        if num_bytes == 8 {
            // Used by LongPoint, DoublePoint.
            Box::new(Self::common_prefix_length8)
        } else if num_bytes == 4 {
            // Used by IntPoint, FloatPoint, LatLonPoint, LatLonShape.
            Box::new(Self::common_prefix_length4)
        } else {
            Box::new(move |a, a_offset, b, b_offset| {
                Self::common_prefix_length_n(a, a_offset, b, b_offset, num_bytes)
            })
        }
    }

    /// Returns the equality predicate specialised for keys of `num_bytes`
    /// bytes.
    ///
    /// Equivalent to `BKDUtil.getEqualsPredicate(int)`.
    pub fn get_equals_predicate(num_bytes: usize) -> Box<ByteArrayPredicate> {
        if num_bytes == 8 {
            // Used by LongPoint, DoublePoint.
            Box::new(Self::equals8)
        } else if num_bytes == 4 {
            // Used by IntPoint, FloatPoint, LatLonPoint, LatLonShape.
            Box::new(Self::equals4)
        } else {
            Box::new(
                move |a: &[u8], a_offset: usize, b: &[u8], b_offset: usize| {
                    a[a_offset..a_offset + num_bytes] == b[b_offset..b_offset + num_bytes]
                },
            )
        }
    }
}

// -----------------------------------------------------------------------------
// PointValue
// -----------------------------------------------------------------------------

/// A packed dimensional point together with its document id.
///
/// Equivalent to `org.apache.lucene.util.bkd.PointValue`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PointValue {
    /// Packed byte representation of the point value.
    pub packed: Vec<u8>,
    /// Document id this value belongs to.
    pub doc_id: i32,
}

impl PointValue {
    /// Creates a new point value.
    pub fn new(packed: Vec<u8>, doc_id: i32) -> Self {
        Self { packed, doc_id }
    }

    /// Returns the packed values for the dimensions.
    ///
    /// Equivalent to `PointValue#packedValue` (`PointValue.java:30`). Java
    /// returns a `BytesRef` view over the point writer's storage; this port's
    /// [`PointValue`] owns its packed bytes, so the view is a slice of them.
    pub fn packed_value(&self) -> &[u8] {
        &self.packed
    }

    fn read_from_buffer(buffer: &[u8], packed_len: usize) -> Self {
        let packed = buffer[..packed_len].to_vec();
        let doc_id = BitUtil::read_be_int(buffer, packed_len);
        Self { packed, doc_id }
    }

    /// Writes the packed value followed by the doc ID into `dst`, the layout
    /// [`HeapPointWriter`] and [`OfflinePointWriter`] store a point in.
    ///
    /// Equivalent to `PointValue.packedValueDocIDBytes()`. The doc ID is stored
    /// big-endian (`BitUtil.VH_BE_INT` in `HeapPointWriter.append`, and
    /// `out.writeInt(Integer.reverseBytes(docID))` in `OfflinePointWriter.append`)
    /// precisely so that `BKDRadixSelector` can radix-sort the tie-break on the
    /// doc ID by reading those four bytes most-significant first.
    pub fn write_packed_value_doc_id_bytes(&self, dst: &mut [u8]) {
        dst[..self.packed.len()].copy_from_slice(&self.packed);
        BitUtil::write_be_int(dst, self.packed.len(), self.doc_id);
    }
}

// -----------------------------------------------------------------------------
// PointReader / PointWriter traits
// -----------------------------------------------------------------------------

/// Iterator over previously written point values.
///
/// Equivalent to `org.apache.lucene.util.bkd.PointReader`.
pub trait PointReader {
    /// Advances to the next point. Returns `true` while points remain.
    fn next(&mut self) -> Result<bool>;

    /// Returns the current point value. Callers must call `next` first.
    fn point_value(&self) -> &PointValue;

    /// Closes this reader and releases resources.
    fn close(&mut self) -> Result<()>;
}

/// Sink that appends point values and later exposes a [`PointReader`].
///
/// Equivalent to `org.apache.lucene.util.bkd.PointWriter`.
pub trait PointWriter {
    /// Returns this writer as `&mut dyn Any`.
    ///
    /// [`BKDRadixSelector`] branches on whether
    /// the writer is a [`HeapPointWriter`], which Java expresses as
    /// `points.writer instanceof HeapPointWriter`.
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any;

    /// Appends a new point value.
    fn append(&mut self, value: &PointValue) -> Result<()>;

    /// Returns a reader over the half-open range `[start, start + length)`.
    ///
    /// The writer must be closed first, which is only asserted, as in Java.
    fn get_reader(&mut self, start: usize, length: usize) -> Result<Box<dyn PointReader + '_>>;

    /// Returns the number of points written so far.
    fn count(&self) -> usize;

    /// Closes this writer.
    fn close(&mut self) -> Result<()>;

    /// Removes any temporary resources created by this writer.
    fn destroy(&mut self) -> Result<()>;
}

// -----------------------------------------------------------------------------
// HeapPointWriter / HeapPointReader
// -----------------------------------------------------------------------------

/// In-memory point writer that stores values in a flat byte buffer.
///
/// Equivalent to `org.apache.lucene.util.bkd.HeapPointWriter`.
#[derive(Debug)]
pub struct HeapPointWriter {
    config: BKDConfig,
    block: Vec<u8>,
    size: usize,
    next_write: usize,
    closed: bool,
    /// `ArrayUtil.getUnsignedComparator(config.bytesPerDim())`
    /// (`HeapPointWriter.java:34, 45`).
    dim_comparator: ByteArrayComparator,
}

impl HeapPointWriter {
    /// Creates a heap writer that can hold at most `size` points.
    pub fn new(config: BKDConfig, size: usize) -> Result<Self> {
        let bytes_per_doc = config.bytes_per_doc() as usize;
        let block = vec![
            0u8;
            bytes_per_doc.checked_mul(size).ok_or_else(|| {
                LuceneError::illegal_argument("heap point writer size overflowed".to_string())
            })?
        ];
        Ok(Self {
            dim_comparator: ArrayUtil::get_unsigned_comparator(config.bytes_per_dim as usize),
            config,
            block,
            size,
            next_write: 0,
            closed: false,
        })
    }

    fn packed_value(&self, index: usize) -> &[u8] {
        let pos = index * self.config.bytes_per_doc() as usize;
        &self.block[pos..pos + self.config.packed_bytes_length() as usize]
    }

    fn doc_id(&self, index: usize) -> i32 {
        let pos = index * self.config.bytes_per_doc() as usize
            + self.config.packed_bytes_length() as usize;
        BitUtil::read_be_int(&self.block, pos)
    }

    fn point_value_at(&self, index: usize) -> PointValue {
        PointValue {
            packed: self.packed_value(index).to_vec(),
            doc_id: self.doc_id(index),
        }
    }

    /// Swaps the points at positions `i` and `j`.
    pub fn swap(&mut self, i: usize, j: usize) {
        let bytes_per_doc = self.config.bytes_per_doc() as usize;
        let i_pos = i * bytes_per_doc;
        let j_pos = j * bytes_per_doc;
        for k in 0..bytes_per_doc {
            self.block.swap(i_pos + k, j_pos + k);
        }
    }

    /// Returns the byte at position `k` of point `i`.
    pub fn byte_at(&self, i: usize, k: usize) -> u8 {
        self.block[i * self.config.bytes_per_doc() as usize + k]
    }

    /// The maximum number of points this writer can hold.
    ///
    /// Equivalent to the package-private `HeapPointWriter.size` field.
    pub fn size(&self) -> usize {
        self.size
    }

    /// How many bytes the data dimensions plus the doc ID occupy.
    ///
    /// Equivalent to `HeapPointWriter.dataDimsAndDocLength`.
    fn data_dims_and_doc_length(&self) -> usize {
        (self.config.bytes_per_doc() - self.config.packed_index_bytes_length()) as usize
    }

    /// Returns the point at `index`.
    ///
    /// Equivalent to `HeapPointWriter.getPackedValueSlice(int)`, which hands back a
    /// view into the block; this port returns an owned value because Rust cannot
    /// hand out a mutable view and keep the writer usable at the same time.
    pub fn get_packed_value_slice(&self, index: usize) -> PointValue {
        debug_assert!(index < self.next_write);
        self.point_value_at(index)
    }

    /// Copies the dimension starting at byte offset `dim` of the point at `i` into
    /// `bytes` at `offset`.
    ///
    /// Equivalent to `HeapPointWriter.copyDim(int, int, byte[], int)`.
    pub fn copy_dim(&self, i: usize, dim: usize, bytes: &mut [u8], offset: usize) {
        let bytes_per_dim = self.config.bytes_per_dim as usize;
        let src = i * self.config.bytes_per_doc() as usize + dim;
        bytes[offset..offset + bytes_per_dim]
            .copy_from_slice(&self.block[src..src + bytes_per_dim]);
    }

    /// Copies the data dimensions and doc ID of the point at `i` into `bytes` at
    /// `offset`.
    ///
    /// Equivalent to `HeapPointWriter.copyDataDimsAndDoc(int, byte[], int)`.
    pub fn copy_data_dims_and_doc(&self, i: usize, bytes: &mut [u8], offset: usize) {
        let len = self.data_dims_and_doc_length();
        let src = i * self.config.bytes_per_doc() as usize
            + self.config.packed_index_bytes_length() as usize;
        bytes[offset..offset + len].copy_from_slice(&self.block[src..src + len]);
    }

    /// Compares the dimension starting at byte offset `dim` of points `i` and `j` as
    /// unsigned bytes.
    ///
    /// Equivalent to `HeapPointWriter.compareDim(int, int, int)`, where `dim` is a
    /// byte offset into the packed value, not a dimension index.
    pub fn compare_dim(&self, i: usize, j: usize, dim: usize) -> Ordering {
        let i_off = i * self.config.bytes_per_doc() as usize + dim;
        let j_off = j * self.config.bytes_per_doc() as usize + dim;
        self.dim_comparator
            .compare(&self.block, i_off, &self.block, j_off)
            .cmp(&0)
    }

    /// Compares the dimension starting at byte offset `dim` of the point at `j`
    /// against the value held in `dim_value` at `offset`.
    ///
    /// Equivalent to `HeapPointWriter.compareDim(int, byte[], int, int)`, which
    /// compares `dimValue` **against** the stored point, in that order.
    pub fn compare_dim_to(
        &self,
        j: usize,
        dim_value: &[u8],
        offset: usize,
        dim: usize,
    ) -> Ordering {
        let j_off = j * self.config.bytes_per_doc() as usize + dim;
        self.dim_comparator
            .compare(dim_value, offset, &self.block, j_off)
            .cmp(&0)
    }

    /// Compares the data dimensions and doc ID of points `i` and `j`.
    ///
    /// Equivalent to `HeapPointWriter.compareDataDimsAndDoc(int, int)`.
    pub fn compare_data_dims_and_doc(&self, i: usize, j: usize) -> Ordering {
        let len = self.data_dims_and_doc_length();
        let index = self.config.packed_index_bytes_length() as usize;
        let i_off = i * self.config.bytes_per_doc() as usize + index;
        let j_off = j * self.config.bytes_per_doc() as usize + index;
        self.block[i_off..i_off + len].cmp(&self.block[j_off..j_off + len])
    }

    /// Compares the data dimensions and doc ID of the point at `j` against the value
    /// held in `data_dims_and_docs` at `offset`.
    ///
    /// Equivalent to `HeapPointWriter.compareDataDimsAndDoc(int, byte[], int)`.
    pub fn compare_data_dims_and_doc_to(
        &self,
        j: usize,
        data_dims_and_docs: &[u8],
        offset: usize,
    ) -> Ordering {
        let len = self.data_dims_and_doc_length();
        let j_off = j * self.config.bytes_per_doc() as usize
            + self.config.packed_index_bytes_length() as usize;
        data_dims_and_docs[offset..offset + len].cmp(&self.block[j_off..j_off + len])
    }

    /// Computes the cardinality of the points in `[from, to)` using the
    /// provided common-prefix lengths per dimension.
    pub fn compute_cardinality(
        &self,
        from: usize,
        to: usize,
        common_prefix_lengths: &[usize],
    ) -> usize {
        let bytes_per_doc = self.config.bytes_per_doc() as usize;
        let mut cardinality = 1;
        for i in (from + 1)..to {
            let prev_off = (i - 1) * bytes_per_doc;
            let cur_off = i * bytes_per_doc;
            for (dim, &prefix) in common_prefix_lengths
                .iter()
                .enumerate()
                .take(self.config.num_dims as usize)
            {
                let start = dim * self.config.bytes_per_dim as usize + prefix;
                let end = (dim + 1) * self.config.bytes_per_dim as usize;
                if self.block[cur_off + start..cur_off + end]
                    != self.block[prev_off + start..prev_off + end]
                {
                    cardinality += 1;
                    break;
                }
            }
        }
        cardinality
    }

    /// Copies the packed value of point `index` into `dst`.
    pub fn copy_packed_value(&self, index: usize, dst: &mut [u8]) {
        let bytes_per_doc = self.config.bytes_per_doc() as usize;
        let src_off = index * bytes_per_doc;
        dst[..self.config.packed_bytes_length() as usize].copy_from_slice(
            &self.block[src_off..src_off + self.config.packed_bytes_length() as usize],
        );
    }
}

impl PointWriter for HeapPointWriter {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    /// Equivalent to both `HeapPointWriter.append` overloads
    /// (`HeapPointWriter.java:63-94`): a [`PointValue`] carries the packed
    /// value and the doc ID apart, so the `PointValue` overload's
    /// `packedValueDocID.length == bytesPerDoc()` is the packed length check.
    /// Java only asserts the writer's state, so this port checks it with
    /// `debug_assert!` and returns no error for it.
    fn append(&mut self, value: &PointValue) -> Result<()> {
        debug_assert!(!self.closed, "point writer is already closed");
        debug_assert!(
            value.packed.len() == self.config.packed_bytes_length() as usize,
            "[packedValue] must have length [{}] but was [{}]",
            self.config.packed_bytes_length(),
            value.packed.len()
        );
        debug_assert!(
            self.next_write < self.size,
            "nextWrite={} vs size={}",
            self.next_write + 1,
            self.size
        );
        let pos = self.next_write * self.config.bytes_per_doc() as usize;
        self.block[pos..pos + value.packed.len()].copy_from_slice(&value.packed);
        BitUtil::write_be_int(&mut self.block, pos + value.packed.len(), value.doc_id);
        self.next_write += 1;
        Ok(())
    }

    fn get_reader(&mut self, start: usize, length: usize) -> Result<Box<dyn PointReader + '_>> {
        // Java only asserts that the writer is already *closed*
        // (`HeapPointWriter.java:218`): a closed heap writer hands out as many
        // readers as its caller asks for, as `BKDWriter.finish` does for the
        // slices of its closed root writer (`BKDWriter.java:1878-1918`).
        debug_assert!(
            self.closed,
            "point writer is still open and trying to get a reader"
        );
        debug_assert!(
            start + length <= self.size,
            "start={start} length={length} docIDs.length={}",
            self.size
        );
        debug_assert!(
            start + length <= self.next_write,
            "start={start} length={length} nextWrite={}",
            self.next_write
        );
        Ok(Box::new(HeapPointReader {
            writer: self,
            cur: start as i64 - 1,
            end: (start + length) as i64,
            current: PointValue::new(Vec::new(), 0),
        }))
    }

    fn count(&self) -> usize {
        self.next_write
    }

    fn close(&mut self) -> Result<()> {
        self.closed = true;
        Ok(())
    }

    fn destroy(&mut self) -> Result<()> {
        self.block.clear();
        self.next_write = 0;
        Ok(())
    }
}

/// Port of `org.apache.lucene.util.bkd.HeapPointReader`.
///
/// In-memory point reader that reads from a [`HeapPointWriter`].
pub struct HeapPointReader<'a> {
    writer: &'a HeapPointWriter,
    cur: i64,
    end: i64,
    current: PointValue,
}

impl<'a> PointReader for HeapPointReader<'a> {
    fn next(&mut self) -> Result<bool> {
        self.cur += 1;
        if self.cur < self.end {
            self.current = self.writer.point_value_at(self.cur as usize);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn point_value(&self) -> &PointValue {
        &self.current
    }

    fn close(&mut self) -> Result<()> {
        Ok(())
    }
}

// -----------------------------------------------------------------------------
// OfflinePointWriter / OfflinePointReader
// -----------------------------------------------------------------------------

/// Disk-backed point writer that stores fixed-width records in a temporary
/// directory file.
///
/// Equivalent to `org.apache.lucene.util.bkd.OfflinePointWriter`.
pub struct OfflinePointWriter {
    config: BKDConfig,
    temp_dir: Arc<dyn Directory>,
    out: Box<dyn IndexOutput>,
    name: String,
    count: usize,
    closed: bool,
    /// Java's `expectedCount` (`OfflinePointWriter.java:39`): the number of
    /// points the writer will hold, or `0` when unknown; only the assertions
    /// read it.
    expected_count: u64,
}

impl OfflinePointWriter {
    /// Creates a new offline point writer in `temp_dir`.
    ///
    /// Equivalent to `OfflinePointWriter(BKDConfig, Directory, String, String,
    /// long expectedCount)` (`OfflinePointWriter.java:41-52`); pass `0` for an
    /// unknown number of points.
    pub fn new(
        config: BKDConfig,
        temp_dir: Arc<dyn Directory>,
        temp_file_name_prefix: &str,
        desc: &str,
        expected_count: u64,
    ) -> Result<Self> {
        // Lucene calls `tempDir.createTempOutput(tempFileNamePrefix, "bkd_" + desc,
        // IOContext.DEFAULT)` and takes the name the directory chose
        // (`OfflinePointWriter.java:49`). That name carries the directory's own
        // counter — `<prefix>_bkd_<desc>_<n>.tmp` — which is what keeps two
        // writers created with the same prefix and description from opening the
        // same file. Building the name here instead would drop the counter.
        let out = temp_dir.create_temp_output(
            temp_file_name_prefix,
            &format!("bkd_{desc}"),
            &*DEFAULT_IO_CONTEXT,
        )?;
        let name = out.name().to_string();
        Ok(Self {
            config,
            temp_dir,
            out,
            name,
            count: 0,
            closed: false,
            expected_count,
        })
    }

    /// Returns the name of the temporary file, Java's package-private field
    /// `OfflinePointWriter.name`, which `BKDWriter` and its fork
    /// `SimpleTextBKDWriter` read to delete or verify the file.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The temporary file's output, Java's public field
    /// `OfflinePointWriter.out` (`OfflinePointWriter.java:34`), which
    /// `SimpleTextBKDWriter.close()` closes directly — without the codec
    /// footer `close()` writes — when the writer is abandoned.
    pub fn out_mut(&mut self) -> &mut dyn IndexOutput {
        self.out.as_mut()
    }
}

impl PointWriter for OfflinePointWriter {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    /// Equivalent to both `OfflinePointWriter.append` overloads
    /// (`OfflinePointWriter.java:56-88`); Java only asserts the writer's
    /// state, so this port checks it with `debug_assert!`.
    fn append(&mut self, value: &PointValue) -> Result<()> {
        debug_assert!(!self.closed, "Point writer is already closed");
        debug_assert!(
            value.packed.len() == self.config.packed_bytes_length() as usize,
            "[packedValue] must have length [{}] but was [{}]",
            self.config.packed_bytes_length(),
            value.packed.len()
        );
        self.out.write_bytes(&value.packed, 0, value.packed.len())?;
        // `IndexOutput::write_int` is little-endian, as in Lucene 9+; reversing the
        // bytes first stores the doc ID big-endian, exactly as
        // `OfflinePointWriter.append` does with `Integer.reverseBytes(docID)`.
        self.out.write_int(value.doc_id.swap_bytes())?;
        self.count += 1;
        debug_assert!(
            self.expected_count == 0 || self.count as u64 <= self.expected_count,
            "expectedCount={} vs count={}",
            self.expected_count,
            self.count
        );
        Ok(())
    }

    fn get_reader(&mut self, start: usize, length: usize) -> Result<Box<dyn PointReader + '_>> {
        debug_assert!(
            self.closed,
            "point writer is still open and trying to get a reader"
        );
        debug_assert!(
            start + length <= self.count,
            "start={start} length={length} count={}",
            self.count
        );
        debug_assert!(self.expected_count == 0 || self.count as u64 == self.expected_count);
        let buf = vec![0u8; self.config.bytes_per_doc() as usize];
        Ok(Box::new(OfflinePointReader::new(
            self.config.clone(),
            self.temp_dir.as_ref(),
            &self.name,
            start,
            length,
            buf,
        )?))
    }

    fn count(&self) -> usize {
        self.count
    }

    /// Writes the codec footer and closes the file
    /// (`OfflinePointWriter.java:109-119`), so that a reader of the whole file
    /// can verify its checksum.
    fn close(&mut self) -> Result<()> {
        if !self.closed {
            // `finally { out.close(); closed = true; }`: a failure to close
            // replaces the footer's.
            IOUtils::try_finally(
                self,
                |writer| write_footer(writer.out.as_mut()),
                |writer| {
                    writer.out.close()?;
                    writer.closed = true;
                    Ok(())
                },
            )?;
        }
        Ok(())
    }

    /// Equivalent to `OfflinePointWriter.destroy()`
    /// (`OfflinePointWriter.java:121-124`): `tempDir.deleteFile(name)`,
    /// whose failure is the caller's.
    ///
    /// # Errors
    ///
    /// Propagates the failure to delete the temporary file.
    fn destroy(&mut self) -> Result<()> {
        self.temp_dir.delete_file(&self.name)
    }
}

impl OfflinePointWriter {
    /// Sorts all points by packed value then doc id and returns a reader over
    /// a new temporary file containing the sorted records.
    ///
    /// The implementation is an external merge sort in structure: records are
    /// read into memory, sorted, and written to a fresh temporary file.
    pub fn sorted_reader(&mut self) -> Result<Box<dyn PointReader>> {
        self.close()?;
        let count = self.count;
        let bytes_per_doc = self.config.bytes_per_doc() as usize;
        let mut records = Vec::with_capacity(count);
        {
            let mut reader = self.get_reader(0, count)?;
            IOUtils::try_with_resource(
                &mut reader,
                |reader| {
                    while reader.next()? {
                        let value = reader.point_value().clone();
                        let mut record = vec![0u8; bytes_per_doc];
                        record[..value.packed.len()].copy_from_slice(&value.packed);
                        BitUtil::write_be_int(&mut record, value.packed.len(), value.doc_id);
                        records.push(record);
                    }
                    Ok(())
                },
                |reader| reader.close(),
            )?;
        }
        records.sort_by(|a, b| {
            let packed_len = self.config.packed_bytes_length() as usize;
            let packed_cmp = a[..packed_len].cmp(&b[..packed_len]);
            if packed_cmp != Ordering::Equal {
                return packed_cmp;
            }
            let a_doc = BitUtil::read_be_int(a, packed_len);
            let b_doc = BitUtil::read_be_int(b, packed_len);
            a_doc.cmp(&b_doc)
        });

        let sorted_name = format!("{}_bkd_sorted.tmp", self.name);
        let mut sorted_out = self
            .temp_dir
            .create_output(&sorted_name, &*DEFAULT_IO_CONTEXT)?;
        IOUtils::try_with_resource(
            &mut sorted_out,
            |sorted_out| {
                for record in &records {
                    sorted_out.write_bytes(record, 0, record.len())?;
                }
                // Same layout as an `OfflinePointWriter` file: the records, then the
                // codec footer the reader expects.
                write_footer(sorted_out.as_mut())
            },
            |sorted_out| sorted_out.close(),
        )?;

        let buf = vec![0u8; bytes_per_doc];
        Ok(Box::new(OfflinePointReader::new(
            self.config.clone(),
            self.temp_dir.as_ref(),
            &sorted_name,
            0,
            count,
            buf,
        )?))
    }
}

/// Port of `org.apache.lucene.util.bkd.OfflinePointReader`.
///
/// Disk-backed point reader for records previously written by
/// [`OfflinePointWriter`].
pub struct OfflinePointReader {
    config: BKDConfig,
    in_: OfflineInput,
    buffer: Vec<u8>,
    offset: usize,
    points_in_buffer: usize,
    count_left: usize,
    /// Whether the footer was verified already.
    checked: bool,
    current: PointValue,
}

impl OfflinePointReader {
    fn new(
        config: BKDConfig,
        temp_dir: &dyn Directory,
        name: &str,
        start: usize,
        length: usize,
        reusable_buffer: Vec<u8>,
    ) -> Result<Self> {
        let bytes_per_doc = i64::from(config.bytes_per_doc());
        let file_length = temp_dir.file_length(name)?;
        let footer_length = i64::from(codec_util_footer_length());
        if (start + length) as i64 * bytes_per_doc + footer_length > file_length {
            return Err(LuceneError::illegal_argument(format!(
                "requested slice is beyond the length of this file: start={start} \
                 length={length} bytesPerDoc={bytes_per_doc} fileLength={file_length} \
                 tempFileName={name}"
            )));
        }
        // `OfflinePointReader.java:76-79`, checked after the slice.
        if reusable_buffer.len() < config.bytes_per_doc() as usize {
            return Err(LuceneError::illegal_argument(format!(
                "Length of [reusableBuffer] must be bigger than {}",
                config.bytes_per_doc()
            )));
        }
        // Best-effort checksumming (`OfflinePointReader.java:83-96`): a reader
        // of the entire file, e.g. because `BKDWriter` is now partitioning it,
        // verifies the checksum at close; one that seeks into the middle of
        // the file does not.
        let mut in_ = if start == 0 && length as i64 * bytes_per_doc == file_length - footer_length
        {
            OfflineInput::Checksum(temp_dir.open_checksum_input(name)?)
        } else {
            OfflineInput::Plain(temp_dir.open_input(name, &*READONCE_IO_CONTEXT)?)
        };
        let seek_fp = start as i64 * bytes_per_doc;
        in_.as_input().seek(seek_fp)?;
        Ok(Self {
            config,
            in_,
            buffer: reusable_buffer,
            offset: 0,
            points_in_buffer: 0,
            count_left: length,
            checked: false,
            current: PointValue::new(Vec::new(), 0),
        })
    }
}

impl PointReader for OfflinePointReader {
    fn next(&mut self) -> Result<bool> {
        if self.points_in_buffer == 0 {
            if self.count_left == 0 {
                return Ok(false);
            }
            let max_point_on_heap = self.buffer.len() / self.config.bytes_per_doc() as usize;
            let to_read = self.count_left.min(max_point_on_heap);
            let bytes = to_read * self.config.bytes_per_doc() as usize;
            match self
                .in_
                .as_input()
                .read_bytes(Some(&mut self.buffer), 0, bytes)
            {
                Ok(()) => {}
                // `catch (EOFException eofe) { assert countLeft == -1; return
                // false; }` (`OfflinePointReader.java:125-130`). `countLeft` is
                // never -1, so the assertion fails whenever the file ends early;
                // without assertions the points just end.
                Err(error)
                    if matches!(error.kind(), LuceneErrorKind::Io(e)
                        if e.kind() == std::io::ErrorKind::UnexpectedEof) =>
                {
                    debug_assert!(
                        false,
                        "java.lang.AssertionError: countLeft == {}, not -1",
                        self.count_left
                    );
                    return Ok(false);
                }
                Err(error) => return Err(error),
            }
            self.points_in_buffer = to_read - 1;
            self.count_left -= to_read;
            self.offset = 0;
        } else {
            self.points_in_buffer -= 1;
            self.offset += self.config.bytes_per_doc() as usize;
        }
        self.current =
            PointValue::read_from_buffer(&self.buffer, self.config.packed_bytes_length() as usize);
        Ok(true)
    }

    fn point_value(&self) -> &PointValue {
        &self.current
    }

    /// Verifies the footer when the whole file was read through a checksum
    /// input, then closes it (`OfflinePointReader.java:145-155`).
    fn close(&mut self) -> Result<()> {
        IOUtils::try_finally(
            self,
            |reader| match reader.in_ {
                OfflineInput::Checksum(ref mut input)
                    if reader.count_left == 0 && !reader.checked =>
                {
                    reader.checked = true;
                    check_footer(input.as_mut()).map(|_| ())
                }
                _ => Ok(()),
            },
            |reader| reader.in_.as_input().close(),
        )
    }
}

/// The file an [`OfflinePointReader`] reads: through a checksum when it reads
/// the whole file, plainly otherwise.
enum OfflineInput {
    Checksum(Box<BufferedChecksumIndexInput>),
    Plain(Box<dyn IndexInput>),
}

impl OfflineInput {
    fn as_input(&mut self) -> &mut dyn IndexInput {
        match self {
            Self::Checksum(input) => input.as_mut(),
            Self::Plain(input) => input.as_mut(),
        }
    }
}

// -----------------------------------------------------------------------------
// DocIdsWriter
// -----------------------------------------------------------------------------

/// Encodes and decodes blocks of document ids for BKD leaf blocks.
///
/// Equivalent to `org.apache.lucene.util.bkd.DocIdsWriter`.
///
/// This implementation supports `CONTINUOUS_IDS`, `BITSET_IDS`, `DELTA_BPV_16`,
/// `BPV_21`, `BPV_24` (both the scalar and the vectorized layout, selected by
/// the BKD format version), and `BPV_32`. The byte layout matches the Java
/// reference exactly, including the version gate that chooses between the
/// scalar and vectorized `BPV_24` encodings.
pub struct DocIdsWriter;

/// Rounds `n` down to the nearest multiple of 16.
///
/// Equivalent to `DocIdsWriter.floorToMultipleOf16` in Lucene Core 10.6.1,
/// which masks off the low four bits.
fn floor_to_multiple_of_16(n: i32) -> i32 {
    debug_assert!(n >= 0);
    n & !0xF
}

impl DocIdsWriter {
    /// Writes `doc_ids` to `out` using the most appropriate encoding.
    ///
    /// `version` is the BKD format version of the index being written; it
    /// selects between the scalar and vectorized `BPV_24` layouts and gates the
    /// availability of `BPV_21`, exactly as `DocIdsWriter.writeDocIds` does in
    /// Lucene Core 10.6.1.
    pub fn write_doc_ids(out: &mut dyn IndexOutput, doc_ids: &[i32], version: i32) -> Result<()> {
        // `int min = docIds[0]`: the JVM's `ArrayIndexOutOfBoundsException`
        // for an empty block.
        if doc_ids.is_empty() {
            return Err(crate::store::array_index_out_of_bounds(0, 0));
        }
        let count = doc_ids.len();
        let mut strictly_sorted = true;
        let mut min = doc_ids[0];
        let mut max = doc_ids[0];
        for i in 1..count {
            let last = doc_ids[i - 1];
            let current = doc_ids[i];
            if last >= current {
                strictly_sorted = false;
            }
            min = min.min(current);
            max = max.max(current);
        }

        let min2max = max - min + 1;
        if strictly_sorted {
            if min2max == count as i32 {
                out.write_byte(CONTINUOUS_IDS as u8)?;
                out.write_v_int(doc_ids[0])?;
                return Ok(());
            } else if min2max <= (count << 4) as i32 {
                debug_assert!(min2max > count as i32, "min2max: {min2max}, count: {count}");
                out.write_byte(BITSET_IDS as u8)?;
                Self::write_ids_as_bit_set(out, doc_ids)?;
                return Ok(());
            }
        }

        if min2max <= 0xFFFF {
            out.write_byte(DELTA_BPV_16 as u8)?;
            let mut scratch = vec![0i32; count];
            for i in 0..count {
                scratch[i] = doc_ids[i] - min;
            }
            out.write_v_int(min)?;
            let half_len = count >> 1;
            for i in 0..half_len {
                scratch[i] = scratch[half_len + i] | (scratch[i] << 16);
            }
            for &v in scratch.iter().take(half_len) {
                out.write_int(v)?;
            }
            if (count & 1) == 1 {
                out.write_short(scratch[count - 1] as i16)?;
            }
        } else if max <= 0x1FFFFF && version >= VERSION_VECTORIZE_BPV24_AND_INTRODUCE_BPV21 {
            out.write_byte(BPV_21 as u8)?;
            Self::write_ints21(out, doc_ids)?;
        } else if max <= 0xFFFFFF {
            out.write_byte(BPV_24 as u8)?;
            if version < VERSION_VECTORIZE_BPV24_AND_INTRODUCE_BPV21 {
                Self::write_scalar_ints24(out, doc_ids)?;
            } else {
                Self::write_ints24(out, doc_ids)?;
            }
        } else {
            out.write_byte(BPV_32 as u8)?;
            for &v in doc_ids {
                out.write_int(v)?;
            }
        }
        Ok(())
    }

    /// Writes `doc_ids` using the 21-bits-per-value layout introduced in BKD
    /// format version 10.
    ///
    /// The first `floorToMultipleOf16(count / 3) * 2` doc ids are packed into
    /// ints (21 bits each, two per int plus the low 11 bits of a third), the
    /// following ids are packed three per long, and the residual ids are
    /// written as a short plus a byte. Mirrors `DocIdsWriter.writeDocIds` in
    /// Lucene Core 10.6.1.
    fn write_ints21(out: &mut dyn IndexOutput, doc_ids: &[i32]) -> Result<()> {
        let count = doc_ids.len();
        let one_third = floor_to_multiple_of_16((count / 3) as i32) as usize;
        let num_ints = one_third * 2;
        let mut scratch = vec![0i32; count];
        for i in 0..num_ints {
            scratch[i] = doc_ids[i] << 11;
        }
        for i in 0..one_third {
            let long_idx = i + num_ints;
            scratch[i] |= doc_ids[long_idx] & 0x7FF;
            scratch[i + one_third] |= (doc_ids[long_idx] >> 11) & 0x7FF;
        }
        for &v in scratch.iter().take(num_ints) {
            out.write_int(v)?;
        }
        let mut i = one_third * 3;
        while i + 2 < count {
            let l = (doc_ids[i] as i64)
                | ((doc_ids[i + 1] as i64) << 21)
                | ((doc_ids[i + 2] as i64) << 42);
            out.write_long(l)?;
            i += 3;
        }
        while i < count {
            out.write_short(doc_ids[i] as i16)?;
            out.write_byte((doc_ids[i] >> 16) as u8)?;
            i += 1;
        }
        Ok(())
    }

    /// Writes `doc_ids` using the vectorized 24-bits-per-value layout
    /// introduced in BKD format version 10.
    ///
    /// The first `(count >> 2) * 3` doc ids are packed into ints (24 bits
    /// each, three per int plus the low 8 bits of a fourth), and the residual
    /// ids are written as a short plus a byte. Mirrors the vectorized branch
    /// of `DocIdsWriter.writeDocIds` in Lucene Core 10.6.1.
    fn write_ints24(out: &mut dyn IndexOutput, doc_ids: &[i32]) -> Result<()> {
        let count = doc_ids.len();
        let quarter = count >> 2;
        let num_ints = quarter * 3;
        let mut scratch = vec![0i32; count];
        for i in 0..num_ints {
            scratch[i] = doc_ids[i] << 8;
        }
        for i in 0..quarter {
            let long_idx = i + num_ints;
            scratch[i] |= doc_ids[long_idx] & 0xFF;
            scratch[i + quarter] |= (doc_ids[long_idx] >> 8) & 0xFF;
            scratch[i + quarter * 2] |= doc_ids[long_idx] >> 16;
        }
        for &v in scratch.iter().take(num_ints) {
            out.write_int(v)?;
        }
        let mut i = quarter << 2;
        while i < count {
            out.write_short(doc_ids[i] as i16)?;
            out.write_byte((doc_ids[i] >> 16) as u8)?;
            i += 1;
        }
        Ok(())
    }

    fn write_ids_as_bit_set(out: &mut dyn IndexOutput, doc_ids: &[i32]) -> Result<()> {
        let min = doc_ids[0];
        let max = doc_ids[doc_ids.len() - 1];
        let offset_words = (min as usize) >> 6;
        let offset_bits = (offset_words as i32) << 6;
        let total_word_count = FixedBitSet::bits2words((max - offset_bits + 1) as usize);
        let mut current_word: u64 = 0;
        let mut current_word_index: usize = 0;
        out.write_v_int(offset_words as i32)?;
        out.write_v_int(total_word_count as i32)?;
        for &doc in doc_ids {
            let index = (doc - offset_bits) as usize;
            let next_word_index = index >> 6;
            debug_assert!(current_word_index <= next_word_index);
            while current_word_index < next_word_index {
                out.write_long(current_word as i64)?;
                current_word = 0;
                current_word_index += 1;
            }
            current_word |= 1u64 << (index & 0x3f);
        }
        out.write_long(current_word as i64)?;
        debug_assert_eq!(current_word_index + 1, total_word_count);
        Ok(())
    }

    fn write_scalar_ints24(out: &mut dyn IndexOutput, doc_ids: &[i32]) -> Result<()> {
        let count = doc_ids.len();
        let mut i = 0;
        while i + 8 <= count {
            let d = &doc_ids[i..i + 8];
            let l1 = ((d[0] as u64 & 0xffffff) << 40)
                | ((d[1] as u64 & 0xffffff) << 16)
                | (((d[2] as u64) >> 8) & 0xffff);
            let l2 = ((d[2] as u64 & 0xff) << 56)
                | ((d[3] as u64 & 0xffffff) << 32)
                | ((d[4] as u64 & 0xffffff) << 8)
                | (((d[5] as u64) >> 16) & 0xff);
            let l3 = ((d[5] as u64 & 0xffff) << 48)
                | ((d[6] as u64 & 0xffffff) << 24)
                | (d[7] as u64 & 0xffffff);
            out.write_long(l1 as i64)?;
            out.write_long(l2 as i64)?;
            out.write_long(l3 as i64)?;
            i += 8;
        }
        while i < count {
            out.write_short((doc_ids[i] >> 8) as i16)?;
            out.write_byte(doc_ids[i] as u8)?;
            i += 1;
        }
        Ok(())
    }

    /// Reads `count` doc ids from `in_` into `out`.
    ///
    /// Equivalent to `DocIdsWriter.readInts(IndexInput, int, int[])`
    /// (`DocIdsWriter.java:240-271`). `version` is the BKD format version of
    /// the index being read; it selects between the scalar and vectorized
    /// `BPV_24` layouts. `out` is Java's `docIDs` array — in `BKDReader` the
    /// reused `int[maxPointsInLeafNode]` of its scratch iterator — and its
    /// length is also that of `DocIdsWriter`'s own `scratch`
    /// (`int[maxPointsInLeafNode]`, `DocIdsWriter.java:42,64`). `count` is the
    /// leaf's unchecked `int`: a store outside either array is the
    /// `ArrayIndexOutOfBoundsException` Java throws there, after the value it
    /// stores was read; a bulk `readInts` outside either array is the
    /// `IndexOutOfBoundsException` of the input, before anything was read; a
    /// negative count reads nothing in the loops it bounds.
    ///
    /// # Errors
    ///
    /// The I/O error of a read, the two unchecked exceptions above, and
    /// `IOException("Unsupported number of bits per value: " + bpv)` for
    /// an unknown encoding.
    pub fn read_doc_ids(
        in_: &mut dyn IndexInput,
        count: i32,
        out: &mut [i32],
        version: i32,
    ) -> Result<()> {
        let bpv = in_.read_byte()? as i8;
        let scratch_len = out.len();
        match bpv {
            CONTINUOUS_IDS => Self::read_continuous_ids(in_, count, out),
            BITSET_IDS => Self::read_bit_set(in_, count, out),
            DELTA_BPV_16 => Self::read_delta16(in_, count, out),
            BPV_21 => Self::read_ints21(in_, count, out, &mut vec![0; scratch_len]),
            BPV_24 => {
                if version < VERSION_VECTORIZE_BPV24_AND_INTRODUCE_BPV21 {
                    Self::read_scalar_ints24(in_, count, out)
                } else {
                    Self::read_ints24(in_, count, out, &mut vec![0; scratch_len])
                }
            }
            BPV_32 => Self::read_ints32(in_, count, out),
            LEGACY_DELTA_VINT => Self::read_legacy_delta_vints(in_, count, out),
            // `throw new IOException("Unsupported number of bits per value: "
            // + bpv)` (`DocIdsWriter.java:269-270`).
            _ => Err(LuceneError::from(std::io::Error::other(format!(
                "Unsupported number of bits per value: {}",
                bpv
            )))),
        }
    }

    /// Reads `count` doc IDs and hands them to `visitor`: a run of
    /// consecutive IDs and a bit set as a [`DocIdSetIterator`], the
    /// legacy delta-vInt encoding one `visit(int)` per ID, every other
    /// encoding decoded into `buffer` (or `DocIdsWriter`'s scratch, of the
    /// same `int[maxPointsInLeafNode]` length) and passed as an [`IntsRef`].
    ///
    /// Equivalent to `DocIdsWriter.readInts(IndexInput, int,
    /// IntersectVisitor, int[])` (`DocIdsWriter.java:443-533`), with the
    /// writer's `version` passed in as Rucene's [`DocIdsWriter`] is
    /// stateless.
    ///
    /// **Divergence from Lucene 10.6.1.** A negative `count` reaches the
    /// visitor as an empty [`IntsRef`]: Java's `IntsRef.length` is an `int`
    /// that carries it, which `IntsRef`'s `usize` length cannot; a visitor
    /// iterating `offset..offset + length` visits nothing either way.
    ///
    /// # Errors
    ///
    /// The I/O error of a read, `ArrayIndexOutOfBoundsException` for a store
    /// outside the arrays, `IndexOutOfBoundsException` for a bulk read outside
    /// them, and `IOException("Unsupported number of bits per
    /// value: …")` for an unknown encoding.
    pub fn read_doc_ids_visitor(
        in_: &mut dyn IndexInput,
        count: i32,
        visitor: &mut dyn IntersectVisitor,
        buffer: &mut [i32],
        version: i32,
    ) -> Result<()> {
        let bpv = in_.read_byte()? as i8;
        let scratch_len = buffer.len();
        // `scratchIntsRef` of Java, over `scratch` or `buffer`, `length =
        // count`.
        let visit_ints = |visitor: &mut dyn IntersectVisitor, ints: &[i32]| -> Result<()> {
            let length = count.max(0) as usize;
            visitor.visit_ints_ref(&IntsRef::with_offset_length(ints.to_vec(), 0, length))
        };
        match bpv {
            CONTINUOUS_IDS => {
                let start = in_.read_v_int()?;
                let mut iterator =
                    crate::search::doc_id_set_iterator::range(start, start.wrapping_add(count))?;
                visitor.visit_iterator(&mut iterator)
            }
            BITSET_IDS => {
                let mut iterator = Self::read_bit_set_iterator(in_, count)?;
                visitor.visit_iterator(&mut iterator)
            }
            DELTA_BPV_16 => {
                let mut scratch = vec![0i32; scratch_len];
                Self::read_delta16(in_, count, &mut scratch)?;
                visit_ints(visitor, &scratch)
            }
            BPV_21 => {
                Self::read_ints21(in_, count, buffer, &mut vec![0; scratch_len])?;
                visit_ints(visitor, buffer)
            }
            BPV_24 => {
                if version < VERSION_VECTORIZE_BPV24_AND_INTRODUCE_BPV21 {
                    let mut scratch = vec![0i32; scratch_len];
                    Self::read_scalar_ints24(in_, count, &mut scratch)?;
                    visit_ints(visitor, &scratch)
                } else {
                    Self::read_ints24(in_, count, buffer, &mut vec![0; scratch_len])?;
                    visit_ints(visitor, buffer)
                }
            }
            BPV_32 => {
                // `in.readInts(scratch, 0, count)`.
                let mut scratch = vec![0i32; scratch_len];
                Self::read_ints32(in_, count, &mut scratch)?;
                visit_ints(visitor, &scratch)
            }
            LEGACY_DELTA_VINT => {
                let mut doc = 0i32;
                for _ in 0..count.max(0) {
                    doc = doc.wrapping_add(in_.read_v_int()?);
                    visitor.visit(doc)?;
                }
                Ok(())
            }
            // `throw new IOException("Unsupported number of bits per value: "
            // + bpv)` (`DocIdsWriter.java:472-473`).
            _ => Err(LuceneError::from(std::io::Error::other(format!(
                "Unsupported number of bits per value: {}",
                bpv
            )))),
        }
    }

    fn read_continuous_ids(in_: &mut dyn IndexInput, count: i32, out: &mut [i32]) -> Result<()> {
        let start = in_.read_v_int()?;
        for i in 0..count.max(0) {
            // Java computes `start + i` in 32-bit arithmetic, which wraps.
            int_array_store(out, i, start.wrapping_add(i))?;
        }
        Ok(())
    }

    /// Reads a bit-set-encoded doc id block and returns it as an iterator over
    /// the doc ids it holds.
    ///
    /// Equivalent to `org.apache.lucene.util.bkd.DocIdsWriter#readBitSetIterator`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::CorruptIndex`] when the block declares a word
    /// count or a doc base that no writer can have produced, and propagates any
    /// I/O error.
    fn read_bit_set_iterator(
        in_: &mut dyn IndexInput,
        count: i32,
    ) -> Result<DocBaseBitSetIterator> {
        let offset_words = in_.read_v_int()?;
        let long_len = in_.read_v_int()?;
        // `writeIdsAsBitSet` runs only when `max - min + 1 <= count << 4`
        // (`DocIdsWriter.java:84-97`) and then writes
        // `bits2words(max - offsetBits + 1)` words, where `offsetBits` is `min`
        // rounded down to a word (`DocIdsWriter.java:206-213`). No leaf Lucene
        // wrote can therefore name more words than this. Java sizes its
        // `scratchLongs` straight from the value with `ArrayUtil.growNoCopy`
        // and answers a hostile one with an `OutOfMemoryError`. Java is not
        // the boundary this bound draws: given the memory and the bytes to
        // back it, `ArrayUtil.growNoCopy` plus `readLongs` will happily read a
        // `longLen` far larger than any writer emits. What the bound draws is
        // the boundary of the *writer*: no segment Lucene has written is
        // refused by it, and beyond it no word count can name an allocation
        // here.
        // **Divergence from Lucene 10.6.1.** This and the two checks below
        // refuse a bit-set block no Lucene writer emits; Java reads it (an
        // `OutOfMemoryError` for a huge word count, stale scratch words or an
        // assertion in `FixedBitSet.nextSetBit` for a short one).
        let max_words = (((count as i64) << 4) + 63 + 63) >> 6;
        if long_len < 0 || i64::from(long_len) > max_words {
            return Err(LuceneError::from(LuceneErrorKind::corrupt_index_message(format!(
                "bit set block declares {long_len} words for {count} doc ids, but at most {max_words} are possible"
            ))));
        }
        // The same boundary drawn from the other side. `writeIdsAsBitSet` sets
        // exactly one bit per doc id (`DocIdsWriter.java:206-219`), so a block
        // naming `count` doc ids needs at least `count` bits to put them in.
        // Below that the set cannot hold what the block claims, and the
        // iterator walks off its own end: `DocBaseBitSetIterator::advance` is a
        // line-for-line port of Java's and asks `nextSetBit` for a bit outside
        // the set, which is where Java's `assert index >= 0 && index < numBits`
        // sits (`FixedBitSet.java:415`). With assertions off Java reads a stale
        // word out of the reused `scratchLongs` and answers a doc id that was
        // never written. Neither a panic nor a fabricated doc id is acceptable,
        // so the contradiction is refused where it is read.
        if (count as i64) > (i64::from(long_len)) << 6 {
            return Err(LuceneError::from(LuceneErrorKind::corrupt_index_message(
                format!(
                    "bit set block declares {count} doc ids but only {long_len} words to hold them"
                ),
            )));
        }
        // The same writer-shaped boundary, drawn around the doc base:
        // `writeIdsAsBitSet` writes `offsetWords = min >>> 6` for a doc id
        // `min`, so it is never negative and `offsetWords << 6` never leaves
        // the positive `int` range. Java's `<<` and the `+ docBase` inside
        // `DocBaseBitSetIterator` are 32-bit and wrap; wrapping to a negative
        // base names no doc id, so the block is rejected instead.
        let doc_base = i64::from(offset_words) << 6;
        if offset_words < 0 || doc_base > i64::from(i32::MAX) {
            return Err(LuceneError::from(LuceneErrorKind::corrupt_index_message(
                format!("bit set block declares a doc base of {doc_base}, which is not a doc id"),
            )));
        }
        let long_len = long_len as usize;
        let mut words = vec![0u64; long_len];
        for word in words.iter_mut().take(long_len) {
            *word = in_.read_long()? as u64;
        }
        // Java grows one reused `scratchLongs` and clears the ghost bits past
        // `longLen` so that `FixedBitSet` never sees stale words; a fresh
        // zero-filled `Vec` of exactly `longLen` words has nothing stale in it.
        let bit_set = FixedBitSet::from_bits(words, long_len << 6)?;
        DocBaseBitSetIterator::new(Arc::new(bit_set), i64::from(count), doc_base as i32)
    }

    fn read_bit_set(in_: &mut dyn IndexInput, count: i32, out: &mut [i32]) -> Result<()> {
        let mut iterator = Self::read_bit_set_iterator(in_, count)?;
        let mut pos: i32 = 0;
        loop {
            let doc_id = iterator.next_doc()?;
            if doc_id == NO_MORE_DOCS {
                break;
            }
            // `docIDs[pos++] = docId`.
            int_array_store(out, pos, doc_id)?;
            pos += 1;
        }
        debug_assert!(pos == count, "pos: {pos}, count: {count}");
        Ok(())
    }

    fn read_delta16(in_: &mut dyn IndexInput, count: i32, out: &mut [i32]) -> Result<()> {
        let min = in_.read_v_int()?;
        let half = count >> 1;
        // `in.readInts(docIds, 0, half)`.
        Self::read_ints_into(in_, out, half)?;
        // Java calls `decode16` twice from two arms of an `if`, once with the
        // constant `DEFAULT_MAX_POINTS_IN_LEAF_NODE / 2` so the JIT can
        // specialise the loop for the common leaf size. Both arms run the same
        // code on the same values, so this port keeps one call.
        Self::decode16(out, half, min)?;
        // Read the remaining doc if count is odd.
        let mut i = half.wrapping_shl(1);
        while i < count {
            let value = (i32::from(in_.read_short()?) & 0xFFFF).wrapping_add(min);
            int_array_store(out, i, value)?;
            i += 1;
        }
        Ok(())
    }

    /// Splits `half` packed pairs of 16-bit deltas into `2 * half` doc ids.
    ///
    /// Equivalent to `org.apache.lucene.util.bkd.DocIdsWriter#decode16`. Java
    /// adds `min` in 32-bit arithmetic, which wraps.
    fn decode16(doc_ids: &mut [i32], half: i32, min: i32) -> Result<()> {
        for i in 0..half.max(0) {
            let l = int_array_load(doc_ids, i)?;
            int_array_store(doc_ids, i, ((l as u32 >> 16) as i32).wrapping_add(min))?;
            int_array_store(
                doc_ids,
                i.wrapping_add(half),
                (l & 0xFFFF).wrapping_add(min),
            )?;
        }
        Ok(())
    }

    fn read_ints21(
        in_: &mut dyn IndexInput,
        count: i32,
        out: &mut [i32],
        scratch: &mut [i32],
    ) -> Result<()> {
        // `floorToMultipleOf16(count / 3)`, whose `assert n >= 0` a negative
        // count fails.
        debug_assert!(count / 3 >= 0);
        let one_third = (count / 3) & !0xF;
        let num_ints = one_third.wrapping_shl(1);
        // `in.readInts(scratch, 0, numInts)`.
        Self::read_ints_into(in_, scratch, num_ints)?;
        Self::decode21(out, scratch, one_third, num_ints)?;
        let mut i = one_third.wrapping_mul(3);
        while i < count.wrapping_sub(2) {
            let l = in_.read_long()? as u64;
            int_array_store(out, i, (l & 0x1FFFFF) as i32)?;
            int_array_store(out, i.wrapping_add(1), ((l >> 21) & 0x1FFFFF) as i32)?;
            int_array_store(out, i.wrapping_add(2), (l >> 42) as i32)?;
            i = i.wrapping_add(3);
        }
        while i < count {
            let low = i32::from(in_.read_short()?) & 0xFFFF;
            let high = (i32::from(in_.read_byte()?) & 0xFF) << 16;
            int_array_store(out, i, low | high)?;
            i += 1;
        }
        Ok(())
    }

    fn decode21(doc_ids: &mut [i32], scratch: &[i32], one_third: i32, num_ints: i32) -> Result<()> {
        for i in 0..num_ints.max(0) {
            let value = (int_array_load(scratch, i)? as u32 >> 11) as i32;
            int_array_store(doc_ids, i, value)?;
        }
        for i in 0..one_third.max(0) {
            let value = (int_array_load(scratch, i)? & 0x7FF)
                | ((int_array_load(scratch, i.wrapping_add(one_third))? & 0x7FF) << 11);
            int_array_store(doc_ids, i.wrapping_add(num_ints), value)?;
        }
        Ok(())
    }

    fn read_ints24(
        in_: &mut dyn IndexInput,
        count: i32,
        out: &mut [i32],
        scratch: &mut [i32],
    ) -> Result<()> {
        let quarter = count >> 2;
        let num_ints = quarter.wrapping_mul(3);
        // `in.readInts(scratch, 0, numInts)`.
        Self::read_ints_into(in_, scratch, num_ints)?;
        if count == BKDConfig::DEFAULT_MAX_POINTS_IN_LEAF_NODE {
            // Java specializes this case (`DocIdsWriter.java:381-391`); the
            // decoding is the same, so only its assertion is reproduced.
            debug_assert!(
                floor_to_multiple_of_16(quarter) == quarter,
                "We are relying on the fact that quarter of BKDConfig.DEFAULT_MAX_POINTS_IN_LEAF_NODE \
                 is a multiple of 16 to vectorize the decoding loop, \
                 please check performance issue if you want to break this assumption."
            );
        }
        Self::decode24(out, scratch, quarter, num_ints)?;
        // Now read the remaining 0, 1, 2 or 3 values.
        let mut i = quarter.wrapping_shl(2);
        while i < count {
            let low = i32::from(in_.read_short()?) & 0xFFFF;
            let high = (i32::from(in_.read_byte()?) & 0xFF) << 16;
            int_array_store(out, i, low | high)?;
            i += 1;
        }
        Ok(())
    }

    fn decode24(doc_ids: &mut [i32], scratch: &[i32], quarter: i32, num_ints: i32) -> Result<()> {
        for i in 0..num_ints.max(0) {
            let value = (int_array_load(scratch, i)? as u32 >> 8) as i32;
            int_array_store(doc_ids, i, value)?;
        }
        for i in 0..quarter.max(0) {
            let value = (int_array_load(scratch, i)? & 0xFF)
                | ((int_array_load(scratch, i.wrapping_add(quarter))? & 0xFF) << 8)
                | ((int_array_load(scratch, i.wrapping_add(quarter.wrapping_mul(2)))? & 0xFF)
                    << 16);
            int_array_store(doc_ids, i.wrapping_add(num_ints), value)?;
        }
        Ok(())
    }

    fn read_scalar_ints24(in_: &mut dyn IndexInput, count: i32, out: &mut [i32]) -> Result<()> {
        let mut i: i32 = 0;
        while i < count.wrapping_sub(7) {
            let l1 = in_.read_long()? as u64;
            let l2 = in_.read_long()? as u64;
            let l3 = in_.read_long()? as u64;
            int_array_store(out, i, (l1 >> 40) as i32)?;
            int_array_store(out, i.wrapping_add(1), ((l1 >> 16) & 0xffffff) as i32)?;
            int_array_store(
                out,
                i.wrapping_add(2),
                (((l1 & 0xffff) << 8) | (l2 >> 56)) as i32,
            )?;
            int_array_store(out, i.wrapping_add(3), ((l2 >> 32) & 0xffffff) as i32)?;
            int_array_store(out, i.wrapping_add(4), ((l2 >> 8) & 0xffffff) as i32)?;
            int_array_store(
                out,
                i.wrapping_add(5),
                (((l2 & 0xff) << 16) | (l3 >> 48)) as i32,
            )?;
            int_array_store(out, i.wrapping_add(6), ((l3 >> 24) & 0xffffff) as i32)?;
            int_array_store(out, i.wrapping_add(7), (l3 & 0xffffff) as i32)?;
            i = i.wrapping_add(8);
        }
        while i < count {
            let high = (i32::from(in_.read_short()?) & 0xFFFF) << 8;
            let low = i32::from(in_.read_byte()?) & 0xFF;
            int_array_store(out, i, high | low)?;
            i += 1;
        }
        Ok(())
    }

    /// `in.readInts(docIDs, 0, count)`.
    fn read_ints32(in_: &mut dyn IndexInput, count: i32, out: &mut [i32]) -> Result<()> {
        Self::read_ints_into(in_, out, count)
    }

    /// `in.readInts(dst, 0, count)` (`DocIdsWriter.java:315,345,381,436,529`).
    ///
    /// `count` comes from the leaf unchecked. One that `dst` does not hold
    /// fails as the input's `readInts` does: with the
    /// `IndexOutOfBoundsException` of its range check, except that a
    /// `BufferedIndexInput` reads nothing for a negative count.
    fn read_ints_into(in_: &mut dyn IndexInput, dst: &mut [i32], count: i32) -> Result<()> {
        // PERF: one bulk read instead of one dynamic `read_int` per value.
        crate::store::read_ints_java(in_, dst, 0, count)
    }

    fn read_legacy_delta_vints(
        in_: &mut dyn IndexInput,
        count: i32,
        out: &mut [i32],
    ) -> Result<()> {
        let mut doc: i32 = 0;
        for i in 0..count.max(0) {
            // `doc += in.readVInt()`: Java's `int` addition wraps.
            doc = doc.wrapping_add(in_.read_v_int()?);
            int_array_store(out, i, doc)?;
        }
        Ok(())
    }
}

/// The `ArrayIndexOutOfBoundsException` of an `int[]` access at `index` in
/// an array of `length` elements: `Index index out of bounds for length
/// length`.
fn array_index_out_of_bounds(index: i64, length: usize) -> LuceneError {
    LuceneError::from(LuceneErrorKind::Unchecked {
        class: "java.lang.ArrayIndexOutOfBoundsException",
        message: Some(format!("Index {index} out of bounds for length {length}")),
        cause: None,
    })
}

/// Java's `array[index] = value` on an `int[]`.
fn int_array_store(array: &mut [i32], index: i32, value: i32) -> Result<()> {
    match usize::try_from(index).ok().and_then(|i| array.get_mut(i)) {
        Some(slot) => {
            *slot = value;
            Ok(())
        }
        None => Err(array_index_out_of_bounds(i64::from(index), array.len())),
    }
}

/// Java's `array[index]` on an `int[]`.
fn int_array_load(array: &[i32], index: i32) -> Result<i32> {
    usize::try_from(index)
        .ok()
        .and_then(|i| array.get(i).copied())
        .ok_or_else(|| array_index_out_of_bounds(i64::from(index), array.len()))
}

// -----------------------------------------------------------------------------
// IntersectVisitor / Relation
// -----------------------------------------------------------------------------

// The BKD reader guides its traversal with the very same visitor the index
// layer defines; `org.apache.lucene.util.bkd.BKDReader` likewise imports
// `org.apache.lucene.index.PointValues`. Re-exporting keeps a single definition
// in the crate while leaving `crate::util::bkd::IntersectVisitor` usable as a
// path, as it is in Lucene.
pub use crate::index::point_values::{IntersectVisitor, Relation};
use crate::index::point_values::{PointTree, PointValues};

// -----------------------------------------------------------------------------
// BkdReaderDocIdSetIterator
// -----------------------------------------------------------------------------

/// Borrowing `DocIdSetIterator` over a slice of doc IDs, mirroring Java's
/// `BKDReader.BKDReaderDocIDSetIterator`.
///
/// Java's iterator owns an `int[]` populated by the reader; this Rust equivalent
/// borrows a `&[i32]` slice for the same lifetime. It is reusable across leaves:
/// call [`reset`](Self::reset) before each bulk visit to reposition the window.
///
/// Equivalent to `org.apache.lucene.util.bkd.BKDReader.BKDReaderDocIDSetIterator`.
pub struct BkdReaderDocIdSetIterator<'a> {
    doc_ids: &'a [i32],
    offset: i32,
    length: i32,
    idx: i32,
    doc: i32,
}

impl<'a> BkdReaderDocIdSetIterator<'a> {
    /// Creates an iterator over the given doc-ID array, initially
    /// unpositioned. In `BKDReader` the array is the reused
    /// `int[maxPointsInLeafNode]` of the scratch iterator.
    pub fn new(doc_ids: &'a [i32]) -> Self {
        Self {
            doc_ids,
            offset: 0,
            length: 0,
            idx: 0,
            doc: -1,
        }
    }

    /// Repositions the iterator to before `offset` for a run of `length` doc IDs.
    ///
    /// Equivalent to `BKDReaderDocIDSetIterator.reset(int, int)`
    /// (`BKDReader.java:1050-1056`): the two `int`s are taken unchecked, as a
    /// corrupt leaf hands them over, behind Java's `assert offset + length <=
    /// docIDs.length`.
    pub fn reset(&mut self, offset: i32, length: i32) {
        self.offset = offset;
        self.length = length;
        debug_assert!(i64::from(offset) + i64::from(length) <= self.doc_ids.len() as i64);
        self.doc = -1;
        self.idx = 0;
    }
}

impl<'a> DocIdSetIterator for BkdReaderDocIdSetIterator<'a> {
    fn doc_id(&self) -> i32 {
        self.doc
    }

    /// Equivalent to `BKDReaderDocIDSetIterator.nextDoc()`
    /// (`BKDReader.java:1058-1067`): exhausted on `idx == length` only, so a
    /// run longer than the block reads the stale doc IDs an earlier leaf left
    /// in the reused array, and a negative one walks it until an index leaves
    /// it, the `ArrayIndexOutOfBoundsException` Java throws.
    fn next_doc(&mut self) -> Result<i32> {
        if self.idx == self.length {
            self.doc = NO_MORE_DOCS;
        } else {
            self.doc = int_array_load(self.doc_ids, self.offset.wrapping_add(self.idx))?;
            self.idx = self.idx.wrapping_add(1);
        }
        Ok(self.doc)
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.slow_advance(target)
    }

    fn cost(&self) -> i64 {
        i64::from(self.length)
    }
}

// -----------------------------------------------------------------------------
// BKDReader
// -----------------------------------------------------------------------------

/// Counts the doc IDs a [`PointTree`] node holds.
///
/// Equivalent to the anonymous `IntersectVisitor` that
/// `BKDReader.isTreeBalanced` uses to count the points of the last leaf node.
/// Java throws `AssertionError` from `visit(int, byte[])` and `compare`,
/// because `visitDocIDs` never calls either.
struct LastLeafDocIdCounter {
    count: i32,
}

impl IntersectVisitor for LastLeafDocIdCounter {
    /// `BKDReader$1` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.util.bkd.BKDReader$1",
        )
    }
    fn visit(&mut self, _doc_id: i32) -> Result<()> {
        self.count += 1;
        Ok(())
    }

    fn visit_ints_ref(&mut self, ints_ref: &IntsRef) -> Result<()> {
        self.count += ints_ref.length as i32;
        Ok(())
    }

    /// `throw new AssertionError()` (`BKDReader.java:172-174`).
    fn visit_with_value(&mut self, _doc_id: i32, _packed_value: &[u8]) -> Result<()> {
        Err(LuceneError::from(LuceneErrorKind::AssertionError(
            String::new(),
        )))
    }

    /// `throw new AssertionError()` (`BKDReader.java:177-179`).
    fn compare(&self, _min_packed_value: &[u8], _max_packed_value: &[u8]) -> Result<Relation> {
        Err(LuceneError::from(LuceneErrorKind::AssertionError(
            String::new(),
        )))
    }
}

/// Reads a BKD tree previously written by [`BKDWriter`].
///
/// Equivalent to `org.apache.lucene.util.bkd.BKDReader`.
#[allow(dead_code)]
pub struct BKDReader {
    config: BKDConfig,
    num_leaves: i32,
    /// `in`, the data input. Java keeps the input it is passed, the points
    /// reader's one `dataIn` for every field (`BKDReader.java:122`); the
    /// handle is shared the same way.
    data_in: Arc<SharedIndexInput>,
    /// `indexIn`, kept the same way (`BKDReader.java:121`).
    index_in: Arc<SharedIndexInput>,
    min_packed_value: Vec<u8>,
    max_packed_value: Vec<u8>,
    point_count: i64,
    doc_count: i32,
    version: i32,
    index_start_pointer: i64,
    num_index_bytes: i32,
    min_leaf_block_fp: i64,
    /// If true, the tree is a legacy balanced tree.
    is_tree_balanced: bool,
}

impl BKDReader {
    /// Creates a reader from the meta, index, and data inputs.
    ///
    /// The inputs must be positioned at the start of their respective BKD
    /// sections. A borrowed input cannot be kept, so the reader keeps a clone
    /// of `index_in` and of `data_in`; see `new_shared` (crate-private) for the
    /// constructor that keeps the inputs themselves, as Java does.
    pub fn new(
        meta_in: &mut dyn IndexInput,
        index_in: &mut dyn IndexInput,
        data_in: &mut dyn IndexInput,
    ) -> Result<Self> {
        Self::read_meta(meta_in, index_in, |index_in| {
            Ok((
                Arc::new(SharedIndexInput::new(data_in.clone_input()?)),
                Arc::new(SharedIndexInput::new(index_in.clone_input()?)),
            ))
        })?
        .with_tree_balance()
    }

    /// Creates a reader that keeps the given index and data inputs, shared.
    ///
    /// Equivalent to `BKDReader(IndexInput, IndexInput, IndexInput)`
    /// (`BKDReader.java:58-126`), which keeps `indexIn` and `dataIn`
    /// themselves (`:121-122`): the points reader passes its one pair of
    /// inputs to every field's reader (`Lucene90PointsReader.java:107`), and
    /// each reader clones them only when it walks its tree.
    pub(crate) fn new_shared(
        meta_in: &mut dyn IndexInput,
        index_in: &Arc<SharedIndexInput>,
        data_in: &Arc<SharedIndexInput>,
    ) -> Result<Self> {
        // PERF: shares the segment's inputs; a clone of each per field cost
        // two input copies per point field at every segment open.
        let reader = {
            let mut index = index_in.write();
            Self::read_meta(meta_in, &mut **index, |_| {
                Ok((Arc::clone(data_in), Arc::clone(index_in)))
            })?
        };
        reader.with_tree_balance()
    }

    /// `this.isTreeBalanced = numLeaves != 1 && isTreeBalanced()`
    /// (`BKDReader.java:123-125`), the constructor's last step, run once the
    /// reader holds its inputs.
    fn with_tree_balance(mut self) -> Result<Self> {
        // For only one leaf, balanced and unbalanced trees can be handled the
        // same way, so it is set to unbalanced.
        self.is_tree_balanced = self.num_leaves != 1 && self.is_tree_balanced()?;
        Ok(self)
    }

    /// The constructor up to `isTreeBalanced`: reads the metadata, rewinding
    /// `index_in` for a pre-meta-file index, then takes the data and index
    /// inputs the reader keeps from `inputs`, called with `index_in`.
    fn read_meta(
        meta_in: &mut dyn IndexInput,
        index_in: &mut dyn IndexInput,
        inputs: impl FnOnce(
            &mut dyn IndexInput,
        ) -> Result<(Arc<SharedIndexInput>, Arc<SharedIndexInput>)>,
    ) -> Result<Self> {
        let version = check_header(meta_in, CODEC_NAME, VERSION_START, VERSION_CURRENT)?;
        let num_dims = meta_in.read_v_int()?;
        let num_index_dims = if version >= VERSION_SELECTIVE_INDEXING {
            meta_in.read_v_int()?
        } else {
            num_dims
        };
        let max_points_in_leaf_node = meta_in.read_v_int()?;
        let bytes_per_dim = meta_in.read_v_int()?;
        let config = BKDConfig::of(
            num_dims,
            num_index_dims,
            bytes_per_dim,
            max_points_in_leaf_node,
        )?;

        let num_leaves = meta_in.read_v_int()?;
        debug_assert!(num_leaves > 0);
        let index_bytes_len = config.packed_index_bytes_length() as usize;
        let mut min_packed_value = vec![0u8; index_bytes_len];
        let mut max_packed_value = vec![0u8; index_bytes_len];
        meta_in.read_bytes(Some(&mut min_packed_value), 0, index_bytes_len)?;
        meta_in.read_bytes(Some(&mut max_packed_value), 0, index_bytes_len)?;

        // `ArrayUtil.getUnsignedComparator(config.bytesPerDim())`
        // (`BKDReader.java:82-83`).
        let comparator = ArrayUtil::get_unsigned_comparator(config.bytes_per_dim as usize);
        for dim in 0..config.num_index_dims as usize {
            let off = dim * config.bytes_per_dim as usize;
            if comparator.compare(&min_packed_value, off, &max_packed_value, off) > 0 {
                // BKDReader.java:84-100.
                return Err(LuceneError::corrupt_index(
                    format!(
                        "minPackedValue {} is > maxPackedValue {} for dim={}",
                        BytesRef::new(min_packed_value.clone()),
                        BytesRef::new(max_packed_value.clone()),
                        dim
                    ),
                    meta_in.resource_description(),
                ));
            }
        }

        let point_count = meta_in.read_v_long()?;
        let doc_count = meta_in.read_v_int()?;
        let num_index_bytes = meta_in.read_v_int()?;
        // BKDReader.java:113-120: a pre-meta-file index stores
        // `minLeafBlockFP` at the start of the index section, which is read
        // and then rewound.
        let (min_leaf_block_fp, index_start_pointer) = if version >= VERSION_META_FILE {
            let min_leaf_block_fp = meta_in.read_long()?;
            (min_leaf_block_fp, meta_in.read_long()?)
        } else {
            let index_start_pointer = index_in.file_pointer()?;
            let min_leaf_block_fp = index_in.read_v_long()?;
            index_in.seek(index_start_pointer)?;
            (min_leaf_block_fp, index_start_pointer)
        };

        let (data_in, index_in) = inputs(index_in)?;
        Ok(Self {
            config,
            num_leaves,
            data_in,
            index_in,
            min_packed_value,
            max_packed_value,
            point_count,
            doc_count,
            version,
            index_start_pointer,
            num_index_bytes,
            min_leaf_block_fp,
            is_tree_balanced: false,
        })
    }

    /// Returns whether this is a legacy (pre-8.6) fully balanced tree.
    ///
    /// # Errors
    ///
    /// Propagates the I/O errors of walking to the last leaf node and reading
    /// its doc IDs.
    ///
    /// Equivalent to `org.apache.lucene.util.bkd.BKDReader#isTreeBalanced`.
    fn is_tree_balanced(&self) -> Result<bool> {
        if self.version >= VERSION_META_FILE {
            // Since Lucene 8.6 all trees are unbalanced.
            return Ok(false);
        }
        if self.config.num_dims > 1 {
            // High-dimensional trees in pre-8.6 indices are balanced.
            debug_assert!(MathUtil::log(self.num_leaves as i64, 2)
                .is_ok_and(|log| 1i32 << log == self.num_leaves));
            return Ok(true);
        }
        if 1i32 << MathUtil::log(self.num_leaves as i64, 2)? != self.num_leaves {
            // If we do not have enough leaves to fill the last level then it is
            // unbalanced.
            return Ok(false);
        }
        // Count of the last node for unbalanced trees. Java's `Math.toIntExact`
        // cannot fail here: the remainder is bounded by `maxPointsInLeafNode`,
        // itself an `int`.
        let last_leaf_node_point_count =
            (self.point_count % self.config.max_points_in_leaf_node as i64) as i32;
        // Navigate to the last node.
        let mut point_tree = self.point_tree()?;
        loop {
            while point_tree.move_to_sibling()? {}
            if !point_tree.move_to_child()? {
                break;
            }
        }
        // Count the number of docs in the node.
        let mut counter = LastLeafDocIdCounter { count: 0 };
        point_tree.visit_doc_ids(&mut counter)?;
        Ok(counter.count != last_leaf_node_point_count)
    }

    /// Visits one leaf: its doc IDs into the reused scratch array, then its
    /// values.
    ///
    /// Equivalent to `BKDPointTree.visitDocValues(IntersectVisitor, long)` and
    /// `readDocIDs` (`BKDReader.java:640-674`): the point count is read
    /// unchecked into an `int`, and every array is the tree's reused scratch,
    /// so a corrupt count or run fails where Java's does — an
    /// `ArrayIndexOutOfBoundsException` on the arrays, stale doc IDs from an
    /// earlier leaf, or the late "Sub blocks do not add up" check.
    fn visit_leaf(
        leaf_in: &mut Box<dyn IndexInput>,
        config: &BKDConfig,
        version: i32,
        block_fp: i64,
        visitor: &mut dyn IntersectVisitor,
        scratch: &mut LeafScratch,
    ) -> Result<()> {
        leaf_in.seek(block_fp)?;
        // How many points are stored in this leaf cell:
        let count = leaf_in.read_v_int()?;
        DocIdsWriter::read_doc_ids(leaf_in.as_mut(), count, &mut scratch.doc_ids, version)?;
        if version >= VERSION_LOW_CARDINALITY_LEAVES {
            Self::visit_leaf_with_cardinality(leaf_in, config, version, scratch, count, visitor)
        } else {
            Self::visit_leaf_no_cardinality(leaf_in, config, version, scratch, count, visitor)
        }
    }

    /// Visits a leaf block written in the version-7-and-later layout, where the
    /// compressed-dimension byte precedes the actual value bounds.
    ///
    /// Equivalent to `BKDReader.visitDocValuesWithCardinality`
    /// (`BKDReader.java:818-883`).
    fn visit_leaf_with_cardinality(
        leaf_in: &mut Box<dyn IndexInput>,
        config: &BKDConfig,
        version: i32,
        scratch: &mut LeafScratch,
        count: i32,
        visitor: &mut dyn IntersectVisitor,
    ) -> Result<()> {
        read_common_prefixes(
            leaf_in.as_mut(),
            &mut scratch.common_prefix_lengths,
            &mut scratch.data_packed,
            config,
        )?;
        let compressed_dim = read_compressed_dim(leaf_in.as_mut(), version, config)?;
        if compressed_dim == -1 {
            // all values are the same
            visitor.grow(count)?;
            visit_unique_raw_doc_values(&scratch.data_packed, &scratch.doc_ids, count, visitor)?;
            return Ok(());
        }
        if config.num_index_dims != 1 {
            if Self::refine_relation_with_leaf_bounds(
                leaf_in.as_mut(),
                config,
                scratch,
                count,
                visitor,
            )? {
                return Ok(());
            }
        } else {
            visitor.grow(count)?;
        }
        if compressed_dim == -2 {
            // low cardinality values
            visit_sparse_doc_values(
                leaf_in.as_mut(),
                config,
                &scratch.common_prefix_lengths,
                &mut scratch.data_packed,
                &scratch.doc_ids,
                count,
                visitor,
            )
        } else {
            // high cardinality
            visit_compressed_doc_values(
                leaf_in.as_mut(),
                config,
                &mut scratch.common_prefix_lengths,
                &mut scratch.data_packed,
                &scratch.doc_ids,
                count,
                visitor,
                i32::from(compressed_dim),
            )
        }
    }

    /// Visits a leaf block written in the pre-version-7 layout, where the actual
    /// value bounds precede the compressed-dimension byte.
    ///
    /// Equivalent to `BKDReader.visitDocValuesNoCardinality`
    /// (`BKDReader.java:760-816`).
    fn visit_leaf_no_cardinality(
        leaf_in: &mut Box<dyn IndexInput>,
        config: &BKDConfig,
        version: i32,
        scratch: &mut LeafScratch,
        count: i32,
        visitor: &mut dyn IntersectVisitor,
    ) -> Result<()> {
        read_common_prefixes(
            leaf_in.as_mut(),
            &mut scratch.common_prefix_lengths,
            &mut scratch.data_packed,
            config,
        )?;
        if config.num_index_dims != 1 && version >= VERSION_LEAF_STORES_BOUNDS {
            if Self::refine_relation_with_leaf_bounds(
                leaf_in.as_mut(),
                config,
                scratch,
                count,
                visitor,
            )? {
                return Ok(());
            }
        } else {
            visitor.grow(count)?;
        }
        let compressed_dim = read_compressed_dim(leaf_in.as_mut(), version, config)?;
        if compressed_dim == -1 {
            visit_unique_raw_doc_values(&scratch.data_packed, &scratch.doc_ids, count, visitor)
        } else {
            visit_compressed_doc_values(
                leaf_in.as_mut(),
                config,
                &mut scratch.common_prefix_lengths,
                &mut scratch.data_packed,
                &scratch.doc_ids,
                count,
                visitor,
                i32::from(compressed_dim),
            )
        }
    }

    /// Reads the leaf's actual value bounds and re-checks the visitor relation
    /// against them, refining what the cell bounds from the index implied.
    ///
    /// Returns `Ok(true)` when the leaf was fully handled by this check: the
    /// bounds fall outside the query (nothing visited) or they fall entirely
    /// inside it (all doc IDs handed over through the bulk visit, without
    /// decoding a single value). Returns `Ok(false)` when the leaf crosses the
    /// query and its values must be decoded. In the latter two cases the
    /// visitor has been grown to the leaf's point count; in the outside case
    /// it has not, exactly as Java does.
    ///
    /// Equivalent to the `readMinMax` + `visitor.compare` block shared by
    /// `BKDReader.visitDocValuesNoCardinality` and
    /// `BKDReader.visitDocValuesWithCardinality` (`BKDReader.java:786-788,851-853`),
    /// over the tree's reused `scratchMinIndexPackedValue` and
    /// `scratchMaxIndexPackedValue`.
    fn refine_relation_with_leaf_bounds(
        leaf_in: &mut dyn IndexInput,
        config: &BKDConfig,
        scratch: &mut LeafScratch,
        count: i32,
        visitor: &mut dyn IntersectVisitor,
    ) -> Result<bool> {
        let bounds_len = config.packed_index_bytes_length() as usize;
        // Copy common prefixes before reading adjusted box.
        scratch.min_packed[..bounds_len].copy_from_slice(&scratch.data_packed[..bounds_len]);
        scratch.max_packed[..bounds_len].copy_from_slice(&scratch.min_packed[..bounds_len]);
        read_min_max(
            leaf_in,
            config,
            &scratch.common_prefix_lengths,
            &mut scratch.min_packed,
            &mut scratch.max_packed,
        )?;

        let relation = visitor.compare(&scratch.min_packed, &scratch.max_packed)?;
        if relation == Relation::CellOutsideQuery {
            return Ok(true);
        }
        visitor.grow(count)?;
        if relation == Relation::CellInsideQuery {
            visit_scratch_ints_ref(visitor, &scratch.doc_ids, count)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Returns the configured BKD parameters.
    pub fn config(&self) -> &BKDConfig {
        &self.config
    }

    /// Returns the number of points indexed.
    pub fn point_count(&self) -> i64 {
        self.point_count
    }

    /// Returns the number of distinct documents that contributed points.
    pub fn doc_count(&self) -> i32 {
        self.doc_count
    }

    /// Returns the minimum packed value across all indexed points.
    pub fn min_packed_value(&self) -> &[u8] {
        &self.min_packed_value
    }

    /// Returns the maximum packed value across all indexed points.
    pub fn max_packed_value(&self) -> &[u8] {
        &self.max_packed_value
    }

    /// Returns the number of data dimensions stored in leaf blocks.
    pub fn num_dims(&self) -> i32 {
        self.config.num_dims
    }

    /// Returns the number of dimensions indexed in internal nodes.
    pub fn num_index_dims(&self) -> i32 {
        self.config.num_index_dims
    }

    /// Returns the number of bytes per dimension value.
    pub fn bytes_per_dim(&self) -> i32 {
        self.config.bytes_per_dim
    }

    /// Builds a new [`PointTree`] cursor over this BKD tree.
    ///
    /// Equivalent to `BKDReader.getPointTree()`. The cursor owns fresh clones
    /// of the inner-nodes and leaf-data inputs, so it can be moved independently
    /// of the reader and several cursors can coexist over the same reader.
    ///
    /// # Errors
    ///
    /// Returns an error when the index inputs cannot be cloned or the root node
    /// data cannot be read.
    pub fn point_tree(&self) -> Result<Box<dyn PointTree>> {
        BKDPointTree::new(self).map(|tree| Box::new(tree) as Box<dyn PointTree>)
    }
}

/// `BKDReader` is itself a [`PointValues`]: the metadata accessors read the
/// cached header fields, and `intersect`/`estimate_*`/`visit_doc_values` are
/// inherited from the trait defaults, which walk the [`PointTree`] produced by
/// [`BKDReader::point_tree`]. This mirrors Java's `BKDReader extends
/// PointValues`, where only the accessors and `getPointTree` are overridden.
impl PointValues for BKDReader {
    /// `BKDReader` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.util.bkd.BKDReader",
        )
    }
    fn point_tree(&self) -> Result<Box<dyn PointTree>> {
        self.point_tree()
    }

    fn size(&self) -> Result<i64> {
        Ok(self.point_count)
    }

    fn doc_count(&self) -> Result<i32> {
        Ok(self.doc_count)
    }

    fn min_packed_value(&self) -> Result<Option<Vec<u8>>> {
        if self.point_count == 0 {
            Ok(None)
        } else {
            Ok(Some(self.min_packed_value.clone()))
        }
    }

    fn max_packed_value(&self) -> Result<Option<Vec<u8>>> {
        if self.point_count == 0 {
            Ok(None)
        } else {
            Ok(Some(self.max_packed_value.clone()))
        }
    }

    fn num_dimensions(&self) -> Result<i32> {
        Ok(self.config.num_dims)
    }

    fn num_index_dimensions(&self) -> Result<i32> {
        Ok(self.config.num_index_dims)
    }

    fn bytes_per_dimension(&self) -> Result<i32> {
        Ok(self.config.bytes_per_dim)
    }
}

// -----------------------------------------------------------------------------
// BKDPointTree — explicit-stack PointTree cursor
// -----------------------------------------------------------------------------

/// Explicit-stack cursor over a [`BKDReader`] BKD tree.
///
/// Equivalent to `BKDReader.BKDPointTree` (`BKDReader.java:198-998`), with its
/// layout: the per-level state (leaf-block file pointer, child positions,
/// split dimension, negative-delta flags, split value) lives in arrays sized
/// by the tree depth and allocated once, and one `min_packed_value` /
/// `max_packed_value` pair holds the current cell, narrowed in place by
/// `move_to_child`/`move_to_sibling` and restored from the saved
/// `bytesPerDim` bytes by `move_to_sibling`/`move_to_parent`
/// (`pushBoundsLeft`, `pushBoundsRight`, `popBounds`,
/// `BKDReader.java:405-500`). The full-subtree walks (`visit_doc_ids`,
/// `visit_doc_values`) push and pop without touching the bounds, as Java's
/// `addAll` and `visitLeavesOneByOne` do.
///
/// The cursor owns fresh clones of the inner-nodes and leaf-data inputs, so it
/// can be moved independently of the reader and several cursors can coexist.
/// `clone_tree` re-roots at the current node and copies that level's state,
/// as `BKDPointTree.clone()` does.
pub struct BKDPointTree {
    config: BKDConfig,
    version: i32,
    /// `leafNodeOffset`: the number of leaves; node IDs at or above it are
    /// leaves.
    num_leaves: i32,
    inner: Box<dyn IndexInput>,
    leaf: Box<dyn IndexInput>,
    /// `nodeID`: the node the cursor is on.
    node_id: i32,
    /// `nodeRoot`: the node this cursor was created on (at construction or by
    /// `clone_tree`), where `move_to_parent` and `move_to_sibling` stop.
    node_root: i32,
    /// `level`, 1-based so that `level - 1` needs no check.
    level: usize,
    /// `leafBlockFPStack`: the minimum (left-most) leaf block file pointer of
    /// each level; `tree_depth + 1` entries.
    leaf_block_fp_stack: Vec<i64>,
    /// `readNodeDataPositions`: where each level's left-child data starts in
    /// the inner-nodes index; `tree_depth + 1` entries.
    read_node_data_positions: Vec<i64>,
    /// `rightNodePositions`: where each level's right child starts in the
    /// inner-nodes index; `tree_depth` entries.
    right_node_positions: Vec<i64>,
    /// The split dimension of each level. Java keeps `splitDimsPos`, the
    /// dimension times `bytesPerDim`; the dimension is kept here and
    /// multiplied where Java uses the position, which reads the same bytes.
    split_dims: Vec<i32>,
    /// `negativeDeltas`: `[level * numIndexDims + dim]`, whether the last
    /// split on `dim` at or above `level` descended to the left.
    negative_deltas: Vec<bool>,
    /// `splitValuesStack`, packed: level `l` is
    /// `[l * packedIndexBytesLength, (l + 1) * packedIndexBytesLength)`.
    /// Java allocates the levels below the root lazily, by cloning the level
    /// above; they are allocated here at once, and each is overwritten from
    /// the level above before it is read, as Java's `arraycopy` does.
    split_values_stack: Vec<u8>,
    /// `minPackedValue`: the current cell's lower bound.
    min_packed_value: Vec<u8>,
    /// `maxPackedValue`: the current cell's upper bound.
    max_packed_value: Vec<u8>,
    /// `splitDimValueStack`, packed: level `l` is
    /// `[l * bytesPerDim, (l + 1) * bytesPerDim)`, the bound bytes the
    /// descent below level `l` overwrote.
    split_dim_value_stack: Vec<u8>,
    /// `size()` parameters.
    point_count: i64,
    last_leaf_node_point_count: i32,
    right_most_leaf_node: i32,
    is_tree_balanced: bool,
    /// The reused leaf scratch, shared with the trees cloned from this one;
    /// see [`LeafScratch`] and [`Self::take_scratch`]. `None` while a leaf
    /// visit has it out.
    scratch: Arc<Mutex<Option<LeafScratch>>>,
}

impl BKDPointTree {
    /// Creates a cursor rooted at the BKD tree's root node.
    ///
    /// Equivalent to the public-facing `BKDPointTree` constructor: the inner
    /// input is sought to the packed-index start, the state arrays are
    /// allocated, and `readNodeData(false)` reads the root (the root is
    /// treated as a right child for the leaf-block-FP delta, as in Java).
    fn new(reader: &BKDReader) -> Result<Self> {
        let config = reader.config.clone();
        let scratch = Arc::new(Mutex::new(Some(LeafScratch::new(&config))));
        let mut inner = reader.index_in.clone_input()?;
        let leaf = reader.data_in.clone_input()?;
        inner.seek(reader.index_start_pointer)?;
        let mut tree = Self::with_state(
            config,
            reader.version,
            reader.num_leaves,
            inner,
            leaf,
            reader.point_count,
            1,
            1,
            &reader.min_packed_value,
            &reader.max_packed_value,
            scratch,
            reader.is_tree_balanced,
        );
        // read root node
        tree.read_node_data(false)?;
        Ok(tree)
    }

    /// Allocates a cursor on `node_id` at `level`, with fresh state arrays.
    ///
    /// Equivalent to the private `BKDPointTree` constructor that both the
    /// public one and `clone()` delegate to (`BKDReader.java:287-339`).
    #[allow(clippy::too_many_arguments)]
    fn with_state(
        config: BKDConfig,
        version: i32,
        num_leaves: i32,
        inner: Box<dyn IndexInput>,
        leaf: Box<dyn IndexInput>,
        point_count: i64,
        node_id: i32,
        level: usize,
        min_packed_value: &[u8],
        max_packed_value: &[u8],
        scratch: Arc<Mutex<Option<LeafScratch>>>,
        is_tree_balanced: bool,
    ) -> Self {
        // `getTreeDepth(numLeaves)`: `MathUtil.log(numLeaves, 2) + 2`.
        let tree_depth = if num_leaves >= 1 {
            num_leaves.ilog2() as i32 + 2
        } else {
            2
        };
        let depth = tree_depth as usize;
        let right_most_leaf_node = (1i32 << (tree_depth - 1)) - 1;
        let last_leaf_node_point_count = if point_count == 0 {
            0
        } else {
            let r = (point_count % config.max_points_in_leaf_node as i64) as i32;
            if r == 0 {
                config.max_points_in_leaf_node
            } else {
                r
            }
        };
        let packed_index_bytes_length = config.packed_index_bytes_length() as usize;
        let num_index_dims = config.num_index_dims as usize;
        let bytes_per_dim = config.bytes_per_dim as usize;
        Self {
            version,
            num_leaves,
            inner,
            leaf,
            node_id,
            node_root: node_id,
            level,
            leaf_block_fp_stack: vec![0; depth + 1],
            read_node_data_positions: vec![0; depth + 1],
            right_node_positions: vec![0; depth],
            split_dims: vec![0; depth],
            negative_deltas: vec![false; num_index_dims * depth],
            split_values_stack: vec![0; packed_index_bytes_length * depth],
            min_packed_value: min_packed_value.to_vec(),
            max_packed_value: max_packed_value.to_vec(),
            split_dim_value_stack: vec![0; bytes_per_dim * depth],
            point_count,
            last_leaf_node_point_count,
            right_most_leaf_node,
            is_tree_balanced,
            scratch,
            config,
        }
    }

    /// `isLeafNode()`.
    #[inline]
    fn is_leaf(&self) -> bool {
        self.node_id >= self.num_leaves
    }

    /// `isLeftNode()`.
    #[inline]
    fn is_left_node(&self) -> bool {
        (self.node_id & 1) == 0
    }

    /// `isRootNode()`: the node this cursor was created on.
    #[inline]
    fn is_root_node(&self) -> bool {
        self.node_id == self.node_root
    }

    /// The split value of `level`, a slice of
    /// [`split_values_stack`](Self::split_values_stack).
    #[inline]
    fn split_value(&self, level: usize) -> &[u8] {
        let len = self.config.packed_index_bytes_length() as usize;
        &self.split_values_stack[level * len..(level + 1) * len]
    }

    /// `pushLeft()`: descends to the left child and reads its node data.
    fn push_left(&mut self) -> Result<()> {
        self.node_id *= 2;
        self.level += 1;
        self.read_node_data(true)
    }

    /// `pushRight()`: seeks the inner-nodes input to the right child's
    /// recorded position, descends to it and reads its node data.
    fn push_right(&mut self) -> Result<()> {
        let node_position = self.right_node_positions[self.level];
        debug_assert!(
            node_position >= self.inner.file_pointer()?,
            "nodePosition = {} < currentPosition={}",
            node_position,
            self.inner.file_pointer()?
        );
        self.inner.seek(node_position)?;
        self.node_id = 2 * self.node_id + 1;
        self.level += 1;
        self.read_node_data(false)
    }

    /// `pop()`: back to the parent, leaving the bounds as they are.
    fn pop(&mut self) {
        self.node_id /= 2;
        self.level -= 1;
    }

    /// `pushBoundsLeft()` (`BKDReader.java:405-427`): saves the current upper
    /// bound on this level's split dimension and replaces it with the split
    /// value, the left child's upper bound.
    fn push_bounds_left(&mut self) {
        let level = self.level;
        let bytes_per_dim = self.config.bytes_per_dim as usize;
        let split_dim_pos = self.split_dims[level] as usize * bytes_per_dim;
        let dim = split_dim_pos..split_dim_pos + bytes_per_dim;
        // save the dimension we are going to change
        self.split_dim_value_stack[level * bytes_per_dim..(level + 1) * bytes_per_dim]
            .copy_from_slice(&self.max_packed_value[dim.clone()]);
        debug_assert!(
            self.max_packed_value[dim.clone()] >= self.split_value(level)[dim.clone()],
            "config.bytesPerDim()={} splitDimPos={split_dim_pos} config.numIndexDims()={} config.numDims()={}",
            self.config.bytes_per_dim,
            self.config.num_index_dims,
            self.config.num_dims
        );
        // add the split dim value:
        let len = self.config.packed_index_bytes_length() as usize;
        let split_start = level * len + split_dim_pos;
        self.max_packed_value[dim]
            .copy_from_slice(&self.split_values_stack[split_start..split_start + bytes_per_dim]);
    }

    /// `pushBoundsRight()` (`BKDReader.java:435-456`): saves the current lower
    /// bound on this level's split dimension and replaces it with the split
    /// value, the right child's lower bound.
    fn push_bounds_right(&mut self) {
        let level = self.level;
        let bytes_per_dim = self.config.bytes_per_dim as usize;
        let split_dim_pos = self.split_dims[level] as usize * bytes_per_dim;
        let dim = split_dim_pos..split_dim_pos + bytes_per_dim;
        // save the dimension we are going to change
        self.split_dim_value_stack[level * bytes_per_dim..(level + 1) * bytes_per_dim]
            .copy_from_slice(&self.min_packed_value[dim.clone()]);
        debug_assert!(
            self.min_packed_value[dim.clone()] <= self.split_value(level)[dim.clone()],
            "config.bytesPerDim()={} splitDimPos={split_dim_pos} config.numIndexDims()={} config.numDims()={}",
            self.config.bytes_per_dim,
            self.config.num_index_dims,
            self.config.num_dims
        );
        // add the split dim value:
        let len = self.config.packed_index_bytes_length() as usize;
        let split_start = level * len + split_dim_pos;
        self.min_packed_value[dim]
            .copy_from_slice(&self.split_values_stack[split_start..split_start + bytes_per_dim]);
    }

    /// `popBounds(byte[])` (`BKDReader.java:486-490`): restores this level's
    /// split dimension of the upper bound (`max == true`) or of the lower
    /// bound from the bytes the descent saved.
    fn pop_bounds(&mut self, max: bool) {
        let level = self.level;
        let bytes_per_dim = self.config.bytes_per_dim as usize;
        let split_dim_pos = self.split_dims[level] as usize * bytes_per_dim;
        let saved = &self.split_dim_value_stack[level * bytes_per_dim..(level + 1) * bytes_per_dim];
        let packed_value = if max {
            &mut self.max_packed_value
        } else {
            &mut self.min_packed_value
        };
        packed_value[split_dim_pos..split_dim_pos + bytes_per_dim].copy_from_slice(saved);
    }

    /// Reads the node data of the node the cursor just moved to.
    ///
    /// Equivalent to `BKDPointTree.readNodeData(boolean)`
    /// (`BKDReader.java:688-748`): the leaf-block file pointer of every node,
    /// and for an inner node its negative-delta flags, split dimension, split
    /// value and child positions.
    fn read_node_data(&mut self, is_left: bool) -> Result<()> {
        let level = self.level;
        self.leaf_block_fp_stack[level] = self.leaf_block_fp_stack[level - 1];
        if !is_left {
            // read leaf block FP delta
            self.leaf_block_fp_stack[level] += self.inner.read_v_long()?;
        }

        if !self.is_leaf() {
            let num_index_dims = self.config.num_index_dims as usize;
            let bytes_per_dim = self.config.bytes_per_dim;
            let packed_index_bytes_length = self.config.packed_index_bytes_length();
            let len = packed_index_bytes_length as usize;
            self.negative_deltas.copy_within(
                (level - 1) * num_index_dims..level * num_index_dims,
                level * num_index_dims,
            );
            // `negativeDeltas[level * numIndexDims + splitDimsPos[level - 1] /
            // bytesPerDim] = isLeft`, set BEFORE the split code is read, so
            // that the delta below uses this node's flag. The parent's split
            // dimension is never negative here: a negative one comes only from
            // a corrupt code, which `readNodeData` of the parent refused.
            let parent_split_dim = self.split_dims[level - 1];
            if parent_split_dim >= 0 {
                self.negative_deltas[level * num_index_dims + parent_split_dim as usize] = is_left;
            }
            self.split_values_stack
                .copy_within((level - 1) * len..level * len, level * len);

            // read split dim, prefix, firstDiffByteDelta encoded as int:
            let code = self.inner.read_v_int()?;
            // `BKDWriter` packs the split dimension, the common-prefix length
            // and the first differing byte's delta into a single non-negative
            // int, `(firstDiffByteDelta * (1 + bytesPerDim) + prefix) *
            // numIndexDims + splitDim`, with `firstDiffByteDelta >= 0`,
            // `prefix` in `[0, bytesPerDim]` and `splitDim` in
            // `[0, numIndexDims)` (`BKDWriter.java:1195-1197`). A corrupt file
            // can still name a negative one, and Java checks nothing: it lets
            // `splitDim`, `splitDimsPos[level]` and `prefix` go negative and
            // `suffix` grow past `bytesPerDim`, then uses the result as an
            // array index (`BKDReader.java:718-733`). The arithmetic is
            // reproduced here in `i32`, exactly as Java does it, so that the
            // two implementations agree branch for branch:
            //
            // * `negativeDeltas[level * numIndexDims + splitDim]` never throws
            //   for a corrupt code. `splitDim` is `code % numIndexDims`, so it
            //   is greater than `-numIndexDims`, and `readNodeData` only runs
            //   for `level >= 1` (it reads `leafBlockFPStack[level - 1]`), so
            //   the index stays non-negative. Java simply reads a *previous
            //   level's* slot. That case is unreachable, though: whenever
            //   `splitDim < 0` the very next statement throws, see below.
            // * `splitValuesStack[level][startPos]` **does** throw, and it is
            //   the only place a corrupt code is refused. So the faithful
            //   condition is exactly `startPos` out of the packed index value,
            //   which is what is checked below and nothing more.
            // * `readBytes(splitValuesStack[level], startPos + 1, suffix - 1)`
            //   cannot add a refusal of its own: `startPos + suffix` is
            //   `(splitDim + 1) * bytesPerDim`, independent of `prefix`, and
            //   `splitDim <= numIndexDims - 1` always holds.
            //
            // The one corrupt code Java carries on with is therefore
            // `splitDim == 0` together with `prefix == 0`, which puts
            // `startPos` at `0`: Java wraps a negative `firstDiffByteDelta`
            // into a byte and continues with a nonsense split value. This port
            // does the same — `as u8` truncates exactly as Java's `(byte)`
            // cast does — and, because `splitDim` is `0` there, the
            // negative-delta slot it consults is the node's own. No
            // divergence: a file Java reads is read here, and a file Java
            // refuses is refused here.
            let split_dim = code % self.config.num_index_dims;
            // Java's `splitDimsPos[level]`, assigned before the suffix branch.
            self.split_dims[level] = split_dim;
            let code = code / self.config.num_index_dims;
            let prefix = code % (1 + bytes_per_dim);
            let suffix = bytes_per_dim - prefix;
            let dim_off = split_dim * bytes_per_dim;
            if suffix > 0 {
                let start = dim_off + prefix;
                // `splitValuesStack[level][startPos]` (`BKDReader.java:731-733`)
                // with no check of its own: a start outside the packed index
                // value raises `ArrayIndexOutOfBoundsException`. The
                // `negativeDeltas` read before it cannot fail first: it is
                // indexed `level * numIndexDims + splitDim` with `level >= 1`
                // and `|splitDim| < numIndexDims`.
                if start < 0 || start >= packed_index_bytes_length {
                    return Err(LuceneError::unchecked(
                        "java.lang.ArrayIndexOutOfBoundsException",
                        format!(
                            "Index {start} out of bounds for length {packed_index_bytes_length}"
                        ),
                    ));
                }
                // `start >= 0` forces `split_dim >= 0`: a negative `split_dim`
                // only arises from a negative code, which also makes `prefix`
                // non-positive, so `start` would be at most `-bytes_per_dim`.
                let start = start as usize;
                let split_dim = split_dim as usize;
                let mut first_diff = code / (1 + bytes_per_dim);
                if self.negative_deltas[level * num_index_dims + split_dim] {
                    first_diff = -first_diff;
                }
                let split_value = &mut self.split_values_stack[level * len..(level + 1) * len];
                let old_byte = split_value[start] as i32;
                split_value[start] = (old_byte + first_diff) as u8;
                if suffix > 1 {
                    self.inner
                        .read_bytes(Some(split_value), start + 1, suffix as usize - 1)?;
                }
            } else {
                // our split value is == last split value in this dim, which
                // can happen when there are many duplicate values
            }

            let left_num_bytes = if self.node_id * 2 < self.num_leaves {
                self.inner.read_v_int()? as i64
            } else {
                0
            };
            let position = self.inner.file_pointer()?;
            self.right_node_positions[level] = position + left_num_bytes;
            self.read_node_data_positions[level] = position;
        }
        Ok(())
    }

    /// Equivalent to the assertion helper `BKDPointTree.getNumLeavesSlow(int)`
    /// (`BKDReader.java:676-686`).
    fn get_num_leaves_slow(&self, node: i32) -> i32 {
        if node >= 2 * self.num_leaves {
            0
        } else if node >= self.num_leaves {
            1
        } else {
            let left_count = self.get_num_leaves_slow(node * 2);
            let right_count = self.get_num_leaves_slow(node * 2 + 1);
            left_count + right_count
        }
    }

    /// `resetNodeDataPosition()`: seeks the inner-nodes input back to where
    /// the current level's left-child data starts.
    fn reset_node_data_position(&mut self) -> Result<()> {
        // move position of the inner nodes index to visit the first child
        let pos = self.read_node_data_positions[self.level];
        debug_assert!(pos <= self.inner.file_pointer()?);
        self.inner.seek(pos)
    }

    /// `getLeafBlockFP()`: only valid after `push_left` or `push_right`, not
    /// `pop`.
    fn leaf_block_fp(&self) -> i64 {
        debug_assert!(self.is_leaf(), "nodeID={} is not a leaf", self.node_id);
        self.leaf_block_fp_stack[self.level]
    }

    /// Takes the shared leaf scratch out for one leaf visit, so that no lock
    /// is held while the visitor runs.
    ///
    /// Java shares `scratchIterator`, `commonPrefixLengths`,
    /// `scratchDataPackedValue` and the two bound arrays between a tree and
    /// its clones (`BKDReader.java:233-260,342-360`) without any lock, so a
    /// visitor that walks a clone from inside a callback runs in Java. Holding
    /// a lock across the callbacks would deadlock that visitor here; taking the
    /// scratch out instead keeps it working.
    ///
    /// Divergence (Rust aliasing rules): in Java such a re-entrant walk writes
    /// into the very arrays the outer leaf is still reading. Safe Rust cannot
    /// alias them, so a walk that finds the scratch already taken decodes
    /// into a fresh [`LeafScratch`] (allocated as the constructor does) and
    /// the outer leaf keeps its own contents. A walk that does not re-enter —
    /// every walk Lucene itself makes — sees exactly Java's reused arrays.
    fn take_scratch(&self) -> LeafScratch {
        self.scratch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            .unwrap_or_else(|| LeafScratch::new(&self.config))
    }

    /// Puts the leaf scratch back after a leaf visit, whatever its outcome;
    /// see [`Self::take_scratch`].
    fn restore_scratch(&self, scratch: LeafScratch) {
        *self
            .scratch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(scratch);
    }

    /// Recursive bulk-accept walk: visits every doc ID below the current node.
    ///
    /// Equivalent to Java's `BKDPointTree.addAll` (`BKDReader.java:592-616`).
    /// `grow` is called **once** with the subtree size before any leaf is read
    /// (when `grown == false`), then `grown = true` is propagated so leaves do
    /// not grow again; each leaf hands its doc IDs to the visitor through
    /// `DocIdsWriter.readInts(IndexInput, int, IntersectVisitor, int[])`
    /// (`DocIdsWriter.java:443-475`), whose callback depends on the leaf's
    /// encoding: `visit(DocIdSetIterator)` for continuous and bit-set leaves,
    /// `visit(int)` per document for legacy delta-vint leaves, and
    /// `visit(IntsRef)` for the others.
    fn add_all(&mut self, grown: bool, visitor: &mut dyn IntersectVisitor) -> Result<()> {
        let mut grown = grown;
        if !grown {
            let size = self.size()?;
            if size <= i32::MAX as i64 {
                visitor.grow(size as i32)?;
                grown = true;
            }
        }
        if self.is_leaf() {
            // Leaf node
            let block_fp = self.leaf_block_fp();
            self.leaf.seek(block_fp)?;
            // How many points are stored in this leaf cell:
            let count = self.leaf.read_v_int()?;
            // No need to call grow(), it has been called up-front. Borrow
            // `scratchIterator.docIDs` as decoding buffer.
            let mut scratch = self.take_scratch();
            let result = DocIdsWriter::read_doc_ids_visitor(
                self.leaf.as_mut(),
                count,
                visitor,
                &mut scratch.doc_ids,
                self.version,
            );
            self.restore_scratch(scratch);
            result?;
        } else {
            self.push_left()?;
            self.add_all(grown, visitor)?;
            self.pop();
            self.push_right()?;
            self.add_all(grown, visitor)?;
            self.pop();
        }
        Ok(())
    }

    /// Recursive per-value walk: visits every doc ID and packed value below the
    /// current node. Equivalent to Java's `BKDPointTree.visitLeavesOneByOne`.
    fn visit_leaves_one_by_one(&mut self, visitor: &mut dyn IntersectVisitor) -> Result<()> {
        if self.is_leaf() {
            // Leaf node
            let block_fp = self.leaf_block_fp();
            let mut scratch = self.take_scratch();
            let result = BKDReader::visit_leaf(
                &mut self.leaf,
                &self.config,
                self.version,
                block_fp,
                visitor,
                &mut scratch,
            );
            self.restore_scratch(scratch);
            result?;
        } else {
            self.push_left()?;
            self.visit_leaves_one_by_one(visitor)?;
            self.pop();
            self.push_right()?;
            self.visit_leaves_one_by_one(visitor)?;
            self.pop();
        }
        Ok(())
    }
}

impl PointTree for BKDPointTree {
    /// `BKDReader.BKDPointTree.toString()` (`BKDReader.java:995-998`):
    /// `"nodeID=" + nodeID`, the node the cursor is on.
    fn java_to_string(&self) -> String {
        format!("nodeID={}", self.node_id)
    }

    /// Equivalent to `BKDPointTree.clone()` (`BKDReader.java:342-376`): a tree
    /// rooted at the current node, over fresh clones of both inputs, sharing
    /// the leaf scratch, with the current level's leaf-block file pointer and,
    /// for an inner node, its child positions, split value, negative-delta
    /// flags and split dimension.
    fn clone_tree(&self) -> Result<Box<dyn PointTree>> {
        let inner = self
            .inner
            .clone_input()
            .expect("INVARIANT: cloning a readable index input does not fail");
        let leaf = self
            .leaf
            .clone_input()
            .expect("INVARIANT: cloning a readable index input does not fail");
        let level = self.level;
        let mut index = Self::with_state(
            self.config.clone(),
            self.version,
            self.num_leaves,
            inner,
            leaf,
            self.point_count,
            self.node_id,
            level,
            &self.min_packed_value,
            &self.max_packed_value,
            Arc::clone(&self.scratch),
            self.is_tree_balanced,
        );
        index.leaf_block_fp_stack[level] = self.leaf_block_fp_stack[level];
        if !self.is_leaf() {
            // copy node data
            let num_index_dims = self.config.num_index_dims as usize;
            let len = self.config.packed_index_bytes_length() as usize;
            index.right_node_positions[level] = self.right_node_positions[level];
            index.read_node_data_positions[level] = self.read_node_data_positions[level];
            index.split_values_stack[level * len..(level + 1) * len]
                .copy_from_slice(self.split_value(level));
            index.negative_deltas[level * num_index_dims..(level + 1) * num_index_dims]
                .copy_from_slice(
                    &self.negative_deltas[level * num_index_dims..(level + 1) * num_index_dims],
                );
            index.split_dims[level] = self.split_dims[level];
        }
        Ok(Box::new(index))
    }

    fn move_to_child(&mut self) -> Result<bool> {
        if self.is_leaf() {
            return Ok(false);
        }
        self.reset_node_data_position()?;
        self.push_bounds_left();
        self.push_left()?;
        Ok(true)
    }

    fn move_to_sibling(&mut self) -> Result<bool> {
        if !self.is_left_node() || self.is_root_node() {
            return Ok(false);
        }
        self.pop();
        self.pop_bounds(true);
        self.push_bounds_right();
        self.push_right()?;
        // Java's `nodeExists()`: `nodeID - leafNodeOffset < leafNodeOffset`.
        debug_assert!(self.node_id - self.num_leaves < self.num_leaves);
        Ok(true)
    }

    fn move_to_parent(&mut self) -> Result<bool> {
        if self.is_root_node() {
            return Ok(false);
        }
        let max = self.is_left_node();
        self.pop();
        self.pop_bounds(max);
        Ok(true)
    }

    fn min_packed_value(&self) -> Result<&[u8]> {
        Ok(&self.min_packed_value)
    }

    fn max_packed_value(&self) -> Result<&[u8]> {
        Ok(&self.max_packed_value)
    }

    fn size(&self) -> Result<i64> {
        let mut left_most = self.node_id;
        while left_most < self.num_leaves {
            left_most *= 2;
        }
        let mut right_most = self.node_id;
        while right_most < self.num_leaves {
            right_most = right_most * 2 + 1;
        }
        let num_leaves = if right_most >= left_most {
            right_most - left_most + 1
        } else {
            right_most - left_most + 1 + self.num_leaves
        };
        debug_assert!(
            num_leaves == self.get_num_leaves_slow(self.node_id),
            "{num_leaves} {}",
            self.get_num_leaves_slow(self.node_id)
        );
        if self.is_tree_balanced {
            return size_from_balanced_tree(
                left_most,
                right_most,
                self.num_leaves,
                self.point_count,
                self.config.max_points_in_leaf_node,
            );
        }
        if right_most == self.right_most_leaf_node {
            Ok(
                (num_leaves as i64 - 1) * self.config.max_points_in_leaf_node as i64
                    + self.last_leaf_node_point_count as i64,
            )
        } else {
            Ok(num_leaves as i64 * self.config.max_points_in_leaf_node as i64)
        }
    }

    fn visit_doc_ids(&mut self, visitor: &mut dyn IntersectVisitor) -> Result<()> {
        self.reset_node_data_position()?;
        self.add_all(false, visitor)
    }

    fn visit_doc_values(&mut self, visitor: &mut dyn IntersectVisitor) -> Result<()> {
        self.reset_node_data_position()?;
        self.visit_leaves_one_by_one(visitor)
    }
}

/// Size of a subtree in a legacy (pre-8.6) balanced BKD tree.
///
/// Equivalent to `BKDPointTree.sizeFromBalancedTree` (`BKDReader.java:554-571`).
/// Only reachable when `version < VERSION_META_FILE` and `num_leaves != 1`; for
/// current indices the tree is always unbalanced and this is never called.
///
/// # Errors
///
/// [`LuceneErrorKind::Arithmetic`] `"integer overflow"` when the points to
/// distribute between the leaves do not fit an `int`, Java's
/// `Math.toIntExact` (`BKDReader.java:556-557`).
fn size_from_balanced_tree(
    left_most_leaf_node: i32,
    right_most_leaf_node: i32,
    leaf_node_offset: i32,
    point_count: i64,
    max_points_in_leaf_node: i32,
) -> Result<i64> {
    // number of points that need to be distributed between leaves, one per leaf
    let extra_points = crate::error::to_int_exact(
        max_points_in_leaf_node as i64 * leaf_node_offset as i64 - point_count,
    )?;
    debug_assert!(
        extra_points < leaf_node_offset,
        "point excess should be lower than leafNodeOffset"
    );
    let node_offset = leaf_node_offset - extra_points;
    let mut count: i64 = 0;
    for node in left_most_leaf_node..=right_most_leaf_node {
        if balance_tree_node_position(0, leaf_node_offset, node - leaf_node_offset, 0, 0)
            < node_offset
        {
            count += max_points_in_leaf_node as i64;
        } else {
            count += max_points_in_leaf_node as i64 - 1;
        }
    }
    Ok(count)
}

/// Recursive helper for [`size_from_balanced_tree`].
fn balance_tree_node_position(
    min_node: i32,
    max_node: i32,
    node: i32,
    position: i32,
    level: i32,
) -> i32 {
    if max_node - min_node == 1 {
        return position;
    }
    let mid = ((min_node.wrapping_add(max_node).wrapping_add(1)) as u32 >> 1) as i32;
    if mid > node {
        balance_tree_node_position(min_node, mid, node, position, level + 1)
    } else {
        balance_tree_node_position(mid, max_node, node, position + (1 << level), level + 1)
    }
}

/// The scratch arrays a `BKDPointTree` allocates once and reuses for every
/// leaf it visits, shared with the trees `clone()` makes of it
/// (`BKDReader.java:233-260,342-360`): `scratchIterator.docIDs`
/// (`int[maxPointsInLeafNode]`), `commonPrefixLengths` (`int[numDims]`),
/// `scratchDataPackedValue` (`byte[packedBytesLength]`) and the two
/// `byte[packedIndexBytesLength]` bounds. What a leaf does not overwrite
/// keeps the previous leaf's contents, as in Java.
pub(crate) struct LeafScratch {
    doc_ids: Vec<i32>,
    common_prefix_lengths: Vec<i32>,
    data_packed: Vec<u8>,
    min_packed: Vec<u8>,
    max_packed: Vec<u8>,
}

impl LeafScratch {
    fn new(config: &BKDConfig) -> Self {
        Self {
            doc_ids: vec![0; config.max_points_in_leaf_node.max(0) as usize],
            common_prefix_lengths: vec![0; config.num_dims.max(0) as usize],
            data_packed: vec![0; config.packed_bytes_length().max(0) as usize],
            min_packed: vec![0; config.packed_index_bytes_length().max(0) as usize],
            max_packed: vec![0; config.packed_index_bytes_length().max(0) as usize],
        }
    }
}

/// Java's `array[index] = value` on a `byte[]`.
fn byte_array_store(array: &mut [u8], index: i32, value: u8) -> Result<()> {
    match usize::try_from(index).ok().and_then(|i| array.get_mut(i)) {
        Some(slot) => {
            *slot = value;
            Ok(())
        }
        None => Err(array_index_out_of_bounds(i64::from(index), array.len())),
    }
}

/// `scratchIntsRef.ints = scratchIterator.docIDs; scratchIntsRef.length =
/// count; visitor.visit(scratchIntsRef)` (`BKDReader.java:793-795`).
///
/// **Divergence from Lucene 10.6.1.** Java's `IntsRef` takes any `int`
/// length; this port's `usize` length cannot carry a negative one, which
/// reaches the visitor as an empty reference, and a length past the array is
/// handed over as the whole array followed by the
/// `ArrayIndexOutOfBoundsException` the default `visit(IntsRef)` loop throws
/// at that index.
fn visit_scratch_ints_ref(
    visitor: &mut dyn IntersectVisitor,
    doc_ids: &[i32],
    count: i32,
) -> Result<()> {
    let length = count.max(0) as usize;
    if length > doc_ids.len() {
        visitor.visit_ints_ref(&IntsRef::with_offset_length(
            doc_ids.to_vec(),
            0,
            doc_ids.len(),
        ))?;
        return Err(array_index_out_of_bounds(
            doc_ids.len() as i64,
            doc_ids.len(),
        ));
    }
    visitor.visit_ints_ref(&IntsRef::with_offset_length(doc_ids.to_vec(), 0, length))
}

/// Reads the common prefix of every dimension of a leaf.
///
/// Equivalent to `BKDReader.readCommonPrefixes` (`BKDReader.java:983-993`):
/// each prefix is stored unchecked, and a positive one reads that many bytes
/// at its dimension's offset.
fn read_common_prefixes(
    in_: &mut dyn IndexInput,
    common_prefix_lengths: &mut [i32],
    scratch_packed: &mut [u8],
    config: &BKDConfig,
) -> Result<()> {
    for dim in 0..config.num_dims {
        let prefix = in_.read_v_int()?;
        int_array_store(common_prefix_lengths, dim, prefix)?;
        if prefix > 0 {
            crate::store::read_bytes_java(
                in_,
                scratch_packed,
                dim.wrapping_mul(config.bytes_per_dim),
                prefix,
            )?;
        }
    }
    Ok(())
}

/// Equivalent to `BKDReader.readCompressedDim` (`BKDReader.java:973-981`).
fn read_compressed_dim(in_: &mut dyn IndexInput, version: i32, config: &BKDConfig) -> Result<i8> {
    let compressed_dim = in_.read_byte()? as i8;
    if compressed_dim < -2
        || i32::from(compressed_dim) >= config.num_dims
        || (version < VERSION_LOW_CARDINALITY_LEAVES && compressed_dim == -2)
    {
        return Err(LuceneError::corrupt_index(
            format!("Got compressedDim={compressed_dim}"),
            in_.to_java_string(),
        ));
    }
    Ok(compressed_dim)
}

/// Reads the leaf's actual value bounds, one min/max pair per index dimension,
/// skipping the common prefix of each dimension.
///
/// Equivalent to `BKDReader.readMinMax` (`BKDReader.java:885-895`): the
/// lengths `bytesPerDim - prefix` are Java `int`s, negative after a corrupt
/// prefix, and go to the input as they are.
fn read_min_max(
    in_: &mut dyn IndexInput,
    config: &BKDConfig,
    common_prefix_lengths: &[i32],
    min_packed: &mut [u8],
    max_packed: &mut [u8],
) -> Result<()> {
    for dim in 0..config.num_index_dims {
        let prefix = int_array_load(common_prefix_lengths, dim)?;
        let off = dim.wrapping_mul(config.bytes_per_dim).wrapping_add(prefix);
        let len = config.bytes_per_dim.wrapping_sub(prefix);
        crate::store::read_bytes_java(in_, min_packed, off, len)?;
        crate::store::read_bytes_java(in_, max_packed, off, len)?;
    }
    Ok(())
}

/// Reads the suffix of every dimension of one value.
fn read_suffixes(
    in_: &mut dyn IndexInput,
    config: &BKDConfig,
    common_prefix_lengths: &[i32],
    scratch_packed: &mut [u8],
) -> Result<()> {
    for dim in 0..config.num_dims {
        let prefix = int_array_load(common_prefix_lengths, dim)?;
        crate::store::read_bytes_java(
            in_,
            scratch_packed,
            dim.wrapping_mul(config.bytes_per_dim).wrapping_add(prefix),
            config.bytes_per_dim.wrapping_sub(prefix),
        )?;
    }
    Ok(())
}

/// Equivalent to `BKDReader.visitUniqueRawDocValues` (`BKDReader.java:897-905`):
/// one bulk `visit(DocIdSetIterator, byte[])` over the first `count` doc IDs.
fn visit_unique_raw_doc_values(
    scratch_packed: &[u8],
    doc_ids: &[i32],
    count: i32,
    visitor: &mut dyn IntersectVisitor,
) -> Result<()> {
    let mut iter = BkdReaderDocIdSetIterator::new(doc_ids);
    iter.reset(0, count);
    visitor.visit_iterator_with_value(&mut iter, scratch_packed)
}

/// Equivalent to `BKDReader.visitSparseRawDocValues` (`BKDReader.java:898-924`):
/// each run's length is read unchecked and handed to the reused scratch
/// iterator, so a run past the block visits stale doc IDs or walks off the
/// array, and the trailing check reports a total that does not add up.
fn visit_sparse_doc_values(
    in_: &mut dyn IndexInput,
    config: &BKDConfig,
    common_prefix_lengths: &[i32],
    scratch_packed: &mut [u8],
    doc_ids: &[i32],
    count: i32,
    visitor: &mut dyn IntersectVisitor,
) -> Result<()> {
    let mut i: i32 = 0;
    while i < count {
        let length = in_.read_v_int()?;
        read_suffixes(in_, config, common_prefix_lengths, scratch_packed)?;
        let mut scratch_iterator = BkdReaderDocIdSetIterator::new(doc_ids);
        scratch_iterator.reset(i, length);
        visitor.visit_iterator_with_value(&mut scratch_iterator, scratch_packed)?;
        i = i.wrapping_add(length);
    }
    if i != count {
        return Err(LuceneError::corrupt_index(
            format!("Sub blocks do not add up to the expected count: {count} != {i}"),
            in_.to_java_string(),
        ));
    }
    Ok(())
}

/// Equivalent to `BKDReader.visitCompressedDocValues` (`BKDReader.java:907-970`):
/// the byte at `compressedByteOffset` is run-length compressed, the other
/// suffix bytes are stored verbatim. The offset and the incremented prefix are
/// Java `int`s taken unchecked, and every doc ID is read from the reused
/// scratch array at `i + j`.
#[allow(clippy::too_many_arguments)]
fn visit_compressed_doc_values(
    in_: &mut dyn IndexInput,
    config: &BKDConfig,
    common_prefix_lengths: &mut [i32],
    scratch_packed: &mut [u8],
    doc_ids: &[i32],
    count: i32,
    visitor: &mut dyn IntersectVisitor,
    compressed_dim: i32,
) -> Result<()> {
    let compressed_prefix = int_array_load(common_prefix_lengths, compressed_dim)?;
    let compressed_byte_offset = compressed_dim
        .wrapping_mul(config.bytes_per_dim)
        .wrapping_add(compressed_prefix);
    int_array_store(
        common_prefix_lengths,
        compressed_dim,
        compressed_prefix.wrapping_add(1),
    )?;
    let mut i: i32 = 0;
    while i < count {
        let byte = in_.read_byte()?;
        byte_array_store(scratch_packed, compressed_byte_offset, byte)?;
        let run_len = i32::from(in_.read_byte()?);
        for j in 0..run_len {
            read_suffixes(in_, config, common_prefix_lengths, scratch_packed)?;
            let doc = int_array_load(doc_ids, i.wrapping_add(j))?;
            visitor.visit_with_value(doc, scratch_packed)?;
        }
        i = i.wrapping_add(run_len);
    }
    if i != count {
        return Err(LuceneError::corrupt_index(
            format!("Sub blocks do not add up to the expected count: {count} != {i}"),
            in_.to_java_string(),
        ));
    }
    Ok(())
}

// -----------------------------------------------------------------------------
// The point buffer `build` reorders
// -----------------------------------------------------------------------------

/// The read side of the two point buffers the `build` methods write: the
/// [`HeapPointWriter`] of the offline path and the [`MutablePointTree`] of the
/// in-memory `writeField` path.
///
/// Java reads the two through their own types in each `build`
/// (`BKDWriter.java:1641`, `:1922`). This port shares the helpers both builds
/// use — the common prefix, the exact bounds and the leaf cardinality — over
/// this trait. The reordering itself is not shared: the `MutablePointTree`
/// build sorts and partitions with [`MutablePointTreeReaderUtils`], as Java
/// does, and the offline build with [`BKDRadixSelector`].
///
/// Every method is the direct equivalent of a `MutablePointTree` method, which
/// is the narrower of the two Java interfaces.
trait BuildPoints {
    /// The `k`-th byte of the packed value of point `i`.
    fn byte_at(&self, i: usize, k: usize) -> u8;

    /// The doc ID of point `i`.
    fn doc_id(&self, i: usize) -> i32;

    /// Copies the whole packed value of point `i` into `dst`.
    fn copy_packed_value(&self, i: usize, dst: &mut [u8]);
}

impl BuildPoints for HeapPointWriter {
    fn byte_at(&self, i: usize, k: usize) -> u8 {
        HeapPointWriter::byte_at(self, i, k)
    }

    fn doc_id(&self, i: usize) -> i32 {
        HeapPointWriter::doc_id(self, i)
    }

    fn copy_packed_value(&self, i: usize, dst: &mut [u8]) {
        HeapPointWriter::copy_packed_value(self, i, dst)
    }
}

/// Adapts a [`MutablePointTree`] to the shared [`BuildPoints`] helpers of
/// [`BKDWriter::build_mutable`], which reorders `tree` itself through
/// [`MutablePointTreeReaderUtils`].
///
/// The tree is reordered **in place**, which is the whole point of Java's
/// `writeField` fast path: no copy of the indexing buffer is made and no
/// temporary file is written.
struct MutableTreePoints<'a> {
    tree: &'a mut dyn MutablePointTree,
}

impl BuildPoints for MutableTreePoints<'_> {
    fn byte_at(&self, i: usize, k: usize) -> u8 {
        self.tree.byte_at(i as i32, k as i32)
    }

    fn doc_id(&self, i: usize) -> i32 {
        self.tree.doc_id(i as i32)
    }

    fn copy_packed_value(&self, i: usize, dst: &mut [u8]) {
        let value = self.tree.value(i as i32);
        dst[..value.len()].copy_from_slice(&value);
    }
}

// -----------------------------------------------------------------------------
// BKDWriter
// -----------------------------------------------------------------------------

/// Builds and writes a block KD-tree.
///
/// Equivalent to `org.apache.lucene.util.bkd.BKDWriter`.
#[allow(dead_code)]
pub struct BKDWriter {
    max_doc: i32,
    /// The caller's directory behind a [`TrackingDirectoryWrapper`], as
    /// `this.tempDir = new TrackingDirectoryWrapper(tempDir)`
    /// (`BKDWriter.java:173`): every temporary file this writer and its
    /// `BKDRadixSelector` create is recorded, so a failed `finish` can delete
    /// them all and `verifyChecksum` can tell a temporary file it made.
    tracking_dir: Arc<TrackingDirectoryWrapper>,
    /// [`Self::tracking_dir`] as the `Directory` the point writers take.
    temp_dir: Arc<dyn Directory>,
    temp_prefix: String,
    config: BKDConfig,
    /// `ArrayUtil.getUnsignedComparator(config.bytesPerDim())`
    /// (`BKDWriter.java:103, 181`).
    comparator: ByteArrayComparator,
    max_mb_sort_in_heap: f64,
    total_point_count: i64,
    version: i32,
    point_writer: Option<Box<dyn PointWriter>>,
    temp_input_name: Option<String>,
    max_points_sort_in_heap: usize,
    min_packed_value: Vec<u8>,
    max_packed_value: Vec<u8>,
    common_prefix_lengths: Vec<usize>,
    scratch: Vec<u8>,
    scratch_diff: Vec<u8>,
    docs_seen: DocsSeen,
    point_count: i64,
    finished: bool,
    /// The override of `split` a subclass installs, `None` for `BKDWriter`'s
    /// own choice of the widest dimension; see [`BKDSplitOverride`].
    split_override: Option<BKDSplitOverride>,
}

/// A replacement for `BKDWriter.split(byte[] minPackedValue, byte[]
/// maxPackedValue, int[] parentSplits)` (`BKDWriter.java:1592`): it receives
/// the cell bounds, the per-dimension split counts and the writer's
/// [`BKDConfig`], and returns the dimension to split on.
///
/// Java overrides the `protected` method in a subclass —
/// `RandomCodec.RandomlySplittingBKDWriter` of `lucene/test-framework` is the
/// one Lucene ships; a Rust struct has no subclass, so the overriding body is
/// installed on the writer with [`BKDWriter::set_split_override`].
pub type BKDSplitOverride = Box<dyn FnMut(&[u8], &[u8], &[i32], &BKDConfig) -> usize + Send>;

impl BKDWriter {
    /// Minimum supported BKD format version, written by Lucene 7.0.
    ///
    /// Mirrors the `BKDWriter` version constants of Lucene Core 10.6.1. Every
    /// value is re-exported from the single module-level definition so the two
    /// views can never drift apart.
    pub const VERSION_START: i32 = self::VERSION_START;

    /// Version that introduced storing the actual min/max bounds in leaf blocks.
    pub const VERSION_LEAF_STORES_BOUNDS: i32 = self::VERSION_LEAF_STORES_BOUNDS;

    /// Version that introduced indexing only a prefix of the data dimensions.
    pub const VERSION_SELECTIVE_INDEXING: i32 = self::VERSION_SELECTIVE_INDEXING;

    /// Version that introduced the low-cardinality leaf block encoding.
    pub const VERSION_LOW_CARDINALITY_LEAVES: i32 = self::VERSION_LOW_CARDINALITY_LEAVES;

    /// Version that introduced the separate meta file.
    pub const VERSION_META_FILE: i32 = self::VERSION_META_FILE;

    /// Version that introduced vectorized BPV_24 and BPV_21 doc-id encodings.
    pub const VERSION_VECTORIZE_BPV24_AND_INTRODUCE_BPV21: i32 =
        self::VERSION_VECTORIZE_BPV24_AND_INTRODUCE_BPV21;

    /// Current format version used by this implementation.
    pub const VERSION_CURRENT: i32 = self::VERSION_CURRENT;

    /// Checks the two constructor parameters Lucene validates before anything
    /// else.
    ///
    /// Equivalent to `BKDWriter.verifyParams(double, long)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when the heap budget is
    /// negative or the point count is.
    fn verify_params(max_mb_sort_in_heap: f64, total_point_count: i64) -> Result<()> {
        if max_mb_sort_in_heap < 0.0 {
            return Err(LuceneError::illegal_argument(format!(
                "maxMBSortInHeap must be >= 0.0 (got: {max_mb_sort_in_heap})"
            )));
        }
        if total_point_count < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "totalPointCount must be >=0 (got: {total_point_count})"
            )));
        }
        Ok(())
    }

    /// Checks that a packed value falls inside a leaf cell's bounds.
    ///
    /// Equivalent to `BKDWriter.valueInBounds(BKDConfig, BytesRef, byte[], byte[])`,
    /// which Lucene calls only from an assertion: a value outside the cell that
    /// claims to hold it is a writer bug, and it would make the tree unsearchable.
    fn value_in_bounds(
        config: &BKDConfig,
        packed_value: &[u8],
        min_packed_value: &[u8],
        max_packed_value: &[u8],
    ) -> bool {
        let bytes_per_dim = config.bytes_per_dim as usize;
        for dim in 0..config.num_index_dims as usize {
            let offset = bytes_per_dim * dim;
            let value = &packed_value[offset..offset + bytes_per_dim];
            if value < &min_packed_value[offset..offset + bytes_per_dim]
                || value > &max_packed_value[offset..offset + bytes_per_dim]
            {
                return false;
            }
        }
        true
    }

    /// Checks that a value follows its predecessor in the sorted dimension,
    /// then in the data dimensions, then by document id, and makes it the new
    /// predecessor.
    ///
    /// Equivalent to `BKDWriter.valueInOrder(BKDConfig, long, int, byte[], byte[], int, int, int)`
    /// (`BKDWriter.java:2196-2249`), which Lucene calls only from an assertion:
    /// it throws an `AssertionError` naming the broken order, and otherwise
    /// copies `packedValue` into `lastPackedValue` and returns `true`.
    ///
    /// # Panics
    ///
    /// With Java's `AssertionError` message, when the value is out of order.
    #[allow(clippy::too_many_arguments)]
    fn value_in_order(
        config: &BKDConfig,
        ord: i64,
        sorted_dim: usize,
        last_packed_value: &mut [u8],
        packed_value: &[u8],
        packed_value_offset: usize,
        doc: i32,
        last_doc: i32,
    ) -> bool {
        let bytes_per_dim = config.bytes_per_dim as usize;
        let packed_len = config.packed_bytes_length() as usize;
        let dim_offset = sorted_dim * bytes_per_dim;
        if ord > 0 {
            let current_value = || {
                BytesRef::new(
                    packed_value[packed_value_offset..packed_value_offset + packed_len].to_vec(),
                )
            };
            let last = &last_packed_value[dim_offset..dim_offset + bytes_per_dim];
            let current = &packed_value[packed_value_offset + dim_offset
                ..packed_value_offset + dim_offset + bytes_per_dim];
            let mut cmp = last.cmp(current);
            if cmp == std::cmp::Ordering::Greater {
                panic!(
                    "values out of order: last value={} current value={} ord={ord}",
                    BytesRef::new(last_packed_value.to_vec()),
                    current_value()
                );
            }
            if cmp == std::cmp::Ordering::Equal && config.num_dims > config.num_index_dims {
                let index_len = config.packed_index_bytes_length() as usize;
                cmp = last_packed_value[index_len..packed_len].cmp(
                    &packed_value
                        [packed_value_offset + index_len..packed_value_offset + packed_len],
                );
                if cmp == std::cmp::Ordering::Greater {
                    panic!(
                        "data values out of order: last value={} current value={} ord={ord}",
                        BytesRef::new(last_packed_value.to_vec()),
                        current_value()
                    );
                }
            }
            if cmp == std::cmp::Ordering::Equal && doc < last_doc {
                panic!("docs out of order: last doc={last_doc} current doc={doc} ord={ord}");
            }
        }
        last_packed_value[..packed_len]
            .copy_from_slice(&packed_value[packed_value_offset..packed_value_offset + packed_len]);
        true
    }

    /// Checks a whole leaf block: every value in order, and every value inside
    /// the cell.
    ///
    /// Equivalent to `BKDWriter.valuesInOrderAndBounds(BKDConfig, int, int, byte[], byte[], IntFunction, int[], int)`
    /// (`BKDWriter.java:2163-2193`), which Lucene calls only from an assertion
    /// and which asserts each condition itself, then returns `true`.
    #[allow(clippy::too_many_arguments)]
    fn values_in_order_and_bounds(
        config: &BKDConfig,
        count: usize,
        sorted_dim: usize,
        min_packed_value: &[u8],
        max_packed_value: &[u8],
        values: impl Fn(usize) -> Vec<u8>,
        docs: &[i32],
        docs_offset: usize,
    ) -> bool {
        let packed_len = config.packed_bytes_length() as usize;
        let mut last_packed_value = vec![0u8; packed_len];
        let mut last_doc = -1i32;
        for i in 0..count {
            let packed_value = values(i);
            debug_assert!(packed_value.len() == packed_len);
            debug_assert!(Self::value_in_order(
                config,
                i as i64,
                sorted_dim,
                &mut last_packed_value,
                &packed_value,
                0,
                docs[docs_offset + i],
                last_doc,
            ));
            last_doc = docs[docs_offset + i];

            // Make sure this value does in fact fall within this leaf cell:
            debug_assert!(Self::value_in_bounds(
                config,
                &packed_value,
                min_packed_value,
                max_packed_value
            ));
        }
        true
    }

    /// Creates a writer using [`Self::VERSION_CURRENT`].
    pub fn new_default(
        max_doc: i32,
        temp_dir: Arc<dyn Directory>,
        temp_prefix: &str,
        config: BKDConfig,
        max_mb_sort_in_heap: f64,
        total_point_count: i64,
    ) -> Result<Self> {
        Self::new(
            max_doc,
            temp_dir,
            temp_prefix,
            config,
            max_mb_sort_in_heap,
            total_point_count,
            VERSION_CURRENT,
        )
    }

    /// Creates a writer with an explicit format version.
    ///
    /// `temp_dir` receives the temporary files of a writer whose
    /// `total_point_count` exceeds what `max_mb_sort_in_heap` holds
    /// (`BKDWriter.java:222-232`), and those of the partitions `finish`
    /// spills; `Lucene90PointsWriter` passes the segment's own directory.
    pub fn new(
        max_doc: i32,
        temp_dir: Arc<dyn Directory>,
        temp_prefix: &str,
        config: BKDConfig,
        max_mb_sort_in_heap: f64,
        total_point_count: i64,
        version: i32,
    ) -> Result<Self> {
        if !(VERSION_START..=VERSION_CURRENT).contains(&version) {
            return Err(LuceneError::illegal_argument(format!(
                "Version out of range: {}",
                version
            )));
        }
        Self::verify_params(max_mb_sort_in_heap, total_point_count)?;
        // `docsSeen = new FixedBitSet(maxDoc)` (`BKDWriter.java:185`).
        let docs_seen = DocsSeen::new(max_doc)?;
        let bytes_per_doc = config.bytes_per_doc() as f64;
        // Java's `(int)` cast saturates at `Integer.MAX_VALUE`
        // (`BKDWriter.java:195`), as Rust's `as i32` does; the value is never
        // negative because `verifyParams` refused a negative budget.
        let max_points_sort_in_heap =
            ((max_mb_sort_in_heap * 1024.0 * 1024.0) / bytes_per_doc) as i32 as usize;
        // Finally, we must be able to hold at least the leaf node in heap
        // during build (`BKDWriter.java:197-208`).
        if max_points_sort_in_heap < config.max_points_in_leaf_node as usize {
            return Err(LuceneError::illegal_argument(format!(
                "maxMBSortInHeap={} only allows for maxPointsSortInHeap={max_points_sort_in_heap}, \
                 but this is less than maxPointsInLeafNode={}; either increase maxMBSortInHeap \
                 or decrease maxPointsInLeafNode",
                crate::util::java_fmt::double_to_string(max_mb_sort_in_heap),
                config.max_points_in_leaf_node
            )));
        }
        let init_config = config.clone();
        let tracking_dir = Arc::new(TrackingDirectoryWrapper::new(Box::new(SharedDirectory(
            temp_dir,
        ))));
        Ok(Self {
            max_doc,
            temp_dir: Arc::clone(&tracking_dir) as Arc<dyn Directory>,
            tracking_dir,
            temp_prefix: temp_prefix.to_string(),
            comparator: ArrayUtil::get_unsigned_comparator(config.bytes_per_dim as usize),
            config,
            max_mb_sort_in_heap,
            total_point_count,
            version,
            point_writer: None,
            temp_input_name: None,
            max_points_sort_in_heap,
            min_packed_value: vec![0u8; init_config.packed_index_bytes_length() as usize],
            max_packed_value: vec![0u8; init_config.packed_index_bytes_length() as usize],
            common_prefix_lengths: vec![0usize; init_config.num_dims as usize],
            scratch: vec![0u8; init_config.bytes_per_dim as usize],
            scratch_diff: vec![0u8; init_config.bytes_per_dim as usize],
            docs_seen,
            point_count: 0,
            finished: false,
            split_override: None,
        })
    }

    /// Replaces `split` with `split_override`, as a subclass overriding
    /// `BKDWriter.split` does (`BKDWriter.java:1592`); see
    /// [`BKDSplitOverride`].
    pub fn set_split_override(&mut self, split_override: BKDSplitOverride) {
        self.split_override = Some(split_override);
    }

    /// Returns the number of points that have been added so far.
    pub fn point_count(&self) -> i64 {
        self.point_count
    }

    /// Creates the writer [`add`](Self::add) buffers points into.
    ///
    /// Equivalent to `BKDWriter.initPointWriter()` (`BKDWriter.java:222-232`):
    /// the points go to heap while `totalPointCount`, an upper bound on what
    /// the caller adds, fits in `maxPointsSortInHeap`, and to a temporary
    /// `spill` file in the caller's directory otherwise.
    fn init_point_writer(&mut self) -> Result<()> {
        debug_assert!(
            self.point_writer.is_none(),
            "Point writer is already initialized"
        );
        if self.total_point_count > self.max_points_sort_in_heap as i64 {
            let writer = OfflinePointWriter::new(
                self.config.clone(),
                Arc::clone(&self.temp_dir),
                &self.temp_prefix,
                "spill",
                0,
            )?;
            // Java's `tempInput`: the file `close` deletes when `finish` never
            // took the writer over.
            self.temp_input_name = Some(writer.name.clone());
            self.point_writer = Some(Box::new(writer));
        } else {
            self.point_writer = Some(Box::new(HeapPointWriter::new(
                self.config.clone(),
                self.total_point_count as usize,
            )?));
        }
        Ok(())
    }

    /// Adds a new point to the writer.
    ///
    /// Equivalent to `BKDWriter.add(byte[], int)` (`BKDWriter.java:234-268`),
    /// which has no `finished` check of its own.
    pub fn add(&mut self, packed_value: &[u8], doc_id: i32) -> Result<()> {
        if packed_value.len() != self.config.packed_bytes_length() as usize {
            return Err(LuceneError::illegal_argument(format!(
                "packedValue should be length={} (got: {})",
                self.config.packed_bytes_length(),
                packed_value.len()
            )));
        }
        if self.point_count >= self.total_point_count {
            return Err(LuceneError::illegal_state(format!(
                "totalPointCount={} was passed when we were created, but we just hit {} values",
                self.total_point_count,
                self.point_count + 1
            )));
        }
        if self.point_count == 0 {
            self.init_point_writer()?;
            self.min_packed_value[..self.config.packed_index_bytes_length() as usize]
                .copy_from_slice(&packed_value[..self.config.packed_index_bytes_length() as usize]);
            self.max_packed_value[..self.config.packed_index_bytes_length() as usize]
                .copy_from_slice(&packed_value[..self.config.packed_index_bytes_length() as usize]);
        } else {
            for dim in 0..self.config.num_index_dims as usize {
                let off = dim * self.config.bytes_per_dim as usize;
                if self
                    .comparator
                    .compare(packed_value, off, &self.min_packed_value, off)
                    < 0
                {
                    self.min_packed_value[off..off + self.config.bytes_per_dim as usize]
                        .copy_from_slice(
                            &packed_value[off..off + self.config.bytes_per_dim as usize],
                        );
                } else if self
                    .comparator
                    .compare(packed_value, off, &self.max_packed_value, off)
                    > 0
                {
                    self.max_packed_value[off..off + self.config.bytes_per_dim as usize]
                        .copy_from_slice(
                            &packed_value[off..off + self.config.bytes_per_dim as usize],
                        );
                }
            }
        }
        self.point_writer
            .as_mut()
            .unwrap()
            .append(&PointValue::new(packed_value.to_vec(), doc_id))?;
        self.point_count += 1;
        self.docs_seen.set(doc_id)?;
        Ok(())
    }

    /// Writes one field straight from a [`MutablePointTree`], reordering the
    /// points **in place** instead of buffering them through
    /// [`BKDWriter::add`].
    ///
    /// Equivalent to `BKDWriter.writeField` (`BKDWriter.java:455-467`): it
    /// forks on `numDims`, not on `numIndexDims`, because the one-dimensional
    /// path can only stream points that are totally ordered by their whole
    /// packed value.
    ///
    /// This path writes no temporary file and makes no copy of the indexing
    /// buffer, which is why Lucene's own flush prefers it.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`] when the writer has already been
    /// finished or has had points added through [`BKDWriter::add`], and
    /// propagates whatever the outputs raise.
    pub fn write_field(
        &mut self,
        data_out: &mut dyn IndexOutput,
        tree: &mut dyn MutablePointTree,
    ) -> Result<Option<BKDFinalizer>> {
        if self.config.num_dims == 1 {
            self.write_field_1dim(data_out, tree)
        } else {
            self.write_field_n_dims(data_out, tree)
        }
    }

    /// Computes the per-index-dimension bounds of `[from, to)`.
    ///
    /// Equivalent to `BKDWriter.computePackedValueBounds(MutablePointTree, …)`
    /// (`BKDWriter.java:469-517`), including its `else if`: a value that is
    /// below the running minimum on a dimension is never also tested against
    /// the maximum on that dimension. That is safe because the two start out as
    /// the same value.
    fn compute_packed_value_bounds(&mut self, points: &dyn BuildPoints, from: usize, to: usize) {
        if from == to {
            return;
        }
        let index_len = self.config.packed_index_bytes_length() as usize;
        let bytes_per_dim = self.config.bytes_per_dim as usize;
        let mut scratch = vec![0u8; self.config.packed_bytes_length() as usize];
        points.copy_packed_value(from, &mut scratch);
        self.min_packed_value[..index_len].copy_from_slice(&scratch[..index_len]);
        self.max_packed_value[..index_len].copy_from_slice(&scratch[..index_len]);
        for i in (from + 1)..to {
            points.copy_packed_value(i, &mut scratch);
            for dim in 0..self.config.num_index_dims as usize {
                let start = dim * bytes_per_dim;
                let end = start + bytes_per_dim;
                if scratch[start..end] < self.min_packed_value[start..end] {
                    self.min_packed_value[start..end].copy_from_slice(&scratch[start..end]);
                } else if scratch[start..end] > self.max_packed_value[start..end] {
                    self.max_packed_value[start..end].copy_from_slice(&scratch[start..end]);
                }
            }
        }
    }

    /// The multi-dimensional half of [`write_field`](Self::write_field):
    /// recursively pick a split dimension, partition around the median and
    /// write the tree on the fly.
    ///
    /// Equivalent to `BKDWriter.writeFieldNDims` (`BKDWriter.java:524-596`).
    fn write_field_n_dims(
        &mut self,
        data_out: &mut dyn IndexOutput,
        tree: &mut dyn MutablePointTree,
    ) -> Result<Option<BKDFinalizer>> {
        if self.point_count != 0 {
            return Err(LuceneError::illegal_state(
                "cannot mix add and writeField".to_string(),
            ));
        }
        if self.finished {
            return Err(LuceneError::illegal_state("already finished".to_string()));
        }
        self.finished = true;
        self.point_count = tree.size()?;
        if self.point_count == 0 {
            return Ok(None);
        }
        let point_count = self.point_count as usize;
        let num_leaves = point_count.div_ceil(self.config.max_points_in_leaf_node as usize) as i32;
        check_max_leaf_node_count(num_leaves, &self.config)?;

        let mut split_packed_values =
            vec![0u8; (num_leaves as usize - 1) * self.config.bytes_per_dim as usize];
        let mut split_dimension_values = vec![0u8; num_leaves as usize - 1];
        let mut leaf_block_fps = Vec::with_capacity(num_leaves as usize);
        let mut points = MutableTreePoints { tree };

        self.compute_packed_value_bounds(&points, 0, point_count);
        for i in 0..point_count {
            self.docs_seen.set(points.doc_id(i))?;
        }

        let data_start_fp = data_out.file_pointer();
        let mut parent_splits = vec![0i32; self.config.num_index_dims as usize];
        self.build_mutable(
            0,
            num_leaves,
            &mut points,
            0,
            point_count,
            data_out,
            self.min_packed_value.clone(),
            self.max_packed_value.clone(),
            &mut parent_splits,
            &mut split_packed_values,
            &mut split_dimension_values,
            &mut leaf_block_fps,
            num_leaves,
        )?;
        debug_assert!(parent_splits.iter().all(|&splits| splits == 0));

        Ok(Some(self.make_writer(
            split_dimension_values,
            split_packed_values,
            leaf_block_fps,
            num_leaves,
            data_start_fp,
        )))
    }

    /// The one-dimensional half of [`write_field`](Self::write_field): sort the
    /// points once and stream them into leaf blocks.
    ///
    /// Equivalent to `BKDWriter.writeField1Dim` (`BKDWriter.java:606-637`),
    /// which sorts with `MutablePointTreeReaderUtils.sort` and then replays the
    /// points through the same `OneDimensionBKDWriter` that `merge` uses.
    ///
    /// Java replays them by calling `reader.visitDocValues(visitor)`; this port
    /// walks `0..size` directly. A `MutablePointTree` is one leaf visited in
    /// buffer order, so the two produce the same sequence — after the sort, the
    /// buffer order **is** the sorted order.
    fn write_field_1dim(
        &mut self,
        data_out: &mut dyn IndexOutput,
        tree: &mut dyn MutablePointTree,
    ) -> Result<Option<BKDFinalizer>> {
        let count = tree.size()? as usize;
        MutablePointTreeReaderUtils::sort(&self.config, self.max_doc, tree, 0, count)?;
        let mut one_dim = OneDimensionBKDWriter::new(self, data_out)?;
        let mut scratch = vec![0u8; self.config.packed_bytes_length() as usize];
        for i in 0..count {
            let value = tree.value(i as i32);
            scratch.copy_from_slice(&value);
            let doc_id = tree.doc_id(i as i32);
            one_dim.add(data_out, &scratch, doc_id, self.total_point_count)?;
        }
        one_dim.finish(self, data_out)
    }

    /// More efficient bulk-add for incoming [`PointValues`].
    ///
    /// This does a merge sort of the already sorted values and currently only
    /// works when `numDims == 1`.
    ///
    /// Equivalent to `org.apache.lucene.util.bkd.BKDWriter#merge`
    /// (`BKDWriter.java:645-689`).
    ///
    /// Returns the deferred index write, `None` — Java's `null` — when every
    /// document holding dimensional values was deleted; the caller writes the
    /// field number and then runs it. See [`BKDFinalizer`].
    ///
    /// # Errors
    ///
    /// Propagates the errors of walking the readers and of writing the leaf
    /// blocks.
    pub fn merge(
        &mut self,
        data_out: &mut dyn IndexOutput,
        doc_maps: Option<&[DocMap]>,
        readers: &[&dyn PointValues],
    ) -> Result<Option<BKDFinalizer>> {
        debug_assert!(doc_maps.is_none_or(|maps| maps.len() == readers.len()));

        let mut queue = PriorityQueue::new(
            readers.len(),
            BKDMergeQueue {
                bytes_per_dim: self.config.bytes_per_dim as usize,
            },
        )?;

        for (i, point_values) in readers.iter().enumerate() {
            debug_assert_eq!(point_values.num_dimensions()?, self.config.num_dims);
            debug_assert_eq!(
                point_values.bytes_per_dimension()?,
                self.config.bytes_per_dim
            );
            debug_assert_eq!(
                point_values.num_index_dimensions()?,
                self.config.num_index_dims
            );
            let doc_map = doc_maps.map(|maps| Arc::clone(&maps[i]));
            let mut reader = MergeReader::new(*point_values, doc_map)?;
            if reader.next()? {
                queue.add(reader);
            }
        }

        let total_point_count = self.total_point_count;
        let mut one_dim_writer = OneDimensionBKDWriter::new(self, data_out)?;

        while queue.size() != 0 {
            let has_more = {
                let reader = queue
                    .top_mut()
                    .expect("INVARIANT: the queue is not empty inside this loop");
                one_dim_writer.add(
                    data_out,
                    &reader.packed_value,
                    reader.doc_id,
                    total_point_count,
                )?;
                reader.next()?
            };
            if has_more {
                queue.update_top();
            } else {
                // This segment was exhausted.
                queue.pop();
            }
        }

        one_dim_writer.finish(self, data_out)
    }

    /// Finishes writing the BKD tree: the leaf data blocks go to `data_out`,
    /// and the returned [`BKDFinalizer`] writes the meta header and the packed
    /// index once the caller runs it.
    ///
    /// Equivalent to `org.apache.lucene.util.bkd.BKDWriter#finish`
    /// (`BKDWriter.java:930-1034`), which returns `null` — `None` here — when
    /// no point was added, writing nothing at all.
    pub fn finish(&mut self, data_out: &mut dyn IndexOutput) -> Result<Option<BKDFinalizer>> {
        // Catch user silliness (`BKDWriter.java:939-941`).
        if self.finished {
            return Err(LuceneError::illegal_state("already finished".to_string()));
        }
        if self.point_count == 0 {
            return Ok(None);
        }
        self.finished = true;

        // `pointWriter.close(); … pointWriter = null;` (`BKDWriter.java:943-947`):
        // when closing fails the writer is still this one's, and
        // [`close`](Self::close) closes its file again before deleting it.
        const COUNTED: &str = "INVARIANT: add created the point writer before counting a point";
        self.point_writer.as_mut().expect(COUNTED).close()?;
        let point_writer = self.point_writer.take().expect(COUNTED);
        let points = PathSlice::of(point_writer, 0, self.point_count);
        // Clean up pointers: from here on the slices own the spill file.
        self.temp_input_name = None;

        // `Math.toIntExact((pointCount + maxPointsInLeafNode - 1) /
        // maxPointsInLeafNode)` (`BKDWriter.java:956-958`).
        let num_leaves = crate::error::to_int_exact(
            (self.point_count + i64::from(self.config.max_points_in_leaf_node) - 1)
                / i64::from(self.config.max_points_in_leaf_node),
        )?;
        let num_splits = num_leaves - 1;
        check_max_leaf_node_count(num_leaves, &self.config)?;

        let mut split_packed_values =
            vec![0u8; num_splits as usize * self.config.bytes_per_dim as usize];
        let mut split_dimension_values = vec![0u8; num_splits as usize];
        let mut leaf_block_fps = Vec::with_capacity(num_leaves as usize);

        // Make sure the math above "worked":
        debug_assert!(
            self.point_count / i64::from(num_leaves)
                <= i64::from(self.config.max_points_in_leaf_node),
            "pointCount={} numLeaves={num_leaves} config.maxPointsInLeafNode()={}",
            self.point_count,
            self.config.max_points_in_leaf_node
        );

        // We re-use the selector so we do not need to create an object every
        // time.
        let mut radix_selector = BKDRadixSelector::new(
            self.config.clone(),
            self.max_points_sort_in_heap,
            Arc::clone(&self.temp_dir),
            &self.temp_prefix,
        );

        let data_start_fp = data_out.file_pointer();
        let mut parent_splits = vec![0i32; self.config.num_index_dims as usize];
        let mut spare_doc_ids = vec![0i32; self.config.max_points_in_leaf_node as usize];
        let result = IOUtils::try_block(|| {
            self.build_path_slice(
                0,
                num_leaves,
                points,
                data_out,
                &mut radix_selector,
                self.min_packed_value.clone(),
                self.max_packed_value.clone(),
                &mut parent_splits,
                &mut split_packed_values,
                &mut split_dimension_values,
                &mut leaf_block_fps,
                num_leaves,
                &mut spare_doc_ids,
            )?;
            // Java's `try` ends after these assertions
            // (`BKDWriter.java:1009-1017`), so one that fails deletes the
            // temporary files too.
            debug_assert!(parent_splits.iter().all(|&splits| splits == 0));
            debug_assert_eq!(leaf_block_fps.len(), num_leaves as usize);
            // If no exception, we should have cleaned everything up.
            debug_assert!(self.tracking_dir.get_created_files().is_empty());
            Ok(())
        });
        if let Err(error) = result {
            // `IOUtils.deleteFilesIgnoringExceptions(tempDir,
            // tempDir.getCreatedFiles())` (`BKDWriter.java:1017-1021`).
            IOUtils::delete_files_ignoring_exceptions_in(
                self.temp_dir.as_ref(),
                self.tracking_dir.get_created_files(),
            );
            return Err(error.rethrow());
        }

        Ok(Some(self.make_writer(
            split_dimension_values,
            split_packed_values,
            leaf_block_fps,
            num_leaves,
            data_start_fp,
        )))
    }

    /// Returns the deferred write of a finished tree's index.
    ///
    /// Equivalent to `org.apache.lucene.util.bkd.BKDWriter#makeWriter`
    /// (`BKDWriter.java:1036-1069`), which wraps the split values and the leaf
    /// file pointers in a `BKDTreeLeafNodes` view and returns an `IORunnable`
    /// that runs `writeIndex` when the caller chooses to.
    fn make_writer(
        &self,
        split_dimension_values: Vec<u8>,
        split_packed_values: Vec<u8>,
        leaf_block_fps: Vec<i64>,
        num_leaves: i32,
        data_start_fp: i64,
    ) -> BKDFinalizer {
        BKDFinalizer {
            config: self.config.clone(),
            version: self.version,
            leaf_nodes: Box::new(MakeWriterLeafNodes {
                leaf_block_fps,
                split_packed_values,
                split_dimension_values,
                num_leaves,
                bytes_per_dim: self.config.bytes_per_dim as usize,
            }),
            min_packed_value: self.min_packed_value.clone(),
            max_packed_value: self.max_packed_value.clone(),
            point_count: self.point_count,
            doc_count: self.docs_seen.cardinality(),
            data_start_fp,
        }
    }

    /// Called on error, to check whether the checksum is also corrupt in this
    /// source, and to fold that information -- checksum matched or did not --
    /// into the error that is reported.
    ///
    /// Returning the error rather than a `Result` mirrors
    /// [`check_footer_with_thrown`] and the fact that Java's method only ever
    /// exists to be thrown. A panic is resumed, unless the footer is corrupt.
    ///
    /// Equivalent to `org.apache.lucene.util.bkd.BKDWriter#verifyChecksum`
    /// (`BKDWriter.java:1563-1583`).
    fn verify_checksum(
        &self,
        prior_exception: Thrown,
        writer: &mut dyn PointWriter,
    ) -> LuceneError {
        // TODO (Lucene's own): this could always validate the checksum while
        // recursing, if the left and right readers were shared after recursing
        // to children, since together they make a single pass through the file.
        if let Some(offline) = writer.as_any_mut().downcast_mut::<OfflinePointWriter>() {
            // We are reading from a temp file; go verify the checksum.
            let temp_file_name = offline.name.clone();
            if self
                .tracking_dir
                .get_created_files()
                .contains(&temp_file_name)
            {
                // `try (ChecksumIndexInput in = ...)`: closed on every exit.
                return match self.temp_dir.open_checksum_input(&temp_file_name) {
                    Ok(mut input) => {
                        let Err(error) = IOUtils::try_with_resource(
                            input.as_mut(),
                            |input| {
                                Err::<std::convert::Infallible, _>(
                                    check_footer_with_thrown(input, prior_exception).rethrow(),
                                )
                            },
                            |input| input.close(),
                        );
                        error
                    }
                    Err(open_error) => open_error,
                };
            }
        }
        // We are reading from heap; nothing to add.
        prior_exception.rethrow()
    }

    /// Pulls a partition back into heap once the point count is low enough
    /// while recursing.
    ///
    /// Equivalent to `BKDWriter.switchToHeap(PointWriter)`
    /// (`BKDWriter.java:1623-1638`): every point of `source`, which is then
    /// destroyed.
    fn switch_to_heap(&self, source: &mut dyn PointWriter) -> Result<HeapPointWriter> {
        let count = source.count();
        // Java destroys the source inside its `try` block, before the
        // `try`-with-resources closes the reader over it. The reader borrows
        // `source` here, so an offline source's `destroy` — deleting its file
        // from the temporary directory — is performed by name while the
        // reader is still open; a heap source's `destroy` does nothing.
        let offline_name = source
            .as_any_mut()
            .downcast_mut::<OfflinePointWriter>()
            .map(|offline| offline.name.clone());
        let result = IOUtils::try_block(|| {
            let mut reader = source.get_reader(0, count)?;
            IOUtils::try_with_resource(
                &mut reader,
                |reader| {
                    let mut heap = HeapPointWriter::new(self.config.clone(), count)?;
                    for _ in 0..count {
                        let has_next = reader.next()?;
                        debug_assert!(has_next);
                        heap.append(reader.point_value())?;
                    }
                    // `OfflinePointWriter.destroy()`, whose failure Java's `catch`
                    // hands to `verifyChecksum`.
                    if let Some(name) = offline_name.as_ref() {
                        self.temp_dir.delete_file(name)?;
                    }
                    // The `try`-with-resources closes the heap writer, which holds no
                    // resource and cannot fail to close, then the reader.
                    heap.close()?;
                    Ok(heap)
                },
                |reader| reader.close(),
            )
        });
        match result {
            Ok(heap) => {
                if offline_name.is_none() {
                    source.destroy()?;
                }
                Ok(heap)
            }
            Err(thrown) => Err(self.verify_checksum(thrown, source)),
        }
    }

    /// Recursively reorders `points` and writes the tree on the fly, for a
    /// buffer that can be reordered in place.
    ///
    /// Equivalent to `BKDWriter.build(int, int, MutablePointTree, …)`
    /// (`BKDWriter.java:1641-1874`), the half of `build` that serves
    /// `writeField`. Java has two `build` methods and they are **not** the same
    /// algorithm; see [`build_path_slice`](Self::build_path_slice) for the
    /// differences and why they are kept apart.
    #[allow(clippy::too_many_arguments)]
    fn build_mutable(
        &mut self,
        leaves_offset: i32,
        num_leaves: i32,
        points: &mut MutableTreePoints<'_>,
        from: usize,
        to: usize,
        out: &mut dyn IndexOutput,
        mut min_packed_value: Vec<u8>,
        mut max_packed_value: Vec<u8>,
        parent_splits: &mut [i32],
        split_packed_values: &mut [u8],
        split_dimension_values: &mut [u8],
        leaf_block_fps: &mut Vec<i64>,
        total_num_leaves: i32,
    ) -> Result<()> {
        if num_leaves == 1 {
            let count = to - from;
            debug_assert!(count <= self.config.max_points_in_leaf_node as usize);
            self.compute_common_prefix_length(points, from, to);

            let mut sorted_dim = 0;
            let mut sorted_dim_cardinality = usize::MAX;
            let mut used_bytes: Vec<Option<FixedBitSet>> = (0..self.config.num_dims as usize)
                .map(|dim| {
                    if self.common_prefix_lengths[dim] < self.config.bytes_per_dim as usize {
                        Some(FixedBitSet::new(256))
                    } else {
                        None
                    }
                })
                .collect();
            for (dim, &prefix) in self
                .common_prefix_lengths
                .iter()
                .enumerate()
                .take(self.config.num_dims as usize)
            {
                if prefix < self.config.bytes_per_dim as usize {
                    let offset = dim * self.config.bytes_per_dim as usize;
                    // Java's mutable `build` counts from `from + 1`
                    // (`BKDWriter.java:1688`): the first point of the leaf never
                    // contributes to a dimension's byte cardinality. The offline
                    // `build` counts from `from` (`:1968`), so the two can pick
                    // different sorted dimensions for the same leaf — which is
                    // exactly why they are separate methods.
                    for i in from + 1..to {
                        let bucket = points.byte_at(i, offset + prefix) as usize;
                        used_bytes[dim].as_mut().unwrap().set(bucket);
                    }
                    let cardinality = used_bytes[dim].as_ref().unwrap().cardinality();
                    if cardinality < sorted_dim_cardinality {
                        sorted_dim = dim;
                        sorted_dim_cardinality = cardinality;
                    }
                }
            }

            let (mut scratch1, mut scratch2) = (Vec::new(), Vec::new());
            MutablePointTreeReaderUtils::sort_by_dim(
                &self.config,
                sorted_dim,
                &self.common_prefix_lengths,
                &mut *points.tree,
                from,
                to,
                &mut scratch1,
                &mut scratch2,
            );
            let leaf_cardinality =
                self.compute_cardinality(points, from, to, &self.common_prefix_lengths);

            let block_fp = out.file_pointer();
            leaf_block_fps.push(block_fp);

            let mut doc_ids = vec![0i32; count];
            for (i, slot) in doc_ids.iter_mut().enumerate().take(count) {
                *slot = points.doc_id(from + i);
            }
            write_leaf_block_docs(
                out,
                &doc_ids,
                self.config.max_points_in_leaf_node as usize,
                self.version,
            )?;

            let mut first_value = vec![0u8; self.config.packed_bytes_length() as usize];
            points.copy_packed_value(from, &mut first_value);
            write_common_prefixes(out, &self.common_prefix_lengths, &first_value, &self.config)?;

            // `IntFunction<BytesRef> packedValues` filling one scratch
            // (`BKDWriter.java:1759-1763`): no allocation per value.
            let packed_values = |i: usize, value: &mut [u8]| {
                points.copy_packed_value(from + i, value);
            };
            debug_assert!(BKDWriter::values_in_order_and_bounds(
                &self.config,
                count,
                sorted_dim,
                &min_packed_value,
                &max_packed_value,
                owned_packed_values(&self.config, &packed_values),
                &doc_ids,
                0
            ));
            write_leaf_block_packed_values(
                out,
                &self.config,
                &mut self.common_prefix_lengths.clone(),
                count,
                sorted_dim,
                &packed_values,
                leaf_cardinality,
            )?;
        } else {
            let split_dim = if self.config.num_index_dims == 1 {
                0
            } else {
                // Above two index dimensions the inherited bounds are loose on
                // every dimension the parent did not split on, and `split`
                // would then pick the wrong one and take the whole subtree with
                // it. Java therefore recomputes the exact bounds of this node
                // every `SPLITS_BEFORE_EXACT_BOUNDS` splits, but never at the
                // root, whose bounds are already exact
                // (`BKDWriter.java:1781-1786`). It is an expensive scan, which is
                // why it is rationed rather than done at every node.
                if num_leaves != total_num_leaves
                    && self.config.num_index_dims > 2
                    && parent_splits.iter().sum::<i32>() % SPLITS_BEFORE_EXACT_BOUNDS == 0
                {
                    let (mut exact_min, mut exact_max) =
                        (min_packed_value.clone(), max_packed_value.clone());
                    self.compute_exact_bounds(points, from, to, &mut exact_min, &mut exact_max);
                    min_packed_value = exact_min;
                    max_packed_value = exact_max;
                }
                self.split(&min_packed_value, &max_packed_value, parent_splits)?
            };
            let num_left_leaf_nodes = get_num_left_leaf_nodes(leaves_offset, num_leaves);
            let left_count = subtree_point_count(
                leaves_offset,
                leaves_offset + num_left_leaf_nodes,
                total_num_leaves,
                self.point_count as usize,
                self.config.max_points_in_leaf_node as usize,
            );
            let mid = from + left_count;

            let common_prefix_len = BKDUtil::common_prefix_length(
                &min_packed_value,
                split_dim * self.config.bytes_per_dim as usize,
                &max_packed_value,
                split_dim * self.config.bytes_per_dim as usize,
                self.config.bytes_per_dim as usize,
            );
            let (mut scratch1, mut scratch2) = (Vec::new(), Vec::new());
            MutablePointTreeReaderUtils::partition(
                &self.config,
                self.max_doc,
                split_dim,
                common_prefix_len,
                &mut *points.tree,
                from,
                to,
                mid,
                &mut scratch1,
                &mut scratch2,
            )?;

            let right_offset = leaves_offset + num_left_leaf_nodes;
            let split_offset = right_offset - 1;
            split_dimension_values[split_offset as usize] = split_dim as u8;
            let address = split_offset as usize * self.config.bytes_per_dim as usize;
            let mut split_value = vec![0u8; self.config.packed_bytes_length() as usize];
            points.copy_packed_value(mid, &mut split_value);
            // The split value lives in the split dimension's slice of the packed
            // value (`splitDim * bytesPerDim`), not at offset 0. Copying from
            // offset 0 (always dimension 0) stored the wrong bytes whenever
            // `split_dim != 0`, so the reader decoded some other dimension's
            // value as this node's split value — which diverged the 2D tree
            // from Lucene 10.6.1. The 1D tree was unaffected because its only
            // dimension is at offset 0. This mirrors Java's `BKDWriter.build`,
            // which copies from `splitDim * config.bytesPerDim()`.
            let bpd = self.config.bytes_per_dim as usize;
            let dim_off = split_dim * bpd;
            split_packed_values[address..address + bpd]
                .copy_from_slice(&split_value[dim_off..dim_off + bpd]);

            let mut min_split_packed = min_packed_value.clone();
            let mut max_split_packed = max_packed_value.clone();
            min_split_packed[dim_off..dim_off + bpd]
                .copy_from_slice(&split_value[dim_off..dim_off + bpd]);
            max_split_packed[dim_off..dim_off + bpd]
                .copy_from_slice(&split_value[dim_off..dim_off + bpd]);

            parent_splits[split_dim] += 1;
            self.build_mutable(
                leaves_offset,
                num_left_leaf_nodes,
                points,
                from,
                mid,
                out,
                min_packed_value,
                max_split_packed,
                parent_splits,
                split_packed_values,
                split_dimension_values,
                leaf_block_fps,
                total_num_leaves,
            )?;
            self.build_mutable(
                right_offset,
                num_leaves - num_left_leaf_nodes,
                points,
                mid,
                to,
                out,
                min_split_packed,
                max_packed_value,
                parent_splits,
                split_packed_values,
                split_dimension_values,
                leaf_block_fps,
                total_num_leaves,
            )?;
            parent_splits[split_dim] -= 1;
        }
        Ok(())
    }

    /// Recursively partitions the points of a [`PathSlice`] and writes the tree
    /// on the fly.
    ///
    /// Equivalent to `BKDWriter.build(int, int, BKDRadixSelector.PathSlice, …)`
    /// (`BKDWriter.java:1922-2126`), the half of `build` that serves
    /// [`BKDWriter::finish`] — the path a caller takes after
    /// [`BKDWriter::add`], and the path `Lucene90PointsWriter` takes for a
    /// tree that is not mutable. It differs from
    /// [`build_mutable`](Self::build_mutable) as Java's two methods do: a leaf
    /// counts every one of its points for the byte-cardinality census
    /// (`:1972`) and is sorted with `BKDRadixSelector.heapRadixSort`, and an
    /// inner node is partitioned with `BKDRadixSelector.select`, which writes
    /// a partition that does not fit in heap to a temporary file.
    #[allow(clippy::too_many_arguments)]
    fn build_path_slice(
        &mut self,
        leaves_offset: i32,
        num_leaves: i32,
        points: PathSlice,
        out: &mut dyn IndexOutput,
        radix_selector: &mut BKDRadixSelector,
        mut min_packed_value: Vec<u8>,
        mut max_packed_value: Vec<u8>,
        parent_splits: &mut [i32],
        split_packed_values: &mut [u8],
        split_dimension_values: &mut [u8],
        leaf_block_fps: &mut Vec<i64>,
        total_num_leaves: i32,
        spare_doc_ids: &mut [i32],
    ) -> Result<()> {
        if num_leaves == 1 {
            // Leaf node: write block. We can write the block in any order, so
            // by default we write it sorted by the dimension that has the
            // least number of unique bytes at `commonPrefixLengths[dim]`,
            // which makes compression more efficient.
            let mut writer = points.writer.borrow_mut();
            let mut switched;
            let heap_source: &mut HeapPointWriter = if writer.as_any_mut().is::<HeapPointWriter>() {
                writer
                    .as_any_mut()
                    .downcast_mut::<HeapPointWriter>()
                    .expect("INVARIANT: checked with `is::<HeapPointWriter>` above")
            } else {
                // Adversarial cases can cause this, e.g. merging big
                // segments with most of the points deleted.
                switched = self.switch_to_heap(writer.as_mut())?;
                &mut switched
            };

            let from = points.start as usize;
            let to = (points.start + points.count) as usize;
            self.compute_common_prefix_length(&*heap_source, from, to);

            let mut sorted_dim = 0;
            let mut sorted_dim_cardinality = usize::MAX;
            for dim in 0..self.config.num_dims as usize {
                let prefix = self.common_prefix_lengths[dim];
                if prefix < self.config.bytes_per_dim as usize {
                    let mut used_bytes = FixedBitSet::new(256);
                    let offset = dim * self.config.bytes_per_dim as usize;
                    for i in from..to {
                        used_bytes.set(heap_source.byte_at(i, offset + prefix) as usize);
                    }
                    let cardinality = used_bytes.cardinality();
                    if cardinality < sorted_dim_cardinality {
                        sorted_dim = dim;
                        sorted_dim_cardinality = cardinality;
                    }
                }
            }

            // Sort the chosen dimension.
            radix_selector.heap_radix_sort(
                heap_source,
                from,
                to,
                sorted_dim,
                self.common_prefix_lengths[sorted_dim],
            );
            let leaf_cardinality =
                heap_source.compute_cardinality(from, to, &self.common_prefix_lengths);

            // Save the block file pointer.
            leaf_block_fps.push(out.file_pointer());

            // Write the doc IDs first, as their own chunk, so that at intersect
            // time we can add all doc IDs without loading the values.
            let count = to - from;
            debug_assert!(
                count > 0,
                "numLeaves={num_leaves} leavesOffset={leaves_offset}"
            );
            debug_assert!(
                count <= spare_doc_ids.len(),
                "count={count} > length={}",
                spare_doc_ids.len()
            );
            for (i, slot) in spare_doc_ids.iter_mut().enumerate().take(count) {
                *slot = heap_source.doc_id(from + i);
            }
            write_leaf_block_docs(
                out,
                &spare_doc_ids[..count],
                self.config.max_points_in_leaf_node as usize,
                self.version,
            )?;

            // Write the common prefixes. Every value of the leaf shares them,
            // so the first one after the sort carries the same bytes as the
            // first one before it, which is where Java copies them from.
            let mut first_value = vec![0u8; self.config.packed_bytes_length() as usize];
            heap_source.copy_packed_value(from, &mut first_value);
            write_common_prefixes(out, &self.common_prefix_lengths, &first_value, &self.config)?;

            // Write the full values.
            // `IntFunction<BytesRef> packedValues` filling one scratch
            // (`BKDWriter.java:2015-2016`): no allocation per value.
            let packed_values = |i: usize, value: &mut [u8]| {
                heap_source.copy_packed_value(from + i, value);
            };
            debug_assert!(BKDWriter::values_in_order_and_bounds(
                &self.config,
                count,
                sorted_dim,
                &min_packed_value,
                &max_packed_value,
                owned_packed_values(&self.config, &packed_values),
                &spare_doc_ids[..count],
                0
            ));
            write_leaf_block_packed_values(
                out,
                &self.config,
                &mut self.common_prefix_lengths.clone(),
                count,
                sorted_dim,
                &packed_values,
                leaf_cardinality,
            )?;
        } else {
            // Inner node: partition and recurse.
            let split_dim = if self.config.num_index_dims == 1 {
                0
            } else {
                // For dimensions > 2 we recompute the bounds for the current
                // inner node to help the algorithm choose the best split
                // dimension. Because it is an expensive operation, the
                // frequency is given by `SPLITS_BEFORE_EXACT_BOUNDS`.
                if num_leaves != total_num_leaves
                    && self.config.num_index_dims > 2
                    && parent_splits.iter().sum::<i32>() % SPLITS_BEFORE_EXACT_BOUNDS == 0
                {
                    self.compute_path_slice_bounds(
                        &points,
                        &mut min_packed_value,
                        &mut max_packed_value,
                    )?;
                }
                self.split(&min_packed_value, &max_packed_value, parent_splits)?
            };
            debug_assert!(
                num_leaves <= total_num_leaves,
                "numLeaves={num_leaves} totalNumLeaves={total_num_leaves}"
            );

            // How many leaves will be in the left tree, and how many points.
            let num_left_leaf_nodes = get_num_left_leaf_nodes(leaves_offset, num_leaves);
            let left_count =
                i64::from(num_left_leaf_nodes) * i64::from(self.config.max_points_in_leaf_node);

            let bytes_per_dim = self.config.bytes_per_dim as usize;
            let common_prefix_len = BKDUtil::common_prefix_length(
                &min_packed_value,
                split_dim * bytes_per_dim,
                &max_packed_value,
                split_dim * bytes_per_dim,
                bytes_per_dim,
            );

            let (split_value, [left, right]) = radix_selector.select(
                &points,
                points.start,
                points.start + points.count,
                points.start + left_count,
                split_dim,
                common_prefix_len,
            )?;
            drop(points);

            let right_offset = leaves_offset + num_left_leaf_nodes;
            let split_value_offset = right_offset - 1;

            split_dimension_values[split_value_offset as usize] = split_dim as u8;
            let address = split_value_offset as usize * bytes_per_dim;
            split_packed_values[address..address + bytes_per_dim]
                .copy_from_slice(&split_value[..bytes_per_dim]);

            let dim_off = split_dim * bytes_per_dim;
            let index_len = self.config.packed_index_bytes_length() as usize;
            let mut min_split_packed_value = min_packed_value[..index_len].to_vec();
            let mut max_split_packed_value = max_packed_value[..index_len].to_vec();
            min_split_packed_value[dim_off..dim_off + bytes_per_dim]
                .copy_from_slice(&split_value[..bytes_per_dim]);
            max_split_packed_value[dim_off..dim_off + bytes_per_dim]
                .copy_from_slice(&split_value[..bytes_per_dim]);

            parent_splits[split_dim] += 1;
            // Recurse on the left tree.
            self.build_path_slice(
                leaves_offset,
                num_left_leaf_nodes,
                left,
                out,
                radix_selector,
                min_packed_value,
                max_split_packed_value,
                parent_splits,
                split_packed_values,
                split_dimension_values,
                leaf_block_fps,
                total_num_leaves,
                spare_doc_ids,
            )?;
            // Recurse on the right tree.
            self.build_path_slice(
                right_offset,
                num_leaves - num_left_leaf_nodes,
                right,
                out,
                radix_selector,
                min_split_packed_value,
                max_packed_value,
                parent_splits,
                split_packed_values,
                split_dimension_values,
                leaf_block_fps,
                total_num_leaves,
                spare_doc_ids,
            )?;
            parent_splits[split_dim] -= 1;
        }
        Ok(())
    }

    /// Recomputes the exact per-index-dimension bounds of the points of
    /// `slice` into `min` and `max`.
    ///
    /// Equivalent to `BKDWriter.computePackedValueBounds(BKDRadixSelector.PathSlice, …)`
    /// (`BKDWriter.java:1878-1918`), `else if` included: a value below the
    /// running minimum on a dimension is never also tested against the
    /// maximum on that dimension.
    fn compute_path_slice_bounds(
        &self,
        slice: &PathSlice,
        min: &mut [u8],
        max: &mut [u8],
    ) -> Result<()> {
        let mut writer = slice.writer.borrow_mut();
        let mut reader = writer.get_reader(slice.start as usize, slice.count as usize)?;
        IOUtils::try_with_resource(
            &mut reader,
            |reader| {
                if !reader.next()? {
                    return Ok(());
                }
                let index_len = self.config.packed_index_bytes_length() as usize;
                let bytes_per_dim = self.config.bytes_per_dim as usize;
                let first = &reader.point_value().packed;
                min[..index_len].copy_from_slice(&first[..index_len]);
                max[..index_len].copy_from_slice(&first[..index_len]);
                while reader.next()? {
                    let value = &reader.point_value().packed;
                    for dim in 0..self.config.num_index_dims as usize {
                        let start = dim * bytes_per_dim;
                        let end = start + bytes_per_dim;
                        if value[start..end] < min[start..end] {
                            min[start..end].copy_from_slice(&value[start..end]);
                        } else if value[start..end] > max[start..end] {
                            max[start..end].copy_from_slice(&value[start..end]);
                        }
                    }
                }
                Ok(())
            },
            |reader| reader.close(),
        )
    }

    /// Recomputes the exact per-index-dimension bounds of `[from, to)` into
    /// `min` and `max`.
    ///
    /// Equivalent to `BKDWriter.computePackedValueBounds(MutablePointTree, …)`
    /// (`BKDWriter.java:469-517`), including its `else if`: a value below the
    /// running minimum on a dimension is never also tested against the maximum
    /// on that dimension, which is safe because the two start out equal.
    ///
    /// [`compute_packed_value_bounds`](Self::compute_packed_value_bounds) is
    /// the same computation writing into the writer's own bounds; this one
    /// writes into a caller-owned pair, because inside `build` the bounds being
    /// refined belong to one node of the recursion.
    fn compute_exact_bounds(
        &self,
        points: &dyn BuildPoints,
        from: usize,
        to: usize,
        min: &mut [u8],
        max: &mut [u8],
    ) {
        if from == to {
            return;
        }
        let index_len = self.config.packed_index_bytes_length() as usize;
        let bytes_per_dim = self.config.bytes_per_dim as usize;
        let mut scratch = vec![0u8; self.config.packed_bytes_length() as usize];
        points.copy_packed_value(from, &mut scratch);
        min[..index_len].copy_from_slice(&scratch[..index_len]);
        max[..index_len].copy_from_slice(&scratch[..index_len]);
        for i in (from + 1)..to {
            points.copy_packed_value(i, &mut scratch);
            for dim in 0..self.config.num_index_dims as usize {
                let start = dim * bytes_per_dim;
                let end = start + bytes_per_dim;
                if scratch[start..end] < min[start..end] {
                    min[start..end].copy_from_slice(&scratch[start..end]);
                } else if scratch[start..end] > max[start..end] {
                    max[start..end].copy_from_slice(&scratch[start..end]);
                }
            }
        }
    }

    fn compute_common_prefix_length(&mut self, points: &dyn BuildPoints, from: usize, to: usize) {
        let bytes_per_dim = self.config.bytes_per_dim as usize;
        for dim in 0..self.config.num_dims as usize {
            self.common_prefix_lengths[dim] = bytes_per_dim;
        }
        let mut first = vec![0u8; self.config.packed_bytes_length() as usize];
        points.copy_packed_value(from, &mut first);
        for i in (from + 1)..to {
            let mut current = vec![0u8; self.config.packed_bytes_length() as usize];
            points.copy_packed_value(i, &mut current);
            for dim in 0..self.config.num_dims as usize {
                if self.common_prefix_lengths[dim] != 0 {
                    let off = dim * bytes_per_dim;
                    let prefix =
                        BKDUtil::common_prefix_length(&first, off, &current, off, bytes_per_dim);
                    self.common_prefix_lengths[dim] = self.common_prefix_lengths[dim].min(prefix);
                }
            }
        }
    }

    /// Counts the distinct packed values in `[from, to)`, which must already be
    /// sorted.
    ///
    /// Equivalent to the inline run-counting loop of Java's `MutablePointTree`
    /// build (`BKDWriter.java:1719-1740`). Java compares whole dimensions; this
    /// skips the prefix every value of the leaf shares in each dimension, which
    /// is the same test for those values. The heap path calls
    /// [`HeapPointWriter::compute_cardinality`], as Java does
    /// (`BKDWriter.java:1989`).
    fn compute_cardinality(
        &self,
        points: &dyn BuildPoints,
        from: usize,
        to: usize,
        common_prefix_lengths: &[usize],
    ) -> usize {
        let bytes_per_dim = self.config.bytes_per_dim as usize;
        let packed_len = self.config.packed_bytes_length() as usize;
        let mut previous = vec![0u8; packed_len];
        let mut current = vec![0u8; packed_len];
        points.copy_packed_value(from, &mut previous);
        let mut cardinality = 1;
        for i in (from + 1)..to {
            points.copy_packed_value(i, &mut current);
            for (dim, &prefix) in common_prefix_lengths
                .iter()
                .enumerate()
                .take(self.config.num_dims as usize)
            {
                let start = dim * bytes_per_dim + prefix;
                let end = (dim + 1) * bytes_per_dim;
                if current[start..end] != previous[start..end] {
                    cardinality += 1;
                    break;
                }
            }
            previous.copy_from_slice(&current);
        }
        cardinality
    }

    fn split(
        &mut self,
        min_packed_value: &[u8],
        max_packed_value: &[u8],
        parent_splits: &[i32],
    ) -> Result<usize> {
        if let Some(split_override) = self.split_override.as_mut() {
            return Ok(split_override(
                min_packed_value,
                max_packed_value,
                parent_splits,
                &self.config,
            ));
        }
        let mut max_num_splits = 0;
        for &num_splits in parent_splits {
            max_num_splits = max_num_splits.max(num_splits);
        }
        for (dim, &num_splits) in parent_splits
            .iter()
            .enumerate()
            .take(self.config.num_index_dims as usize)
        {
            let off = dim * self.config.bytes_per_dim as usize;
            if num_splits < max_num_splits / 2
                && self
                    .comparator
                    .compare(min_packed_value, off, max_packed_value, off)
                    != 0
            {
                return Ok(dim);
            }
        }

        let mut split_dim = 0usize;
        let mut first = true;
        for dim in 0..self.config.num_index_dims as usize {
            NumericUtils::subtract(
                self.config.bytes_per_dim as usize,
                dim,
                max_packed_value,
                min_packed_value,
                &mut self.scratch_diff,
            )?;
            if first
                || self
                    .comparator
                    .compare(&self.scratch_diff, 0, &self.scratch, 0)
                    > 0
            {
                self.scratch.copy_from_slice(&self.scratch_diff);
                split_dim = dim;
                first = false;
            }
        }
        Ok(split_dim)
    }

    /// Closes the writer and removes any temporary files.
    ///
    /// Equivalent to `BKDWriter.close()` (`BKDWriter.java:1545-1557`): the
    /// spill file `add` was writing — `tempInput`, set until `finish` hands it
    /// to the tree build — is closed and deleted; that only happens on an
    /// exception, e.g. when the caller closes without finishing. Java closes
    /// the raw `IndexOutput` (`tempInput`), not the `OfflinePointWriter`, so
    /// no codec footer is written. As in Java, nothing closes the writer but
    /// an explicit call: its owner closes it on every exit, as Java's
    /// `try`-with-resources does.
    ///
    /// # Errors
    ///
    /// Propagates the failure to delete the spill file, which Java's
    /// `finally` raises over a failure to close it, and otherwise that one.
    pub fn close(&mut self) -> Result<()> {
        self.finished = true;
        if let Some(name) = self.temp_input_name.clone() {
            IOUtils::try_finally(
                self,
                |writer| match writer
                    .point_writer
                    .as_mut()
                    .and_then(|w| w.as_any_mut().downcast_mut::<OfflinePointWriter>())
                {
                    Some(offline) => offline.out.close(),
                    None => Ok(()),
                },
                // `tempDir.deleteFile(tempInput.getName()); tempInput = null;`:
                // a file that could not be deleted is tried again by the next
                // `close`.
                |writer| {
                    writer.temp_dir.delete_file(&name)?;
                    writer.temp_input_name = None;
                    Ok(())
                },
            )?;
        }
        Ok(())
    }
}

/// `BKDWriter.docsSeen`, a `FixedBitSet(maxDoc)` (`BKDWriter.java:118, 185`).
///
/// Java's `FixedBitSet.set` checks the index only with an assertion
/// (`FixedBitSet.java:297-302`), which a debug build reproduces: without it,
/// an index inside the last word but past `maxDoc` sets a ghost bit, which
/// `cardinality()` (the segment's `docCount`) counts, and one outside the word
/// array raises `ArrayIndexOutOfBoundsException`. The set is therefore sized
/// to whole words, and only the word index is checked.
#[derive(Debug, Clone)]
struct DocsSeen {
    bits: crate::util::FixedBitSet,
    num_words: i32,
    /// `numBits` of Java's `FixedBitSet(maxDoc)`, which its assertion checks.
    max_doc: i32,
}

impl DocsSeen {
    /// `new FixedBitSet(maxDoc)`: `bits2words(maxDoc)` words, which raises
    /// `NegativeArraySizeException` when negative.
    fn new(max_doc: i32) -> Result<Self> {
        let num_words = (((i64::from(max_doc) - 1) >> 6) as i32).wrapping_add(1);
        if num_words < 0 {
            return Err(LuceneError::unchecked(
                "java.lang.NegativeArraySizeException",
                num_words.to_string(),
            ));
        }
        Ok(Self {
            bits: crate::util::FixedBitSet::new(num_words as usize * 64),
            num_words,
            max_doc,
        })
    }

    /// A placeholder for a set moved out of its writer.
    fn empty() -> Self {
        Self {
            bits: crate::util::FixedBitSet::new(0),
            num_words: 0,
            max_doc: 0,
        }
    }

    /// `docsSeen.set(docID)`: `assert index >= 0 && index < numBits`, then
    /// `bits[docID >> 6] |= 1L << docID` (`FixedBitSet.java:297-302`).
    fn set(&mut self, doc_id: i32) -> Result<()> {
        debug_assert!(
            doc_id >= 0 && doc_id < self.max_doc,
            "index={doc_id}, numBits={}",
            self.max_doc
        );
        let word = doc_id >> 6;
        if word < 0 || word >= self.num_words {
            return Err(LuceneError::unchecked(
                "java.lang.ArrayIndexOutOfBoundsException",
                format!("Index {word} out of bounds for length {}", self.num_words),
            ));
        }
        self.bits.set(doc_id as usize);
        Ok(())
    }

    /// `docsSeen.cardinality()`.
    fn cardinality(&self) -> i32 {
        self.bits.cardinality() as i32
    }
}

fn subtree_point_count(
    leaf_start: i32,
    leaf_end: i32,
    total_leaves: i32,
    total_points: usize,
    max_per_leaf: usize,
) -> usize {
    let mut count = 0;
    for i in leaf_start..leaf_end {
        let leaf_count = if i == total_leaves - 1 && !total_points.is_multiple_of(max_per_leaf) {
            total_points % max_per_leaf
        } else {
            max_per_leaf
        };
        count += leaf_count;
    }
    count
}

/// Equivalent to `BKDWriter.getNumLeftLeafNodes(int)` (`BKDWriter.java:877-893`),
/// whose precondition and result checks are assertions.
fn get_num_left_leaf_nodes(_leaves_offset: i32, num_leaves: i32) -> i32 {
    debug_assert!(
        num_leaves > 1,
        "getNumLeftLeaveNodes() called with {num_leaves}"
    );
    // return the level that can be filled with this number of leaves
    let last_full_level = 31 - (num_leaves as u32).leading_zeros();
    // how many leaf nodes are in the full level
    let leaves_full_level = 1 << last_full_level;
    // half of the leaf nodes from the full level goes to the left
    let mut num_left = leaves_full_level / 2;
    // leaf nodes that do not fit in the full level
    let unbalanced = num_leaves - leaves_full_level;
    // distribute unbalanced leaf nodes
    num_left += unbalanced.min(num_left);
    // we should always place unbalanced leaf nodes on the left
    debug_assert!(
        num_left >= num_leaves - num_left
            && i64::from(num_left) <= 2 * i64::from(num_leaves - num_left)
    );
    num_left
}

fn check_max_leaf_node_count(num_leaves: i32, config: &BKDConfig) -> Result<()> {
    if config.bytes_per_dim as i64 * num_leaves as i64
        > crate::util::ArrayUtil::MAX_ARRAY_LENGTH as i64
    {
        // BKDWriter.java:917-924.
        return Err(LuceneError::illegal_state(format!(
            "too many nodes; increase config.maxPointsInLeafNode() (currently {}) and reindex",
            config.max_points_in_leaf_node
        )));
    }
    Ok(())
}

// -----------------------------------------------------------------------------
// Merge helpers
// -----------------------------------------------------------------------------

/// Collects the doc IDs and packed values of one leaf while merging.
///
/// Equivalent to the private `BKDWriter.MergeIntersectsVisitor`.
struct MergeIntersectsVisitor {
    docs_in_block: usize,
    packed_values: Vec<u8>,
    doc_ids: Vec<i32>,
    packed_bytes_length: usize,
}

impl MergeIntersectsVisitor {
    fn new(packed_bytes_length: usize) -> Self {
        Self {
            docs_in_block: 0,
            packed_values: Vec::new(),
            doc_ids: Vec::new(),
            packed_bytes_length,
        }
    }

    fn reset(&mut self) {
        self.docs_in_block = 0;
    }
}

impl IntersectVisitor for MergeIntersectsVisitor {
    /// `BKDWriter$MergeIntersectsVisitor` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.util.bkd.BKDWriter$MergeIntersectsVisitor",
        )
    }
    fn visit(&mut self, _doc_id: i32) -> Result<()> {
        // `throw new UnsupportedOperationException()` (`BKDWriter.java:381-384`).
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn visit_with_value(&mut self, doc_id: i32, packed_value: &[u8]) -> Result<()> {
        let offset = self.docs_in_block * self.packed_bytes_length;
        self.packed_values[offset..offset + self.packed_bytes_length]
            .copy_from_slice(&packed_value[..self.packed_bytes_length]);
        self.doc_ids[self.docs_in_block] = doc_id;
        self.docs_in_block += 1;
        Ok(())
    }

    fn compare(&self, _min_packed_value: &[u8], _max_packed_value: &[u8]) -> Result<Relation> {
        Ok(Relation::CellCrossesQuery)
    }

    /// Equivalent to `BKDWriter.MergeIntersectsVisitor.grow(int)`
    /// (`BKDWriter.java:364-379`).
    ///
    /// # Errors
    ///
    /// [`LuceneErrorKind::Arithmetic`] when the size of the packed values does not
    /// fit an `int`: Java's `Math.toIntExact(docIDs.length * (long)
    /// packedBytesLength)` (`BKDWriter.java:369`); and
    /// [`LuceneErrorKind::IllegalState`] `"array length must be <= to <max> but
    /// was: <size>"` when it exceeds `ArrayUtil.MAX_ARRAY_LENGTH`, the
    /// `IllegalStateException` Java throws (`BKDWriter.java:370-376`).
    fn grow(&mut self, count: i32) -> Result<()> {
        debug_assert_eq!(self.docs_in_block, 0);
        let count = count as usize;
        if self.doc_ids.len() < count {
            self.doc_ids = ArrayUtil::grow_int(std::mem::take(&mut self.doc_ids), count);
            let packed_values_size = crate::error::to_int_exact(
                self.doc_ids.len() as i64 * self.packed_bytes_length as i64,
            )? as usize;
            if packed_values_size > ArrayUtil::MAX_ARRAY_LENGTH {
                return Err(LuceneError::illegal_state(format!(
                    "array length must be <= to {} but was: {packed_values_size}",
                    ArrayUtil::MAX_ARRAY_LENGTH
                )));
            }
            self.packed_values = ArrayUtil::grow_exact(&self.packed_values, packed_values_size);
        };
        Ok(())
    }
}

/// One segment's points, walked leaf by leaf and mapped through its doc map.
///
/// Equivalent to the private `BKDWriter.MergeReader`.
struct MergeReader {
    point_tree: Box<dyn PointTree>,
    packed_bytes_length: usize,
    doc_map: Option<DocMap>,
    merge_intersects_visitor: MergeIntersectsVisitor,
    /// Which doc in this block we are up to.
    doc_block_upto: usize,
    /// Current doc ID.
    doc_id: i32,
    /// Current packed value.
    packed_value: Vec<u8>,
}

impl MergeReader {
    /// Equivalent to `MergeReader(PointValues, MergeState.DocMap)`.
    fn new(point_values: &dyn PointValues, doc_map: Option<DocMap>) -> Result<Self> {
        let packed_bytes_length =
            (point_values.bytes_per_dimension()? * point_values.num_dimensions()?) as usize;
        let mut point_tree = point_values.point_tree()?;
        let mut merge_intersects_visitor = MergeIntersectsVisitor::new(packed_bytes_length);
        // Move to the first child of the tree and collect docs.
        while point_tree.move_to_child()? {}
        point_tree.visit_doc_values(&mut merge_intersects_visitor)?;
        Ok(Self {
            point_tree,
            packed_bytes_length,
            doc_map,
            merge_intersects_visitor,
            doc_block_upto: 0,
            doc_id: 0,
            packed_value: vec![0u8; packed_bytes_length],
        })
    }

    /// Equivalent to `MergeReader.next()`.
    fn next(&mut self) -> Result<bool> {
        loop {
            if self.doc_block_upto == self.merge_intersects_visitor.docs_in_block {
                if !self.collect_next_leaf()? {
                    debug_assert_eq!(self.merge_intersects_visitor.docs_in_block, 0);
                    return Ok(false);
                }
                debug_assert!(self.merge_intersects_visitor.docs_in_block > 0);
                self.doc_block_upto = 0;
            }

            let index = self.doc_block_upto;
            self.doc_block_upto += 1;
            let old_doc_id = self.merge_intersects_visitor.doc_ids[index];

            let mapped_doc_id = match &self.doc_map {
                None => old_doc_id,
                Some(doc_map) => doc_map(old_doc_id),
            };

            if mapped_doc_id != -1 {
                // Not deleted!
                self.doc_id = mapped_doc_id;
                let offset = index * self.packed_bytes_length;
                self.packed_value.copy_from_slice(
                    &self.merge_intersects_visitor.packed_values
                        [offset..offset + self.packed_bytes_length],
                );
                return Ok(true);
            }
        }
    }

    /// Equivalent to the private `MergeReader.collectNextLeaf()`.
    ///
    /// Java asserts here that the cursor already sits on a leaf; testing that
    /// in Rust would mean performing the move, so the assertion is left out.
    fn collect_next_leaf(&mut self) -> Result<bool> {
        if cfg!(debug_assertions) {
            // `assert pointTree.moveToChild() == false` (`BKDWriter.java:333`):
            // Java moves only when assertions are enabled, as here.
            debug_assert!(!self.point_tree.move_to_child()?);
        }
        self.merge_intersects_visitor.reset();
        loop {
            if self.point_tree.move_to_sibling()? {
                // Move to the first child of this node and collect docs.
                while self.point_tree.move_to_child()? {}
                self.point_tree
                    .visit_doc_values(&mut self.merge_intersects_visitor)?;
                return Ok(true);
            }
            if !self.point_tree.move_to_parent()? {
                return Ok(false);
            }
        }
    }
}

/// Orders [`MergeReader`]s by their current packed value, then by doc ID.
///
/// Equivalent to the private `BKDWriter.BKDMergeQueue`, which Java expresses as
/// a `PriorityQueue` subclass overriding `lessThan`.
struct BKDMergeQueue {
    bytes_per_dim: usize,
}

impl PriorityQueueComparator<MergeReader> for BKDMergeQueue {
    fn less_than(&self, a: &MergeReader, b: &MergeReader) -> bool {
        debug_assert!(!std::ptr::eq(a, b));
        let cmp = ArrayUtil::compare_unsigned_len(
            &a.packed_value,
            0,
            &b.packed_value,
            0,
            self.bytes_per_dim,
        );
        if cmp < 0 {
            return true;
        }
        if cmp > 0 {
            return false;
        }
        // Tie break by sorting smaller doc IDs earlier.
        a.doc_id < b.doc_id
    }
}

// -----------------------------------------------------------------------------
// OneDimensionBKDWriter
// -----------------------------------------------------------------------------

/// Streams already-sorted one-dimensional points straight into leaf blocks.
///
/// Equivalent to `BKDWriter.OneDimensionBKDWriter` (`BKDWriter.java:692-870`).
/// Because the points arrive in order, no tree has to be built: every leaf is
/// exactly `maxPointsInLeafNode` points except the last, the split value of
/// each internal node is the first value of the leaf to its right, and the
/// split dimension is always `0`.
///
/// Java declares it as an inner class that mutates the enclosing `BKDWriter`'s
/// `minPackedValue`, `maxPackedValue`, `docsSeen` and `pointCount` as it goes.
/// Rust's borrow rules do not allow an object to hold a mutable reference to
/// the writer it is called from, so this port keeps that state here and hands
/// it back to the writer in [`finish`](Self::finish). The values written are
/// the same, in the same order.
struct OneDimensionBKDWriter {
    config: BKDConfig,
    version: i32,
    data_start_fp: i64,
    leaf_block_fps: Vec<i64>,
    /// First value of every leaf block except the first: the split value of
    /// each internal node. Equivalent to `leafBlockStartValues`, a
    /// `FixedLengthBytesRefArray` of `packedIndexBytesLength` entries
    /// (`BKDWriter.java:698-699`).
    leaf_block_start_values: FixedLengthBytesRefArray,
    leaf_values: Vec<u8>,
    leaf_docs: Vec<i32>,
    value_count: i64,
    leaf_count: usize,
    leaf_cardinality: usize,
    min_packed_value: Vec<u8>,
    max_packed_value: Vec<u8>,
    docs_seen: DocsSeen,
    common_prefix_lengths: Vec<usize>,
    /// Java's `lastPackedValue` (`BKDWriter.java:730`), kept "for asserts".
    last_packed_value: Vec<u8>,
    /// Java's `lastDocID` (`BKDWriter.java:731`), assigned only when
    /// assertions are enabled.
    last_doc_id: i32,
}

impl OneDimensionBKDWriter {
    fn new(writer: &mut BKDWriter, data_out: &dyn IndexOutput) -> Result<Self> {
        if writer.config.num_index_dims != 1 {
            return Err(LuceneError::unsupported_operation(format!(
                "config.numIndexDims() must be 1 but got {}",
                writer.config.num_index_dims
            )));
        }
        if writer.point_count != 0 {
            return Err(LuceneError::illegal_state(
                "cannot mix add and merge".to_string(),
            ));
        }
        // Catch user silliness (`BKDWriter.java:716-718`).
        if writer.finished {
            return Err(LuceneError::illegal_state("already finished".to_string()));
        }
        writer.finished = true;
        let config = writer.config.clone();
        let packed_len = config.packed_bytes_length() as usize;
        let max_points = config.max_points_in_leaf_node as usize;
        Ok(Self {
            version: writer.version,
            data_start_fp: data_out.file_pointer(),
            leaf_block_fps: Vec::new(),
            leaf_block_start_values: FixedLengthBytesRefArray::new(
                config.packed_index_bytes_length() as usize,
            ),
            leaf_values: vec![0u8; max_points * packed_len],
            leaf_docs: vec![0i32; max_points],
            value_count: 0,
            leaf_count: 0,
            leaf_cardinality: 0,
            min_packed_value: vec![0u8; config.packed_index_bytes_length() as usize],
            max_packed_value: vec![0u8; config.packed_index_bytes_length() as usize],
            // Java's inner class adds to the enclosing writer's `docsSeen`;
            // it is moved here and handed back by `finish`.
            docs_seen: std::mem::replace(&mut writer.docs_seen, DocsSeen::empty()),
            common_prefix_lengths: vec![0usize; config.num_dims as usize],
            last_packed_value: vec![0u8; packed_len],
            last_doc_id: 0,
            config,
        })
    }

    /// Buffers one point, flushing a leaf block once exactly
    /// `maxPointsInLeafNode` of them have arrived.
    ///
    /// Equivalent to `OneDimensionBKDWriter.add` (`BKDWriter.java:734-773`).
    /// Unlike the N-dimensional builder, which fills leaves between half and
    /// full, this one writes a block only when it is exactly full.
    fn add(
        &mut self,
        data_out: &mut dyn IndexOutput,
        packed_value: &[u8],
        doc_id: i32,
        total_point_count: i64,
    ) -> Result<()> {
        debug_assert!(BKDWriter::value_in_order(
            &self.config,
            self.value_count + self.leaf_count as i64,
            0,
            &mut self.last_packed_value,
            packed_value,
            0,
            doc_id,
            self.last_doc_id
        ));
        let packed_len = self.config.packed_bytes_length() as usize;
        let bytes_per_dim = self.config.bytes_per_dim as usize;
        // Java compares the new value with `leafValues` at offset
        // `(leafCount - 1) * bytesPerDim` — not `* packedBytesLength`
        // (`BKDWriter.java:738-743`) — so with `numDims > 1` it reads inside
        // an earlier point. Reproduced as written: the cardinality decides the
        // leaf encoding, hence the bytes.
        if self.leaf_count == 0 {
            self.leaf_cardinality += 1;
        } else {
            let previous = (self.leaf_count - 1) * bytes_per_dim;
            if self.leaf_values[previous..previous + bytes_per_dim] != packed_value[..bytes_per_dim]
            {
                self.leaf_cardinality += 1;
            }
        }
        let offset = self.leaf_count * packed_len;
        self.leaf_values[offset..offset + packed_len].copy_from_slice(&packed_value[..packed_len]);
        self.leaf_docs[self.leaf_count] = doc_id;
        self.docs_seen.set(doc_id)?;
        self.leaf_count += 1;

        if self.value_count + self.leaf_count as i64 > total_point_count {
            return Err(LuceneError::illegal_state(format!(
                "totalPointCount={total_point_count} was passed when we were created, \
                 but we just hit {} values",
                self.value_count + self.leaf_count as i64
            )));
        }

        if self.leaf_count == self.config.max_points_in_leaf_node as usize {
            self.write_leaf_block(data_out)?;
            self.leaf_cardinality = 0;
            self.leaf_count = 0;
        }

        // `assert (lastDocID = docID) >= 0`: only assign when asserts are
        // enabled (`BKDWriter.java:772`).
        if cfg!(debug_assertions) {
            self.last_doc_id = doc_id;
            debug_assert!(self.last_doc_id >= 0);
        }
        Ok(())
    }

    /// Writes the buffered points as one leaf block.
    ///
    /// Equivalent to `OneDimensionBKDWriter.writeLeafBlock`
    /// (`BKDWriter.java:819-870`). The common prefix of a sorted block is the
    /// common prefix of its first and last value, which is why no scan is
    /// needed here.
    fn write_leaf_block(&mut self, data_out: &mut dyn IndexOutput) -> Result<()> {
        debug_assert!(self.leaf_count != 0);
        let packed_len = self.config.packed_bytes_length() as usize;
        let index_len = self.config.packed_index_bytes_length() as usize;
        let last = (self.leaf_count - 1) * packed_len;
        if self.value_count == 0 {
            self.min_packed_value
                .copy_from_slice(&self.leaf_values[..index_len]);
        }
        self.max_packed_value
            .copy_from_slice(&self.leaf_values[last..last + index_len]);
        self.value_count += self.leaf_count as i64;

        if !self.leaf_block_fps.is_empty() {
            // Save the first (minimum) value in each leaf block except the
            // first, to build the split value index in the end
            // (`BKDWriter.java:833-840`).
            self.leaf_block_start_values
                .append(&BytesRef::new(self.leaf_values[..index_len].to_vec()))?;
        }
        self.leaf_block_fps.push(data_out.file_pointer());
        check_max_leaf_node_count(self.leaf_block_fps.len() as i32, &self.config)?;

        self.common_prefix_lengths[0] = BKDUtil::common_prefix_length(
            &self.leaf_values,
            0,
            &self.leaf_values,
            last,
            self.config.bytes_per_dim as usize,
        );

        // Every value must be in the sorted dimension's order and inside the
        // cell bounded by the block's first and last value
        // (`BKDWriter.java:857-868`).
        debug_assert!(BKDWriter::values_in_order_and_bounds(
            &self.config,
            self.leaf_count,
            0,
            &self.leaf_values[..packed_len],
            &self.leaf_values[last..last + packed_len],
            |i| self.leaf_values[i * packed_len..(i + 1) * packed_len].to_vec(),
            &self.leaf_docs,
            0,
        ));

        write_leaf_block_docs(
            data_out,
            &self.leaf_docs[..self.leaf_count],
            self.config.max_points_in_leaf_node as usize,
            self.version,
        )?;
        write_common_prefixes(
            data_out,
            &self.common_prefix_lengths,
            &self.leaf_values,
            &self.config,
        )?;

        // `packedValues` is a view of `leafValues` at `packedBytesLength * i`
        // (`BKDWriter.java:852-859`): each value is copied into the
        // consumer's scratch, with no allocation per value and no copy of the
        // leaf.
        let leaf_values = &self.leaf_values;
        let packed_values = |i: usize, value: &mut [u8]| {
            value.copy_from_slice(&leaf_values[i * packed_len..(i + 1) * packed_len]);
        };
        write_leaf_block_packed_values(
            data_out,
            &self.config,
            &mut self.common_prefix_lengths.clone(),
            self.leaf_count,
            0,
            &packed_values,
            self.leaf_cardinality,
        )
    }

    /// Flushes the last partial block and writes the index.
    ///
    /// Equivalent to `OneDimensionBKDWriter.finish` (`BKDWriter.java:775-816`).
    /// Java returns an `IORunnable` that the caller invokes to write the index;
    /// this port writes it here, because nothing in this crate defers it.
    fn finish(
        mut self,
        writer: &mut BKDWriter,
        data_out: &mut dyn IndexOutput,
    ) -> Result<Option<BKDFinalizer>> {
        if self.leaf_count > 0 {
            self.write_leaf_block(data_out)?;
            self.leaf_cardinality = 0;
            self.leaf_count = 0;
        }
        if self.value_count == 0 {
            return Ok(None);
        }
        writer.point_count = self.value_count;
        writer.min_packed_value = self.min_packed_value.clone();
        writer.max_packed_value = self.max_packed_value.clone();
        writer.docs_seen = self.docs_seen;

        // `assert leafBlockStartValues.size() + 1 == leafBlockFPs.size()`
        // (`BKDWriter.java:790`).
        debug_assert_eq!(
            self.leaf_block_start_values.size() + 1,
            self.leaf_block_fps.len()
        );
        Ok(Some(BKDFinalizer {
            config: writer.config.clone(),
            version: writer.version,
            leaf_nodes: Box::new(OneDimensionLeafNodes {
                leaf_block_fps: self.leaf_block_fps,
                leaf_block_start_values: self.leaf_block_start_values,
            }),
            min_packed_value: writer.min_packed_value.clone(),
            max_packed_value: writer.max_packed_value.clone(),
            point_count: writer.point_count,
            doc_count: writer.docs_seen.cardinality(),
            data_start_fp: self.data_start_fp,
        }))
    }
}

// -----------------------------------------------------------------------------
// Index packing / writing helpers
// -----------------------------------------------------------------------------

/// The index write a finished BKD tree leaves to its caller.
///
/// Equivalent to the `IORunnable` that `BKDWriter.makeWriter` returns
/// (`BKDWriter.java:1036-1069`) from `writeField`, `merge` and `finish`: its
/// [`run`](Self::run) is `writeIndex(metaOut, indexOut, maxPointsInLeafNode,
/// leafNodes, dataStartFP)` — the meta header, the packed index and its file
/// pointers. The leaf blocks are already in the data file by then. Java's
/// caller writes the field number to the meta file between receiving the
/// runnable and running it, and writes nothing at all when it receives `null`
/// (`Lucene90PointsWriter.java:160-166, 189-193, 286-290`).
///
/// **Divergence from Lucene 10.6.1.** Java's runnable captures the two outputs
/// it writes to. A Rust value holding them would keep both mutably borrowed
/// until it ran, so the caller could not write the field number in between;
/// [`run`](Self::run) receives them instead. Called with the outputs the tree
/// was written for, it writes what Java's runnable writes. The values Java's
/// `writeIndex` reads off the writer — the bounds, the point count and the
/// number of documents seen — are captured when the tree is finished, after
/// which the writer no longer changes them.
#[derive(Debug)]
pub struct BKDFinalizer {
    config: BKDConfig,
    version: i32,
    leaf_nodes: Box<dyn BKDTreeLeafNodes>,
    min_packed_value: Vec<u8>,
    max_packed_value: Vec<u8>,
    point_count: i64,
    doc_count: i32,
    data_start_fp: i64,
}

impl BKDFinalizer {
    /// Writes the tree's meta header to `meta_out` and its packed index to
    /// `index_out`.
    ///
    /// Equivalent to running the `IORunnable` of `BKDWriter.makeWriter`, that
    /// is `BKDWriter.writeIndex(IndexOutput, IndexOutput, int, BKDTreeLeafNodes,
    /// long)` (`BKDWriter.java:1284-1293`).
    ///
    /// # Errors
    ///
    /// Propagates the errors of packing and writing the index.
    pub fn run(
        self,
        meta_out: &mut dyn IndexOutput,
        index_out: &mut dyn IndexOutput,
    ) -> Result<()> {
        let packed_index = pack_index(&self.config, self.leaf_nodes.as_ref())?;
        write_index(
            meta_out,
            index_out,
            &self.config,
            self.version,
            self.leaf_nodes.num_leaves(),
            &self.min_packed_value,
            &self.max_packed_value,
            self.point_count,
            self.doc_count,
            &packed_index,
            self.data_start_fp,
        )
    }
}

/// Flat representation of a kd-tree.
///
/// Equivalent to the private interface `BKDWriter.BKDTreeLeafNodes`
/// (`BKDWriter.java:425-448`).
trait BKDTreeLeafNodes: std::fmt::Debug + Send {
    /// Number of leaf nodes.
    ///
    /// Equivalent to `BKDTreeLeafNodes.numLeaves()`.
    fn num_leaves(&self) -> i32;

    /// Pointer to the leaf node previously written. Leaves are ordered from
    /// left to right, so leaf `0` is the leftmost one.
    ///
    /// Equivalent to `BKDTreeLeafNodes.getLeafLP(int)`.
    fn get_leaf_lp(&self, index: i32) -> i64;

    /// Split value between two leaves: the split value at position `n` lies
    /// between the leaves `n - 1` and `n`.
    ///
    /// Equivalent to `BKDTreeLeafNodes.getSplitValue(int)`, whose `BytesRef`
    /// points into the backing array or is filled from it; the
    /// [`Cow`](std::borrow::Cow) is that view or copy.
    fn get_split_value(&self, index: i32) -> Result<std::borrow::Cow<'_, [u8]>>;

    /// Split dimension between two leaves, at the same positions as
    /// [`get_split_value`](Self::get_split_value).
    ///
    /// Equivalent to `BKDTreeLeafNodes.getSplitDimension(int)`.
    fn get_split_dimension(&self, index: i32) -> i32;
}

/// The leaf nodes of a tree built by `writeField` or `finish`.
///
/// Equivalent to the anonymous `BKDTreeLeafNodes` of `BKDWriter.makeWriter`
/// (`BKDWriter.java:1043-1064`): the split values are `bytesPerDim`-long
/// slices of `splitPackedValues`, the split dimensions the bytes of
/// `splitDimensionValues`.
#[derive(Debug)]
struct MakeWriterLeafNodes {
    leaf_block_fps: Vec<i64>,
    split_packed_values: Vec<u8>,
    split_dimension_values: Vec<u8>,
    num_leaves: i32,
    bytes_per_dim: usize,
}

impl BKDTreeLeafNodes for MakeWriterLeafNodes {
    fn num_leaves(&self) -> i32 {
        self.num_leaves
    }

    fn get_leaf_lp(&self, index: i32) -> i64 {
        self.leaf_block_fps[index as usize]
    }

    fn get_split_value(&self, index: i32) -> Result<std::borrow::Cow<'_, [u8]>> {
        let offset = index as usize * self.bytes_per_dim;
        Ok(std::borrow::Cow::Borrowed(
            &self.split_packed_values[offset..offset + self.bytes_per_dim],
        ))
    }

    fn get_split_dimension(&self, index: i32) -> i32 {
        i32::from(self.split_dimension_values[index as usize])
    }
}

/// The leaf nodes of a tree written by `OneDimensionBKDWriter`.
///
/// Equivalent to the anonymous `BKDTreeLeafNodes` of
/// `OneDimensionBKDWriter.finish` (`BKDWriter.java:792-813`): the split values
/// are read with `leafBlockStartValues.get`, and every split is on dimension 0.
#[derive(Debug)]
struct OneDimensionLeafNodes {
    leaf_block_fps: Vec<i64>,
    leaf_block_start_values: FixedLengthBytesRefArray,
}

impl BKDTreeLeafNodes for OneDimensionLeafNodes {
    fn num_leaves(&self) -> i32 {
        self.leaf_block_fps.len() as i32
    }

    fn get_leaf_lp(&self, index: i32) -> i64 {
        self.leaf_block_fps[index as usize]
    }

    fn get_split_value(&self, index: i32) -> Result<std::borrow::Cow<'_, [u8]>> {
        let value = self.leaf_block_start_values.get(index as usize)?;
        let BytesRef {
            mut bytes,
            offset,
            length,
        } = value;
        bytes.truncate(offset + length);
        bytes.drain(..offset);
        Ok(std::borrow::Cow::Owned(bytes))
    }

    fn get_split_dimension(&self, _index: i32) -> i32 {
        0
    }
}

/// Appends the current contents of `write_buffer` as another block on the
/// growing in-memory file, and returns how many bytes that block holds.
///
/// Equivalent to `org.apache.lucene.util.bkd.BKDWriter#appendBlock`.
fn append_block(write_buffer: &mut VecDataOutput, blocks: &mut Vec<Vec<u8>>) -> usize {
    let block = write_buffer.as_inner().to_vec();
    let len = block.len();
    blocks.push(block);
    // `ByteBuffersDataOutput.reset()`: the buffer is reused for the next block.
    *write_buffer = VecDataOutput::new();
    len
}

fn pack_index(config: &BKDConfig, leaf_nodes: &dyn BKDTreeLeafNodes) -> Result<Vec<u8>> {
    // Reused while packing the index.
    let mut write_buffer = VecDataOutput::new();
    let mut blocks: Vec<Vec<u8>> = Vec::new();
    let mut last_split_values = vec![0u8; config.packed_index_bytes_length() as usize];
    let mut negative_deltas = vec![false; config.num_index_dims as usize];
    let total_size = recurse_pack_index(
        config,
        leaf_nodes,
        0,
        &mut write_buffer,
        &mut blocks,
        &mut last_split_values,
        &mut negative_deltas,
        false,
        0,
        leaf_nodes.num_leaves(),
    )?;
    let mut index = vec![0u8; total_size];
    let mut upto = 0;
    for block in blocks {
        index[upto..upto + block.len()].copy_from_slice(&block);
        upto += block.len();
    }
    debug_assert_eq!(upto, total_size);
    Ok(index)
}

#[allow(clippy::too_many_arguments)]
fn recurse_pack_index(
    config: &BKDConfig,
    leaf_nodes: &dyn BKDTreeLeafNodes,
    min_block_fp: i64,
    write_buffer: &mut VecDataOutput,
    blocks: &mut Vec<Vec<u8>>,
    last_split_values: &mut [u8],
    negative_deltas: &mut [bool],
    is_left: bool,
    leaves_offset: i32,
    num_leaves: i32,
) -> Result<usize> {
    if num_leaves == 1 {
        if is_left {
            debug_assert!(leaf_nodes.get_leaf_lp(leaves_offset) - min_block_fp == 0);
            return Ok(0);
        }
        let delta = leaf_nodes.get_leaf_lp(leaves_offset) - min_block_fp;
        debug_assert!(
            leaf_nodes.num_leaves() == num_leaves || delta > 0,
            "expected delta > 0; got numLeaves ={num_leaves} and delta={delta}"
        );
        write_buffer.write_v_long(delta)?;
        return Ok(append_block(write_buffer, blocks));
    }

    let (left_block_fp, leaf_fp_delta) = if is_left {
        // The left tree's left most leaf block FP is always the minimal FP:
        debug_assert!(leaf_nodes.get_leaf_lp(leaves_offset) == min_block_fp);
        (min_block_fp, None)
    } else {
        let fp = leaf_nodes.get_leaf_lp(leaves_offset);
        let delta = fp - min_block_fp;
        debug_assert!(
            leaf_nodes.num_leaves() == num_leaves || delta > 0,
            "expected delta > 0; got numLeaves ={num_leaves} and delta={delta}"
        );
        (fp, Some(delta))
    };

    let num_left_leaf_nodes = get_num_left_leaf_nodes(leaves_offset, num_leaves);
    let right_offset = leaves_offset + num_left_leaf_nodes;
    let split_offset = right_offset - 1;

    let split_dim = leaf_nodes.get_split_dimension(split_offset) as usize;
    let split_value = leaf_nodes.get_split_value(split_offset)?;
    let split_value = &split_value[..config.bytes_per_dim as usize];

    let dim_off = split_dim * config.bytes_per_dim as usize;
    let prefix = BKDUtil::common_prefix_length(
        split_value,
        0,
        &last_split_values[dim_off..],
        0,
        config.bytes_per_dim as usize,
    );

    let mut first_diff_byte_delta = 0i32;
    if prefix < config.bytes_per_dim as usize {
        let cur = split_value[prefix] as i32;
        let prev = last_split_values[dim_off + prefix] as i32;
        first_diff_byte_delta = cur - prev;
        if negative_deltas[split_dim] {
            first_diff_byte_delta = -first_diff_byte_delta;
        }
        debug_assert!(first_diff_byte_delta > 0);
    }

    let code = (first_diff_byte_delta * (1 + config.bytes_per_dim) + prefix as i32)
        * config.num_index_dims
        + split_dim as i32;

    if let Some(delta) = leaf_fp_delta {
        write_buffer.write_v_long(delta)?;
    }
    write_buffer.write_v_int(code)?;
    let suffix = config.bytes_per_dim as usize - prefix;
    if suffix > 1 {
        write_buffer.write_bytes(split_value, prefix + 1, suffix - 1)?;
    }
    // Java's `byte[] cmp = lastSplitValues.clone()`, read only by the final
    // assertion (`BKDWriter.java:1212, 1278`).
    let cmp = if cfg!(debug_assertions) {
        last_split_values.to_vec()
    } else {
        Vec::new()
    };
    let mut saved_split_value = vec![0u8; suffix];
    saved_split_value
        .copy_from_slice(&last_split_values[dim_off + prefix..dim_off + prefix + suffix]);
    last_split_values[dim_off + prefix..dim_off + prefix + suffix]
        .copy_from_slice(&split_value[prefix..prefix + suffix]);

    let num_bytes = append_block(write_buffer, blocks);

    // Placeholder for the left tree's byte count; it is needed so that at
    // search time a reader that only recurses into the right sub-tree can
    // quickly seek to its starting point.
    let idx_sav = blocks.len();
    blocks.push(Vec::new()); // placeholder

    let saved_negative_delta = negative_deltas[split_dim];
    negative_deltas[split_dim] = true;

    let left_num_bytes = recurse_pack_index(
        config,
        leaf_nodes,
        left_block_fp,
        write_buffer,
        blocks,
        last_split_values,
        negative_deltas,
        true,
        leaves_offset,
        num_left_leaf_nodes,
    )?;

    if num_left_leaf_nodes != 1 {
        write_buffer.write_v_int(left_num_bytes as i32)?;
    } else {
        debug_assert!(left_num_bytes == 0, "leftNumBytes={left_num_bytes}");
    }
    // Java copies the buffer out and *replaces* the placeholder rather than
    // appending, which is why this cannot go through `append_block`.
    let bytes2 = write_buffer.as_inner().to_vec();
    *write_buffer = VecDataOutput::new();
    let bytes2_len = bytes2.len();
    blocks[idx_sav] = bytes2;

    negative_deltas[split_dim] = false;
    let right_num_bytes = recurse_pack_index(
        config,
        leaf_nodes,
        left_block_fp,
        write_buffer,
        blocks,
        last_split_values,
        negative_deltas,
        false,
        right_offset,
        num_leaves - num_left_leaf_nodes,
    )?;

    negative_deltas[split_dim] = saved_negative_delta;
    last_split_values[dim_off + prefix..dim_off + prefix + suffix]
        .copy_from_slice(&saved_split_value);

    debug_assert!(*last_split_values == *cmp);

    Ok(num_bytes + bytes2_len + left_num_bytes + right_num_bytes)
}

#[allow(clippy::too_many_arguments)]
fn write_index(
    meta_out: &mut dyn IndexOutput,
    index_out: &mut dyn IndexOutput,
    config: &BKDConfig,
    version: i32,
    num_leaves: i32,
    min_packed_value: &[u8],
    max_packed_value: &[u8],
    point_count: i64,
    doc_count: i32,
    packed_index: &[u8],
    data_start_fp: i64,
) -> Result<()> {
    write_header(meta_out, CODEC_NAME, version)?;
    meta_out.write_v_int(config.num_dims)?;
    meta_out.write_v_int(config.num_index_dims)?;
    meta_out.write_v_int(config.max_points_in_leaf_node)?;
    meta_out.write_v_int(config.bytes_per_dim)?;
    debug_assert!(num_leaves > 0);
    meta_out.write_v_int(num_leaves)?;
    meta_out.write_bytes(
        min_packed_value,
        0,
        config.packed_index_bytes_length() as usize,
    )?;
    meta_out.write_bytes(
        max_packed_value,
        0,
        config.packed_index_bytes_length() as usize,
    )?;
    meta_out.write_v_long(point_count)?;
    meta_out.write_v_int(doc_count)?;
    meta_out.write_v_int(packed_index.len() as i32)?;
    meta_out.write_long(data_start_fp)?;
    // If metaOut and indexOut are the same file, we account for the fact that
    // writing a long makes the index start 8 bytes later: `metaOut == indexOut`
    // (`BKDWriter.java:1318-1320`), the outputs' identity.
    let same_file = meta_out.output_identity() == index_out.output_identity();
    meta_out.write_long(index_out.file_pointer() + if same_file { 8 } else { 0 })?;
    index_out.write_bytes(packed_index, 0, packed_index.len())?;
    Ok(())
}

// -----------------------------------------------------------------------------
// Leaf block writing helpers
// -----------------------------------------------------------------------------

fn write_leaf_block_docs(
    out: &mut dyn IndexOutput,
    doc_ids: &[i32],
    max_points_in_leaf: usize,
    version: i32,
) -> Result<()> {
    debug_assert!(
        !doc_ids.is_empty(),
        "config.maxPointsInLeafNode()={max_points_in_leaf}"
    );
    out.write_v_int(doc_ids.len() as i32)?;
    DocIdsWriter::write_doc_ids(out, doc_ids, version)
}

fn write_common_prefixes(
    out: &mut dyn IndexOutput,
    common_prefixes: &[usize],
    packed_value: &[u8],
    config: &BKDConfig,
) -> Result<()> {
    for (dim, &prefix) in common_prefixes
        .iter()
        .enumerate()
        .take(config.num_dims as usize)
    {
        out.write_v_int(prefix as i32)?;
        let off = dim * config.bytes_per_dim as usize;
        out.write_bytes(packed_value, off, prefix)?;
    }
    Ok(())
}

/// Java's `IntFunction<BytesRef> packedValues`: writes the packed value of
/// point `i` into the given buffer of `packedBytesLength` bytes.
///
/// Java returns one reused scratch `BytesRef` per call (`BKDWriter.java:852-859,
/// 1759-1763`); the port fills a buffer the consumer allocates once per leaf,
/// so reading a value allocates nothing.
type PackedValues<'a> = dyn Fn(usize, &mut [u8]) + 'a;

/// An owning view of `packed_values`, for the debug-only
/// [`BKDWriter::values_in_order_and_bounds`] check.
fn owned_packed_values<'a>(
    config: &'a BKDConfig,
    packed_values: &'a PackedValues<'a>,
) -> impl Fn(usize) -> Vec<u8> + 'a {
    move |i| {
        let mut value = vec![0u8; config.packed_bytes_length() as usize];
        packed_values(i, &mut value);
        value
    }
}

fn write_leaf_block_packed_values(
    out: &mut dyn IndexOutput,
    config: &BKDConfig,
    common_prefix_lengths: &mut [usize],
    count: usize,
    sorted_dim: usize,
    packed_values: &PackedValues<'_>,
    leaf_cardinality: usize,
) -> Result<()> {
    let prefix_len_sum: usize = common_prefix_lengths.iter().sum();
    if prefix_len_sum == config.packed_bytes_length() as usize {
        out.write_byte(ALL_VALUES_SAME as u8)?;
    } else {
        debug_assert!(common_prefix_lengths[sorted_dim] < config.bytes_per_dim as usize);
        let compressed_byte_offset =
            sorted_dim * config.bytes_per_dim as usize + common_prefix_lengths[sorted_dim];
        let (high_cardinality_cost, low_cardinality_cost) = if count == leaf_cardinality {
            (0, 1)
        } else {
            let mut num_run_lens = 0;
            let mut i = 0;
            let mut scratch = vec![0u8; config.packed_bytes_length() as usize];
            while i < count {
                let end = (i + 0xff).min(count);
                let run_len = run_len(packed_values, i, end, compressed_byte_offset, &mut scratch);
                debug_assert!(run_len <= 0xff);
                num_run_lens += 1;
                i += run_len;
            }
            let high = count * (config.packed_bytes_length() as usize - prefix_len_sum - 1)
                + 2 * num_run_lens;
            let low =
                leaf_cardinality * (config.packed_bytes_length() as usize - prefix_len_sum + 1);
            (high, low)
        };

        if low_cardinality_cost <= high_cardinality_cost {
            out.write_byte(LOW_CARDINALITY as u8)?;
            write_low_cardinality_leaf_block_packed_values(
                out,
                config,
                common_prefix_lengths,
                count,
                packed_values,
            )?;
        } else {
            out.write_byte(sorted_dim as u8)?;
            write_high_cardinality_leaf_block_packed_values(
                out,
                config,
                common_prefix_lengths,
                count,
                sorted_dim,
                packed_values,
                compressed_byte_offset,
            )?;
        }
    }
    Ok(())
}

fn write_low_cardinality_leaf_block_packed_values(
    out: &mut dyn IndexOutput,
    config: &BKDConfig,
    common_prefix_lengths: &[usize],
    count: usize,
    packed_values: &PackedValues<'_>,
) -> Result<()> {
    if config.num_index_dims != 1 {
        write_actual_bounds(out, config, common_prefix_lengths, count, packed_values)?;
    }
    let mut scratch = vec![0u8; config.packed_bytes_length() as usize];
    packed_values(0, &mut scratch);
    let mut value = vec![0u8; config.packed_bytes_length() as usize];
    let mut cardinality = 1;
    for i in 1..count {
        packed_values(i, &mut value);
        let mut differs = false;
        for dim in 0..config.num_dims as usize {
            let start = dim * config.bytes_per_dim as usize;
            if !BKDUtil::equals(
                &value,
                start,
                &scratch,
                start,
                config.bytes_per_dim as usize,
            ) {
                out.write_v_int(cardinality)?;
                for (j, &prefix) in common_prefix_lengths
                    .iter()
                    .enumerate()
                    .take(config.num_dims as usize)
                {
                    let off = j * config.bytes_per_dim as usize + prefix;
                    out.write_bytes(&scratch, off, config.bytes_per_dim as usize - prefix)?;
                }
                scratch.copy_from_slice(&value);
                cardinality = 1;
                differs = true;
                break;
            }
        }
        if !differs {
            cardinality += 1;
        }
    }
    out.write_v_int(cardinality)?;
    for (j, &prefix) in common_prefix_lengths
        .iter()
        .enumerate()
        .take(config.num_dims as usize)
    {
        let off = j * config.bytes_per_dim as usize + prefix;
        out.write_bytes(&scratch, off, config.bytes_per_dim as usize - prefix)?;
    }
    Ok(())
}

fn write_high_cardinality_leaf_block_packed_values(
    out: &mut dyn IndexOutput,
    config: &BKDConfig,
    common_prefix_lengths: &mut [usize],
    count: usize,
    sorted_dim: usize,
    packed_values: &PackedValues<'_>,
    compressed_byte_offset: usize,
) -> Result<()> {
    if config.num_index_dims != 1 {
        write_actual_bounds(out, config, common_prefix_lengths, count, packed_values)?;
    }
    common_prefix_lengths[sorted_dim] += 1;
    let mut i = 0;
    let mut scratch = vec![0u8; config.packed_bytes_length() as usize];
    while i < count {
        let end = (i + 0xff).min(count);
        let run_len = run_len(packed_values, i, end, compressed_byte_offset, &mut scratch);
        debug_assert!(run_len <= 0xff);
        packed_values(i, &mut scratch);
        out.write_byte(scratch[compressed_byte_offset])?;
        out.write_byte(run_len as u8)?;
        write_leaf_block_packed_values_range(
            out,
            config,
            common_prefix_lengths,
            i,
            i + run_len,
            packed_values,
        )?;
        i += run_len;
        debug_assert!(i <= count);
    }
    Ok(())
}

fn write_actual_bounds(
    out: &mut dyn IndexOutput,
    config: &BKDConfig,
    common_prefix_lengths: &[usize],
    count: usize,
    packed_values: &PackedValues<'_>,
) -> Result<()> {
    for (dim, &prefix) in common_prefix_lengths
        .iter()
        .enumerate()
        .take(config.num_index_dims as usize)
    {
        let suffix = config.bytes_per_dim as usize - prefix;
        if suffix > 0 {
            let offset = dim * config.bytes_per_dim as usize + prefix;
            let (min, max) = compute_min_max(config, count, packed_values, offset, suffix);
            out.write_bytes(&min, 0, min.len())?;
            out.write_bytes(&max, 0, max.len())?;
        }
    }
    Ok(())
}

fn compute_min_max(
    config: &BKDConfig,
    count: usize,
    packed_values: &PackedValues<'_>,
    offset: usize,
    length: usize,
) -> (Vec<u8>, Vec<u8>) {
    debug_assert!(length > 0);
    let mut candidate = vec![0u8; config.packed_bytes_length() as usize];
    packed_values(0, &mut candidate);
    let mut min = candidate[offset..offset + length].to_vec();
    let mut max = min.clone();
    for i in 1..count {
        packed_values(i, &mut candidate);
        let slice = &candidate[offset..offset + length];
        if slice < &min[..] {
            min.copy_from_slice(slice);
        } else if slice > &max[..] {
            max.copy_from_slice(slice);
        }
    }
    (min, max)
}

fn write_leaf_block_packed_values_range(
    out: &mut dyn IndexOutput,
    config: &BKDConfig,
    common_prefix_lengths: &[usize],
    start: usize,
    end: usize,
    packed_values: &PackedValues<'_>,
) -> Result<()> {
    let mut value = vec![0u8; config.packed_bytes_length() as usize];
    for i in start..end {
        packed_values(i, &mut value);
        for (dim, &prefix) in common_prefix_lengths
            .iter()
            .enumerate()
            .take(config.num_dims as usize)
        {
            let off = dim * config.bytes_per_dim as usize + prefix;
            out.write_bytes(&value, off, config.bytes_per_dim as usize - prefix)?;
        }
    }
    Ok(())
}

fn run_len(
    packed_values: &PackedValues<'_>,
    start: usize,
    end: usize,
    byte_offset: usize,
    value: &mut [u8],
) -> usize {
    packed_values(start, value);
    let b = value[byte_offset];
    for i in (start + 1)..end {
        packed_values(i, value);
        debug_assert!(value[byte_offset] >= b);
        if value[byte_offset] != b {
            return i - start;
        }
    }
    end - start
}

// -----------------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// `PointValue.packedValue()` returns the packed dimensions of the point
    /// a writer holds — for `HeapPointWriter.getPackedValueSlice(i)` the
    /// first `packedBytesLength` bytes of slot `i`, without the doc ID that
    /// follows them (`HeapPointWriter.java:57-61`, `PointValue.java:30`).
    #[test]
    fn packed_value_is_the_packed_dimensions_without_the_doc_id() {
        let config = BKDConfig::new(2, 2, 4, BKDConfig::DEFAULT_MAX_POINTS_IN_LEAF_NODE).unwrap();
        let mut writer = HeapPointWriter::new(config, 3).unwrap();
        let points = [
            (vec![0u8, 0, 0, 1, 0x80, 0, 0, 0], 7),
            (vec![0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0], 0),
            (vec![1, 2, 3, 4, 5, 6, 7, 8], i32::MAX),
        ];
        for (packed, doc_id) in &points {
            writer
                .append(&PointValue::new(packed.clone(), *doc_id))
                .unwrap();
        }
        for (i, (packed, doc_id)) in points.iter().enumerate() {
            let value = writer.get_packed_value_slice(i);
            assert_eq!(value.packed_value(), packed.as_slice(), "slot {i}");
            assert_eq!(value.doc_id, *doc_id, "slot {i}");
        }
    }

    /// Pins the BKD format version constants to the values declared by
    /// `BKDWriter` in Lucene Core 10.6.1 (`BKDWriter.java:86-92`).
    ///
    /// These numbers are part of the on-disk contract: every version gate in
    /// the reader is a comparison against one of them, so a silent edit here
    /// would change how existing indexes are decoded. The test also asserts
    /// that the public `BKDWriter` associated constants stay in lockstep with
    /// the module-level definitions they alias.
    #[test]
    fn bkd_version_constants_match_lucene_10_5_0() {
        assert_eq!(VERSION_START, 4);
        assert_eq!(VERSION_LEAF_STORES_BOUNDS, 5);
        assert_eq!(VERSION_SELECTIVE_INDEXING, 6);
        assert_eq!(VERSION_LOW_CARDINALITY_LEAVES, 7);
        assert_eq!(VERSION_META_FILE, 9);
        assert_eq!(VERSION_VECTORIZE_BPV24_AND_INTRODUCE_BPV21, 10);
        assert_eq!(VERSION_CURRENT, VERSION_VECTORIZE_BPV24_AND_INTRODUCE_BPV21);

        assert_eq!(BKDWriter::VERSION_START, VERSION_START);
        assert_eq!(
            BKDWriter::VERSION_LEAF_STORES_BOUNDS,
            VERSION_LEAF_STORES_BOUNDS
        );
        assert_eq!(
            BKDWriter::VERSION_SELECTIVE_INDEXING,
            VERSION_SELECTIVE_INDEXING
        );
        assert_eq!(
            BKDWriter::VERSION_LOW_CARDINALITY_LEAVES,
            VERSION_LOW_CARDINALITY_LEAVES
        );
        assert_eq!(BKDWriter::VERSION_META_FILE, VERSION_META_FILE);
        assert_eq!(
            BKDWriter::VERSION_VECTORIZE_BPV24_AND_INTRODUCE_BPV21,
            VERSION_VECTORIZE_BPV24_AND_INTRODUCE_BPV21
        );
        assert_eq!(BKDWriter::VERSION_CURRENT, VERSION_CURRENT);

        // The constants are strictly ordered, which is what makes the `>=` and
        // `<` gates in the reader meaningful.
        let ordered = [
            VERSION_START,
            VERSION_LEAF_STORES_BOUNDS,
            VERSION_SELECTIVE_INDEXING,
            VERSION_LOW_CARDINALITY_LEAVES,
            VERSION_META_FILE,
            VERSION_VECTORIZE_BPV24_AND_INTRODUCE_BPV21,
        ];
        assert!(ordered.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn bkd_config_validation_and_defaults() {
        let cfg = BKDConfig::of(1, 1, 4, 512).unwrap();
        assert_eq!(cfg.packed_bytes_length(), 4);
        assert_eq!(cfg.packed_index_bytes_length(), 4);
        assert_eq!(cfg.bytes_per_doc(), 8);

        // Canonical default configs should be identical to the static list.
        let default7 = BKDConfig::of(7, 4, 4, 512).unwrap();
        assert_eq!(default7.num_dims, 7);

        assert!(BKDConfig::of(0, 1, 4, 512).is_err());
        assert!(BKDConfig::of(1, 2, 4, 512).is_err());
        assert!(BKDConfig::of(1, 1, 0, 512).is_err());
        assert!(BKDConfig::of(1, 1, 4, 0).is_err());
    }

    /// `MergeIntersectsVisitor.grow` throws `IllegalStateException` when the
    /// packed values would exceed `ArrayUtil.MAX_ARRAY_LENGTH`
    /// (`BKDWriter.java:370-376`); the check precedes the allocation.
    #[test]
    fn merge_visitor_grow_refuses_packed_values_past_the_max_array_length() {
        let doc_ids_len = ArrayUtil::grow_int(Vec::new(), 1).len();
        let packed_bytes_length = i32::MAX as usize / doc_ids_len;
        let size = doc_ids_len * packed_bytes_length;
        assert!(size > ArrayUtil::MAX_ARRAY_LENGTH && size <= i32::MAX as usize);
        let mut visitor = MergeIntersectsVisitor::new(packed_bytes_length);
        let error = visitor.grow(1).unwrap_err();
        let expected = format!(
            "array length must be <= to {} but was: {size}",
            ArrayUtil::MAX_ARRAY_LENGTH
        );
        assert!(
            matches!(&error.kind, LuceneErrorKind::IllegalState { .. })
                && error.to_string().contains(&expected),
            "{error:?}"
        );
    }

    /// `sizeFromBalancedTree` narrows the points to distribute with
    /// `Math.toIntExact` (`BKDReader.java:556-557`), which throws
    /// `ArithmeticException("integer overflow")` rather than wrapping.
    #[test]
    fn size_from_balanced_tree_refuses_an_extra_point_count_past_an_int() {
        let error = size_from_balanced_tree(4096, 4096, 1 << 12, 0, 1 << 20).unwrap_err();
        assert!(
            matches!(&error.kind, LuceneErrorKind::Arithmetic(m) if m == "integer overflow"),
            "{error:?}"
        );
        // A balanced tree whose excess fits: 4 leaves of up to 3 points, 10 points.
        assert_eq!(size_from_balanced_tree(4, 7, 4, 10, 3).unwrap(), 10);
    }

    #[test]
    fn bkd_util_helpers() {
        let a = [0x01u8, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        let b = [0x01u8, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x09];
        assert_eq!(BKDUtil::common_prefix_length(&a, 0, &b, 0, 8), 7);
        assert!(BKDUtil::equals(&a, 0, &b, 0, 7));
        assert!(!BKDUtil::equals(&a, 0, &b, 0, 8));

        let mut result = [0u8; 2];
        let min = [0x10u8, 0x00];
        let max = [0x12u8, 0x05];
        NumericUtils::subtract(2, 0, &max, &min, &mut result).unwrap();
        assert_eq!(result, [0x02, 0x05]);
        assert!(NumericUtils::subtract(2, 0, &min, &max, &mut result).is_err());
    }

    #[test]
    fn doc_ids_writer_round_trip() {
        let sequences: Vec<Vec<i32>> = vec![
            (0..100).collect(),
            vec![5, 10, 15, 20, 25, 30],
            vec![0, 2, 4, 8, 16, 32, 64, 128],
            vec![1000, 50000, 100000, 200000, 300000],
            vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
            (0..512).collect(),
            vec![0, 5, 10, 15, 20, 25],
        ];
        // Exercise both the scalar (pre-10) and vectorized (10) BKD versions so
        // the version gate in the writer and reader is covered.
        for version in [VERSION_META_FILE, VERSION_CURRENT] {
            for doc_ids in &sequences {
                let mut out = MockIndexOutput::new("test", "docids.bin");
                DocIdsWriter::write_doc_ids(&mut out, doc_ids, version).unwrap();
                let bytes = out.into_inner();
                let mut input = MockIndexInput::new(bytes, "docids.bin");
                let mut decoded = vec![0i32; doc_ids.len()];
                DocIdsWriter::read_doc_ids(&mut input, doc_ids.len() as i32, &mut decoded, version)
                    .unwrap();
                assert_eq!(
                    decoded, *doc_ids,
                    "doc ids round-trip failed for {:?} at version {}",
                    doc_ids, version
                );
            }
        }
    }

    /// Regression: the BPV_24 encoding must be selected by the BKD format
    /// version, exactly as `DocIdsWriter.writeDocIds` does in Lucene 10.6.1.
    ///
    /// Before the fix, `VERSION_CURRENT` was set to 10 but the scalar BPV_24
    /// layout was always written, so a Java reader (which dispatches on the
    /// version) would mis-decode the leaf. This test locks in the version gate
    /// in both directions: version 9 writes the scalar layout, version 10 the
    /// vectorized one, and the two byte streams differ.
    #[test]
    fn doc_ids_bpv24_version_gate() {
        // max > 0x1FFFFF and <= 0xFFFFFF, min2max > 0xFFFF: BPV_24 at every
        // version, but with a different layout depending on the version.
        let doc_ids = vec![2000000, 2020000, 2040000, 2060000, 2080000, 2100000];

        let mut scalar_out = MockIndexOutput::new("test", "scalar.bin");
        DocIdsWriter::write_doc_ids(&mut scalar_out, &doc_ids, VERSION_META_FILE).unwrap();
        let scalar_bytes = scalar_out.into_inner();
        assert_eq!(
            scalar_bytes[0], BPV_24 as u8,
            "version 9 must write the BPV_24 marker"
        );

        let mut vector_out = MockIndexOutput::new("test", "vector.bin");
        DocIdsWriter::write_doc_ids(&mut vector_out, &doc_ids, VERSION_CURRENT).unwrap();
        let vector_bytes = vector_out.into_inner();
        assert_eq!(
            vector_bytes[0], BPV_24 as u8,
            "version 10 must write the BPV_24 marker"
        );

        assert_ne!(
            scalar_bytes, vector_bytes,
            "the scalar and vectorized BPV_24 layouts must differ"
        );

        for version in [VERSION_META_FILE, VERSION_CURRENT] {
            let mut out = MockIndexOutput::new("test", "docids.bin");
            DocIdsWriter::write_doc_ids(&mut out, &doc_ids, version).unwrap();
            let bytes = out.into_inner();
            let mut input = MockIndexInput::new(bytes, "docids.bin");
            let mut decoded = vec![0i32; doc_ids.len()];
            DocIdsWriter::read_doc_ids(&mut input, doc_ids.len() as i32, &mut decoded, version)
                .unwrap();
            assert_eq!(
                decoded, doc_ids,
                "BPV_24 round-trip failed at version {}",
                version
            );
        }
    }

    /// Regression: BPV_21 was missing entirely. Before the fix, a leaf whose
    /// doc ids fit in 21 bits (max <= 0x1FFFFF) with a span above 0xFFFF was
    /// written as BPV_24, and reading a Java-written BPV_21 leaf failed with
    /// "Unsupported number of bits per value: 21".
    #[test]
    fn doc_ids_bpv21_encoding() {
        // max <= 0x1FFFFF, min2max > 0xFFFF: BPV_21 at version 10.
        let doc_ids = vec![100000, 120000, 140000, 160000, 180000, 200000];

        let mut out = MockIndexOutput::new("test", "bpv21.bin");
        DocIdsWriter::write_doc_ids(&mut out, &doc_ids, VERSION_CURRENT).unwrap();
        let bytes = out.into_inner();
        assert_eq!(
            bytes[0], BPV_21 as u8,
            "version 10 must write the BPV_21 marker"
        );

        let mut input = MockIndexInput::new(bytes, "bpv21.bin");
        let mut decoded = vec![0i32; doc_ids.len()];
        DocIdsWriter::read_doc_ids(
            &mut input,
            doc_ids.len() as i32,
            &mut decoded,
            VERSION_CURRENT,
        )
        .unwrap();
        assert_eq!(decoded, doc_ids, "BPV_21 round-trip failed");

        // At version 9 the BPV_21 branch is gated off, so the same doc ids fall
        // through to BPV_24.
        let mut out = MockIndexOutput::new("test", "bpv24.bin");
        DocIdsWriter::write_doc_ids(&mut out, &doc_ids, VERSION_META_FILE).unwrap();
        let bytes = out.into_inner();
        assert_eq!(bytes[0], BPV_24 as u8, "version 9 must fall back to BPV_24");
    }

    /// Regression: DELTA_BPV_16 packed adjacent pairs (2i, 2i+1) instead of
    /// halves (i, half+i). The byte stream below is the exact layout Lucene
    /// 10.6.1 produces for this input, so it also locks in the big-endian byte
    /// order of the packed ints and the odd-count residual short.
    #[test]
    fn doc_ids_delta16_halves_layout() {
        // min2max (101) > count << 4 (96) and <= 0xFFFF: DELTA_BPV_16.
        let doc_ids = vec![1000, 1020, 1040, 1060, 1080, 1100];

        let mut out = MockIndexOutput::new("test", "delta16.bin");
        DocIdsWriter::write_doc_ids(&mut out, &doc_ids, VERSION_CURRENT).unwrap();
        let bytes = out.into_inner();
        assert_eq!(bytes[0], DELTA_BPV_16 as u8);

        // vInt(1000) = 0xE8 0x07, then three little-endian ints packing element i
        // with element half+i: 60 | (0 << 16), 80 | (20 << 16), 100 | (40 << 16).
        let expected: Vec<u8> = vec![
            0x10, 0xE8, 0x07, 0x3C, 0x00, 0x00, 0x00, 0x50, 0x00, 0x14, 0x00, 0x64, 0x00, 0x28,
            0x00,
        ];
        assert_eq!(
            bytes, expected,
            "DELTA_BPV_16 byte layout diverges from Lucene"
        );

        let mut input = MockIndexInput::new(bytes, "delta16.bin");
        let mut decoded = vec![0i32; doc_ids.len()];
        DocIdsWriter::read_doc_ids(
            &mut input,
            doc_ids.len() as i32,
            &mut decoded,
            VERSION_CURRENT,
        )
        .unwrap();
        assert_eq!(decoded, doc_ids, "DELTA_BPV_16 round-trip failed");
    }

    /// Regression: the BITSET_IDS reader tested the bit set with the absolute
    /// doc id instead of the block-relative index. With a smallest doc id of 64
    /// the block base is non-zero, so the bug would have produced wrong doc ids.
    /// The byte stream below is the exact layout Lucene 10.6.1 produces.
    #[test]
    fn doc_ids_bitset_relative_index() {
        // Strictly sorted, count (6) < min2max (11) <= count << 4 (96): BITSET_IDS.
        let doc_ids = vec![64, 66, 68, 70, 72, 74];

        let mut out = MockIndexOutput::new("test", "bitset.bin");
        DocIdsWriter::write_doc_ids(&mut out, &doc_ids, VERSION_CURRENT).unwrap();
        let bytes = out.into_inner();
        assert_eq!(bytes[0], BITSET_IDS as u8);

        // vInt(offsetWords=1), vInt(totalWordCount=1), then one little-endian
        // long with bits 0, 2, 4, 6, 8, 10 set (relative to the block base 64).
        let expected: Vec<u8> = vec![
            0xFF, 0x01, 0x01, 0x55, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        assert_eq!(
            bytes, expected,
            "BITSET_IDS byte layout diverges from Lucene"
        );

        let mut input = MockIndexInput::new(bytes, "bitset.bin");
        let mut decoded = vec![0i32; doc_ids.len()];
        DocIdsWriter::read_doc_ids(
            &mut input,
            doc_ids.len() as i32,
            &mut decoded,
            VERSION_CURRENT,
        )
        .unwrap();
        assert_eq!(decoded, doc_ids, "BITSET_IDS round-trip failed");
    }

    /// `getReader` of both point writers starts with `assert closed : "point
    /// writer is still open and trying to get a reader"`
    /// (`HeapPointWriter.java`, `OfflinePointWriter.java`): it does not close
    /// the writer for its caller.
    #[test]
    #[cfg(debug_assertions)]
    fn a_reader_over_an_open_point_writer_trips_the_assertion() {
        let config = BKDConfig::of(1, 1, 4, 512).unwrap();
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let writers: [Box<dyn PointWriter>; 2] = [
            Box::new(HeapPointWriter::new(config.clone(), 1).unwrap()),
            Box::new(OfflinePointWriter::new(config, dir, "bkd", "t", 0).unwrap()),
        ];
        for mut writer in writers {
            let payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = writer.get_reader(0, 0);
            }))
            .expect_err("the writer is open");
            let message = payload
                .downcast_ref::<&str>()
                .map(ToString::to_string)
                .or_else(|| payload.downcast_ref::<String>().cloned());
            assert_eq!(
                message.as_deref(),
                Some("point writer is still open and trying to get a reader")
            );
            writer.close().unwrap();
            writer.get_reader(0, 0).unwrap();
        }
    }

    #[test]
    fn heap_point_writer_reader_round_trip() {
        let config = BKDConfig::of(1, 1, 4, 512).unwrap();
        let mut writer = HeapPointWriter::new(config.clone(), 10).unwrap();
        for i in 0..10 {
            let mut packed = vec![0u8; 4];
            BitUtil::write_le_int(&mut packed, 0, i * 10);
            writer.append(&PointValue::new(packed, i)).unwrap();
        }
        writer.close().unwrap();
        let mut reader = writer.get_reader(2, 5).unwrap();
        let mut seen = 0;
        while reader.next().unwrap() {
            let v = reader.point_value();
            assert_eq!(v.doc_id, seen + 2);
            seen += 1;
        }
        assert_eq!(seen, 5);
    }

    /// Pins the exact point at which a corrupt split code is refused.
    ///
    /// `BKDReader.readNodeData` derives a split dimension, a common-prefix
    /// length and a byte delta from one vInt and checks none of them
    /// (`BKDReader.java:718-733`). The only place a corrupt code is refused is
    /// the array access `splitValuesStack[level][startPos]`, so this port must
    /// refuse exactly the codes that put `startPos` outside the packed index
    /// value — and must **read** the ones that do not, wrapping the split byte
    /// the way Java's `(byte)` cast does.
    ///
    /// Before this was fixed, `bytes_per_dim - prefix` was computed over
    /// `usize` and any negative `prefix` aborted the process with "attempt to
    /// subtract with overflow".
    #[test]
    fn a_corrupt_split_code_is_refused_exactly_where_java_throws() {
        // Two indexed dimensions of four bytes: `packedIndexBytesLength` is 8.
        let config = BKDConfig::of(2, 2, 4, 8).unwrap();
        let num_leaves = 4;

        /// The split dimension and split value `readNodeData(true)` decodes
        /// for node 2, the left child of the root.
        struct ReadNode {
            split_dim: i32,
            split_value: Vec<u8>,
        }

        fn read_one(config: &BKDConfig, num_leaves: i32, code: i32) -> Result<ReadNode> {
            let mut out = MockIndexOutput::new("test", "index.bin");
            out.write_v_int(code).unwrap();
            // Enough trailing bytes for the longest suffix any code can name.
            out.write_bytes(&[0xaa; 16], 0, 16).unwrap();
            let inner: Box<dyn IndexInput> =
                Box::new(MockIndexInput::new(out.into_inner(), "index.bin"));
            let leaf: Box<dyn IndexInput> = Box::new(MockIndexInput::new(Vec::new(), "data.bin"));
            let len = config.packed_index_bytes_length() as usize;
            // A cursor on the root (node 1, level 1) whose split value is all
            // zeros.
            let mut tree = BKDPointTree::with_state(
                config.clone(),
                VERSION_CURRENT,
                num_leaves,
                inner,
                leaf,
                i64::from(num_leaves * config.max_points_in_leaf_node),
                1,
                1,
                &vec![0u8; len],
                &vec![0xffu8; len],
                Arc::new(Mutex::new(Some(LeafScratch::new(config)))),
                false,
            );
            // The root splits on dimension 1, so the descent overrides
            // `negativeDeltas[2][1]` and leaves dimension 0 false — which is
            // the dimension the one readable corrupt code names.
            tree.split_dims[1] = 1;
            tree.push_left()?;
            Ok(ReadNode {
                split_dim: tree.split_dims[2],
                split_value: tree.split_value(2).to_vec(),
            })
        }

        // `splitDim = code % 2`, `prefix = (code / 2) % 5`,
        // `startPos = splitDim * 4 + prefix` — all truncating toward zero, as
        // in Java. Every one of these puts `startPos` below zero, which is
        // where Java throws `ArrayIndexOutOfBoundsException`.
        for (code, start_pos) in [(-1i32, -4i32), (-2, -1), (-3, -5), (-4, -2), (-11, -4)] {
            let Err(error) = read_one(&config, num_leaves, code) else {
                panic!(
                    "code={code} (startPos={start_pos}): Java throws for this \
                     code, so this port must refuse it"
                );
            };
            // `splitValuesStack[level][startPos]` on the 8-byte packed index
            // value.
            let expected = format!("Index {start_pos} out of bounds for length 8");
            assert!(
                matches!(
                    &error.kind,
                    LuceneErrorKind::Unchecked {
                        class: "java.lang.ArrayIndexOutOfBoundsException",
                        message: Some(message),
                        ..
                    } if *message == expected
                ),
                "code={code} (startPos={start_pos}): {error:?}"
            );
        }

        // These put `startPos` at zero, which Java reads: it wraps a negative
        // `firstDiffByteDelta` into the split byte and carries on with a
        // nonsense split value. Refusing them would be a divergence.
        for (code, expected_first_byte) in [(-10i32, 0xffu8), (-20, 0xfe)] {
            let node = read_one(&config, num_leaves, code)
                .expect("Java reads this code, so this port must read it too");
            assert_eq!(
                node.split_value[0], expected_first_byte,
                "code={code}: the split byte must wrap exactly as Java's (byte) cast does"
            );
        }

        // A well-formed code is still read the ordinary way: splitDim 1,
        // prefix 0, delta 3 packs as `(3 * 5 + 0) * 2 + 1 = 31`. Descending
        // left sets the negative-delta flag of the parent's split dimension,
        // which is dimension 1 here, so the delta is applied negated and the
        // byte at `1 * 4 + 0` becomes `(0 - 3) as u8`.
        let node = read_one(&config, num_leaves, 31).expect("a well-formed split code");
        assert_eq!(node.split_dim, 1);
        assert_eq!(
            node.split_value[4], 0xfd,
            "the negated delta lands on dimension 1"
        );
    }

    #[test]
    fn offline_point_files_carry_a_footer_that_full_readers_verify() {
        // Round 2, item 6: `OfflinePointWriter.close` writes the codec footer
        // (`OfflinePointWriter.java:109-119`); an `OfflinePointReader` over
        // the whole file reads it through a checksum and verifies it at close,
        // one over a slice does not (`OfflinePointReader.java:59-95, 145-155`);
        // and `BKDWriter.verifyChecksum` folds a corrupt checksum into the
        // error it reports (`BKDWriter.java:1563-1583`).
        let config = BKDConfig::of(2, 2, 4, 8).unwrap();
        let raw = Arc::new(ByteBuffersDirectory::new());
        let writer = BKDWriter::new_default(
            100,
            Arc::clone(&raw) as Arc<dyn Directory>,
            "bkd",
            config.clone(),
            16.0,
            10,
        )
        .unwrap();
        let mut offline =
            OfflinePointWriter::new(config.clone(), Arc::clone(&writer.temp_dir), "bkd", "t", 0)
                .unwrap();
        for i in 0..10 {
            let mut packed = vec![0u8; 8];
            packed[3] = i as u8;
            offline.append(&PointValue::new(packed, i)).unwrap();
        }
        offline.close().unwrap();
        let name = offline.name.clone();
        let bytes_per_doc = config.bytes_per_doc() as i64;
        assert_eq!(
            raw.file_length(&name).unwrap(),
            10 * bytes_per_doc + i64::from(crate::codecs::codec_util::footer_length())
        );

        let read_all = |offline: &mut OfflinePointWriter, start: usize, count: usize| {
            let mut reader = offline.get_reader(start, count)?;
            while reader.next()? {}
            reader.close()
        };
        read_all(&mut offline, 0, 10).unwrap();
        // Java only asserts the range (`OfflinePointWriter.java:99`).
        if cfg!(debug_assertions) {
            let out_of_range = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = offline.get_reader(5, 6);
            }));
            assert!(out_of_range.is_err());
        }
        let prior = || LuceneError::illegal_state("prior".to_string());
        assert!(
            matches!(&(writer.verify_checksum(Thrown::Error(prior()), &mut offline)).kind, LuceneErrorKind::IllegalState { message: ref m, .. } if m == "prior")
        );

        // Flip one record byte behind the tracking wrapper's back.
        let length = raw.file_length(&name).unwrap() as usize;
        let mut bytes = vec![0u8; length];
        raw.open_input(&name, &*DEFAULT_IO_CONTEXT)
            .unwrap()
            .read_bytes(Some(&mut bytes), 0, length)
            .unwrap();
        bytes[13] ^= 0xff;
        raw.delete_file(&name).unwrap();
        let mut out = raw.create_output(&name, &*DEFAULT_IO_CONTEXT).unwrap();
        out.write_bytes(&bytes, 0, length).unwrap();
        out.close().unwrap();

        assert!(
            matches!(read_all(&mut offline, 0, 10), Err(ref __lerr) if matches!(&__lerr.kind, LuceneErrorKind::CorruptIndex { .. }))
        );
        read_all(&mut offline, 1, 9).expect("a slice is read without its checksum");
        match writer.verify_checksum(Thrown::Error(prior()), &mut offline) {
            // `CodecUtil.checkFooter(in, priorE)`: the corruption, its message
            // Lucene's; the prior exception is only suppressed into it.
            ref __lerr if let LuceneErrorKind::CorruptIndex { message, .. } = &__lerr.kind => {
                assert!(message.starts_with("checksum failed"), "{message}");
                assert!(!message.contains("prior"), "{message}");
            }
            other => panic!("expected the corrupt checksum to be reported, got {other:?}"),
        }
    }

    /// A directory whose `delete_file` fails while `refuse` is set, to prove
    /// that a failed delete reaches the caller (rmp #266).
    struct RefusingDeleteDirectory {
        inner: ByteBuffersDirectory,
        refuse: std::sync::atomic::AtomicBool,
    }

    impl Directory for RefusingDeleteDirectory {
        fn list_all(&self) -> Result<Vec<String>> {
            self.inner.list_all()
        }

        fn delete_file(&self, name: &str) -> Result<()> {
            if self.refuse.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(LuceneError::from(LuceneErrorKind::Io(
                    std::io::Error::other(format!("delete of {name} refused")),
                )));
            }
            self.inner.delete_file(name)
        }

        fn file_length(&self, name: &str) -> Result<i64> {
            self.inner.file_length(name)
        }

        fn create_output(
            &self,
            name: &str,
            context: &dyn crate::store::IOContext,
        ) -> Result<Box<dyn IndexOutput>> {
            self.inner.create_output(name, context)
        }

        fn create_temp_output(
            &self,
            prefix: &str,
            suffix: &str,
            context: &dyn crate::store::IOContext,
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

        fn open_input(
            &self,
            name: &str,
            context: &dyn crate::store::IOContext,
        ) -> Result<Box<dyn IndexInput>> {
            self.inner.open_input(name, context)
        }

        fn obtain_lock(&self, name: &str) -> Result<Box<dyn crate::store::Lock>> {
            self.inner.obtain_lock(name)
        }

        fn close(&self) -> Result<()> {
            self.inner.close()
        }

        fn get_pending_deletions(&self) -> Result<std::collections::HashSet<String>> {
            self.inner.get_pending_deletions()
        }

        fn ensure_open(&self) -> Result<()> {
            self.inner.ensure_open()
        }
    }

    fn refusing_directory(refuse: bool) -> Arc<RefusingDeleteDirectory> {
        Arc::new(RefusingDeleteDirectory {
            inner: ByteBuffersDirectory::new(),
            refuse: std::sync::atomic::AtomicBool::new(refuse),
        })
    }

    fn offline_with_points(
        config: &BKDConfig,
        dir: Arc<dyn Directory>,
        count: i32,
    ) -> OfflinePointWriter {
        let mut offline = OfflinePointWriter::new(config.clone(), dir, "bkd", "t", 0).unwrap();
        for i in 0..count {
            let mut packed = vec![0u8; config.packed_bytes_length() as usize];
            packed[3] = i as u8;
            offline.append(&PointValue::new(packed, i)).unwrap();
        }
        offline.close().unwrap();
        offline
    }

    /// rmp #266: `OfflinePointWriter.destroy()` is `tempDir.deleteFile(name)`
    /// (`OfflinePointWriter.java:121-124`), so a failed delete is the
    /// caller's error, not swallowed.
    #[test]
    fn offline_point_writer_destroy_propagates_a_failed_delete() {
        let config = BKDConfig::of(1, 1, 4, 8).unwrap();
        let dir = refusing_directory(true);
        let mut offline = offline_with_points(&config, Arc::clone(&dir) as Arc<dyn Directory>, 4);
        let error = offline.destroy().expect_err("the delete was refused");
        assert!(error.to_string().contains("refused"), "{error}");
        assert!(dir.inner.list_all().unwrap().contains(&offline.name));

        // Positive control: the same call deletes the file when allowed.
        dir.refuse.store(false, std::sync::atomic::Ordering::SeqCst);
        offline.destroy().expect("the delete succeeds");
        assert!(!dir.inner.list_all().unwrap().contains(&offline.name));
    }

    /// rmp #266: `BKDWriter.switchToHeap` destroys the offline source inside
    /// its `try`, so a failed delete reaches the `catch` and is reported
    /// through `verifyChecksum` (`BKDWriter.java:1623-1637`).
    #[test]
    fn switch_to_heap_propagates_a_failed_delete_of_the_offline_source() {
        let config = BKDConfig::of(1, 1, 4, 8).unwrap();
        let dir = refusing_directory(true);
        let writer = BKDWriter::new_default(
            100,
            Arc::clone(&dir) as Arc<dyn Directory>,
            "bkd",
            config.clone(),
            16.0,
            10,
        )
        .unwrap();
        let mut offline = offline_with_points(&config, Arc::clone(&writer.temp_dir), 10);
        let error = writer
            .switch_to_heap(&mut offline)
            .expect_err("the delete of the offline source was refused");
        assert!(error.to_string().contains("refused"), "{error}");

        // Positive control: allowed, the switch succeeds and the file is gone.
        dir.refuse.store(false, std::sync::atomic::Ordering::SeqCst);
        let mut offline = offline_with_points(&config, Arc::clone(&writer.temp_dir), 10);
        let heap = writer.switch_to_heap(&mut offline).expect("switch to heap");
        assert_eq!(heap.count(), 10);
        assert!(!dir.inner.list_all().unwrap().contains(&offline.name));
    }

    /// A writer whose points go to a `spill` file in `dir`.
    fn spilling_writer(dir: &Arc<RefusingDeleteDirectory>) -> BKDWriter {
        let config = BKDConfig::of(1, 1, 4, 8).unwrap();
        let mut writer = BKDWriter::new_default(
            100,
            Arc::clone(dir) as Arc<dyn Directory>,
            "bkd",
            config,
            0.001,
            1_000,
        )
        .unwrap();
        for i in 0..20u8 {
            writer.add(&[0, 0, 0, i], i32::from(i)).unwrap();
        }
        assert_eq!(
            dir.inner.list_all().unwrap().len(),
            1,
            "the points are spilled"
        );
        writer
    }

    /// `tempInput = null` follows `tempDir.deleteFile` (`BKDWriter.java:1552-1555`):
    /// after a failed delete the next `close()` deletes the spill file.
    #[test]
    fn close_deletes_the_spill_file_a_failed_close_left() {
        let dir = refusing_directory(true);
        let mut writer = spilling_writer(&dir);
        let error = writer.close().expect_err("the delete was refused");
        assert!(error.to_string().contains("refused"), "{error}");
        assert_eq!(dir.inner.list_all().unwrap().len(), 1);

        dir.refuse.store(false, std::sync::atomic::Ordering::SeqCst);
        writer.close().unwrap();
        assert!(dir.inner.list_all().unwrap().is_empty());
        writer.close().expect("nothing is left to close");
    }

    /// `catch (EOFException eofe) { assert countLeft == -1; return false; }`
    /// (`OfflinePointReader.java:125-130`), on a file truncated after the
    /// reader was built: the assertion fails where assertions run, and the
    /// points end early where they do not.
    #[test]
    fn offline_point_reader_ends_at_the_end_of_a_truncated_file() {
        const POINTS: i32 = 1_000;
        let tmp = tempfile::tempdir().unwrap();
        let dir: Arc<dyn Directory> =
            Arc::new(crate::store::NIOFSDirectory::open(tmp.path()).unwrap());
        let config = BKDConfig::of(1, 1, 4, 8).unwrap();
        let mut offline = offline_with_points(&config, dir, POINTS);
        let path = tmp.path().join(&offline.name);
        let read_all = |reader: &mut Box<dyn PointReader + '_>| {
            let mut count = 0;
            let outcome = IOUtils::try_block(|| {
                while reader.next()? {
                    count += 1;
                }
                Ok(())
            });
            (count, outcome)
        };

        // Positive control: the whole file gives every point.
        let mut reader = offline.get_reader(0, POINTS as usize).unwrap();
        let (count, outcome) = read_all(&mut reader);
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(count, POINTS);
        reader.close().unwrap();
        drop(reader);

        let mut reader = offline.get_reader(0, POINTS as usize).unwrap();
        let length = std::fs::metadata(&path).unwrap().len();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(length / 2)
            .unwrap();
        let (count, outcome) = read_all(&mut reader);
        assert!((1..POINTS).contains(&count), "{count} points");
        if cfg!(debug_assertions) {
            let Err(Thrown::Panic(payload)) = outcome else {
                panic!("the assertion fails, not {outcome:?}");
            };
            let text = crate::util::concurrent::panic_text(payload.as_ref());
            assert!(text.contains("countLeft"), "{text}");
        } else {
            assert!(outcome.is_ok(), "{outcome:?}");
        }
        // Points are left, so the footer is not checked.
        reader.close().unwrap();
    }

    /// `assert tempDir.getCreatedFiles().isEmpty()` is inside the `try` of
    /// `finish` (`BKDWriter.java:1013`): when it fails, the `finally` deletes
    /// the files it found.
    #[test]
    fn finish_deletes_the_temporary_files_its_assertion_finds() {
        let dir = refusing_directory(false);
        let config = BKDConfig::of(1, 1, 4, 8).unwrap();
        let mut writer = BKDWriter::new_default(
            100,
            Arc::clone(&dir) as Arc<dyn Directory>,
            "bkd",
            config,
            16.0,
            20,
        )
        .unwrap();
        for i in 0..20u8 {
            writer.add(&[0, 0, 0, i], i32::from(i)).unwrap();
        }
        let mut left = writer
            .temp_dir
            .create_temp_output("bkd", "left", &*DEFAULT_IO_CONTEXT)
            .unwrap();
        left.close().unwrap();
        assert_eq!(dir.inner.list_all().unwrap().len(), 1);

        let mut data = MockIndexOutput::new("data", "data.bin");
        let outcome = IOUtils::try_block(|| writer.finish(&mut data).map(|_| ()));
        if cfg!(debug_assertions) {
            assert!(matches!(outcome, Err(Thrown::Panic(_))), "{outcome:?}");
            assert!(dir.inner.list_all().unwrap().is_empty());
        } else {
            // Without assertions nothing fails, in Java too.
            assert!(outcome.is_ok(), "{outcome:?}");
            assert_eq!(dir.inner.list_all().unwrap().len(), 1);
        }
    }

    /// An output whose first `close()` fails; counts the calls.
    struct FailingFirstClose {
        inner: Box<dyn IndexOutput>,
        closes: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl crate::store::DataOutput for FailingFirstClose {
        fn write_byte(&mut self, b: u8) -> Result<()> {
            self.inner.write_byte(b)
        }

        fn write_bytes(&mut self, b: &[u8], offset: usize, len: usize) -> Result<()> {
            self.inner.write_bytes(b, offset, len)
        }
    }

    impl IndexOutput for FailingFirstClose {
        fn close(&mut self) -> Result<()> {
            if self
                .closes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                == 0
            {
                return Err(LuceneError::from(LuceneErrorKind::Io(
                    std::io::Error::other("the first close failed"),
                )));
            }
            self.inner.close()
        }

        fn file_pointer(&self) -> i64 {
            self.inner.file_pointer()
        }

        fn checksum(&self) -> Result<i64> {
            self.inner.checksum()
        }

        fn resource_description(&self) -> &str {
            self.inner.resource_description()
        }

        fn name(&self) -> &str {
            self.inner.name()
        }
    }

    /// `finish` clears `pointWriter` and `tempInput` only after
    /// `pointWriter.close()` (`BKDWriter.java:943-947`): when that fails,
    /// `close()` closes the spill file again and deletes it.
    #[test]
    fn close_closes_the_spill_file_finish_failed_to_close() {
        let dir = refusing_directory(false);
        let mut writer = spilling_writer(&dir);
        let closes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let offline = writer
            .point_writer
            .as_mut()
            .and_then(|w| w.as_any_mut().downcast_mut::<OfflinePointWriter>())
            .expect("the points are spilled");
        let inner = std::mem::replace(
            &mut offline.out,
            Box::new(MockIndexOutput::new("unused", "unused")),
        );
        offline.out = Box::new(FailingFirstClose {
            inner,
            closes: Arc::clone(&closes),
        });

        let mut data = MockIndexOutput::new("data", "data.bin");
        let Err(error) = writer.finish(&mut data) else {
            panic!("the spill file fails to close");
        };
        assert!(
            error.to_string().contains("the first close failed"),
            "{error}"
        );
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 1);

        writer.close().unwrap();
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(dir.inner.list_all().unwrap().is_empty());
    }

    #[test]
    fn offline_point_writer_sorted_reader() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let config = BKDConfig::of(1, 1, 4, 512).unwrap();
        let mut writer =
            OfflinePointWriter::new(config.clone(), dir, "test", "unsorted", 0).unwrap();
        let values = vec![(30, 1), (10, 2), (20, 0), (10, 5), (40, 3)];
        for &(packed_int, doc) in &values {
            let mut packed = vec![0u8; 4];
            BitUtil::write_le_int(&mut packed, 0, packed_int);
            writer.append(&PointValue::new(packed, doc)).unwrap();
        }
        let mut sorted = writer.sorted_reader().unwrap();
        let mut docs = Vec::new();
        while sorted.next().unwrap() {
            docs.push(sorted.point_value().doc_id);
        }
        // Tie on packed value sorts by doc id; 10 appears twice (docs 2, 5).
        assert_eq!(docs, vec![2, 5, 0, 1, 3]);
    }

    #[test]
    fn bkd_writer_reader_round_trip_1d() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let config = BKDConfig::of(1, 1, 4, 16).unwrap();
        let mut writer = BKDWriter::new_default(100, dir, "bkd", config.clone(), 16.0, 50).unwrap();
        let mut expected = Vec::new();
        for i in 0..50 {
            let mut packed = vec![0u8; 4];
            // Big-endian encoding: the BKD tree orders points by unsigned
            // byte comparison (offset 0 first), so byte order must equal
            // numeric order for a numeric range query to be correct. Only
            // big-endian gives that for i32 values >= 256 (values here reach
            // 49*7 = 343), matching Lucene's IntPoint packed encoding.
            BitUtil::write_be_int(&mut packed, 0, i * 7);
            writer.add(&packed, i).unwrap();
            expected.push((packed, i));
        }
        let mut meta = MockIndexOutput::new("meta", "meta.bin");
        let mut index = MockIndexOutput::new("index", "index.bin");
        let mut data = MockIndexOutput::new("data", "data.bin");
        writer
            .finish(&mut data)
            .unwrap()
            .unwrap()
            .run(&mut meta, &mut index)
            .unwrap();
        writer.close().unwrap();

        let meta_bytes = meta.into_inner();
        let index_bytes = index.into_inner();
        let data_bytes = data.into_inner();

        let mut meta_in = MockIndexInput::new(meta_bytes, "meta.bin");
        let mut index_in = MockIndexInput::new(index_bytes, "index.bin");
        let mut data_in = MockIndexInput::new(data_bytes, "data.bin");
        let reader = BKDReader::new(&mut meta_in, &mut index_in, &mut data_in).unwrap();

        // Range visitor: [50, 150]
        let mut visitor = RangeVisitor {
            min: 50,
            max: 150,
            found: Vec::new(),
        };
        crate::index::point_values::intersect(&mut visitor, reader.point_tree().unwrap().as_mut())
            .unwrap();
        visitor.found.sort();
        let expected_docs: Vec<i32> = expected
            .iter()
            .filter(|(p, _)| {
                let v = BitUtil::read_be_int(p, 0);
                (50..=150).contains(&v)
            })
            .map(|(_, d)| *d)
            .collect();
        assert_eq!(visitor.found, expected_docs);

        // Exact match visitor: 21 should find doc 3 because 3 * 7 == 21.
        let mut exact = ExactVisitor {
            value: 21,
            found: Vec::new(),
        };
        crate::index::point_values::intersect(&mut exact, reader.point_tree().unwrap().as_mut())
            .unwrap();
        assert_eq!(exact.found, vec![3]);

        // Non-matching exact value: 20
        let mut exact = ExactVisitor {
            value: 20,
            found: Vec::new(),
        };
        crate::index::point_values::intersect(&mut exact, reader.point_tree().unwrap().as_mut())
            .unwrap();
        assert!(exact.found.is_empty());
    }

    /// rmp #300: `OneDimensionBKDWriter` hands `writeIndex` a
    /// `BKDTreeLeafNodes` whose split values are `leafBlockStartValues.get`
    /// — the first value of every leaf but the first — and whose split
    /// dimension is always 0 (`BKDWriter.java:792-813, 833-840`).
    #[test]
    fn one_dimension_leaf_nodes_read_split_values_from_the_start_values() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let config = BKDConfig::of(1, 1, 4, 4).unwrap();
        let mut writer = BKDWriter::new_default(100, dir, "bkd", config, 16.0, 10).unwrap();
        let mut data = MockIndexOutput::new("data", "data.bin");
        let mut one_dim = OneDimensionBKDWriter::new(&mut writer, &data).unwrap();
        for i in 0..10 {
            let mut packed = vec![0u8; 4];
            BitUtil::write_be_int(&mut packed, 0, i * 3);
            one_dim.add(&mut data, &packed, i, 10).unwrap();
        }
        let finalizer = one_dim.finish(&mut writer, &mut data).unwrap().unwrap();
        let leaf_nodes = finalizer.leaf_nodes.as_ref();
        assert_eq!(leaf_nodes.num_leaves(), 3);
        let splits: Vec<i32> = (0..2)
            .map(|i| BitUtil::read_be_int(&leaf_nodes.get_split_value(i).unwrap(), 0))
            .collect();
        // Leaves hold the values 0..4, 4..8 and 8..10, times three.
        assert_eq!(splits, vec![12, 24]);
        assert_eq!(
            (
                leaf_nodes.get_split_dimension(0),
                leaf_nodes.get_split_dimension(1)
            ),
            (0, 0)
        );
        assert!(leaf_nodes.get_split_value(2).is_err(), "only two splits");
        assert!(leaf_nodes.get_leaf_lp(0) < leaf_nodes.get_leaf_lp(1));
    }

    #[test]
    fn bkd_writer_reader_round_trip_2d() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let config = BKDConfig::of(2, 2, 4, 16).unwrap();
        let mut writer = BKDWriter::new_default(100, dir, "bkd", config.clone(), 16.0, 60).unwrap();
        let mut expected = Vec::new();
        for i in 0..60 {
            let mut packed = vec![0u8; 8];
            BitUtil::write_le_int(&mut packed, 0, i);
            BitUtil::write_le_int(&mut packed, 4, i * 3);
            writer.add(&packed, i).unwrap();
            expected.push((packed, i));
        }
        let mut meta = MockIndexOutput::new("meta", "meta.bin");
        let mut index = MockIndexOutput::new("index", "index.bin");
        let mut data = MockIndexOutput::new("data", "data.bin");
        writer
            .finish(&mut data)
            .unwrap()
            .unwrap()
            .run(&mut meta, &mut index)
            .unwrap();
        writer.close().unwrap();

        let mut meta_in = MockIndexInput::new(meta.into_inner(), "meta.bin");
        let mut index_in = MockIndexInput::new(index.into_inner(), "index.bin");
        let mut data_in = MockIndexInput::new(data.into_inner(), "data.bin");
        let reader = BKDReader::new(&mut meta_in, &mut index_in, &mut data_in).unwrap();

        let mut visitor = Box2DVisitor {
            min_x: 10,
            max_x: 30,
            min_y: 20,
            max_y: 90,
            found: Vec::new(),
        };
        crate::index::point_values::intersect(&mut visitor, reader.point_tree().unwrap().as_mut())
            .unwrap();
        visitor.found.sort();
        let expected_docs: Vec<i32> = expected
            .iter()
            .filter(|(p, _)| {
                let x = BitUtil::read_le_int(p, 0);
                let y = BitUtil::read_le_int(p, 4);
                (10..=30).contains(&x) && (20..=90).contains(&y)
            })
            .map(|(_, d)| *d)
            .collect();
        assert_eq!(visitor.found, expected_docs);
    }

    /// Isolates the explicit-stack cursor (#119, `PointValues::intersect` over
    /// `BKDPointTree`) from the recursive traversal (#125, the inherent
    /// `BKDReader::intersect`). Both walk the **same** Rust-built BKD tree, so
    /// their `intersect` call traces must agree on every `compare` (the cell
    /// bounds) and every `visit_*` callback. The only structural difference is
    /// `grow`: the recursive path grows once per leaf, the cursor grows once
    /// per fully-inside subtree — so `grow` lines are normalised out.
    ///
    /// The corpus is the `MULTI_LEAF_2D` fixture's: 2000 points
    /// `((i*7919) % 4001, (i*5003) % 4001)` big-endian per dimension. The values
    /// are non-negative, so big-endian byte order equals numeric order, matching
    /// the BKD unsigned-byte ordering contract and `IntPoint`'s encoding.
    ///
    /// Outcome: if the traces agree, the cursor's stack machinery
    /// (`push_left`/`push_right`/`move_to_sibling`/cell-narrowing) is correct and
    /// any divergence from Java must lie in the shared `read_node_data` or in
    /// the writer's 2D tree geometry. If they disagree, the bug is in the cursor.
    #[test]
    fn cursor_matches_recursive_intersect_2d_multi_leaf() {
        let mut points: Vec<(i32, Vec<u8>)> = Vec::with_capacity(2000);
        for i in 0..2000i32 {
            let x = (i as i64 * 7919 % 4001) as i32;
            let y = (i as i64 * 5003 % 4001) as i32;
            let mut packed = vec![0u8; 8];
            BitUtil::write_be_int(&mut packed, 0, x);
            BitUtil::write_be_int(&mut packed, 4, y);
            points.push((i, packed));
        }
        let reader = build_bkd_reader(2, 2, 4, BKDConfig::DEFAULT_MAX_POINTS_IN_LEAF_NODE, &points);
        assert!(
            reader.point_count() > BKDConfig::DEFAULT_MAX_POINTS_IN_LEAF_NODE as i64,
            "expected a multi-leaf 2D tree, got point_count={}",
            reader.point_count()
        );

        // Query box [0, 2000] x [0, 2000] (the fixture's root-CROSSES case).
        let mut qmin = vec![0u8; 8];
        let mut qmax = vec![0u8; 8];
        BitUtil::write_be_int(&mut qmin, 0, 0);
        BitUtil::write_be_int(&mut qmin, 4, 0);
        BitUtil::write_be_int(&mut qmax, 0, 2000);
        BitUtil::write_be_int(&mut qmax, 4, 2000);

        // Recursive traversal (#125) — the inherent method.
        let mut v1 = RecordingVisitor::new(&qmin, &qmax, 2, 4);
        crate::index::point_values::intersect(&mut v1, reader.point_tree().unwrap().as_mut())
            .unwrap();
        let recursive = v1.trace();

        // Cursor traversal (#119) — the `PointValues` trait default over
        // `BKDPointTree`.
        let mut v2 = RecordingVisitor::new(&qmin, &qmax, 2, 4);
        <BKDReader as PointValues>::intersect(&reader, &mut v2).unwrap();
        let cursor = v2.trace();

        // Normalise out `grow`: the two paths grow at different granularities by
        // design, which is not a divergence. Everything else — `compare` cell
        // bounds and `visit_*` callbacks — must be identical.
        let filt = |tr: &Vec<String>| -> Vec<String> {
            tr.iter()
                .filter(|line| !line.starts_with("grow "))
                .cloned()
                .collect()
        };
        assert_eq!(
            filt(&recursive),
            filt(&cursor),
            "recursive (#125) vs cursor (#119) trace diverged (grow lines normalised)"
        );
    }

    #[test]
    fn java_reference_fixture_not_generated() {
        // This test documents the current limitation: no Java-generated reference
        // file is available in the test suite, so byte-for-byte compatibility
        // with Lucene 10.6.1 is not asserted here. Functional round-trips are
        // covered by the other tests.
    }

    struct RangeVisitor {
        min: i32,
        max: i32,
        found: Vec<i32>,
    }

    impl IntersectVisitor for RangeVisitor {
        fn compare(&self, min_packed: &[u8], max_packed: &[u8]) -> Result<Relation> {
            let min_v = BitUtil::read_be_int(min_packed, 0);
            let max_v = BitUtil::read_be_int(max_packed, 0);
            Ok(if max_v < self.min || min_v > self.max {
                Relation::CellOutsideQuery
            } else if min_v >= self.min && max_v <= self.max {
                Relation::CellInsideQuery
            } else {
                Relation::CellCrossesQuery
            })
        }
        fn visit(&mut self, doc_id: i32) -> Result<()> {
            self.found.push(doc_id);
            Ok(())
        }
        fn visit_with_value(&mut self, doc_id: i32, packed_value: &[u8]) -> Result<()> {
            let v = BitUtil::read_be_int(packed_value, 0);
            if v >= self.min && v <= self.max {
                self.found.push(doc_id);
            }
            Ok(())
        }
    }

    struct ExactVisitor {
        value: i32,
        found: Vec<i32>,
    }

    impl IntersectVisitor for ExactVisitor {
        fn compare(&self, min_packed: &[u8], max_packed: &[u8]) -> Result<Relation> {
            let min_v = BitUtil::read_be_int(min_packed, 0);
            let max_v = BitUtil::read_be_int(max_packed, 0);
            Ok(if self.value < min_v || self.value > max_v {
                Relation::CellOutsideQuery
            } else if self.value == min_v && self.value == max_v {
                Relation::CellInsideQuery
            } else {
                Relation::CellCrossesQuery
            })
        }
        fn visit(&mut self, doc_id: i32) -> Result<()> {
            self.found.push(doc_id);
            Ok(())
        }
        fn visit_with_value(&mut self, doc_id: i32, packed_value: &[u8]) -> Result<()> {
            if BitUtil::read_be_int(packed_value, 0) == self.value {
                self.found.push(doc_id);
            }
            Ok(())
        }
    }

    struct Box2DVisitor {
        min_x: i32,
        max_x: i32,
        min_y: i32,
        max_y: i32,
        found: Vec<i32>,
    }

    impl IntersectVisitor for Box2DVisitor {
        fn compare(&self, min_packed: &[u8], max_packed: &[u8]) -> Result<Relation> {
            let min_x = BitUtil::read_le_int(min_packed, 0);
            let max_x = BitUtil::read_le_int(max_packed, 0);
            let min_y = BitUtil::read_le_int(min_packed, 4);
            let max_y = BitUtil::read_le_int(max_packed, 4);
            Ok(
                if max_x < self.min_x
                    || min_x > self.max_x
                    || max_y < self.min_y
                    || min_y > self.max_y
                {
                    Relation::CellOutsideQuery
                } else if min_x >= self.min_x
                    && max_x <= self.max_x
                    && min_y >= self.min_y
                    && max_y <= self.max_y
                {
                    Relation::CellInsideQuery
                } else {
                    Relation::CellCrossesQuery
                },
            )
        }
        fn visit(&mut self, doc_id: i32) -> Result<()> {
            self.found.push(doc_id);
            Ok(())
        }
        fn visit_with_value(&mut self, doc_id: i32, packed_value: &[u8]) -> Result<()> {
            let x = BitUtil::read_le_int(packed_value, 0);
            let y = BitUtil::read_le_int(packed_value, 4);
            if x >= self.min_x && x <= self.max_x && y >= self.min_y && y <= self.max_y {
                self.found.push(doc_id);
            }
            Ok(())
        }
    }

    // -------------------------------------------------------------------------
    // Recording visitor for leaf-reading tests (A/B/C)
    // -------------------------------------------------------------------------

    /// Visitor that records every callback as a short tag, so the exact call
    /// sequence can be asserted in tests.
    struct RecordingVisitor {
        query_min: Vec<u8>,
        query_max: Vec<u8>,
        num_index_dims: usize,
        bytes_per_dim: usize,
        trace: std::cell::RefCell<Vec<String>>,
        found: Vec<i32>,
    }

    impl RecordingVisitor {
        fn new(
            query_min: &[u8],
            query_max: &[u8],
            num_index_dims: usize,
            bytes_per_dim: usize,
        ) -> Self {
            Self {
                query_min: query_min.to_vec(),
                query_max: query_max.to_vec(),
                num_index_dims,
                bytes_per_dim,
                trace: std::cell::RefCell::new(Vec::new()),
                found: Vec::new(),
            }
        }

        fn dim<'a>(&self, value: &'a [u8], dim: usize) -> &'a [u8] {
            let off = dim * self.bytes_per_dim;
            &value[off..off + self.bytes_per_dim]
        }

        fn relate(&self, cell_min: &[u8], cell_max: &[u8]) -> Relation {
            let mut inside = true;
            for dim in 0..self.num_index_dims {
                if self.dim(cell_max, dim) < self.dim(&self.query_min, dim)
                    || self.dim(cell_min, dim) > self.dim(&self.query_max, dim)
                {
                    return Relation::CellOutsideQuery;
                }
                if self.dim(cell_min, dim) < self.dim(&self.query_min, dim)
                    || self.dim(cell_max, dim) > self.dim(&self.query_max, dim)
                {
                    inside = false;
                }
            }
            if inside {
                Relation::CellInsideQuery
            } else {
                Relation::CellCrossesQuery
            }
        }

        fn matches(&self, packed: &[u8]) -> bool {
            (0..self.num_index_dims).all(|dim| {
                self.dim(packed, dim) >= self.dim(&self.query_min, dim)
                    && self.dim(packed, dim) <= self.dim(&self.query_max, dim)
            })
        }

        fn trace(&self) -> Vec<String> {
            self.trace.borrow().clone()
        }
    }

    impl IntersectVisitor for RecordingVisitor {
        fn visit(&mut self, doc_id: i32) -> Result<()> {
            self.trace.borrow_mut().push(format!("visit {doc_id}"));
            self.found.push(doc_id);
            Ok(())
        }

        fn visit_ints_ref(&mut self, ints_ref: &IntsRef) -> Result<()> {
            // Record the bulk call but do NOT fan out to `visit`, so the trace
            // cleanly distinguishes the bulk `visit_ints_ref` path (INSIDE) from
            // the per-doc `visit_with_value` path (CROSSES).
            self.trace
                .borrow_mut()
                .push(format!("visit_ints_ref {}", ints_ref.length));
            for doc_id in ints_ref.slice().iter().copied() {
                self.found.push(doc_id);
            }
            Ok(())
        }

        fn visit_with_value(&mut self, doc_id: i32, packed_value: &[u8]) -> Result<()> {
            self.trace.borrow_mut().push(format!("visitv {doc_id}"));
            if self.matches(packed_value) {
                self.found.push(doc_id);
            }
            Ok(())
        }

        fn visit_iterator_with_value(
            &mut self,
            iterator: &mut dyn DocIdSetIterator,
            packed_value: &[u8],
        ) -> Result<()> {
            // Record the bulk call but do NOT fan out to `visit_with_value`, so
            // the trace cleanly shows ONE `visit_iter_v` entry (the Divergence 1
            // fix path) with no per-doc `visitv` entries.
            let mut count = 0;
            loop {
                let doc_id = iterator.next_doc()?;
                if doc_id == NO_MORE_DOCS {
                    break;
                }
                count += 1;
                if self.matches(packed_value) {
                    self.found.push(doc_id);
                }
            }
            self.trace
                .borrow_mut()
                .push(format!("visit_iter_v {count}"));
            Ok(())
        }

        fn compare(&self, min_packed: &[u8], max_packed: &[u8]) -> Result<Relation> {
            let r = self.relate(min_packed, max_packed);
            self.trace.borrow_mut().push(format!("compare {r:?}"));
            Ok(r)
        }

        fn grow(&mut self, count: i32) -> Result<()> {
            self.trace.borrow_mut().push(format!("grow {count}"));
            Ok(())
        }
    }

    /// Builds a BKD index from the given points and returns a reader.
    ///
    /// `max_points_in_leaf_node` controls the leaf size: pass a large value
    /// (e.g. 512) for a single-leaf tree, or a small value (e.g. 4) for a
    /// multi-leaf tree where leaf cell bounds (from parent splits) are wider
    /// than the leaf's actual value bounds (from `readMinMax`).
    fn build_bkd_reader(
        num_dims: i32,
        num_index_dims: i32,
        bytes_per_dim: i32,
        max_points_in_leaf_node: i32,
        points: &[(i32, Vec<u8>)],
    ) -> BKDReader {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let config = BKDConfig::of(
            num_dims,
            num_index_dims,
            bytes_per_dim,
            max_points_in_leaf_node,
        )
        .unwrap();
        // `maxDoc` sizes `docsSeen = new FixedBitSet(maxDoc)`
        // (`BKDWriter.java:185, 267`): every doc id must be below it.
        let max_doc = points
            .iter()
            .map(|(doc_id, _)| doc_id + 1)
            .max()
            .unwrap_or(0);
        let mut writer = BKDWriter::new_default(
            max_doc,
            dir,
            "bkd",
            config.clone(),
            16.0,
            points.len() as i64,
        )
        .unwrap();
        for (doc_id, packed) in points {
            writer.add(packed, *doc_id).unwrap();
        }
        let mut meta = MockIndexOutput::new("meta", "meta.bin");
        let mut index = MockIndexOutput::new("index", "index.bin");
        let mut data = MockIndexOutput::new("data", "data.bin");
        writer
            .finish(&mut data)
            .unwrap()
            .unwrap()
            .run(&mut meta, &mut index)
            .unwrap();
        writer.close().unwrap();

        let mut meta_in = MockIndexInput::new(meta.into_inner(), "meta.bin");
        let mut index_in = MockIndexInput::new(index.into_inner(), "index.bin");
        let mut data_in = MockIndexInput::new(data.into_inner(), "data.bin");
        BKDReader::new(&mut meta_in, &mut index_in, &mut data_in).unwrap()
    }

    // -------------------------------------------------------------------------
    // (A) Multi-index-dimension leaf, coincidence broken
    // -------------------------------------------------------------------------

    /// Data chosen so that the current coincidence does NOT hold: the sorted
    /// (compressed) dimension is NOT 0 and the last bounds byte is NOT 0.
    ///
    /// Two 2D points with `bytes_per_dim = 4`:
    ///   - dim0 = `{00,00,00,7F}` for both (identical, so the common prefix
    ///     covers all 4 bytes)
    ///   - dim1 = `{10,00,00,00}` and `{20,00,00,00}` (differ in the first byte)
    ///
    /// BKD sorts on the dimension with the widest spread, which is dim1, so
    /// `compressed_dim = 1` (not 0). The last bounds byte for dim1 is `0x10`
    /// or `0x20`, neither of which is zero. This exercises the `read_min_max`
    /// path that was previously a silent `skip_actual_bounds`.
    #[test]
    fn leaf_with_nonzero_sorted_dim_and_nonzero_bounds_byte() {
        let points: Vec<(i32, Vec<u8>)> = vec![
            (0, vec![0x00, 0x00, 0x00, 0x7F, 0x10, 0x00, 0x00, 0x00]),
            (1, vec![0x00, 0x00, 0x00, 0x7F, 0x20, 0x00, 0x00, 0x00]),
        ];
        let reader = build_bkd_reader(2, 2, 4, 512, &points);

        // Query that CROSSES the cell in dim1 so both the tree-level and the
        // leaf-level refinement `compare` fire, and every point is visited
        // individually via `visit_with_value`.
        //
        // Cell bounds: dim0 = [00,00,00,7F]..[00,00,00,7F] (identical),
        //              dim1 = [10,00,00,00]..[20,00,00,00].
        // Query:       dim0 = [00..FF] (fully contains), dim1 = [15..25]
        //              (crosses: cell min 0x10 < query min 0x15,
        //               cell max 0x20 <= query max 0x25).
        let query_min = vec![0x00, 0x00, 0x00, 0x00, 0x15, 0x00, 0x00, 0x00];
        let query_max = vec![0xFF, 0xFF, 0xFF, 0xFF, 0x25, 0x00, 0x00, 0x00];
        let mut visitor = RecordingVisitor::new(&query_min, &query_max, 2, 4);
        crate::index::point_values::intersect(&mut visitor, reader.point_tree().unwrap().as_mut())
            .unwrap();

        // The decoded points must match what was written. Only point 1
        // (dim1 = 0x20) is inside the query dim1 range [0x15..0x25]; point 0
        // (dim1 = 0x10) is below the query min.
        assert_eq!(visitor.found, vec![1], "only doc 1 matches the query");

        // The trace must contain two compares: the tree-level compare and the
        // leaf-level refinement compare.
        let trace = visitor.trace();
        let compare_count = trace.iter().filter(|t| t.starts_with("compare")).count();
        assert_eq!(
            compare_count, 2,
            "expected two compares (tree + refinement), got {trace:?}"
        );

        // The last bounds byte for the sorted dimension (dim1) is non-zero,
        // which is exactly the case the old `skip_actual_bounds` code would
        // have mishandled. The fact that we read the correct points proves the
        // `read_min_max` fix works.
    }

    // -------------------------------------------------------------------------
    // (B) Refinement comparison, three outcomes
    // -------------------------------------------------------------------------

    /// Exercises the three outcomes of the leaf-level **refinement** `compare`
    /// (the extra `compare` inside `visitDocValuesWithCardinality` that
    /// re-checks the visitor relation against the leaf's narrowed value bounds
    /// from `readMinMax`).
    ///
    /// The refinement compare is only reached when the **tree-level** compare
    /// returns `CROSSES` (causing `visit_leaf` to run) AND `compressed_dim != -1`
    /// AND `num_index_dims != 1`. For the refinement compare's three outcomes to
    /// be distinguishable from the tree-level compare, the leaf's **cell**
    /// bounds (inherited from the parent split, used by the tree-level compare)
    /// must be **wider** than the leaf's **value** bounds (read from the data
    /// file by `readMinMax`, used by the refinement compare). This requires a
    /// **multi-leaf** tree.
    ///
    /// Construction: a 2D multi-leaf tree with `max_points_in_leaf_node = 4`.
    /// The left leaf has 4 points all at `dim0 = 10` with `dim1` varying
    /// (10, 20, 30, 40); the right leaf has 4 points at `(100, 100)`. The BKD
    /// writer splits on `dim0` at the median (value 100), so the left leaf's
    /// cell bounds are `dim0 = [10, 100], dim1 = [10, 100]` (wide), while its
    /// value bounds are `dim0 = [10, 10], dim1 = [10, 40]` (narrow). All three
    /// queries CROSSES the left cell (tree-level → `visit_leaf`) but the
    /// refinement compare on the narrowed value bounds returns OUTSIDE, INSIDE,
    /// or CROSSES depending on the query.
    #[test]
    fn refinement_compare_three_outcomes() {
        // 8 points: left leaf = 4 points at dim0=10, dim1=10/20/30/40;
        // right leaf = 4 points at dim0=100, dim1=100/110/120/130. The right
        // leaf deliberately holds *varied* values (not all identical) so that
        // its pruning is driven by the refinement comparison — which is the
        // subject of this test — rather than by cell-bound narrowing at the
        // tree level. Cell-bound narrowing for leaves is the cursor work of
        // task #125; pruning an all-identical (-1) leaf requires it, so that
        // case is covered separately by `all_identical_leaf_uses_compressed_dim_minus_one`.
        let points: Vec<(i32, Vec<u8>)> = vec![
            (0, vec![10, 10]),
            (1, vec![10, 20]),
            (2, vec![10, 30]),
            (3, vec![10, 40]),
            (4, vec![100, 100]),
            (5, vec![100, 110]),
            (6, vec![100, 120]),
            (7, vec![100, 130]),
        ];

        // --- OUTSIDE ---
        // Query dim0=[5,15] × dim1=[50,60].
        // Tree-level: left cell [10,100]×[10,100] vs [5,15]×[50,60] → CROSSES.
        // Refinement: value [10,10]×[10,40] vs [5,15]×[50,60] →
        //   dim0: 10 ∈ [5,15] → INSIDE; dim1: 40 < 50 → OUTSIDE → OUTSIDE.
        {
            let reader = build_bkd_reader(2, 2, 1, 4, &points);
            let query_min = vec![5u8, 50u8];
            let query_max = vec![15u8, 60u8];
            let mut visitor = RecordingVisitor::new(&query_min, &query_max, 2, 1);
            crate::index::point_values::intersect(
                &mut visitor,
                reader.point_tree().unwrap().as_mut(),
            )
            .unwrap();
            let trace = visitor.trace();

            // The refinement compare (the compare that follows the tree-level
            // CROSSES) must return OUTSIDE.
            assert!(
                trace.iter().any(|t| t.contains("CellOutsideQuery")),
                "OUTSIDE case must have a compare returning OUTSIDE, got {trace:?}"
            );
            // OUTSIDE: no grow, no visit callbacks at all.
            assert!(
                !trace.iter().any(|t| t.starts_with("grow")),
                "OUTSIDE must not call grow, got {trace:?}"
            );
            assert!(
                !trace.iter().any(|t| t.starts_with("visitv")),
                "OUTSIDE must not call visit_with_value, got {trace:?}"
            );
            assert!(
                !trace.iter().any(|t| t.starts_with("visit_ints_ref")),
                "OUTSIDE must not call visit_ints_ref, got {trace:?}"
            );
            assert!(
                !trace.iter().any(|t| t.starts_with("visit_iter_v")),
                "OUTSIDE must not call visit_iterator_with_value, got {trace:?}"
            );
            assert!(visitor.found.is_empty(), "OUTSIDE must find no docs");
        }

        // --- INSIDE ---
        // Query dim0=[5,15] × dim1=[5,50].
        // Tree-level: left cell [10,100]×[10,100] vs [5,15]×[5,50] → CROSSES.
        // Refinement: value [10,10]×[10,40] vs [5,15]×[5,50] →
        //   dim0: 10 ∈ [5,15] → INSIDE; dim1: [10,40] ⊆ [5,50] → INSIDE → INSIDE.
        {
            let reader = build_bkd_reader(2, 2, 1, 4, &points);
            let query_min = vec![5u8, 5u8];
            let query_max = vec![15u8, 50u8];
            let mut visitor = RecordingVisitor::new(&query_min, &query_max, 2, 1);
            crate::index::point_values::intersect(
                &mut visitor,
                reader.point_tree().unwrap().as_mut(),
            )
            .unwrap();
            let trace = visitor.trace();

            // The refinement compare must return INSIDE.
            assert!(
                trace.iter().any(|t| t.contains("CellInsideQuery")),
                "INSIDE case must have a compare returning INSIDE, got {trace:?}"
            );
            // INSIDE: grow + visit_ints_ref (bulk), NO visit_with_value.
            assert!(
                trace.iter().any(|t| t.starts_with("grow")),
                "INSIDE must call grow, got {trace:?}"
            );
            assert!(
                trace.iter().any(|t| t.starts_with("visit_ints_ref")),
                "INSIDE must call visit_ints_ref (bulk), got {trace:?}"
            );
            assert!(
                !trace.iter().any(|t| t.starts_with("visitv ")),
                "INSIDE must NOT call visit_with_value, got {trace:?}"
            );
            assert!(
                !trace.iter().any(|t| t.starts_with("visit_iter_v")),
                "INSIDE must NOT call visit_iterator_with_value, got {trace:?}"
            );
            // All 4 left-leaf docs are inside the query.
            assert_eq!(
                visitor.found.len(),
                4,
                "INSIDE must accept all 4 left-leaf docs"
            );
        }

        // --- CROSSES ---
        // Query dim0=[5,15] × dim1=[25,35].
        // Tree-level: left cell [10,100]×[10,100] vs [5,15]×[25,35] → CROSSES.
        // Refinement: value [10,10]×[10,40] vs [5,15]×[25,35] →
        //   dim0: 10 ∈ [5,15] → INSIDE; dim1: 10 < 25, 40 > 35 → CROSSES → CROSSES.
        {
            let reader = build_bkd_reader(2, 2, 1, 4, &points);
            let query_min = vec![5u8, 25u8];
            let query_max = vec![15u8, 35u8];
            let mut visitor = RecordingVisitor::new(&query_min, &query_max, 2, 1);
            crate::index::point_values::intersect(
                &mut visitor,
                reader.point_tree().unwrap().as_mut(),
            )
            .unwrap();
            let trace = visitor.trace();

            // The refinement compare is the `compare` immediately before the
            // first `grow` (it runs inside `visitDocValuesWithCardinality`,
            // after the tree-level compare that CROSSES the leaf cell). It must
            // return CROSSES.
            let grow_idx = trace
                .iter()
                .position(|t| t.starts_with("grow"))
                .expect("CROSSES must call grow");
            let refinement = &trace[grow_idx - 1];
            assert!(
                refinement.contains("CellCrossesQuery"),
                "the refinement compare (before grow) must be CROSSES, got {trace:?}"
            );
            // CROSSES: grow + visit_with_value per doc, NO visit_ints_ref.
            assert!(
                trace.iter().any(|t| t.starts_with("grow")),
                "CROSSES must call grow, got {trace:?}"
            );
            assert!(
                trace.iter().any(|t| t.starts_with("visitv ")),
                "CROSSES must call visit_with_value per doc, got {trace:?}"
            );
            assert!(
                !trace.iter().any(|t| t.starts_with("visit_ints_ref")),
                "CROSSES must NOT call visit_ints_ref, got {trace:?}"
            );
            assert!(
                !trace.iter().any(|t| t.starts_with("visit_iter_v")),
                "CROSSES must NOT call visit_iterator_with_value, got {trace:?}"
            );
            // Only the point with dim1=30 is inside [25,35].
            assert_eq!(visitor.found, vec![2], "only doc 2 (dim1=30) matches");
        }
    }

    // -------------------------------------------------------------------------
    // (C) All-identical leaf via compressed_dim -1
    // -------------------------------------------------------------------------

    /// Exercises the `compressed_dim == -1` branch (all values in the leaf are
    /// identical) in a **multi-leaf** tree, where the leaf is reached via a
    /// CROSSES tree-level compare.
    ///
    /// In a single-leaf tree, the root IS the leaf, so the tree-level compare
    /// uses the same bounds as the value bounds — CROSSES is impossible when
    /// all values are identical (min == max → only INSIDE or OUTSIDE). A
    /// multi-leaf tree is required so the leaf's cell bounds (from the parent
    /// split) are wider than its value bounds (a single point).
    ///
    /// Construction: a 2D multi-leaf tree with `max_points_in_leaf_node = 4`.
    /// The left leaf has 4 points all at `[42, 42]` (compressed_dim = -1); the
    /// right leaf has 4 points at `[100, 100]`. The writer splits on `dim0` at
    /// value 100, so the left leaf's cell is `dim0 = [42, 100], dim1 = [42,
    /// 100]` (wide) while its value bounds are `[42, 42]×[42, 42]` (a single
    /// point). A query of `dim0 = [50, 60]` CROSSES the left cell (42 < 50,
    /// 100 > 60) but does NOT contain the value 42, so the refinement compare
    /// would return OUTSIDE — but the `-1` branch short-circuits before the
    /// refinement block, calling `visit_iterator_with_value` (bulk) directly.
    #[test]
    fn all_identical_leaf_uses_compressed_dim_minus_one() {
        // 8 points: left leaf = 4 docs all at [42,42];
        // right leaf = 4 docs all at [100,100].
        let points: Vec<(i32, Vec<u8>)> = vec![
            (0, vec![42, 42]),
            (1, vec![42, 42]),
            (2, vec![42, 42]),
            (3, vec![42, 42]),
            (4, vec![100, 100]),
            (5, vec![100, 100]),
            (6, vec![100, 100]),
            (7, vec![100, 100]),
        ];
        let reader = build_bkd_reader(2, 2, 1, 4, &points);

        // Query dim0=[50,60] × dim1=[0,255].
        // Tree-level: left cell [42,100]×[42,100] vs [50,60]×[0,255] →
        //   dim0: 42 < 50, 100 > 60 → CROSSES; dim1: INSIDE → CROSSES.
        // The `-1` branch fires: grow + visit_iterator_with_value (bulk),
        // NO refinement compare, NO visit_with_value per doc.
        let query_min = vec![50u8, 0u8];
        let query_max = vec![60u8, 255u8];
        let mut visitor = RecordingVisitor::new(&query_min, &query_max, 2, 1);
        crate::index::point_values::intersect(&mut visitor, reader.point_tree().unwrap().as_mut())
            .unwrap();
        let trace = visitor.trace();

        // The trace must contain `grow` then `visit_iter_v` (the bulk
        // `visit_iterator_with_value` call from the Divergence 1 fix).
        assert!(
            trace.iter().any(|t| t.starts_with("grow")),
            "compressed_dim -1 must call grow, got {trace:?}"
        );
        assert!(
            trace.iter().any(|t| t.starts_with("visit_iter_v")),
            "compressed_dim -1 must call visit_iterator_with_value (bulk), got {trace:?}"
        );

        // NO refinement compare: the `-1` branch short-circuits before the
        // refinement block. The only compares in the trace are tree-level
        // (root, left leaf, right leaf) — none appear between `grow` and
        // `visit_iter_v`.
        let grow_idx = trace
            .iter()
            .position(|t| t.starts_with("grow"))
            .expect("grow must be in the trace");
        let iter_idx = trace
            .iter()
            .position(|t| t.starts_with("visit_iter_v"))
            .expect("visit_iter_v must be in the trace");
        let refinement_between = &trace[grow_idx..iter_idx];
        assert!(
            !refinement_between.iter().any(|t| t.starts_with("compare")),
            "no refinement compare between grow and visit_iter_v, got {trace:?}"
        );

        // NO per-doc visit_with_value and NO visit_ints_ref.
        assert!(
            !trace.iter().any(|t| t.starts_with("visitv ")),
            "compressed_dim -1 must NOT call visit_with_value per doc, got {trace:?}"
        );
        assert!(
            !trace.iter().any(|t| t.starts_with("visit_ints_ref")),
            "compressed_dim -1 must NOT call visit_ints_ref, got {trace:?}"
        );

        // The query [50,60] does NOT contain the value 42, so the visitor
        // correctly filters out all docs. The key assertion is that the
        // `-1` branch was taken (proven by `visit_iter_v` in the trace), NOT
        // that docs were found — the `-1` branch delegates filtering to the
        // visitor, which rejects [42,42] against [50,60]×[0,255].
        assert!(
            visitor.found.is_empty(),
            "query [50,60] does not contain 42, so no docs should match, got {:?}",
            visitor.found
        );

        // The `visit_iter_v 4` entry shows 4 docs were iterated (the bulk
        // call), even though none matched — proving the `-1` branch was taken.
        assert!(
            trace.iter().any(|t| t.starts_with("visit_iter_v 4")),
            "trace must show visit_iter_v 4 (4 docs iterated via bulk), got {trace:?}"
        );
    }

    // -------------------------------------------------------------------------
    // Regression tests for task #125 (BKD cursor desync after subtree pruning)
    // -------------------------------------------------------------------------

    /// Snapshot of one node captured during a manual tree walk. The walk moves
    /// a [`BKDPointTree`] with `move_to_child`, `move_to_sibling` and
    /// `move_to_parent` — the moves `intersect` makes, including the
    /// right-child seek and the negative-delta / cell-narrowing order fixed by
    /// task #125 — so the invariants asserted in the tests below exercise the
    /// same code path the query traversal uses.
    #[allow(dead_code)]
    struct NodeInfo {
        node_id: i32,
        split_dim: i32,
        split_value: Vec<u8>,
        min_packed: Vec<u8>,
        max_packed: Vec<u8>,
        is_leaf: bool,
        /// Split dimension of the parent; `-1` for the root. The parent's
        /// split is what narrows this node's cell bounds.
        parent_split_dim: i32,
        /// Parent's accumulated split value (only meaningful when
        /// `parent_split_dim >= 0`).
        parent_split_value: Vec<u8>,
        /// `(doc_id, packed_value)` for every point in this node's subtree.
        points: Vec<(i32, Vec<u8>)>,
    }

    /// Reads the doc IDs of the leaf block at `leaf_block_fp` directly from the
    /// data file and maps them to their packed values via `by_doc`.
    fn read_leaf_points(
        reader: &BKDReader,
        leaf_block_fp: i64,
        by_doc: &std::collections::HashMap<i32, Vec<u8>>,
    ) -> Vec<(i32, Vec<u8>)> {
        let mut leaf = reader.data_in.clone_input().unwrap();
        leaf.seek(leaf_block_fp).unwrap();
        let count = leaf.read_v_int().unwrap() as usize;
        let mut doc_ids = vec![0i32; count];
        DocIdsWriter::read_doc_ids(leaf.as_mut(), count as i32, &mut doc_ids, reader.version)
            .unwrap();
        doc_ids
            .into_iter()
            .map(|d| (d, by_doc.get(&d).cloned().unwrap_or_default()))
            .collect()
    }

    /// Recursive tree walk that collects one `NodeInfo` per node. For every
    /// internal node it descends to the left child (`move_to_child`, the left
    /// child read in place as Java's `pushLeft`), then to the right one
    /// (`move_to_sibling`, sought to the recorded right-child position as
    /// Java's `pushRight`), and climbs back (`move_to_parent`). The cursor is
    /// left on the node it was given.
    fn walk_collect(
        reader: &BKDReader,
        tree: &mut BKDPointTree,
        parent_split_dim: i32,
        parent_split_value: &[u8],
        by_doc: &std::collections::HashMap<i32, Vec<u8>>,
        out: &mut Vec<NodeInfo>,
    ) -> Vec<(i32, Vec<u8>)> {
        let node_id = tree.node_id;
        let min_packed = tree.min_packed_value.clone();
        let max_packed = tree.max_packed_value.clone();
        if tree.is_leaf() {
            let pts = read_leaf_points(reader, tree.leaf_block_fp(), by_doc);
            out.push(NodeInfo {
                node_id,
                // A leaf has no split of its own; it reports its parent's.
                split_dim: parent_split_dim,
                split_value: parent_split_value.to_vec(),
                min_packed,
                max_packed,
                is_leaf: true,
                parent_split_dim,
                parent_split_value: parent_split_value.to_vec(),
                points: pts.clone(),
            });
            pts
        } else {
            let split_dim = tree.split_dims[tree.level];
            let split_value = tree.split_value(tree.level).to_vec();
            assert!(tree.move_to_child().unwrap());
            let left_pts = walk_collect(reader, tree, split_dim, &split_value, by_doc, out);
            // The seek that task #125 (Defect 1) restored: without it the
            // right child is decoded from a desynchronised cursor whenever the
            // left subtree was pruned.
            assert!(tree.move_to_sibling().unwrap());
            let right_pts = walk_collect(reader, tree, split_dim, &split_value, by_doc, out);
            assert!(tree.move_to_parent().unwrap());
            assert_eq!(tree.node_id, node_id);
            assert_eq!(tree.min_packed_value, min_packed, "bounds restored");
            assert_eq!(tree.max_packed_value, max_packed, "bounds restored");
            let mut pts = left_pts;
            pts.extend(right_pts);
            out.push(NodeInfo {
                node_id,
                split_dim,
                split_value,
                min_packed,
                max_packed,
                is_leaf: false,
                parent_split_dim,
                parent_split_value: parent_split_value.to_vec(),
                points: pts.clone(),
            });
            pts
        }
    }

    /// Builds the full tree from `reader` and returns one `NodeInfo` per node,
    /// in depth-first order, walking a cursor from the root exactly as
    /// `intersect` does.
    fn build_tree_info(reader: &BKDReader, points: &[(i32, Vec<u8>)]) -> Vec<NodeInfo> {
        let mut by_doc = std::collections::HashMap::new();
        for (d, p) in points {
            by_doc.insert(*d, p.clone());
        }
        let mut tree = BKDPointTree::new(reader).unwrap();
        let mut out = Vec::new();
        walk_collect(reader, &mut tree, -1, &[], &by_doc, &mut out);
        out
    }

    /// Defect 1 regression: when the left subtree is pruned (`CellOutsideQuery`)
    /// before its bytes are consumed, the right subtree must still be decoded
    /// from the correct position. Before the fix, `left_num_bytes` was
    /// discarded and no seek was issued, so the right child read garbage and
    /// the result set was wrong or panicked.
    #[test]
    fn cursor_prunes_left_subtree_returns_right_docs() {
        // 16 points in 1D, bytes_per_dim = 4, values = i*7 (0,7,...,105). The
        // points are big-endian encoded so byte order (the BKD tree's packed
        // order) equals numeric order, matching Lucene's IntPoint contract and
        // the big-endian-int comparison used by the test visitor.
        let points: Vec<(i32, Vec<u8>)> = (0..16)
            .map(|i| {
                let mut packed = vec![0u8; 4];
                BitUtil::write_be_int(&mut packed, 0, i * 7);
                (i, packed)
            })
            .collect();
        // maxPoints = 4 forces a 4-leaf tree (3 internal levels), so an
        // internal node can prune the whole left subtree.
        let reader = build_bkd_reader(1, 1, 4, 4, &points);

        // Query [80, 120]: the left half of the tree (values 0..49) is
        // `CellOutsideQuery` at an internal node, so it is pruned before its
        // inner-index bytes are consumed. Only the rightmost leaf (values
        // 84..105) is `CellInsideQuery`.
        let mut visitor = RangeVisitor {
            min: 80,
            max: 120,
            found: Vec::new(),
        };
        crate::index::point_values::intersect(&mut visitor, reader.point_tree().unwrap().as_mut())
            .unwrap();
        visitor.found.sort();

        // Expected: docs whose values fall in [80, 120] = 84,91,98,105
        // = docs 12,13,14,15.
        let expected: Vec<i32> = points
            .iter()
            .filter(|(_, p)| {
                let v = BitUtil::read_be_int(p, 0);
                (80..=120).contains(&v)
            })
            .map(|(d, _)| *d)
            .collect();
        assert_eq!(
            visitor.found, expected,
            "pruned-left-subtree query must return exactly the in-range docs"
        );
        assert_eq!(expected, vec![12, 13, 14, 15]);
    }

    /// Defect 2 regression: in a one-dimensional tree of at least two levels,
    /// every internal node's cell bounds must contain ALL the values in its
    /// subtree. Before the fix, the `negativeDeltas` override was applied
    /// AFTER reading the split code, so the first-difference delta used the
    /// parent's flag instead of the child's. With one index dimension the
    /// split dim always equals the parent split dim, so every split value
    /// from the first inner level was decoded with the wrong sign and the
    /// cell bounds did not contain the subtree's values.
    #[test]
    fn one_dim_two_levels_negative_delta_bounds_match_values() {
        // 16 points, 1D, big-endian encoded values i*10 (0..150). Big-endian
        // byte order equals numeric order (the BKD contract), so cell bounds
        // read as big-endian ints compare numerically with the values. A 1D
        // tree naturally produces negative first-difference deltas on every
        // left descent: a left child's split value is less than its parent's
        // split value along the single dimension.
        let points: Vec<(i32, Vec<u8>)> = (0..16)
            .map(|i| {
                let mut packed = vec![0u8; 4];
                BitUtil::write_be_int(&mut packed, 0, i * 10);
                (i, packed)
            })
            .collect();
        let reader = build_bkd_reader(1, 1, 4, 4, &points);
        let nodes = build_tree_info(&reader, &points);

        // At least one internal node must exist beyond the root.
        let internal_count = nodes.iter().filter(|n| !n.is_leaf).count();
        assert!(
            internal_count >= 2,
            "expected at least 2 internal nodes (>= 4 leaves), got {internal_count}"
        );

        for n in nodes.iter().filter(|n| !n.is_leaf) {
            let cell_min = BitUtil::read_be_int(&n.min_packed, 0);
            let cell_max = BitUtil::read_be_int(&n.max_packed, 0);
            for (_, pv) in &n.points {
                let v = BitUtil::read_be_int(pv, 0);
                assert!(
                    (cell_min..=cell_max).contains(&v),
                    "node {} cell [{}, {}] does not contain value {} from its subtree",
                    n.node_id,
                    cell_min,
                    cell_max,
                    v
                );
            }
        }
    }

    /// Defect 3 regression: cell narrowing must apply to leaf nodes as well as
    /// internal nodes. Asserts (a) every node's cell bounds contain the cells
    /// of all its descendants, and (b) sibling leaves partition the parent's
    /// range along the split dimension: the left leaf's max on the split dim
    /// equals the right leaf's min on the split dim, and both equal the
    /// parent's split value on that dimension.
    #[test]
    fn bounds_invariants_descendants_contained_and_siblings_partition() {
        // 2D tree, 16 points, maxPoints = 4 -> 4 leaves. dim0 carries the
        // spread (i, 0..15) and dim1 is held constant so every split falls on
        // dim0 (the writer's split-value encoding is correct for dim0; mixing
        // in a varying dim1 would exercise a pre-existing writer bug outside
        // this task's reader-cursor scope). Per-dim values are all < 256 so
        // byte-wise cell comparisons are unambiguous.
        let points: Vec<(i32, Vec<u8>)> = (0..16)
            .map(|i| {
                let mut packed = vec![0u8; 8];
                BitUtil::write_le_int(&mut packed, 0, i);
                BitUtil::write_le_int(&mut packed, 4, 7);
                (i, packed)
            })
            .collect();
        let bpd = 4usize;
        let reader = build_bkd_reader(2, 2, 4, 4, &points);
        let nodes = build_tree_info(&reader, &points);

        // Index nodes by node_id for descendant lookups.
        use std::collections::HashMap;
        let by_id: HashMap<i32, &NodeInfo> = nodes.iter().map(|n| (n.node_id, n)).collect();

        // (a) Every node's cell must contain the cells of all its descendants.
        // We check the direct children: a parent contains its children, and by
        // induction that propagates. We also check that every node contains
        // every point in its subtree.
        for n in nodes.iter() {
            let (nmin, nmax) = (&n.min_packed, &n.max_packed);
            for (_, pv) in &n.points {
                for d in 0..2 {
                    let off = d * bpd;
                    let lo = &nmin[off..off + bpd];
                    let hi = &nmax[off..off + bpd];
                    let v = &pv[off..off + bpd];
                    assert!(
                        v >= lo && v <= hi,
                        "node {} cell dim {} [{:?}, {:?}] does not contain point value {:?}",
                        n.node_id,
                        d,
                        lo,
                        hi,
                        v
                    );
                }
            }
            // Direct children's cells must be contained in this node's cell.
            if !n.is_leaf {
                let left_id = n.node_id * 2;
                let right_id = n.node_id * 2 + 1;
                for cid in [left_id, right_id] {
                    if let Some(child) = by_id.get(&cid) {
                        for d in 0..2 {
                            let off = d * bpd;
                            assert!(
                                child.min_packed[off..off + bpd] >= nmin[off..off + bpd]
                                    && child.max_packed[off..off + bpd] <= nmax[off..off + bpd],
                                "node {} does not contain child {} on dim {}",
                                n.node_id,
                                cid,
                                d
                            );
                        }
                    }
                }
            }
        }

        // (b) Sibling leaves partition the parent's range along the split
        // dimension: left.max == right.min == parent.split_value on that dim.
        for n in nodes.iter().filter(|n| !n.is_leaf) {
            let left_id = n.node_id * 2;
            let right_id = n.node_id * 2 + 1;
            let (left, right) = match (by_id.get(&left_id), by_id.get(&right_id)) {
                (Some(l), Some(r)) => (*l, *r),
                _ => continue,
            };
            if !(left.is_leaf && right.is_leaf) {
                continue;
            }
            assert!(
                n.split_dim >= 0,
                "internal node {} has no split dim",
                n.node_id
            );
            let off = n.split_dim as usize * bpd;
            let parent_split = &n.split_value[off..off + bpd];
            let left_max = &left.max_packed[off..off + bpd];
            let right_min = &right.min_packed[off..off + bpd];
            assert_eq!(
                left_max, parent_split,
                "left leaf {} max on dim {} != parent {} split value",
                left.node_id, n.split_dim, n.node_id
            );
            assert_eq!(
                right_min, parent_split,
                "right leaf {} min on dim {} != parent {} split value",
                right.node_id, n.split_dim, n.node_id
            );
        }
    }
}

// -----------------------------------------------------------------------------
// Object contracts: the `toString()` bodies of the two point writers
// -----------------------------------------------------------------------------

impl std::fmt::Display for HeapPointWriter {
    /// Port of `HeapPointWriter.toString()`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "HeapPointWriter(count={} size={})",
            self.next_write, self.size
        )
    }
}

impl std::fmt::Display for OfflinePointWriter {
    /// Port of `OfflinePointWriter.toString()`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "OfflinePointWriter(count={} tempFileName={})",
            self.count, self.name
        )
    }
}

#[cfg(test)]
mod census_gap_tests {
    use super::*;
    use crate::index::point_values::{IntersectVisitor, Relation};
    use crate::store::{ByteBuffersDirectory, DataOutput, MockIndexInput, MockIndexOutput};

    fn be(value: i32) -> Vec<u8> {
        let mut packed = vec![0u8; 4];
        BitUtil::write_be_int(&mut packed, 0, value);
        packed
    }

    fn message(error: &LuceneError) -> String {
        error.to_string()
    }

    /// Writes `points` (doc, value) into a one-dimension index and opens it.
    fn reader_of(points: &[(i32, i32)], max_points_in_leaf_node: i32) -> BKDReader {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let config = BKDConfig::of(1, 1, 4, max_points_in_leaf_node).unwrap();
        let max_doc = points.iter().map(|p| p.0 + 1).max().unwrap();
        let mut writer =
            BKDWriter::new_default(max_doc, dir, "bkd", config, 16.0, points.len() as i64).unwrap();
        for (doc, value) in points {
            writer.add(&be(*value), *doc).unwrap();
        }
        let mut meta = MockIndexOutput::new("meta", "meta.bin");
        let mut index = MockIndexOutput::new("index", "index.bin");
        let mut data = MockIndexOutput::new("data", "data.bin");
        writer
            .finish(&mut data)
            .unwrap()
            .unwrap()
            .run(&mut meta, &mut index)
            .unwrap();
        writer.close().unwrap();
        let mut meta_in = MockIndexInput::new(meta.into_inner(), "meta.bin");
        let mut index_in = MockIndexInput::new(index.into_inner(), "index.bin");
        let mut data_in = MockIndexInput::new(data.into_inner(), "data.bin");
        BKDReader::new(&mut meta_in, &mut index_in, &mut data_in).unwrap()
    }

    /// Records which `IntersectVisitor` callback each doc arrives through.
    #[derive(Default)]
    struct Recorder {
        relation: Option<Relation>,
        calls: Vec<String>,
    }

    impl IntersectVisitor for Recorder {
        fn visit(&mut self, doc_id: i32) -> Result<()> {
            self.calls.push(format!("int:{doc_id}"));
            Ok(())
        }
        fn visit_iterator(&mut self, iterator: &mut dyn DocIdSetIterator) -> Result<()> {
            let mut docs = Vec::new();
            loop {
                let doc = iterator.next_doc()?;
                if doc == crate::search::NO_MORE_DOCS {
                    break;
                }
                docs.push(doc);
            }
            self.calls.push(format!("iterator:{docs:?}"));
            Ok(())
        }
        fn visit_ints_ref(&mut self, ints_ref: &IntsRef) -> Result<()> {
            self.calls.push(format!("ints:{:?}", ints_ref.slice()));
            Ok(())
        }
        fn visit_with_value(&mut self, doc_id: i32, _packed_value: &[u8]) -> Result<()> {
            self.calls.push(format!("value:{doc_id}"));
            Ok(())
        }
        fn visit_iterator_with_value(
            &mut self,
            iterator: &mut dyn DocIdSetIterator,
            packed_value: &[u8],
        ) -> Result<()> {
            let mut docs = Vec::new();
            loop {
                let doc = iterator.next_doc()?;
                if doc == crate::search::NO_MORE_DOCS {
                    break;
                }
                docs.push(doc);
            }
            self.calls.push(format!(
                "run:{}:{docs:?}",
                BitUtil::read_be_int(packed_value, 0)
            ));
            Ok(())
        }
        fn compare(&self, _min: &[u8], _max: &[u8]) -> Result<Relation> {
            Ok(self.relation.unwrap_or(Relation::CellCrossesQuery))
        }
    }

    /// G-417: `BKDWriter.add` has no `finished` check (`BKDWriter.java:234-268`):
    /// adding past `totalPointCount` after `finish` raises Java's
    /// `IllegalStateException` for the point count.
    #[test]
    fn gap_g417_add_after_finish_fails_on_the_point_count() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let config = BKDConfig::of(1, 1, 4, 4).unwrap();
        let mut writer = BKDWriter::new_default(10, dir, "bkd", config, 16.0, 1).unwrap();
        writer.add(&be(1), 0).unwrap();
        let mut data = MockIndexOutput::new("data", "data.bin");
        let _ = writer.finish(&mut data).unwrap();
        let error = writer.add(&be(2), 1).unwrap_err();
        assert!(
            matches!(
                &error.kind,
                LuceneErrorKind::IllegalState { message, .. }
                    if message == "totalPointCount=1 was passed when we were created, but we just hit 2 values"
            ),
            "{error:?}"
        );
        writer.close().unwrap();
    }

    /// G-418: `docsSeen` is `new FixedBitSet(maxDoc)` (`BKDWriter.java:185`):
    /// a negative `maxDoc` raises `NegativeArraySizeException` from
    /// `bits2words`, and `docsSeen.set` checks the doc only with an assertion
    /// (`FixedBitSet.java:297-302`).
    #[test]
    fn gap_g418_docs_seen_is_a_fixed_bit_set_of_max_doc() {
        let error = DocsSeen::new(-65).unwrap_err();
        assert!(
            matches!(
                &error.kind,
                LuceneErrorKind::Unchecked { class: "java.lang.NegativeArraySizeException", message: Some(m), .. }
                    if m == "-1"
            ),
            "{error:?}"
        );
        let mut seen = DocsSeen::new(70).unwrap();
        seen.set(0).unwrap();
        seen.set(69).unwrap();
        assert_eq!(seen.cardinality(), 2);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "index=70, numBits=70")]
    fn gap_g418_docs_seen_set_past_max_doc_fails_the_java_assertion() {
        let _ = DocsSeen::new(70).unwrap().set(70);
    }

    /// Without assertions, Java's `bits[docID >> 6]` sets a ghost bit inside
    /// the last word, which `cardinality()` counts, and raises
    /// `ArrayIndexOutOfBoundsException` past the word array.
    #[test]
    #[cfg(not(debug_assertions))]
    fn gap_g418_docs_seen_set_past_max_doc_as_java_without_assertions() {
        let mut seen = DocsSeen::new(70).unwrap();
        seen.set(127).unwrap();
        assert_eq!(seen.cardinality(), 1);
        let error = seen.set(128).unwrap_err();
        assert!(
            matches!(
                &error.kind,
                LuceneErrorKind::Unchecked { class: "java.lang.ArrayIndexOutOfBoundsException", message: Some(m), .. }
                    if m == "Index 2 out of bounds for length 2"
            ),
            "{error:?}"
        );
    }

    /// G-419: `maxPointsSortInHeap` is `(int) (maxMBSortInHeap * 1024 * 1024
    /// / bytesPerDoc)`, which saturates at `Integer.MAX_VALUE`
    /// (`BKDWriter.java:195`).
    #[test]
    fn gap_g419_max_points_sort_in_heap_saturates_as_a_java_int() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let config = BKDConfig::of(1, 1, 4, 4).unwrap();
        let writer = BKDWriter::new_default(10, dir, "bkd", config, 1.0e12, 10).unwrap();
        assert_eq!(writer.max_points_sort_in_heap, i32::MAX as usize);
    }

    /// G-420: `OneDimensionBKDWriter.add` compares the new value with
    /// `leafValues` at `(leafCount - 1) * bytesPerDim`, not `* packedBytesLength`
    /// (`BKDWriter.java:738-743`): with two data dimensions the third point is
    /// compared with the first point's second dimension.
    #[test]
    fn gap_g420_one_dimension_leaf_cardinality_reads_at_bytes_per_dim() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let config = BKDConfig::of(2, 1, 4, 16).unwrap();
        let mut writer = BKDWriter::new_default(10, dir, "bkd", config, 16.0, 3).unwrap();
        let mut data = MockIndexOutput::new("data", "data.bin");
        let mut one_dim = OneDimensionBKDWriter::new(&mut writer, &data).unwrap();
        let point = |a: i32, b: i32| [be(a), be(b)].concat();
        one_dim.add(&mut data, &point(1, 5), 0, 3).unwrap();
        one_dim.add(&mut data, &point(1, 7), 1, 3).unwrap();
        assert_eq!(one_dim.leaf_cardinality, 1);
        // Java reads bytes 4..8 — point 0's second dimension, 5 — which equal
        // the new value's first dimension, so the cardinality stays 1.
        one_dim.add(&mut data, &point(5, 9), 2, 3).unwrap();
        assert_eq!(one_dim.leaf_cardinality, 1);
    }

    /// G-421: `close()` closes the raw spill output and deletes it
    /// (`BKDWriter.java:1546-1557`); nothing else closes the writer, so a
    /// writer dropped without `close` leaves its spill file, as in Java.
    #[test]
    fn gap_g421_close_deletes_the_spill_file_and_drop_does_not() {
        let config = BKDConfig::of(1, 1, 4, 4).unwrap();
        // 64 bytes of heap hold 8 points of 8 bytes; 100 points spill.
        let max_mb = 64.0 / (1024.0 * 1024.0);
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let mut writer =
            BKDWriter::new_default(200, Arc::clone(&dir), "bkd", config.clone(), max_mb, 100)
                .unwrap();
        writer.add(&be(1), 0).unwrap();
        assert_eq!(dir.list_all().unwrap().len(), 1);
        writer.close().unwrap();
        assert!(dir.list_all().unwrap().is_empty());

        let mut dropped =
            BKDWriter::new_default(200, Arc::clone(&dir), "bkd", config, max_mb, 100).unwrap();
        dropped.add(&be(1), 0).unwrap();
        drop(dropped);
        assert_eq!(dir.list_all().unwrap().len(), 1);
    }

    /// G-109: `BKDWriter.add` refuses a value of another length with
    /// `"packedValue should be length=" + packedBytesLength + " (got: " +
    /// packedValue.length + ")"` (`BKDWriter.java:234-242`).
    #[test]
    fn gap_g109_packed_value_length_message() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let config = BKDConfig::of(1, 1, 4, 4).unwrap();
        let mut writer = BKDWriter::new_default(10, dir, "bkd", config, 16.0, 1).unwrap();
        let error = writer.add(&[1, 2, 3], 0).unwrap_err();
        assert!(
            matches!(
                &error.kind,
                LuceneErrorKind::IllegalArgument { message, .. }
                    if message == "packedValue should be length=4 (got: 3)"
            ),
            "{error:?}"
        );
        writer.close().unwrap();
    }

    /// G-422: Java's messages for `verifyParams`, a second `finish`, and
    /// `checkMaxLeafNodeCount` (`BKDWriter.java:216-219, 939-941, 917-924`).
    #[test]
    fn gap_g422_writer_messages_as_java() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let config = BKDConfig::of(1, 1, 4, 4).unwrap();
        let error =
            match BKDWriter::new_default(10, Arc::clone(&dir), "bkd", config.clone(), 16.0, -1) {
                Ok(_) => panic!("a negative point count must be refused"),
                Err(e) => e,
            };
        assert!(
            message(&error).contains("totalPointCount must be >=0 (got: -1)"),
            "{error}"
        );

        let mut writer = BKDWriter::new_default(10, dir, "bkd", config.clone(), 16.0, 1).unwrap();
        writer.add(&be(1), 0).unwrap();
        let mut data = MockIndexOutput::new("data", "data.bin");
        let _ = writer.finish(&mut data).unwrap();
        let error = writer.finish(&mut data).unwrap_err();
        assert!(
            matches!(
                &error.kind,
                LuceneErrorKind::IllegalState { message, .. } if message == "already finished"
            ),
            "{error:?}"
        );
        writer.close().unwrap();

        let error = check_max_leaf_node_count(i32::MAX, &config).unwrap_err();
        assert!(
            matches!(
                &error.kind,
                LuceneErrorKind::IllegalState { message, .. }
                    if message == "too many nodes; increase config.maxPointsInLeafNode() (currently 4) and reindex"
            ),
            "{error:?}"
        );
    }

    /// The `.kdm` header and fields `BKDReader(meta, index, data)` reads
    /// before the index pointers, for a one-dimension, one-leaf tree.
    fn meta_prefix(version: i32, min: i32, max: i32) -> MockIndexOutput {
        let mut meta = MockIndexOutput::new("meta", "meta.bin");
        crate::codecs::codec_util::write_header(&mut meta, CODEC_NAME, version).unwrap();
        meta.write_v_int(1).unwrap(); // numDims
        meta.write_v_int(1).unwrap(); // numIndexDims
        meta.write_v_int(4).unwrap(); // maxPointsInLeafNode
        meta.write_v_int(4).unwrap(); // bytesPerDim
        meta.write_v_int(1).unwrap(); // numLeaves
        meta.write_bytes(&be(min), 0, 4).unwrap();
        meta.write_bytes(&be(max), 0, 4).unwrap();
        meta.write_v_long(3).unwrap(); // pointCount
        meta.write_v_int(3).unwrap(); // docCount
        meta.write_v_int(0).unwrap(); // numIndexBytes
        meta
    }

    /// G-423: before `VERSION_META_FILE`, `minLeafBlockFP` is the first vLong
    /// of the index section, read and rewound to `indexStartPointer`
    /// (`BKDReader.java:113-120`).
    #[test]
    fn gap_g423_pre_meta_file_reader_reads_min_leaf_block_fp_from_the_index() {
        let meta = meta_prefix(VERSION_META_FILE - 1, 1, 9);
        let mut index = MockIndexOutput::new("index", "index.bin");
        index.write_bytes(&[7, 7], 0, 2).unwrap();
        index.write_v_long(42).unwrap();
        let mut meta_in = MockIndexInput::new(meta.into_inner(), "meta.bin");
        let mut index_in = MockIndexInput::new(index.into_inner(), "index.bin");
        index_in.seek(2).unwrap();
        let mut data_in = MockIndexInput::new(Vec::new(), "data.bin");
        let reader = BKDReader::new(&mut meta_in, &mut index_in, &mut data_in).unwrap();
        assert_eq!(reader.min_leaf_block_fp, 42);
        assert_eq!(reader.index_start_pointer, 2);
        assert_eq!(index_in.file_pointer().unwrap(), 2);
    }

    /// G-424: the min > max check names both packed values
    /// (`BKDReader.java:84-100`).
    #[test]
    fn gap_g424_min_above_max_names_both_values() {
        let mut meta = meta_prefix(VERSION_CURRENT, 9, 1);
        meta.write_long(0).unwrap();
        meta.write_long(0).unwrap();
        let mut meta_in = MockIndexInput::new(meta.into_inner(), "meta.bin");
        let mut index_in = MockIndexInput::new(Vec::new(), "index.bin");
        let mut data_in = MockIndexInput::new(Vec::new(), "data.bin");
        let error = BKDReader::new(&mut meta_in, &mut index_in, &mut data_in)
            .err()
            .expect("min > max is corrupt");
        assert_eq!(
            error.original_message(),
            Some("minPackedValue [0 0 0 9] is > maxPackedValue [0 0 0 1] for dim=0")
        );
    }

    /// G-425: `visitDocIDs` dispatches per doc-ID encoding
    /// (`BKDReader.java:587-610`, `DocIdsWriter.readInts`): continuous IDs
    /// reach `visit(DocIdSetIterator)`, others `visit(IntsRef)`.
    #[test]
    fn gap_g425_add_all_visits_doc_ids_by_encoding() {
        let continuous: Vec<(i32, i32)> = (0..8).map(|i| (i, i)).collect();
        let reader = reader_of(&continuous, 16);
        let mut recorder = Recorder {
            relation: Some(Relation::CellInsideQuery),
            ..Recorder::default()
        };
        crate::index::point_values::intersect(&mut recorder, reader.point_tree().unwrap().as_mut())
            .unwrap();
        assert_eq!(
            recorder.calls,
            vec!["iterator:[0, 1, 2, 3, 4, 5, 6, 7]".to_string()]
        );

        let scattered: Vec<(i32, i32)> = [3, 900, 17, 40000, 5, 1000, 9, 70000]
            .iter()
            .enumerate()
            .map(|(i, d)| (*d, i as i32))
            .collect();
        let reader = reader_of(&scattered, 16);
        let mut recorder = Recorder {
            relation: Some(Relation::CellInsideQuery),
            ..Recorder::default()
        };
        crate::index::point_values::intersect(&mut recorder, reader.point_tree().unwrap().as_mut())
            .unwrap();
        assert_eq!(recorder.calls.len(), 1);
        assert!(
            recorder.calls[0].starts_with("ints:"),
            "{:?}",
            recorder.calls
        );
    }

    /// G-426: `visitSparseRawDocValues` calls `visitor.visit(scratchIterator,
    /// packedValue)` once per run of equal values (`BKDReader.java:898-924`).
    #[test]
    fn gap_g426_sparse_leaf_visits_once_per_run() {
        let points: Vec<(i32, i32)> = (0..12).map(|i| (i, if i < 5 { 10 } else { 20 })).collect();
        let reader = reader_of(&points, 16);
        let mut recorder = Recorder::default();
        crate::index::point_values::intersect(&mut recorder, reader.point_tree().unwrap().as_mut())
            .unwrap();
        assert_eq!(
            recorder.calls,
            vec![
                "run:10:[0, 1, 2, 3, 4]".to_string(),
                "run:20:[5, 6, 7, 8, 9, 10, 11]".to_string()
            ]
        );
    }

    /// G-427: Lucene has no check of its own for a run that overshoots the
    /// leaf: it visits the run, then throws "Sub blocks do not add up"
    /// (`BKDReader.java:898-924`); and a common prefix longer than
    /// `bytesPerDim` fails in `readBytes` (`BKDReader.java:983-995`), not with
    /// an invented `CorruptIndexException`.
    #[test]
    fn gap_g427_corrupt_leaves_fail_where_java_fails() {
        let config = BKDConfig::of(1, 1, 4, 16).unwrap();
        let mut leaf = MockIndexOutput::new("leaf", "leaf.bin");
        leaf.write_v_int(3).unwrap(); // a run of 3 in a leaf of 2
        leaf.write_bytes(&be(10), 0, 4).unwrap();
        let mut input = MockIndexInput::new(leaf.into_inner(), "leaf.bin");
        let mut scratch = vec![0u8; 4];
        let mut recorder = Recorder::default();
        let error = visit_sparse_doc_values(
            &mut input,
            &config,
            &[0],
            &mut scratch,
            &[4, 5, 6, 7],
            2,
            &mut recorder,
        )
        .unwrap_err();
        assert_eq!(recorder.calls, vec!["run:10:[4, 5, 6]".to_string()]);
        assert_eq!(
            error.original_message(),
            Some("Sub blocks do not add up to the expected count: 2 != 3")
        );

        let mut prefixes = MockIndexOutput::new("leaf", "leaf.bin");
        prefixes.write_v_int(5).unwrap(); // prefix 5 > bytesPerDim 4
        prefixes.write_bytes(&[1, 2, 3, 4, 5], 0, 5).unwrap();
        let mut input = MockIndexInput::new(prefixes.into_inner(), "leaf.bin");
        let mut common = vec![0i32; 1];
        let error =
            read_common_prefixes(&mut input, &mut common, &mut scratch, &config).unwrap_err();
        assert!(
            !matches!(error.kind, LuceneErrorKind::CorruptIndex { .. }),
            "{error:?}"
        );
    }
}
