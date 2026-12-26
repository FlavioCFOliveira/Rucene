//! BlockTree terms dictionary ported from Lucene 10.6.1.
//!
//! This module provides the terms dictionary used by `Lucene104PostingsFormat`,
//! reading and writing the `.tim` (terms), `.tmd` (metadata) and `.tip` (term
//! index) files.
//!
//! Lucene Core equivalent: `org.apache.lucene.codecs.lucene103.blocktree`.

#![deny(unsafe_code)]

use std::fmt;
use std::sync::Arc;

use crate::codecs::codec_util;
use crate::codecs::codec_util::{write_footer, write_index_header};
use crate::codecs::lucene103::field_reader::{BlockTreeShared, FieldReader};
use crate::codecs::lucene103::segment_terms_enum::SegmentTermsEnumFrame;
use crate::codecs::lucene103::trie_reader::{self, ChildSaveStrategy};
use crate::codecs::norms::NormsProducer;
use crate::codecs::postings::{
    Fields, FieldsConsumer, FieldsProducer, PostingsReaderBase, PostingsWriterBase, Terms,
    TermsEnum,
};
use crate::codecs::state::{SegmentReadState, SegmentWriteState};
use crate::codecs::stub::{FieldInfo, FieldInfos};
use crate::codecs::term_state::BlockTermState;
use crate::error::{LuceneError, Result};
use crate::index::index_file_names::segment_file_name;
use crate::index::IndexOptions;
use crate::index::SegmentInfo;
use crate::internal::hppc::IntObjectHashMap;
use crate::store::{
    ByteArrayDataOutput, ByteBuffersDataInput, ByteBuffersDataOutput, DataInput, DataOutput,
    IndexInput, IndexOutput, SharedIndexInput,
};
use crate::util::compress::{
    HighCompressionHashTable, LowercaseAsciiCompression, Lz4, Lz4HashTable,
};
use crate::util::{BytesRef, BytesRefBuilder, FixedBitSet, IOUtils, StringHelper};

// -----------------------------------------------------------------------------
// Constants
// -----------------------------------------------------------------------------

/// Extension of the terms dictionary file (`.tim`).
pub const TERMS_EXTENSION: &str = "tim";
/// Codec name written into the `.tim` header.
pub const TERMS_CODEC_NAME: &str = "BlockTreeTermsDict";
/// Extension of the term index file (`.tip`).
pub const TERMS_INDEX_EXTENSION: &str = "tip";
/// Codec name written into the `.tip` header.
pub const TERMS_INDEX_CODEC_NAME: &str = "BlockTreeTermsIndex";
/// Extension of the term metadata file (`.tmd`).
pub const TERMS_META_EXTENSION: &str = "tmd";
/// Codec name written into the `.tmd` header.
pub const TERMS_META_CODEC_NAME: &str = "BlockTreeTermsMeta";

/// Initial terms format version.
pub const VERSION_START: i32 = 0;
/// Current terms format version.
pub const VERSION_CURRENT: i32 = VERSION_START;

/// Default minimum number of entries per block.
pub const DEFAULT_MIN_BLOCK_SIZE: i32 = 25;
/// Default maximum number of entries per block.
pub const DEFAULT_MAX_BLOCK_SIZE: i32 = 48;

// -----------------------------------------------------------------------------
// CompressionAlgorithm
// -----------------------------------------------------------------------------

/// Port of `org.apache.lucene.codecs.lucene103.blocktree.CompressionAlgorithm`.
///
/// Compression algorithm used for suffix bytes of a block.
///
/// Lucene Core equivalent: `CompressionAlgorithm`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionAlgorithm {
    /// No compression; suffix bytes are stored verbatim.
    NoCompression = 0,
    /// Specialized packer for lowercase ASCII text.
    LowercaseAscii = 1,
    /// LZ4 block compression.
    Lz4 = 2,
}

impl CompressionAlgorithm {
    /// Returns the algorithm for the given code byte.
    pub fn by_code(code: i32) -> Result<Self> {
        match code {
            0 => Ok(Self::NoCompression),
            1 => Ok(Self::LowercaseAscii),
            2 => Ok(Self::Lz4),
            // `CompressionAlgorithm.byCode` (`CompressionAlgorithm.java:59-64`).
            _ => Err(LuceneError::illegal_argument(format!(
                "Illegal code for a compression algorithm: {code}"
            ))),
        }
    }

    /// Returns the code byte for this algorithm.
    pub fn code(&self) -> i32 {
        *self as i32
    }

    /// Decompresses `len` bytes from `input` into `out`.
    pub fn read(
        &self,
        input: &mut dyn crate::store::DataInput,
        out: &mut [u8],
        len: usize,
    ) -> Result<()> {
        match self {
            Self::NoCompression => input.read_bytes(Some(out), 0, len),
            Self::LowercaseAscii => {
                LowercaseAsciiCompression::decompress(input, out, len)?;
                Ok(())
            }
            Self::Lz4 => {
                Lz4::decompress(input, len, out, 0)?;
                Ok(())
            }
        }
    }

    /// [`read`](Self::read) from a terms-dictionary `IndexInput`, as
    /// `SegmentTermsEnumFrame.loadBlock` and `IntersectTermsEnumFrame.load`
    /// call `compressionAlg.read(ste.in, suffixBytes, numSuffixBytes)`.
    ///
    /// PERF: `LZ4.decompress` reads the memory-mapped bytes directly when the
    /// input lends them, as the JIT devirtualises Java's monomorphic
    /// `MemorySegmentIndexInput` call site; the bytes, the final file pointer
    /// and every error are the same as [`read`](Self::read)'s.
    pub(crate) fn read_index_input(
        &self,
        input: &mut dyn crate::store::IndexInput,
        out: &mut [u8],
        len: usize,
    ) -> Result<()> {
        match self {
            Self::Lz4 => {
                crate::codecs::compressing::lz4_decompress_index_input(input, len, out)?;
                Ok(())
            }
            _ => self.read(input, out, len),
        }
    }
}

impl fmt::Display for CompressionAlgorithm {
    /// Writes the algorithm's name.
    ///
    /// Equivalent to the inherited `Enum#toString` of
    /// `org.apache.lucene.codecs.lucene103.blocktree.CompressionAlgorithm`,
    /// which returns the constant's declared name and is what `Stats#toString`
    /// appends to its compression breakdown.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoCompression => "NO_COMPRESSION",
            Self::LowercaseAscii => "LOWERCASE_ASCII",
            Self::Lz4 => "LZ4",
        })
    }
}

// -----------------------------------------------------------------------------
// Stats
// -----------------------------------------------------------------------------

/// BlockTree statistics for a single field.
///
/// Lucene Core equivalent: `org.apache.lucene.codecs.lucene103.blocktree.Stats`.
#[derive(Debug, Default, Clone)]
pub struct Stats {
    /// Byte size of the index.
    pub index_num_bytes: i64,
    /// Total number of terms in the field.
    pub total_term_count: i64,
    /// Total number of bytes across all terms in the field.
    pub total_term_bytes: i64,
    /// Number of normal (non-floor) blocks.
    pub non_floor_block_count: i32,
    /// Number of floor blocks.
    pub floor_block_count: i32,
    /// Number of floor sub-blocks.
    pub floor_sub_block_count: i32,
    /// Number of mixed blocks (terms + sub-blocks).
    pub mixed_block_count: i32,
    /// Number of leaf blocks (terms only).
    pub terms_only_block_count: i32,
    /// Number of sub-block-only blocks.
    pub sub_blocks_only_block_count: i32,
    /// Total number of blocks.
    pub total_block_count: i32,
    /// Number of blocks at each prefix depth.
    pub block_count_by_prefix_len: Vec<i32>,
    /// Total bytes used to store term suffixes after compression.
    pub total_block_suffix_bytes: i64,
    /// Number of times each compression method has been used.
    pub compression_algorithms: [i64; 3],
    /// Total suffix bytes before compression.
    pub total_uncompressed_block_suffix_bytes: i64,
    /// Total bytes used to store term stats.
    pub total_block_stats_bytes: i64,
    /// Total bytes stored by the postings reader plus a few vInts in the frame.
    pub total_block_other_bytes: i64,
    /// Segment name.
    pub segment: String,
    /// Field name.
    pub field: String,
    start_block_count: i32,
    end_block_count: i32,
}

#[allow(dead_code)]
impl Stats {
    pub(crate) fn new(segment: String, field: String) -> Self {
        Self {
            block_count_by_prefix_len: vec![0; 10],
            segment,
            field,
            ..Default::default()
        }
    }

    /// Records that the walk has entered `frame`'s block.
    ///
    /// Equivalent to `org.apache.lucene.codecs.lucene103.blocktree.Stats#startBlock`.
    pub(crate) fn start_block(&mut self, frame: &SegmentTermsEnumFrame, is_floor: bool) {
        self.total_block_count += 1;
        if is_floor {
            if frame.fp == frame.fp_orig {
                self.floor_block_count += 1;
            }
            self.floor_sub_block_count += 1;
        } else {
            self.non_floor_block_count += 1;
        }

        if self.block_count_by_prefix_len.len() <= frame.prefix_length {
            self.block_count_by_prefix_len
                .resize(1 + frame.prefix_length, 0);
        }
        self.block_count_by_prefix_len[frame.prefix_length] += 1;
        self.start_block_count += 1;
        self.total_block_suffix_bytes += frame.total_suffix_bytes;
        self.total_uncompressed_block_suffix_bytes += frame.suffixes_limit as i64;
        self.total_uncompressed_block_suffix_bytes += frame.suffix_lengths_limit as i64;
        self.total_block_stats_bytes += frame.stats_limit as i64;
        self.compression_algorithms[frame.compression_alg.code() as usize] += 1;
    }

    /// Records that the walk has left `frame`'s block.
    ///
    /// Equivalent to `org.apache.lucene.codecs.lucene103.blocktree.Stats#endBlock`.
    pub(crate) fn end_block(&mut self, frame: &SegmentTermsEnumFrame) {
        let term_count = if frame.is_leaf_block {
            frame.ent_count
        } else {
            frame.state.term_block_ord
        };
        let sub_block_count = frame.ent_count - term_count;
        self.total_term_count += i64::from(term_count);
        if term_count != 0 && sub_block_count != 0 {
            self.mixed_block_count += 1;
        } else if term_count != 0 {
            self.terms_only_block_count += 1;
        } else if sub_block_count != 0 {
            self.sub_blocks_only_block_count += 1;
        } else {
            // `throw new IllegalStateException()` (`Stats.java:143-144`).
            crate::store::java_nio_file::throw_unchecked("java.lang.IllegalStateException", None);
        }
        self.end_block_count += 1;
        let other_bytes =
            frame.fp_end - frame.fp - frame.total_suffix_bytes - frame.stats_limit as i64;
        debug_assert!(
            other_bytes > 0,
            "otherBytes={other_bytes} frame.fp={} frame.fpEnd={}",
            frame.fp,
            frame.fp_end
        );
        self.total_block_other_bytes += other_bytes;
    }

    pub(crate) fn term(&mut self, term: &BytesRef) {
        self.total_term_bytes += term.length as i64;
    }

    pub(crate) fn finish(&self) {
        debug_assert_eq!(
            self.start_block_count, self.end_block_count,
            "startBlockCount={} endBlockCount={}",
            self.start_block_count, self.end_block_count
        );
        debug_assert_eq!(
            self.total_block_count,
            self.floor_sub_block_count + self.non_floor_block_count,
            "floorSubBlockCount={} nonFloorBlockCount={} totalBlockCount={}",
            self.floor_sub_block_count,
            self.non_floor_block_count,
            self.total_block_count
        );
        debug_assert_eq!(
            self.total_block_count,
            self.mixed_block_count + self.terms_only_block_count + self.sub_blocks_only_block_count,
            "totalBlockCount={} mixedBlockCount={} subBlocksOnlyBlockCount={} termsOnlyBlockCount={}",
            self.total_block_count,
            self.mixed_block_count,
            self.sub_blocks_only_block_count,
            self.terms_only_block_count
        );
    }
}

/// `FieldReader.getStats()` returns a `Stats` (`FieldReader.java:111-114`).
impl crate::index::terms::StatsObject for Stats {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl fmt::Display for Stats {
    /// Renders the statistics as the multi-line report `CheckIndex` prints.
    ///
    /// Equivalent to `org.apache.lucene.codecs.lucene103.blocktree.Stats#toString`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "  index trie:")?;
        writeln!(f, "    {} bytes", self.index_num_bytes)?;
        writeln!(f, "  terms:")?;
        writeln!(f, "    {} terms", self.total_term_count)?;
        write!(f, "    {} bytes", self.total_term_bytes)?;
        if self.total_term_count != 0 {
            write!(
                f,
                " ({:.1} bytes/term)",
                self.total_term_bytes as f64 / self.total_term_count as f64
            )?;
        }
        writeln!(f)?;
        writeln!(f, "  blocks:")?;
        writeln!(f, "    {} blocks", self.total_block_count)?;
        writeln!(f, "    {} terms-only blocks", self.terms_only_block_count)?;
        writeln!(
            f,
            "    {} sub-block-only blocks",
            self.sub_blocks_only_block_count
        )?;
        writeln!(f, "    {} mixed blocks", self.mixed_block_count)?;
        writeln!(f, "    {} floor blocks", self.floor_block_count)?;
        writeln!(
            f,
            "    {} non-floor blocks",
            self.total_block_count - self.floor_sub_block_count
        )?;
        writeln!(f, "    {} floor sub-blocks", self.floor_sub_block_count)?;
        write!(
            f,
            "    {} term suffix bytes before compression",
            self.total_uncompressed_block_suffix_bytes
        )?;
        if self.total_block_count != 0 {
            write!(
                f,
                " ({:.1} suffix-bytes/block)",
                self.total_block_suffix_bytes as f64 / self.total_block_count as f64
            )?;
        }
        writeln!(f)?;
        let mut compression_counts = String::new();
        for (code, &count) in self.compression_algorithms.iter().enumerate() {
            if count == 0 {
                continue;
            }
            if !compression_counts.is_empty() {
                compression_counts.push_str(", ");
            }
            let algorithm = CompressionAlgorithm::by_code(code as i32)
                .expect("INVARIANT: compression_algorithms has one slot per algorithm code");
            compression_counts.push_str(&format!("{algorithm}: {count}"));
        }
        write!(
            f,
            "    {} compressed term suffix bytes",
            self.total_block_suffix_bytes
        )?;
        if self.total_block_count != 0 {
            write!(
                f,
                " ({:.2} compression ratio - compression count by algorithm: {compression_counts}",
                self.total_block_suffix_bytes as f64
                    / self.total_uncompressed_block_suffix_bytes as f64
            )?;
        }
        // Java concatenates this `)` outside the conditional, so it is printed
        // even when the ratio it would close was not.
        writeln!(f, ")")?;
        // Java also leaves a trailing space after `bytes` here.
        write!(f, "    {} term stats bytes ", self.total_block_stats_bytes)?;
        if self.total_block_count != 0 {
            write!(
                f,
                " ({:.1} stats-bytes/block)",
                self.total_block_stats_bytes as f64 / self.total_block_count as f64
            )?;
        }
        writeln!(f)?;
        write!(f, "    {} other bytes", self.total_block_other_bytes)?;
        if self.total_block_count != 0 {
            write!(
                f,
                " ({:.1} other-bytes/block)",
                self.total_block_other_bytes as f64 / self.total_block_count as f64
            )?;
        }
        writeln!(f)?;
        if self.total_block_count != 0 {
            writeln!(f, "    by prefix length:")?;
            let mut total = 0;
            for (prefix, &block_count) in self.block_count_by_prefix_len.iter().enumerate() {
                total += block_count;
                if block_count != 0 {
                    writeln!(f, "      {prefix:2}: {block_count}")?;
                }
            }
            debug_assert_eq!(self.total_block_count, total);
        }
        Ok(())
    }
}

// -----------------------------------------------------------------------------
// TrieBuilder
// -----------------------------------------------------------------------------

/// The block a trie node points at.
///
/// `fp` is the position of the on-disk terms block; `has_terms` is false when
/// the block holds nothing but pointers to child blocks; `floor_data` is set
/// when one trie prefix's terms were split over several on-disk blocks.
///
/// Lucene Core equivalent: `org.apache.lucene.codecs.lucene103.blocktree.TrieBuilder.Output`.
#[derive(Debug, Clone)]
pub struct Output {
    /// File pointer of the terms block this node points at.
    pub fp: i64,
    /// Whether that block holds terms, rather than only sub-blocks.
    pub has_terms: bool,
    /// The floor data of that block, when it is a floor block.
    pub floor_data: Option<BytesRef>,
}

/// One depth level of the path from the root to the last key inserted.
///
/// Lucene Core equivalent: `TrieBuilder.FrontierNode`.
#[derive(Debug, Clone, Default)]
struct FrontierNode {
    output: Option<Output>,
    child_labels: Vec<i32>,
    child_fps: Vec<i64>,
}

impl FrontierNode {
    fn reset(&mut self) {
        self.output = None;
        self.child_labels.clear();
        self.child_fps.clear();
    }

    fn children_num(&self) -> usize {
        self.child_labels.len()
    }

    fn add_child(&mut self, label: i32, fp: i64) {
        self.child_labels.push(label);
        self.child_fps.push(fp);
    }
}

/// Builder for the block-tree term index trie, which is saved to the `.tip`
/// file.
///
/// Entries are held in a compact prefix-coded byte buffer while the trie is
/// being built. The first non-empty key is kept apart from the buffer so that
/// [`TrieBuilder::append`] only has to re-encode that one entry and can copy
/// the rest of the other builder's bytes verbatim. [`TrieBuilder::save`] then
/// rebuilds the trie structure on the fly, using a frontier array, and writes
/// it out in a single pass.
///
/// Memory is O(encoded bytes) while building and O(max key depth) while saving.
///
/// Lucene Core equivalent: `org.apache.lucene.codecs.lucene103.blocktree.TrieBuilder`.
#[derive(Debug, Clone)]
pub struct TrieBuilder {
    /// Output for the empty key, when there is one.
    empty_output: Option<Output>,
    /// The first non-empty key, held apart from the buffer.
    min_key: BytesRef,
    /// Output for [`Self::min_key`]; `None` when there is no non-empty key.
    min_output: Option<Output>,
    /// Every entry after `min_key`, each prefix-coded against its predecessor:
    /// `[prefix len: vInt] [suffix len: vInt] [suffix] [fp: vLong]
    /// [has terms: byte] [floor data len: vInt] [floor data]`.
    buffer: ByteBuffersDataOutput,
    /// The last key appended; entries always arrive in order, so this is also
    /// the largest key.
    last_key: BytesRefBuilder,
    /// The longest key across all entries.
    max_key_depth: usize,
}

impl TrieBuilder {
    /// Builds a trie holding the single entry `k` -> `v`.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene103.blocktree.TrieBuilder#bytesRefToTrie`.
    pub fn bytes_ref_to_trie(k: &BytesRef, v: Output) -> Self {
        let min_key = BytesRef::new(k.bytes[k.offset..k.offset + k.length].to_vec());
        let mut last_key = BytesRefBuilder::new();
        let (empty_output, min_output) = if k.length == 0 {
            (Some(v), None)
        } else {
            last_key.copy_bytes(&k.bytes, k.offset, k.length);
            (None, Some(v))
        };
        Self {
            empty_output,
            min_key,
            min_output,
            buffer: ByteBuffersDataOutput::new(),
            last_key,
            max_key_depth: k.length,
        }
    }

    /// Builds a trie whose only entry is the empty key, pointing at the block at
    /// `index_start_fp`.
    ///
    /// This is [`Self::bytes_ref_to_trie`] over the empty key; it is what a
    /// field with a single root block needs.
    pub fn new(index_start_fp: i64, has_terms: bool) -> Self {
        Self::bytes_ref_to_trie(
            &BytesRef::new(Vec::new()),
            Output {
                fp: index_start_fp,
                has_terms,
                floor_data: None,
            },
        )
    }

    /// Appends every entry of `other` to this trie. Every key of `other` must be
    /// greater than every key of this one.
    ///
    /// Equivalent to `org.apache.lucene.codecs.lucene103.blocktree.TrieBuilder#append`.
    ///
    /// # Errors
    ///
    /// Returns whatever error writing to the in-memory buffer raised, which in
    /// practice is none.
    pub fn append(&mut self, other: &TrieBuilder) -> Result<()> {
        debug_assert!(&self.last_key.bytes()[..self.last_key.length()] < other.min_key.slice());

        if other.empty_output.is_some() && self.empty_output.is_none() {
            self.empty_output = other.empty_output.clone();
        }

        if let Some(min_output) = other.min_output.as_ref() {
            // Encode `other`'s first entry into the buffer, prefix-coded against
            // the last key of this trie.
            // `BytesRefBuilder::bytes` hands back the whole buffer, which the
            // oversizing in `copy_bytes` can leave longer than the key.
            let last_key = &self.last_key.bytes()[..self.last_key.length()];
            let other_min_key = other.min_key.slice();
            let mismatch = last_key
                .iter()
                .zip(other_min_key.iter())
                .position(|(a, b)| a != b)
                .unwrap_or_else(|| last_key.len().min(other_min_key.len()));
            let suffix_len = other_min_key.len() - mismatch;
            self.buffer.write_v_int(mismatch as i32)?;
            self.buffer.write_v_int(suffix_len as i32)?;
            self.buffer
                .write_bytes(other_min_key, mismatch, suffix_len)?;
            self.buffer.write_v_long(min_output.fp)?;
            self.buffer
                .write_byte(if min_output.has_terms { 1 } else { 0 })?;
            match min_output.floor_data.as_ref() {
                Some(floor_data) => {
                    self.buffer.write_v_int(floor_data.length as i32)?;
                    self.buffer.write_bytes(
                        &floor_data.bytes,
                        floor_data.offset,
                        floor_data.length,
                    )?;
                }
                None => self.buffer.write_v_int(0)?,
            }

            // The rest of `other`'s entries are prefix-coded against
            // `other.min_key`, which is now this trie's last key, so they can be
            // copied over without re-encoding.
            if other.buffer.size() > 0 {
                let bytes = other.buffer.to_array_copy()?;
                self.buffer.write_bytes(&bytes, 0, bytes.len())?;
            }
        }

        self.last_key
            .copy_bytes(other.last_key.bytes(), 0, other.last_key.length());
        self.max_key_depth = self.max_key_depth.max(other.max_key_depth);
        Ok(())
    }

    /// Returns the output of the empty key, when the trie holds one.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene103.blocktree.TrieBuilder#getEmptyOutput`.
    pub fn get_empty_output(&self) -> Option<&Output> {
        self.empty_output.as_ref()
    }

    /// Saves this trie to the term index, recording in `meta` where it starts,
    /// where its root node sits, and where it ends.
    ///
    /// Equivalent to `org.apache.lucene.codecs.lucene103.blocktree.TrieBuilder#save`.
    ///
    /// # Errors
    ///
    /// Returns whatever error writing to either output raised.
    pub fn save(&self, meta: &mut dyn DataOutput, index: &mut dyn IndexOutput) -> Result<()> {
        meta.write_v_long(index.file_pointer())?;
        let root_fp = self.save_nodes(index)?;
        meta.write_v_long(root_fp)?;
        // Eight more bytes, so that the reader may over-read the last node.
        index.write_long(0)?;
        meta.write_v_long(index.file_pointer())?;
        Ok(())
    }

    /// Rebuilds the trie from the prefix-coded entries and writes it out,
    /// returning the position of the root node relative to the trie's start.
    ///
    /// The iteration is in two phases: reading an entry's header exposes the
    /// length of the prefix it shares with its predecessor while the key buffer
    /// still holds that predecessor, which is exactly what
    /// `Self::freeze_from` needs to read the labels off; reading the body then
    /// overwrites the key buffer with the current entry.
    ///
    /// Equivalent to `org.apache.lucene.codecs.lucene103.blocktree.TrieBuilder#saveNodes`.
    ///
    /// # Errors
    ///
    /// Returns whatever error reading the buffer or writing the index raised.
    pub fn save_nodes(&self, index: &mut dyn IndexOutput) -> Result<i64> {
        let start_fp = index.file_pointer();

        let mut frontier: Vec<FrontierNode> = vec![FrontierNode::default(); self.max_key_depth + 1];
        frontier[0].output = self.empty_output.clone();

        let mut iter = self.entry_iterator()?;
        while iter.has_next() {
            // Phase 1: the key buffer still holds the previous key.
            let prev_key_len = iter.key_len;
            iter.read_header()?;

            // Freeze the frontier from the previous key's depth down to the
            // depth the two keys share. On the first entry both are 0, so this
            // does nothing.
            Self::freeze_from(
                &iter.key,
                prev_key_len,
                iter.prefix_len,
                &mut frontier,
                start_fp,
                index,
            )?;

            // Phase 2: the key buffer now holds the current key.
            iter.read_body()?;
            frontier[iter.key_len as usize].output = iter.output.clone();
        }

        // Freeze everything the last key left standing.
        Self::freeze_from(&iter.key, iter.key_len, 0, &mut frontier, start_fp, index)?;

        Self::freeze_node(&frontier[0], start_fp, index)
    }

    /// Freezes the frontier nodes from depth `key_len` down to `to_depth + 1`,
    /// registering each frozen node as a child of the node one level up.
    ///
    /// Equivalent to `org.apache.lucene.codecs.lucene103.blocktree.TrieBuilder#freezeFrom`.
    ///
    /// # Errors
    ///
    /// Returns whatever error writing a node to the index raised.
    fn freeze_from(
        key: &[u8],
        key_len: i32,
        to_depth: i32,
        frontier: &mut [FrontierNode],
        start_fp: i64,
        index: &mut dyn IndexOutput,
    ) -> Result<()> {
        // `for (int d = keyLen; d > toDepth; d--)` over Java `int`s: a
        // negative depth indexes the arrays as Java's does, out of bounds.
        let mut d = key_len;
        while d > to_depth {
            let fp = Self::freeze_node(&frontier[d as usize], start_fp, index)?;
            frontier[(d - 1) as usize].add_child(i32::from(key[(d - 1) as usize]), fp);
            frontier[d as usize].reset();
            d -= 1;
        }
        Ok(())
    }

    /// Writes one node to the index and returns its position relative to
    /// `start_fp`.
    ///
    /// Nodes are always written after all of their children, so every child
    /// pointer is a positive delta backwards.
    ///
    /// Equivalent to `org.apache.lucene.codecs.lucene103.blocktree.TrieBuilder#freezeNode`.
    ///
    /// # Errors
    ///
    /// Returns whatever error writing to the index raised.
    fn freeze_node(node: &FrontierNode, start_fp: i64, index: &mut dyn IndexOutput) -> Result<i64> {
        let children_num = node.children_num();

        if children_num == 0 {
            let bottom_fp = index.file_pointer() - start_fp;
            debug_assert!(node.output.is_some(), "leaf nodes should have output.");
            // Java dereferences the null output (an NPE) when assertions are off.
            let output = node
                .output
                .as_ref()
                .expect("leaf nodes should have output.");
            let output_fp_bytes = Self::bytes_required_v_long(output.fp);
            let header = trie_reader::SIGN_NO_CHILDREN
                | ((output_fp_bytes - 1) << 2)
                | if output.has_terms {
                    trie_reader::LEAF_NODE_HAS_TERMS
                } else {
                    0
                }
                | if output.floor_data.is_some() {
                    trie_reader::LEAF_NODE_HAS_FLOOR
                } else {
                    0
                };
            index.write_byte(header as u8)?;
            Self::write_long_n_bytes(index, output.fp, output_fp_bytes)?;
            if let Some(floor_data) = output.floor_data.as_ref() {
                index.write_bytes(&floor_data.bytes, floor_data.offset, floor_data.length)?;
            }
            return Ok(bottom_fp);
        }

        if children_num == 1 {
            let bottom_fp = index.file_pointer() - start_fp;
            let child_delta_fp = bottom_fp - node.child_fps[0];
            debug_assert!(
                child_delta_fp > 0,
                "parent node is always written after children: {child_delta_fp}"
            );
            let child_fp_bytes = Self::bytes_required_v_long(child_delta_fp);
            let encoded_output_fp_bytes = match node.output.as_ref() {
                None => 0,
                Some(output) => Self::bytes_required_v_long(output.fp << 2),
            };

            let sign = if node.output.is_some() {
                trie_reader::SIGN_SINGLE_CHILD_WITH_OUTPUT
            } else {
                trie_reader::SIGN_SINGLE_CHILD_WITHOUT_OUTPUT
            };
            let header = sign | ((child_fp_bytes - 1) << 2) | ((encoded_output_fp_bytes - 1) << 5);
            index.write_byte(header as u8)?;
            index.write_byte(node.child_labels[0] as u8)?;
            Self::write_long_n_bytes(index, child_delta_fp, child_fp_bytes)?;

            if let Some(output) = node.output.as_ref() {
                let encoded_fp = Self::encode_fp(output);
                Self::write_long_n_bytes(index, encoded_fp, encoded_output_fp_bytes)?;
                if let Some(floor_data) = output.floor_data.as_ref() {
                    index.write_bytes(&floor_data.bytes, floor_data.offset, floor_data.length)?;
                }
            }
            return Ok(bottom_fp);
        }

        // Several children.
        let bottom_fp = index.file_pointer() - start_fp;

        let min_label = node.child_labels[0];
        let max_label = node.child_labels[children_num - 1];
        debug_assert!(max_label > min_label);
        let child_save_strategy =
            ChildSaveStrategy::choose(min_label, max_label, children_num as i32);
        let strategy_bytes =
            child_save_strategy.need_bytes(min_label, max_label, children_num as i32);
        debug_assert!(strategy_bytes > 0 && strategy_bytes <= 32);

        let max_child_delta_fp = bottom_fp - node.child_fps[0];
        debug_assert!(
            max_child_delta_fp > 0,
            "parent always written after all children"
        );

        let children_fp_bytes = Self::bytes_required_v_long(max_child_delta_fp);
        let encoded_output_fp_bytes = match node.output.as_ref() {
            None => 1,
            Some(output) => Self::bytes_required_v_long(output.fp << 2),
        };
        let header = i64::from(trie_reader::SIGN_MULTI_CHILDREN)
            | i64::from((children_fp_bytes - 1) << 2)
            | (i64::from(node.output.is_some()) << 5)
            | (i64::from(encoded_output_fp_bytes - 1) << 6)
            | (i64::from(child_save_strategy.code()) << 9)
            | (i64::from(strategy_bytes - 1) << 11)
            | (i64::from(min_label) << 16);

        Self::write_long_n_bytes(index, header, 3)?;

        if let Some(output) = node.output.as_ref() {
            let encoded_fp = Self::encode_fp(output);
            Self::write_long_n_bytes(index, encoded_fp, encoded_output_fp_bytes)?;
            if output.floor_data.is_some() {
                index.write_byte((children_num - 1) as u8)?;
            }
        }

        let strategy_start_fp = index.file_pointer();
        child_save_strategy.save(&node.child_labels, children_num, strategy_bytes, index)?;
        debug_assert_eq!(
            index.file_pointer(),
            strategy_start_fp + i64::from(strategy_bytes),
            "{child_save_strategy:?} strategy bytes compute error"
        );

        for &child_fp in &node.child_fps[..children_num] {
            debug_assert!(
                bottom_fp > child_fp,
                "parent always written after all children"
            );
            Self::write_long_n_bytes(index, bottom_fp - child_fp, children_fp_bytes)?;
        }

        if let Some(floor_data) = node.output.as_ref().and_then(|o| o.floor_data.as_ref()) {
            index.write_bytes(&floor_data.bytes, floor_data.offset, floor_data.length)?;
        }

        Ok(bottom_fp)
    }

    /// Packs an output's file pointer together with its two flag bits, the way
    /// a node that also has children stores it.
    ///
    /// Equivalent to `org.apache.lucene.codecs.lucene103.blocktree.TrieBuilder#encodeFP`.
    fn encode_fp(output: &Output) -> i64 {
        debug_assert!(output.fp < 1i64 << 62);
        (if output.floor_data.is_some() {
            trie_reader::NON_LEAF_NODE_HAS_FLOOR
        } else {
            0
        }) | (if output.has_terms {
            trie_reader::NON_LEAF_NODE_HAS_TERMS
        } else {
            0
        }) | (output.fp << 2)
    }

    fn bytes_required_v_long(v: i64) -> i32 {
        (8 - ((v | 1).leading_zeros() >> 3)) as i32
    }

    fn write_long_n_bytes(out: &mut dyn IndexOutput, v: i64, n: i32) -> Result<()> {
        let mut v = v;
        for _ in 0..n {
            out.write_byte(v as u8)?;
            v = ((v as u64) >> 8) as i64;
        }
        debug_assert_eq!(v, 0);
        Ok(())
    }

    /// Starts an iteration over every non-empty-key entry of this trie.
    fn entry_iterator(&self) -> Result<EntryIterator<'_>> {
        EntryIterator::new(self)
    }

    /// Hands every entry of this trie to `consumer`: the empty key first, when
    /// it has an output, then every other key in ascending order, each with a
    /// fresh copy of its bytes.
    ///
    /// Equivalent to `TrieBuilder#visit` (`TrieBuilder.java:686-701`), which
    /// Lucene uses for tests only. Java's `BiConsumer` receives the `Output`
    /// object itself; the consumer here borrows it.
    ///
    /// # Errors
    ///
    /// Returns the error decoding the in-memory buffer raises, which Java
    /// wraps in an `UncheckedIOException` ("should not happen on in-memory
    /// buffer").
    pub fn visit<F>(&self, mut consumer: F) -> Result<()>
    where
        F: FnMut(BytesRef, &Output),
    {
        if let Some(empty_output) = &self.empty_output {
            consumer(BytesRef::new(Vec::new()), empty_output);
        }
        let mut iter = self.entry_iterator()?;
        while iter.has_next() {
            iter.read_header()?;
            iter.read_body()?;
            // A `null` output dereferenced: the JVM's `NullPointerException`.
            let output = iter.output.as_ref().ok_or_else(LuceneError::null_pointer)?;
            consumer(
                BytesRef::new(iter.key[..iter.key_len as usize].to_vec()),
                output,
            );
        }
        Ok(())
    }
}

/// Walks the entries of a [`TrieBuilder`]: first the separately held minimum
/// key, then the prefix-coded buffer.
///
/// Lucene Core equivalent: `TrieBuilder.EntryIterator`.
struct EntryIterator<'a> {
    trie: &'a TrieBuilder,
    input: Option<ByteBuffersDataInput>,
    min_key_consumed: bool,
    header_read: bool,
    /// Length of the current entry's suffix, Java's `int suffixLen`.
    suffix_len: i32,
    /// Length of the prefix the current entry shares with its predecessor,
    /// Java's `int prefixLen`.
    prefix_len: i32,
    /// The key buffer, `new byte[Math.max(maxKeyDepth, 1)]` and never grown
    /// (`TrieBuilder.java:198`); after `read_header` it still holds the
    /// previous key.
    key: Vec<u8>,
    /// Length of the key currently in the buffer, Java's `int keyLen`.
    key_len: i32,
    /// The current entry's output.
    output: Option<Output>,
}

impl<'a> EntryIterator<'a> {
    fn new(trie: &'a TrieBuilder) -> Result<Self> {
        let mut key = vec![0u8; trie.max_key_depth.max(1)];
        key[..trie.min_key.length].copy_from_slice(trie.min_key.slice());
        let input = if trie.buffer.size() > 0 {
            Some(trie.buffer.to_data_input()?)
        } else {
            None
        };
        Ok(Self {
            trie,
            input,
            min_key_consumed: trie.min_output.is_none(),
            header_read: false,
            suffix_len: 0,
            prefix_len: 0,
            key,
            key_len: 0,
            output: None,
        })
    }

    fn has_next(&self) -> bool {
        if !self.min_key_consumed {
            return true;
        }
        match self.input.as_ref() {
            Some(input) => input.position() < input.length(),
            None => false,
        }
    }

    /// Reads only the prefix and suffix lengths of the next entry, leaving the
    /// key buffer holding the previous key.
    ///
    /// Equivalent to `TrieBuilder.EntryIterator#readHeader`.
    fn read_header(&mut self) -> Result<()> {
        debug_assert!(!self.header_read);
        self.header_read = true;

        if !self.min_key_consumed {
            self.prefix_len = 0;
            self.suffix_len = self.trie.min_key.length as i32;
            return Ok(());
        }

        let input = self
            .input
            .as_mut()
            // A `null` input read from: the JVM's `NullPointerException`.
            .ok_or_else(LuceneError::null_pointer)?;
        // `TrieBuilder.java:227-228`: read as-is, unclamped.
        self.prefix_len = input.read_v_int()?;
        self.suffix_len = input.read_v_int()?;
        Ok(())
    }

    /// Reads the suffix bytes and the output of the entry whose header was just
    /// read, leaving the key buffer holding that entry's key.
    ///
    /// Equivalent to `TrieBuilder.EntryIterator#readBody`.
    fn read_body(&mut self) -> Result<()> {
        debug_assert!(self.header_read);
        self.header_read = false;

        if !self.min_key_consumed {
            self.key_len = self.trie.min_key.length as i32;
            self.output = self.trie.min_output.clone();
            self.min_key_consumed = true;
            return Ok(());
        }

        let input = self
            .input
            .as_mut()
            // A `null` input read from: the JVM's `NullPointerException`.
            .ok_or_else(LuceneError::null_pointer)?;
        // `TrieBuilder.java:248-257`. `ByteBuffersDataInput.readBytes` loops
        // `while (len > 0)` (`ByteBuffersDataInput.java:143-167`), so a
        // suffix length that is not positive reads nothing.
        self.key_len = self.prefix_len.wrapping_add(self.suffix_len);
        if self.suffix_len > 0 {
            input.read_bytes(
                Some(&mut self.key),
                self.prefix_len as usize,
                self.suffix_len as usize,
            )?;
        }
        let fp = input.read_v_long()?;
        let has_terms = input.read_byte()? == 1;
        let floor_data_len = input.read_v_int()?;
        let floor_data = if floor_data_len > 0 {
            let floor_data_len = floor_data_len as usize;
            let mut fd = vec![0u8; floor_data_len];
            input.read_bytes(Some(&mut fd), 0, floor_data_len)?;
            Some(BytesRef::new(fd))
        } else {
            None
        };
        self.output = Some(Output {
            fp,
            has_terms,
            floor_data,
        });
        Ok(())
    }
}

impl ChildSaveStrategy {
    /// The strategies in the order they are considered, cheapest lookup first.
    ///
    /// Equivalent to `ChildSaveStrategy.STRATEGIES_IN_PRIORITY_ORDER`.
    const IN_PRIORITY_ORDER: [ChildSaveStrategy; 3] = [
        ChildSaveStrategy::Bits,
        ChildSaveStrategy::Array,
        ChildSaveStrategy::ReverseArray,
    ];

    /// Returns the code this strategy is written under.
    ///
    /// Equivalent to the `ChildSaveStrategy.code` field.
    pub fn code(self) -> i32 {
        match self {
            Self::ReverseArray => 0,
            Self::Array => 1,
            Self::Bits => 2,
        }
    }

    /// Returns how many bytes this strategy needs for the given label range.
    ///
    /// Equivalent to `ChildSaveStrategy.needBytes`.
    pub fn need_bytes(self, min_label: i32, max_label: i32, label_cnt: i32) -> i32 {
        match self {
            Self::Bits => {
                let byte_distance = max_label - min_label + 1;
                (byte_distance + 7) >> 3
            }
            Self::Array => label_cnt - 1,
            Self::ReverseArray => {
                let byte_distance = max_label - min_label + 1;
                byte_distance - label_cnt + 1
            }
        }
    }

    /// Returns the strategy that stores this label set in the fewest bytes.
    ///
    /// Equivalent to `ChildSaveStrategy.choose`.
    pub fn choose(min_label: i32, max_label: i32, label_cnt: i32) -> Self {
        let mut chosen = Self::Bits;
        let mut strategy_bytes = i32::MAX;
        for strategy in Self::IN_PRIORITY_ORDER {
            let cost = strategy.need_bytes(min_label, max_label, label_cnt);
            if cost < strategy_bytes {
                chosen = strategy;
                strategy_bytes = cost;
            }
        }
        debug_assert!(strategy_bytes > 0 && strategy_bytes <= 32);
        chosen
    }

    /// Writes the child labels in this strategy's layout.
    ///
    /// Equivalent to `ChildSaveStrategy.save`.
    ///
    /// # Errors
    ///
    /// Returns whatever error writing to the index raised.
    pub fn save(
        self,
        child_labels: &[i32],
        label_cnt: usize,
        _strategy_bytes: i32,
        output: &mut dyn IndexOutput,
    ) -> Result<()> {
        match self {
            Self::Bits => {
                // The first arc is always present.
                let mut presence_bits: u8 = 1;
                let mut presence_index = 0i32;
                let mut previous_label = child_labels[0];
                for &label in child_labels.iter().take(label_cnt).skip(1) {
                    debug_assert!(label > previous_label);
                    presence_index += label - previous_label;
                    while presence_index >= 8 {
                        output.write_byte(presence_bits)?;
                        presence_bits = 0;
                        presence_index -= 8;
                    }
                    presence_bits |= 1 << presence_index;
                    previous_label = label;
                }
                output.write_byte(presence_bits)?;
                Ok(())
            }
            Self::Array => {
                for &label in child_labels.iter().take(label_cnt).skip(1) {
                    output.write_byte(label as u8)?;
                }
                Ok(())
            }
            Self::ReverseArray => {
                output.write_byte(child_labels[label_cnt - 1] as u8)?;
                let mut last_label = child_labels[0];
                for &label in child_labels.iter().take(label_cnt).skip(1) {
                    last_label += 1;
                    while last_label < label {
                        output.write_byte(last_label as u8)?;
                        last_label += 1;
                    }
                }
                Ok(())
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Pending term / block helpers
// -----------------------------------------------------------------------------

/// Base type for entries queued while building a block.
///
/// Lucene Core equivalent: `Lucene103BlockTreeTermsWriter.PendingEntry`.
#[derive(Debug, Clone)]
#[allow(dead_code)]
enum PendingEntry {
    Term(PendingTerm),
    Block(Box<PendingBlock>),
}

/// A term waiting to be written to a block.
///
/// Lucene Core equivalent: `Lucene103BlockTreeTermsWriter.PendingTerm`.
#[derive(Debug, Clone)]
#[allow(dead_code)]
struct PendingTerm {
    term_bytes: Vec<u8>,
    state: BlockTermState,
}

impl PendingTerm {
    #[cfg(test)]
    fn new(term: &BytesRef, state: BlockTermState) -> Self {
        Self::with_buffer(term, state, Vec::new())
    }

    /// `new PendingTerm(BytesRef.deepCopyOf(term), state)`, the copy made into
    /// `buffer`, a byte vector recycled from a term already written.
    ///
    /// PERF (rmp #679): Java's per-term `byte[]` is a bump-pointer allocation;
    /// here each one was a malloc and a free. The bytes are the same.
    fn with_buffer(term: &BytesRef, state: BlockTermState, mut buffer: Vec<u8>) -> Self {
        buffer.clear();
        buffer.extend_from_slice(&term.bytes[term.offset..term.offset + term.length]);
        Self {
            term_bytes: buffer,
            state,
        }
    }
}

impl fmt::Display for PendingTerm {
    /// Equivalent to `PendingTerm.toString()`
    /// (`Lucene103BlockTreeTermsWriter.java:422-425`):
    /// `"TERM: " + ToStringUtils.bytesRefToString(termBytes)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "TERM: {}",
            crate::util::ToStringUtils::bytes_to_string(&self.term_bytes)
        )
    }
}

/// A block that has been written to the terms file and is waiting to be
/// linked into the trie index.
///
/// Lucene Core equivalent: `Lucene103BlockTreeTermsWriter.PendingBlock`.
#[derive(Debug, Clone)]
#[allow(dead_code)]
struct PendingBlock {
    prefix: BytesRef,
    fp: i64,
    has_terms: bool,
    is_floor: bool,
    floor_lead_byte: i32,
    index: Option<TrieBuilder>,
    sub_indices: Option<Vec<TrieBuilder>>,
}

impl fmt::Display for PendingBlock {
    /// Equivalent to `PendingBlock.toString()`
    /// (`Lucene103BlockTreeTermsWriter.java:453-456`):
    /// `"BLOCK: prefix=" + ToStringUtils.bytesRefToString(prefix)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "BLOCK: prefix={}",
            crate::util::ToStringUtils::bytes_ref_to_string(Some(&self.prefix))
        )
    }
}

/// Renders blocks the way Java's `List.toString()` renders a
/// `List<PendingBlock>`: `[` + each block's `toString()`, separated by `, `,
/// + `]`, as the message of `compileIndex`'s first assertion reads it.
fn pending_blocks_to_string(blocks: &[PendingBlock]) -> String {
    let rendered: Vec<String> = blocks.iter().map(ToString::to_string).collect();
    format!("[{}]", rendered.join(", "))
}

impl PendingBlock {
    /// Builds the trie index for the run of blocks that share this block's
    /// prefix, folding in the index every sub-block already built.
    ///
    /// `blocks[0]` is the block the index is built for; the rest are the
    /// further floor blocks of the same prefix, whose lead byte and file
    /// pointer become this block's floor data.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene103.blocktree.Lucene103BlockTreeTermsWriter.PendingBlock#compileIndex`.
    ///
    /// # Errors
    ///
    /// Returns whatever error writing the floor data or appending a sub-index
    /// raised.
    fn compile_index(
        blocks: &mut [PendingBlock],
        scratch_bytes: &mut ByteBuffersDataOutput,
    ) -> Result<TrieBuilder> {
        // `assert ... : "isFloor=" + isFloor + " blocks=" + blocks`
        // (`Lucene103BlockTreeTermsWriter.java:460-461`).
        debug_assert!(
            (blocks[0].is_floor && blocks.len() > 1) || (!blocks[0].is_floor && blocks.len() == 1),
            "isFloor={} blocks={}",
            blocks[0].is_floor,
            pending_blocks_to_string(blocks)
        );
        debug_assert_eq!(scratch_bytes.size(), 0);

        let (prefix, fp, has_terms, is_floor) = {
            let first = &blocks[0];
            (
                first.prefix.clone(),
                first.fp,
                first.has_terms,
                first.is_floor,
            )
        };

        let floor_data = if is_floor {
            scratch_bytes.write_v_int((blocks.len() - 1) as i32)?;
            for sub in &blocks[1..] {
                debug_assert!(sub.floor_lead_byte != -1);
                scratch_bytes.write_byte(sub.floor_lead_byte as u8)?;
                debug_assert!(sub.fp > fp);
                scratch_bytes.write_v_long(((sub.fp - fp) << 1) | i64::from(sub.has_terms))?;
            }
            Some(BytesRef::new(scratch_bytes.to_array_copy()?))
        } else {
            None
        };

        let mut trie_builder = TrieBuilder::bytes_ref_to_trie(
            &prefix,
            Output {
                fp,
                has_terms,
                floor_data,
            },
        );
        scratch_bytes.reset()?;

        // Fold in the index of every sub-block.
        for block in blocks.iter_mut() {
            if let Some(sub_indices) = block.sub_indices.take() {
                for sub_index in &sub_indices {
                    trie_builder.append(sub_index)?;
                }
            }
        }

        Ok(trie_builder)
    }

    fn new(
        prefix: BytesRef,
        fp: i64,
        has_terms: bool,
        is_floor: bool,
        floor_lead_byte: i32,
        sub_indices: Option<Vec<TrieBuilder>>,
    ) -> Self {
        Self {
            prefix,
            fp,
            has_terms,
            is_floor,
            floor_lead_byte,
            index: None,
            sub_indices,
        }
    }
}

// -----------------------------------------------------------------------------
// Per-field terms writer
// -----------------------------------------------------------------------------

/// Writer for the terms of a single field.
///
/// Buffers the field's pending terms and blocks, builds the block tree
/// recursively (`push_term`, `write_blocks`, `write_block`), compresses term
/// suffixes (LZ4 or lowercase-ASCII), and serializes the field's trie index in
/// `finish`.
///
/// Lucene Core equivalent: `Lucene103BlockTreeTermsWriter.TermsWriter`.
struct TermsWriter<'a> {
    field_info: FieldInfo,
    min_items_in_block: i32,
    max_items_in_block: i32,
    num_terms: i64,
    docs_seen: FixedBitSet,
    sum_total_term_freq: i64,
    sum_doc_freq: i64,
    pending: Vec<PendingEntry>,
    prefix_starts: Vec<i32>,
    last_term: BytesRefBuilder,
    /// The bytes of Java's `firstPendingTerm`. Java's `lastPendingTerm`
    /// aliases the last entry pushed to `pending`, whose bytes `last_term`
    /// holds until `finish` closes the blocks.
    first_pending_term: Option<Vec<u8>>,
    suffix_lengths_writer: ByteBuffersDataOutput,
    suffix_writer: BytesRefBuilder,
    stats_writer: ByteBuffersDataOutput,
    /// Number of consecutive singleton terms buffered but not yet written.
    ///
    /// Equivalent to `Lucene103BlockTreeTermsWriter.StatsWriter.singletonCount`.
    stats_singleton_count: i32,
    meta_writer: ByteBuffersDataOutput,
    spare_writer: ByteBuffersDataOutput,
    spare_bytes: Vec<u8>,
    /// Created lazily on the field's first LZ4-compressed block and owned by
    /// this field's writer, as `TermsWriter.compressionHashTable`
    /// (`Lucene103BlockTreeTermsWriter.java:901-902, 1122`): each field
    /// starts with a fresh table.
    compression_hash_table: Option<Box<dyn Lz4HashTable>>,
    terms_out: &'a mut dyn IndexOutput,
    index_out: &'a mut dyn IndexOutput,
    scratch_bytes: &'a mut ByteBuffersDataOutput,
    /// Byte vectors of pending terms already written, reused by the next
    /// pending terms (see [`PendingTerm::with_buffer`]); shared by every
    /// field of the writer.
    spare_term_bytes: &'a mut Vec<Vec<u8>>,
    has_freqs: bool,
    new_blocks: Vec<PendingBlock>,
}

impl<'a> TermsWriter<'a> {
    // Java's inner `TermsWriter` reads these from the outer writer; the port
    // passes them, the recycled term buffers included (rmp #679).
    #[allow(clippy::too_many_arguments)]
    fn new(
        field_info: FieldInfo,
        max_doc: i32,
        min_items_in_block: i32,
        max_items_in_block: i32,
        terms_out: &'a mut dyn IndexOutput,
        index_out: &'a mut dyn IndexOutput,
        scratch_bytes: &'a mut ByteBuffersDataOutput,
        spare_term_bytes: &'a mut Vec<Vec<u8>>,
    ) -> Self {
        debug_assert!(field_info.index_options != IndexOptions::NONE);
        let has_freqs = field_info.index_options != IndexOptions::DOCS;
        Self {
            field_info,
            min_items_in_block,
            max_items_in_block,
            num_terms: 0,
            docs_seen: FixedBitSet::new(max_doc as usize),
            sum_total_term_freq: 0,
            sum_doc_freq: 0,
            pending: Vec::new(),
            prefix_starts: vec![0; 8],
            last_term: BytesRefBuilder::new(),
            first_pending_term: None,
            suffix_lengths_writer: ByteBuffersDataOutput::new_resettable_instance(),
            suffix_writer: BytesRefBuilder::new(),
            stats_writer: ByteBuffersDataOutput::new_resettable_instance(),
            stats_singleton_count: 0,
            meta_writer: ByteBuffersDataOutput::new_resettable_instance(),
            spare_writer: ByteBuffersDataOutput::new_resettable_instance(),
            spare_bytes: Vec::new(),
            compression_hash_table: None,
            terms_out,
            index_out,
            scratch_bytes,
            spare_term_bytes,
            has_freqs,
            new_blocks: Vec::new(),
        }
    }

    fn write(
        &mut self,
        term: &BytesRef,
        terms_enum: &mut dyn TermsEnum,
        postings_writer: &mut dyn PostingsWriterBase,
        norms: Option<&dyn NormsProducer>,
    ) -> Result<()> {
        if let Some(state) =
            postings_writer.write_term(term, terms_enum, &mut self.docs_seen, norms)?
        {
            debug_assert!(state.doc_freq != 0);
            debug_assert!(
                self.field_info.index_options == IndexOptions::DOCS
                    || state.total_term_freq >= i64::from(state.doc_freq),
                "postingsWriter={}",
                std::any::type_name_of_val(postings_writer)
            );
            self.push_term(term, postings_writer)?;
            let buffer = self.spare_term_bytes.pop().unwrap_or_default();
            let pending = PendingTerm::with_buffer(term, state, buffer);
            self.sum_doc_freq += state.doc_freq as i64;
            self.sum_total_term_freq += state.total_term_freq;
            self.num_terms += 1;
            if self.first_pending_term.is_none() {
                // Once per field: Java keeps a second reference to the object.
                self.first_pending_term = Some(pending.term_bytes.clone());
            }
            // PERF: the entry is moved into `pending`, not copied. Java's
            // `lastPendingTerm = term` aliases it; its bytes equal `last_term`,
            // which `push_term` has just set, and `finish` reads them there
            // (`Lucene103BlockTreeTermsWriter.java:1000-1011`).
            self.pending.push(PendingEntry::Term(pending));
        }
        Ok(())
    }

    fn push_term(
        &mut self,
        text: &BytesRef,
        postings_writer: &mut dyn PostingsWriterBase,
    ) -> Result<()> {
        // `Arrays.mismatch(lastTerm.bytes(), 0, lastTerm.length(), text.bytes,
        // text.offset, text.offset + text.length)`, `-1` (equal ranges, only
        // the empty first term) read as `0`
        // (`Lucene103BlockTreeTermsWriter.java:1017-1029`).
        // PERF: compared in place; no copy of either term.
        let prefix_length = {
            let last = &self.last_term.bytes()[..self.last_term.length()];
            let current = text.slice();
            let shared = last.len().min(current.len());
            match last[..shared]
                .iter()
                .zip(&current[..shared])
                .position(|(a, b)| a != b)
            {
                Some(mismatch) => mismatch,
                None if last.len() == current.len() => 0,
                None => shared,
            }
        };

        for i in (prefix_length..self.last_term.length()).rev() {
            let prefix_top_size = self.pending.len() as i32 - self.prefix_starts[i];
            if prefix_top_size >= self.min_items_in_block {
                self.write_blocks(i as i32 + 1, prefix_top_size, postings_writer)?;
                self.prefix_starts[i] -= prefix_top_size - 1;
            }
        }

        if self.prefix_starts.len() < text.length {
            self.prefix_starts.resize(text.length + 1, 0);
        }
        for i in prefix_length..text.length {
            self.prefix_starts[i] = self.pending.len() as i32;
        }

        self.last_term
            .copy_bytes(&text.bytes, text.offset, text.length);
        Ok(())
    }

    fn write_blocks(
        &mut self,
        prefix_length: i32,
        count: i32,
        postings_writer: &mut dyn PostingsWriterBase,
    ) -> Result<()> {
        debug_assert!(count > 0);
        debug_assert!(prefix_length > 0 || count as usize == self.pending.len());

        let start = self.pending.len() - count as usize;
        let end = self.pending.len();
        let mut last_suffix_lead_label = -1;
        let mut has_terms = false;
        let mut has_sub_blocks = false;
        let mut next_block_start = start;
        let mut next_floor_lead_label = -1;

        for i in start..end {
            let suffix_lead_label = match &self.pending[i] {
                PendingEntry::Term(term) => {
                    if term.term_bytes.len() == prefix_length as usize {
                        // Suffix is 0, i.e. prefix 'foo' and term is 'foo' so
                        // the term has empty string suffix in this block.
                        debug_assert!(
                            last_suffix_lead_label == -1,
                            "i={i} lastSuffixLeadLabel={last_suffix_lead_label}"
                        );
                        -1
                    } else {
                        term.term_bytes[prefix_length as usize] as i32 & 0xff
                    }
                }
                PendingEntry::Block(block) => {
                    debug_assert!(block.prefix.length > prefix_length as usize);
                    block.prefix.bytes[block.prefix.offset + prefix_length as usize] as i32 & 0xff
                }
            };

            if suffix_lead_label != last_suffix_lead_label {
                let items_in_block = i as i32 - next_block_start as i32;
                if items_in_block >= self.min_items_in_block
                    && end as i32 - next_block_start as i32 > self.max_items_in_block
                {
                    let is_floor = items_in_block < count;
                    let block = self.write_block(
                        prefix_length,
                        is_floor,
                        next_floor_lead_label,
                        next_block_start,
                        i,
                        has_terms,
                        has_sub_blocks,
                        postings_writer,
                    )?;
                    self.new_blocks.push(block);
                    has_terms = false;
                    has_sub_blocks = false;
                    next_floor_lead_label = suffix_lead_label;
                    next_block_start = i;
                }
                last_suffix_lead_label = suffix_lead_label;
            }

            match &self.pending[i] {
                PendingEntry::Term(_) => has_terms = true,
                PendingEntry::Block(_) => has_sub_blocks = true,
            }
        }

        if next_block_start < end {
            let items_in_block = end as i32 - next_block_start as i32;
            let is_floor = items_in_block < count;
            let block = self.write_block(
                prefix_length,
                is_floor,
                next_floor_lead_label,
                next_block_start,
                end,
                has_terms,
                has_sub_blocks,
                postings_writer,
            )?;
            self.new_blocks.push(block);
        }

        debug_assert!(!self.new_blocks.is_empty());
        let mut all_blocks = std::mem::take(&mut self.new_blocks);
        debug_assert!(all_blocks[0].is_floor || all_blocks.len() == 1);

        // Compile the index for the first block, over the whole floor run.
        let index = PendingBlock::compile_index(&mut all_blocks, self.scratch_bytes)?;
        let mut first_block = all_blocks
            .into_iter()
            .next()
            .expect("INVARIANT: write_block pushed at least one block");
        first_block.index = Some(index);

        // `pending.subList(pending.size() - count, pending.size()).clear()`;
        // the written terms' byte vectors go back for reuse.
        let new_len = self.pending.len() - count as usize;
        for entry in self.pending.drain(new_len..) {
            if let PendingEntry::Term(term) = entry {
                self.spare_term_bytes.push(term.term_bytes);
            }
        }
        self.pending
            .push(PendingEntry::Block(Box::new(first_block)));
        Ok(())
    }

    fn all_equal(bytes: &[u8], start: usize, end: usize, value: u8) -> bool {
        bytes[start..end].iter().all(|&b| b == value)
    }

    // Lucene: `writeBlock` takes seven parameters; the postings writer is Java's field `postingsWriter`.
    #[allow(clippy::too_many_arguments)]
    fn write_block(
        &mut self,
        prefix_length: i32,
        is_floor: bool,
        floor_lead_label: i32,
        start: usize,
        end: usize,
        has_terms: bool,
        has_sub_blocks: bool,
        postings_writer: &mut dyn PostingsWriterBase,
    ) -> Result<PendingBlock> {
        debug_assert!(end > start);
        let start_fp = self.terms_out.file_pointer();
        let has_floor_lead_label = is_floor && floor_lead_label != -1;
        let prefix_len = prefix_length as usize + if has_floor_lead_label { 1 } else { 0 };
        // `BytesRef::with_capacity` reserves capacity but leaves the buffer
        // empty, so the block prefix must be materialised before it is written
        // into; the extra byte is the floor lead label appended below.
        let mut prefix = BytesRef::new(vec![0u8; prefix_len]);
        // `System.arraycopy(lastTerm.get().bytes, 0, prefix.bytes, 0,
        // prefixLength)`; PERF: read through the builder's own buffer, as
        // `lastTerm.get()` lends it (`BytesRefBuilder::get` would copy it).
        prefix.bytes[..prefix_length as usize]
            .copy_from_slice(&self.last_term.bytes()[..prefix_length as usize]);
        prefix.length = prefix_length as usize;

        let num_entries = end - start;
        let mut code = (num_entries as i32) << 1;
        if end == self.pending.len() {
            code |= 1;
        }
        self.terms_out.write_v_int(code)?;

        let is_leaf_block = !has_sub_blocks;
        let mut sub_indices: Option<Vec<TrieBuilder>> = if is_leaf_block {
            None
        } else {
            Some(Vec::new())
        };
        let mut absolute = true;

        // PERF: the entries are read in place, as Java iterates
        // `pending.get(i)` (`Lucene103BlockTreeTermsWriter.java:773, 808`); the
        // writers they feed are other fields of `self`.
        if is_leaf_block {
            for i in start..end {
                debug_assert!(matches!(self.pending[i], PendingEntry::Term(_)), "i={i}");
                if let PendingEntry::Term(term) = &self.pending[i] {
                    // `assert StringHelper.startsWith(term.termBytes, prefix) :
                    // term + " prefix=" + prefix` (`Lucene103BlockTreeTermsWriter.java:779`).
                    debug_assert!(
                        StringHelper::starts_with_bytes(&term.term_bytes, &prefix),
                        "{term} prefix={prefix}"
                    );
                    let suffix = term.term_bytes.len() - prefix_length as usize;
                    self.suffix_lengths_writer.write_v_int(suffix as i32)?;
                    self.suffix_writer.append_bytes(
                        &term.term_bytes,
                        prefix_length as usize,
                        suffix,
                    );
                    debug_assert!(
                        floor_lead_label == -1
                            || i32::from(term.term_bytes[prefix_length as usize])
                                >= floor_lead_label
                    );
                    let state = term.state;
                    self.write_term_stats(state.doc_freq, state.total_term_freq)?;
                    postings_writer.encode_term(
                        &mut self.meta_writer,
                        &self.field_info,
                        &state,
                        absolute,
                    )?;
                    absolute = false;
                } else {
                    panic!("leaf block contains a sub-block");
                }
            }
            self.finish_term_stats()?;
        } else {
            for i in start..end {
                match &mut self.pending[i] {
                    PendingEntry::Term(term) => {
                        // `Lucene103BlockTreeTermsWriter.java:813`.
                        debug_assert!(
                            StringHelper::starts_with_bytes(&term.term_bytes, &prefix),
                            "{term} prefix={prefix}"
                        );
                        let suffix = term.term_bytes.len() - prefix_length as usize;
                        self.suffix_lengths_writer
                            .write_v_int((suffix as i32) << 1)?;
                        self.suffix_writer.append_bytes(
                            &term.term_bytes,
                            prefix_length as usize,
                            suffix,
                        );
                        let state = term.state;
                        self.write_term_stats(state.doc_freq, state.total_term_freq)?;
                        postings_writer.encode_term(
                            &mut self.meta_writer,
                            &self.field_info,
                            &state,
                            absolute,
                        )?;
                        absolute = false;
                    }
                    PendingEntry::Block(block) => {
                        debug_assert!(StringHelper::starts_with_bytes(
                            block.prefix.slice(),
                            &prefix
                        ));
                        let suffix = block.prefix.length - prefix_length as usize;
                        debug_assert!(StringHelper::starts_with_bytes(
                            block.prefix.slice(),
                            &prefix
                        ));

                        debug_assert!(suffix > 0);
                        self.suffix_lengths_writer
                            .write_v_int(((suffix as i32) << 1) | 1)?;
                        self.suffix_writer.append_bytes(
                            &block.prefix.bytes,
                            block.prefix.offset + prefix_length as usize,
                            suffix,
                        );
                        // The pointer back to the sub-block belongs to the
                        // suffix-lengths blob, which is written after the suffix
                        // bytes; writing it straight to the terms output would
                        // put it before them.
                        debug_assert!(
                            floor_lead_label == -1
                                || i32::from(block.prefix.bytes[prefix_length as usize])
                                    >= floor_lead_label,
                            "floorLeadLabel={floor_lead_label} suffixLead={}",
                            block.prefix.bytes[prefix_length as usize]
                        );
                        debug_assert!(block.fp < start_fp);
                        self.suffix_lengths_writer
                            .write_v_long(start_fp - block.fp)?;
                        // PERF: Java adds `block.index` by reference and
                        // `writeBlocks` then drops the block from `pending`
                        // (`Lucene103BlockTreeTermsWriter.java:877, 688`): the
                        // index is moved, not copied.
                        if let Some(idx) = block.index.take() {
                            sub_indices.as_mut().unwrap().push(idx);
                        }
                    }
                }
            }
            self.finish_term_stats()?;

            debug_assert!(sub_indices.as_ref().is_some_and(|s| !s.is_empty()));
        }

        // Write suffixes byte[] blob to terms dict output, either uncompressed,
        // compressed with LZ4 or with LowercaseAsciiCompression
        // (`Lucene103BlockTreeTermsWriter.java:885-922`).
        let mut compression_alg = CompressionAlgorithm::NoCompression;
        let suffix_len = self.suffix_writer.length();
        // If there are 2 suffix bytes or less per term, then we don't bother
        // compressing as suffixes are unlikely what makes the terms dictionary
        // large, and it also tends to be frequently the case for dense IDs like
        // auto-increment IDs, so not compressing in that case helps not hurt ID
        // lookups by too much. We also only start compressing when the prefix
        // length is greater than 2 since blocks whose prefix length is 1 or 2
        // always all get visited when running a fuzzy query whose max number of
        // edits is 2.
        if suffix_len as i64 > 2 * num_entries as i64 && prefix_length > 2 {
            // LZ4 inserts references whenever it sees duplicate strings of 4
            // chars or more, so only try it out if the average suffix length is
            // greater than 6.
            if suffix_len as i64 > 6 * num_entries as i64 {
                let hash_table = self
                    .compression_hash_table
                    .get_or_insert_with(|| Box::new(HighCompressionHashTable::new()));
                Lz4::compress(
                    self.suffix_writer.bytes(),
                    0,
                    suffix_len,
                    &mut self.spare_writer,
                    hash_table.as_mut(),
                )?;
                if self.spare_writer.size() < suffix_len - (suffix_len >> 2) {
                    // LZ4 saved more than 25%, go for it.
                    compression_alg = CompressionAlgorithm::Lz4;
                }
            }
            if compression_alg == CompressionAlgorithm::NoCompression {
                self.spare_writer.reset()?;
                if self.spare_bytes.len() < suffix_len {
                    self.spare_bytes = vec![0u8; crate::util::ArrayUtil::oversize(suffix_len, 1)];
                }
                if LowercaseAsciiCompression::compress(
                    self.suffix_writer.bytes(),
                    suffix_len,
                    &mut self.spare_bytes,
                    &mut self.spare_writer,
                )? {
                    compression_alg = CompressionAlgorithm::LowercaseAscii;
                }
            }
        }

        let mut token = (suffix_len as i64) << 3;
        if is_leaf_block {
            token |= 0x04;
        }
        token |= compression_alg.code() as i64;
        self.terms_out.write_v_long(token)?;
        if compression_alg == CompressionAlgorithm::NoCompression {
            self.terms_out
                .write_bytes(self.suffix_writer.bytes(), 0, suffix_len)?;
        } else {
            self.spare_writer.copy_to(self.terms_out)?;
        }
        self.suffix_writer.clear();
        self.spare_writer.reset()?;

        // Suffix lengths
        let num_suffix_bytes = self.suffix_lengths_writer.size();
        self.spare_bytes.resize(num_suffix_bytes, 0);
        // `suffixLengthsWriter.copyTo(new ByteArrayDataOutput(spareBytes))`
        // (`Lucene103BlockTreeTermsWriter.java:939`).
        self.suffix_lengths_writer
            .copy_to(&mut ByteArrayDataOutput::new(&mut self.spare_bytes))?;
        self.suffix_lengths_writer.reset()?;
        // Java tests `allEqual(spareBytes, 1, numSuffixBytes, spareBytes[0])`,
        // which is vacuously true for a single length byte — the common case of
        // a block holding one term. Requiring more than one byte here produced
        // the uncompressed encoding where Lucene uses the all-equal one.
        if num_suffix_bytes > 0
            && Self::all_equal(&self.spare_bytes, 1, num_suffix_bytes, self.spare_bytes[0])
        {
            self.terms_out
                .write_v_int(((num_suffix_bytes as i32) << 1) | 1)?;
            self.terms_out.write_byte(self.spare_bytes[0])?;
        } else {
            self.terms_out.write_v_int((num_suffix_bytes as i32) << 1)?;
            self.terms_out
                .write_bytes(&self.spare_bytes, 0, num_suffix_bytes)?;
        }

        // Stats
        let num_stats_bytes = self.stats_writer.size();
        self.terms_out.write_v_int(num_stats_bytes as i32)?;
        self.stats_writer.copy_to(self.terms_out)?;
        self.stats_writer.reset()?;

        // Term metadata
        self.terms_out.write_v_int(self.meta_writer.size() as i32)?;
        self.meta_writer.copy_to(self.terms_out)?;
        self.meta_writer.reset()?;

        if has_floor_lead_label {
            prefix.bytes[prefix.length] = floor_lead_label as u8;
            prefix.length += 1;
        }

        Ok(PendingBlock::new(
            prefix,
            start_fp,
            has_terms,
            is_floor,
            floor_lead_label,
            sub_indices,
        ))
    }

    /// Appends the statistics of one term.
    ///
    /// Equivalent to `Lucene103BlockTreeTermsWriter.StatsWriter.add(int, long)`:
    /// singleton terms (one document, one occurrence) are run-length encoded
    /// and only materialise when [`Self::finish_term_stats`] closes the run.
    fn write_term_stats(&mut self, doc_freq: i32, total_term_freq: i64) -> Result<()> {
        if doc_freq == 1 && (!self.has_freqs || total_term_freq == 1) {
            self.stats_singleton_count += 1;
        } else {
            self.finish_term_stats()?;
            self.stats_writer.write_v_int(doc_freq << 1)?;
            if self.has_freqs {
                self.stats_writer
                    .write_v_long(total_term_freq - doc_freq as i64)?;
            }
        }
        Ok(())
    }

    /// Closes an open run of singleton terms.
    ///
    /// Equivalent to `Lucene103BlockTreeTermsWriter.StatsWriter.finish()`.
    fn finish_term_stats(&mut self) -> Result<()> {
        if self.stats_singleton_count > 0 {
            self.stats_writer
                .write_v_int(((self.stats_singleton_count - 1) << 1) | 1)?;
            self.stats_singleton_count = 0;
        }
        Ok(())
    }

    /// Finishes all terms of this field, returning the field's metadata, or
    /// `None` when no term had a document.
    ///
    /// Equivalent to `TermsWriter.finish()` (`Lucene103BlockTreeTermsWriter.java:1060-1113`),
    /// which adds the field's metadata to the writer's `fields` only when
    /// `numTerms > 0`.
    fn finish(&mut self, postings_writer: &mut dyn PostingsWriterBase) -> Result<Option<Vec<u8>>> {
        if self.num_terms > 0 {
            // `lastPendingTerm.termBytes`: the last term `write` pushed, read
            // before the closing empty terms below replace `last_term`.
            let last_pending_term = self.last_term.get_ref().slice().to_vec();
            self.push_term(&BytesRef::new(Vec::new()), postings_writer)?;
            self.push_term(&BytesRef::new(Vec::new()), postings_writer)?;
            self.write_blocks(0, self.pending.len() as i32, postings_writer)?;

            debug_assert!(self.pending.len() == 1);
            let root = match self.pending.pop() {
                Some(PendingEntry::Block(b)) => *b,
                _ => panic!("expected single root block"),
            };
            debug_assert!(root.prefix.length == 0);
            // `assert root.index.getEmptyOutput() != null`
            // (`Lucene103BlockTreeTermsWriter.java:1079`).
            debug_assert!(root
                .index
                .as_ref()
                .is_some_and(|index| index.get_empty_output().is_some()));

            let mut meta = ByteBuffersDataOutput::new();
            meta.write_v_int(self.field_info.number)?;
            meta.write_v_long(self.num_terms)?;
            if self.has_freqs {
                meta.write_v_long(self.sum_total_term_freq)?;
            }
            meta.write_v_long(self.sum_doc_freq)?;
            meta.write_v_int(self.docs_seen.cardinality() as i32)?;
            Self::write_bytes_ref(&mut meta, self.first_pending_term.as_ref().unwrap())?;
            Self::write_bytes_ref(&mut meta, &last_pending_term)?;

            // `root.index.save(...)` on a `null` index: the JVM's
            // `NullPointerException`.
            let root_index = root.index.ok_or_else(LuceneError::null_pointer)?;
            root_index.save(&mut meta, self.index_out)?;

            Ok(Some(meta.to_array_copy()?))
        } else {
            debug_assert!(
                self.sum_total_term_freq == 0
                    || self.field_info.index_options == IndexOptions::DOCS
                        && self.sum_total_term_freq == -1
            );
            debug_assert_eq!(self.sum_doc_freq, 0);
            debug_assert_eq!(self.docs_seen.cardinality(), 0);
            Ok(None)
        }
    }

    /// `writeBytesRef(metaOut, new BytesRef(termBytes))`
    /// (`Lucene103BlockTreeTermsWriter.java:1092-1093`).
    fn write_bytes_ref(out: &mut dyn DataOutput, bytes: &[u8]) -> Result<()> {
        out.write_v_int(bytes.len() as i32)?;
        out.write_bytes(bytes, 0, bytes.len())?;
        Ok(())
    }
}

// -----------------------------------------------------------------------------
// Terms dictionary writer
// -----------------------------------------------------------------------------

/// Block-based terms index and dictionary writer.
///
/// Writes the `.tim`, `.tmd` and `.tip` files for a single segment, with the
/// lifecycle of Lucene's writer: the constructor opens the three files, writes
/// their headers and lets the postings writer write its own header into the
/// metadata file (`Lucene103BlockTreeTermsWriter.java:263-343`);
/// [`write`](FieldsConsumer::write) adds the terms of every field it is given
/// (`:367-398`); [`close`](FieldsConsumer::close) writes the per-field
/// metadata and the footers (`:1128-1153`). A writer closed without a call to
/// `write` therefore leaves a valid, empty terms dictionary, as Lucene's does.
///
/// Lucene Core equivalent: `org.apache.lucene.codecs.lucene103.blocktree.Lucene103BlockTreeTermsWriter`.
pub struct Lucene103BlockTreeTermsWriter<'a> {
    segment_info: &'a SegmentInfo,
    field_infos: FieldInfos,
    max_doc: i32,
    min_items_in_block: i32,
    max_items_in_block: i32,
    version: i32,
    postings_writer: Box<dyn PostingsWriterBase>,
    terms_out: Box<dyn IndexOutput>,
    index_out: Box<dyn IndexOutput>,
    meta_out: Box<dyn IndexOutput>,
    /// The metadata of every field that had terms, in the order the fields
    /// were written. Equivalent to `Lucene103BlockTreeTermsWriter.fields`.
    fields: Vec<Vec<u8>>,
    closed: bool,
    scratch_bytes: ByteBuffersDataOutput,
    /// The [`TermsWriter`]s' recycled pending-term byte vectors.
    spare_term_bytes: Vec<Vec<u8>>,
}

impl<'a> Lucene103BlockTreeTermsWriter<'a> {
    /// Creates a new writer with the current format version.
    ///
    /// Equivalent to `Lucene103BlockTreeTermsWriter(SegmentWriteState,
    /// PostingsWriterBase, int, int)`.
    pub fn new(
        state: &SegmentWriteState<'a>,
        postings_writer: Box<dyn PostingsWriterBase>,
        min_items_in_block: i32,
        max_items_in_block: i32,
    ) -> Result<Self> {
        Self::new_with_version(
            state,
            postings_writer,
            min_items_in_block,
            max_items_in_block,
            VERSION_CURRENT,
        )
    }

    /// Expert constructor that allows configuring the version, used for backward
    /// compatibility tests.
    ///
    /// Equivalent to `Lucene103BlockTreeTermsWriter(SegmentWriteState,
    /// PostingsWriterBase, int, int, int)` (`Lucene103BlockTreeTermsWriter.java:263-343`):
    /// it opens `.tim`, `.tip` and `.tmd` in that order, writes each one's
    /// index header, and has the postings writer write its own header into
    /// `.tmd` with the state's segment suffix.
    pub fn new_with_version(
        state: &SegmentWriteState<'a>,
        mut postings_writer: Box<dyn PostingsWriterBase>,
        min_items_in_block: i32,
        max_items_in_block: i32,
        version: i32,
    ) -> Result<Self> {
        // terms, index and meta outputs, in the order Java opens them.
        let mut outputs: [Option<Box<dyn IndexOutput>>; 3] = [None, None, None];
        let opened = IOUtils::try_block(|| {
            Self::open(
                state,
                postings_writer.as_mut(),
                min_items_in_block,
                max_items_in_block,
                version,
                &mut outputs,
            )
        });
        let max_doc = match opened {
            Ok(max_doc) => max_doc,
            Err(error) => {
                // `IOUtils.closeWhileHandlingException(metaOut, termsOut,
                // indexOut)` (`Lucene103BlockTreeTermsWriter.java:338-341`),
                // then the postings writer, which Java's caller closes when
                // this constructor throws:
                // `IOUtils.closeWhileHandlingException(postingsWriter)`
                // (`Lucene104PostingsFormat.java:419-422`). The writer has
                // moved into this constructor here, so it is closed here. The
                // caller's `finally` runs even when the constructor's throws,
                // and its `Error` replaces the constructor's.
                let [terms_out, index_out, meta_out] = outputs;
                let outputs_closed = IOUtils::close_while_handling_exception(
                    [meta_out, terms_out, index_out].map(|o| o.map(|mut o| move || o.close())),
                );
                let writer_closed =
                    IOUtils::close_while_handling_exception([Some(|| postings_writer.close())]);
                writer_closed?;
                outputs_closed?;
                return Err(error.rethrow());
            }
        };
        let [terms_out, index_out, meta_out] = outputs;
        let expect = "INVARIANT: open succeeded, so it opened every output";
        Ok(Self {
            segment_info: state.segment_info,
            field_infos: state.field_infos.clone(),
            max_doc,
            min_items_in_block,
            max_items_in_block,
            version,
            postings_writer,
            terms_out: terms_out.expect(expect),
            index_out: index_out.expect(expect),
            meta_out: meta_out.expect(expect),
            fields: Vec::new(),
            closed: false,
            scratch_bytes: ByteBuffersDataOutput::new_resettable_instance(),
            spare_term_bytes: Vec::new(),
        })
    }

    /// The fallible part of the constructor: validates the settings, opens the
    /// three outputs into `outputs` (terms, index, meta) and writes their
    /// headers, then lets the postings writer write its own. Returns the
    /// segment's `maxDoc`.
    fn open(
        state: &SegmentWriteState<'a>,
        postings_writer: &mut dyn PostingsWriterBase,
        min_items_in_block: i32,
        max_items_in_block: i32,
        version: i32,
        outputs: &mut [Option<Box<dyn IndexOutput>>; 3],
    ) -> Result<i32> {
        Self::validate_settings(min_items_in_block, max_items_in_block)?;

        if !(VERSION_START..=VERSION_CURRENT).contains(&version) {
            return Err(LuceneError::illegal_argument(format!(
                "Expected version in range [{}, {}], but got {}",
                VERSION_START, VERSION_CURRENT, version
            )));
        }

        let max_doc = state.segment_info.max_doc()?;
        let segment_id = state.segment_info.id();

        for (slot, (extension, codec_name)) in outputs.iter_mut().zip([
            (TERMS_EXTENSION, TERMS_CODEC_NAME),
            (TERMS_INDEX_EXTENSION, TERMS_INDEX_CODEC_NAME),
            (TERMS_META_EXTENSION, TERMS_META_CODEC_NAME),
        ]) {
            let name =
                segment_file_name(&state.segment_info.name, &state.segment_suffix, extension);
            let output = slot.insert(state.directory.create_output(&name, state.context)?);
            write_index_header(
                output.as_mut(),
                codec_name,
                version,
                &segment_id,
                &state.segment_suffix,
            )?;
        }

        // Have the postings writer write its format header, which carries the
        // state's segment suffix.
        let meta_out = outputs[2]
            .as_mut()
            .expect("INVARIANT: the loop above opened the meta output");
        postings_writer.init(meta_out.as_mut(), state)?;
        Ok(max_doc)
    }

    /// Validates the min/max block size settings, matching the Java checks.
    pub fn validate_settings(min_items_in_block: i32, max_items_in_block: i32) -> Result<()> {
        if min_items_in_block <= 1 {
            return Err(LuceneError::illegal_argument(format!(
                "minItemsInBlock must be >= 2; got {min_items_in_block}"
            )));
        }
        if min_items_in_block > max_items_in_block {
            return Err(LuceneError::illegal_argument(format!(
                "maxItemsInBlock must be >= minItemsInBlock; got maxItemsInBlock={max_items_in_block} minItemsInBlock={min_items_in_block}"
            )));
        }
        if 2 * (min_items_in_block - 1) > max_items_in_block {
            return Err(LuceneError::illegal_argument(format!(
                "maxItemsInBlock must be at least 2*(minItemsInBlock-1); got maxItemsInBlock={max_items_in_block} minItemsInBlock={min_items_in_block}"
            )));
        }
        Ok(())
    }
}

impl<'a> fmt::Debug for Lucene103BlockTreeTermsWriter<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lucene103BlockTreeTermsWriter")
            .field("segment", &self.segment_info.name)
            .field("version", &self.version)
            .field("min_items_in_block", &self.min_items_in_block)
            .field("max_items_in_block", &self.max_items_in_block)
            .field("fields", &self.fields.len())
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

impl<'a> FieldsConsumer for Lucene103BlockTreeTermsWriter<'a> {
    /// Equivalent to `Lucene103BlockTreeTermsWriter.write(Fields, NormsProducer)`
    /// (`Lucene103BlockTreeTermsWriter.java:367-398`): a field with no
    /// `Terms`, or whose terms all turn out to have no document, adds nothing.
    fn write(&mut self, fields: &dyn Fields, norms: Option<&dyn NormsProducer>) -> Result<()> {
        let mut last_field: Option<String> = None;
        // The current term, copied out of the terms enum (see the term loop).
        let mut term = BytesRef::default();
        for field in fields.iterator() {
            // `assert lastField == null || lastField.compareTo(field) < 0`
            // (`Lucene103BlockTreeTermsWriter.java:372`): `String.compareTo`,
            // UTF-16 order.
            debug_assert!(
                last_field.as_deref().is_none_or(|last| {
                    crate::util::java_collections::java_compare_to(last, &field)
                        == std::cmp::Ordering::Less
                }),
                "fields must arrive in increasing order: {last_field:?} then {field}"
            );
            let Some(terms) = fields.terms(&field)? else {
                last_field = Some(field);
                continue;
            };
            let mut terms_enum = terms.iterator()?;
            // `new TermsWriter(fieldInfos.fieldInfo(field))`
            // (`Lucene103BlockTreeTermsWriter.java:382`): a field the segment's
            // `FieldInfos` does not know is a `null` `FieldInfo`, which the
            // `TermsWriter` constructor dereferences
            // (`fieldInfo.getIndexOptions()`, line 975) and throws
            // `NullPointerException`.
            let field_info = self
                .field_infos
                .field_info(&field)
                .cloned()
                .ok_or_else(|| {
                    LuceneError::null_pointer_with_message(
                        "Cannot invoke \"org.apache.lucene.index.FieldInfo.getIndexOptions()\" because \"fieldInfo\" is null",
                    )
                })?;
            let postings_writer: &mut dyn PostingsWriterBase = self.postings_writer.as_mut();
            postings_writer.set_field(&field_info)?;
            let mut terms_writer = TermsWriter::new(
                field_info,
                self.max_doc,
                self.min_items_in_block,
                self.max_items_in_block,
                self.terms_out.as_mut(),
                self.index_out.as_mut(),
                &mut self.scratch_bytes,
                &mut self.spare_term_bytes,
            );
            // `termsWriter.write(term, termsEnum, norms)` for each `term =
            // termsEnum.next()` (`Lucene103BlockTreeTermsWriter.java:383-391`).
            // PERF: `next()` lends the enum's own term buffer, which cannot
            // stay borrowed while `write` hands the enum to the postings
            // writer, so the term is copied into one buffer reused for every
            // term of the field (no allocation per term).
            while let Some(next) = terms_enum.next()? {
                term.copy_from(next);
                terms_writer.write(&term, &mut *terms_enum, postings_writer, norms)?;
            }
            if let Some(field_meta) = terms_writer.finish(postings_writer)? {
                self.fields.push(field_meta);
            }
            last_field = Some(field);
        }
        Ok(())
    }

    /// Equivalent to `Lucene103BlockTreeTermsWriter.close()`
    /// (`Lucene103BlockTreeTermsWriter.java:1128-1153`): once the trailer is
    /// written, `IOUtils.close(metaOut, termsOut, indexOut, postingsWriter)`
    /// closes all four and raises the first error after the last; if the
    /// trailer fails, all four are closed while its error is kept.
    fn close(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;

        let trailer = IOUtils::try_block(|| self.write_trailer());
        let closeables = [
            IOUtils::closeable(|| self.meta_out.close()),
            IOUtils::closeable(|| self.terms_out.close()),
            IOUtils::closeable(|| self.index_out.close()),
            IOUtils::closeable(|| self.postings_writer.close()),
        ];
        match trailer {
            Ok(()) => IOUtils::close(closeables),
            Err(error) => {
                IOUtils::close_while_handling_exception(closeables)?;
                Err(error.rethrow())
            }
        }
    }
}

impl<'a> Lucene103BlockTreeTermsWriter<'a> {
    /// Writes every field's metadata and the three footers: the `try` block
    /// of `Lucene103BlockTreeTermsWriter.close()` (`:1135-1145`).
    fn write_trailer(&mut self) -> Result<()> {
        self.meta_out.write_v_int(self.fields.len() as i32)?;
        for field_meta in &self.fields {
            self.meta_out.write_bytes(field_meta, 0, field_meta.len())?;
        }
        write_footer(self.index_out.as_mut())?;
        // `DataOutput.writeLong` is little-endian since Lucene 9; the reader
        // uses these two lengths to retrieve the checksums of `.tip`/`.tim`.
        let index_length = self.index_out.file_pointer();
        self.meta_out.write_long(index_length)?;
        write_footer(self.terms_out.as_mut())?;
        let terms_length = self.terms_out.file_pointer();
        self.meta_out.write_long(terms_length)?;
        write_footer(self.meta_out.as_mut())
    }
}

// -----------------------------------------------------------------------------
// Terms dictionary reader
// -----------------------------------------------------------------------------

/// Block-based terms index and dictionary reader.
///
/// Opens a segment's `.tim`, `.tip` and `.tmd` files, loads one
/// [`FieldReader`] per field with its trie index, and serves the terms through
/// the [`FieldsProducer`] contract.
///
/// Lucene Core equivalent: `org.apache.lucene.codecs.lucene103.blocktree.Lucene103BlockTreeTermsReader`.
pub struct Lucene103BlockTreeTermsReader {
    /// The `.tim` and `.tip` inputs and the postings reader, which Java holds
    /// as `termsIn`, `indexIn` and `postingsReader`.
    shared: Arc<BlockTreeShared>,
    /// The segment's field infos, which resolve a field name to the number
    /// [`Self::fields`] is keyed by.
    ///
    /// Equivalent to `Lucene103BlockTreeTermsReader.fieldInfos`
    /// (`Lucene103BlockTreeTermsReader.java:98`).
    field_infos: FieldInfos,
    /// One reader per field that has terms, keyed by field number.
    ///
    /// Equivalent to `Lucene103BlockTreeTermsReader.fieldMap`
    /// (`Lucene103BlockTreeTermsReader.java:99`).
    // PERF: keyed by number, as Java's `IntObjectHashMap` is, instead of by a
    // copy of each field's name.
    fields: IntObjectHashMap<FieldReader>,
    /// The fields of [`Self::fields`] in name order, as [`Fields::iterator`]
    /// hands their names out: Java's `fieldList` of `fieldInfo.name`
    /// references (`Lucene103BlockTreeTermsReader.java:100,260-268`), here
    /// handles onto the same `FieldInfo` objects.
    field_list: Vec<Arc<FieldInfo>>,
    segment: String,
    segment_suffix: String,
    version: i32,
}

impl std::fmt::Debug for Lucene103BlockTreeTermsReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lucene103BlockTreeTermsReader")
            .field("segment", &self.segment)
            .field("segment_suffix", &self.segment_suffix)
            .field("version", &self.version)
            .field("fields", &self.fields.size())
            .finish_non_exhaustive()
    }
}

impl Lucene103BlockTreeTermsReader {
    /// Opens the terms dictionary of a segment.
    ///
    /// Equivalent to the `Lucene103BlockTreeTermsReader` constructor: it opens
    /// the `.tim` and `.tip` files, then reads the per-field entries out of the
    /// `.tmd` file, each of which names a field's statistics and its offsets
    /// into the other two.
    ///
    /// When it fails, it closes what it holds, as Java's
    /// `IOUtils.closeWhileHandlingException(this)` does
    /// (`Lucene103BlockTreeTermsReader.java:240-244`) through `close()`'s
    /// `IOUtils.close(indexIn, termsIn, postingsReader)` (`:276-278`); then it
    /// closes the postings reader again, as the caller does when this
    /// constructor throws: `IOUtils.closeWhileHandlingException(postingsReader)`
    /// (`Lucene104PostingsFormat.java:428-438`). The reader has moved into
    /// this constructor here, so the caller's close runs here.
    pub fn new(
        postings_reader: Box<dyn PostingsReaderBase>,
        state: &SegmentReadState,
    ) -> Result<Self> {
        let mut postings_reader: Arc<dyn PostingsReaderBase> = Arc::from(postings_reader);
        // `indexIn` and `termsIn`, once opened.
        let mut inputs: [Option<Arc<SharedIndexInput>>; 2] = [None, None];
        let opened = IOUtils::try_block(|| Self::open(&mut postings_reader, &mut inputs, state));
        let error = match opened {
            Ok(reader) => return Ok(reader),
            Err(error) => error,
        };
        let [index_in, terms_in] = &inputs;
        let this_closed = IOUtils::close_while_handling_exception([Some(|| {
            IOUtils::close([
                index_in
                    .as_ref()
                    .and_then(|i| IOUtils::closeable(move || i.close())),
                terms_in
                    .as_ref()
                    .and_then(|i| IOUtils::closeable(move || i.close())),
                IOUtils::closeable(|| postings_reader.close()),
            ])
        })]);
        let caller_closed =
            IOUtils::close_while_handling_exception([Some(|| postings_reader.close())]);
        caller_closed?;
        this_closed?;
        Err(error.rethrow())
    }

    /// The `try` block of the constructor: opens `termsIn` and `indexIn` into
    /// `inputs` (index, terms) and reads the metadata.
    fn open(
        postings_reader: &mut Arc<dyn PostingsReaderBase>,
        inputs: &mut [Option<Arc<SharedIndexInput>>; 2],
        state: &SegmentReadState,
    ) -> Result<Self> {
        let segment = state.segment_info.name.clone();
        let segment_suffix = state.segment_suffix.clone();

        let terms_name = segment_file_name(&segment, &segment_suffix, TERMS_EXTENSION);
        let terms_in = inputs[1].insert(Arc::new(SharedIndexInput::new(
            // `state.context.withHints(FileTypeHint.DATA)`
            // (`Lucene103BlockTreeTermsReader.java:117`).
            state.directory.open_input(
                &terms_name,
                state
                    .context
                    .with_hints(&[crate::store::FileTypeHint::Data.shared()])
                    .as_ref(),
            )?,
        )));
        let version = codec_util::check_index_header(
            &mut **terms_in.write(),
            TERMS_CODEC_NAME,
            VERSION_START,
            VERSION_CURRENT,
            &state.segment_info.id(),
            &segment_suffix,
        )?;

        let index_name = segment_file_name(&segment, &segment_suffix, TERMS_INDEX_EXTENSION);
        let index_in = inputs[0].insert(Arc::new(SharedIndexInput::new(
            // `state.context.withHints(FileTypeHint.INDEX)`
            // (`Lucene103BlockTreeTermsReader.java:129`).
            state.directory.open_input(
                &index_name,
                state
                    .context
                    .with_hints(&[crate::store::FileTypeHint::Index.shared()])
                    .as_ref(),
            )?,
        )));
        codec_util::check_index_header(
            &mut **index_in.write(),
            TERMS_INDEX_CODEC_NAME,
            version,
            version,
            &state.segment_info.id(),
            &segment_suffix,
        )?;

        let meta_name = segment_file_name(&segment, &segment_suffix, TERMS_META_EXTENSION);
        let mut meta_in = state.directory.open_checksum_input(&meta_name)?;
        // PERF: each `CorruptIndexException` of the meta loop renders
        // `Objects.toString(metaIn)` when it is thrown
        // (`Lucene103BlockTreeTermsReader.java:155-215`), not before the loop.
        // The `try` block of the try-with-resources over `metaIn`, whose
        // failure `CodecUtil.checkFooter(metaIn, priorE)` weighs in the
        // `finally` (`Lucene103BlockTreeTermsReader.java:150-246`).
        let (shared, fields, index_length, terms_length) = IOUtils::try_with_resource(
            &mut meta_in,
            |meta_in| {
                let read = IOUtils::try_block(|| -> Result<_> {
                    codec_util::check_index_header(
                        meta_in.as_mut(),
                        TERMS_META_CODEC_NAME,
                        version,
                        version,
                        &state.segment_info.id(),
                        &segment_suffix,
                    )?;
                    Arc::get_mut(postings_reader)
                        .expect("INVARIANT: not shared yet")
                        .init(meta_in.as_mut(), state)?;
                    // `init` is the only method that mutates the reader, and it runs once,
                    // here. From this point it is shared, as Java shares its single
                    // `postingsReader` across every field's terms enum.
                    let shared = Arc::new(BlockTreeShared {
                        terms_in: Arc::clone(inputs[1].as_ref().expect("INVARIANT: opened above")),
                        index_in: Arc::clone(inputs[0].as_ref().expect("INVARIANT: opened above")),
                        segment: segment.clone(),
                        version,
                        postings_reader: Arc::clone(postings_reader),
                        fields_cleared: std::sync::atomic::AtomicBool::new(false),
                    });

                    let num_fields = meta_in.read_v_int()?;
                    if num_fields < 0 {
                        return Err(LuceneError::corrupt_index(
                            format!("invalid numFields: {num_fields}"),
                            meta_in.to_java_string(),
                        ));
                    }

                    let max_doc = state.segment_info.max_doc()?;
                    // `fieldMap = new IntObjectHashMap<>(numFields)`
                    // (`Lucene103BlockTreeTermsReader.java:159`).
                    let mut fields = IntObjectHashMap::with_expected_elements(num_fields);
                    for _ in 0..num_fields {
                        let field_number = meta_in.read_v_int()?;
                        let num_terms = meta_in.read_v_long()?;
                        if num_terms <= 0 {
                            return Err(LuceneError::corrupt_index(
                                format!("Illegal numTerms for field number: {field_number}"),
                                meta_in.to_java_string(),
                            ));
                        }
                        // PERF: the shared handle, as Java keeps the reference
                        // (`Lucene103BlockTreeTermsReader.java:167`), not a deep copy.
                        let field_info = state
                            .field_infos
                            .field_info_checked_shared(field_number)?
                            .cloned()
                            .ok_or_else(|| {
                                LuceneError::corrupt_index(
                                    format!("invalid field number: {field_number}"),
                                    meta_in.to_java_string(),
                                )
                            })?;

                        let sum_total_term_freq = meta_in.read_v_long()?;
                        // With frequencies omitted the two sums are equal and only one is
                        // written.
                        let sum_doc_freq = if field_info.index_options == IndexOptions::DOCS {
                            sum_total_term_freq
                        } else {
                            meta_in.read_v_long()?
                        };
                        let doc_count = meta_in.read_v_int()?;
                        let min_term = read_bytes_ref(meta_in.as_mut())?;
                        // The writer always emits both terms
                        // (`Lucene103BlockTreeTermsWriter.java:1091-1092`), so both must
                        // always be read. Java's `numTerms == 1` branch only *aliases*
                        // `maxTerm` to `minTerm` afterwards, to save one object on the heap;
                        // it does not skip the read. Skipping it left the max term's length
                        // and bytes in the stream, which threw off every field decoded after
                        // it and made the `.tmd` footer land in the wrong place.
                        let max_term_read = read_bytes_ref(meta_in.as_mut())?;
                        // `maxTerm = minTerm` for a single term, "to save heap"
                        // (`Lucene103BlockTreeTermsReader.java:181-185`): `None` is
                        // that alias, and the field reader answers its minimum term.
                        // PERF: no copy of the minimum term.
                        let max_term = if num_terms == 1 {
                            debug_assert_eq!(max_term_read, min_term);
                            None
                        } else {
                            Some(max_term_read)
                        };

                        if doc_count < 0 || doc_count > max_doc {
                            return Err(LuceneError::corrupt_index(
                                format!("invalid docCount: {doc_count} maxDoc: {max_doc}"),
                                meta_in.to_java_string(),
                            ));
                        }
                        if sum_doc_freq < i64::from(doc_count) {
                            return Err(LuceneError::corrupt_index(
                                format!("invalid sumDocFreq: {sum_doc_freq} docCount: {doc_count}"),
                                meta_in.to_java_string(),
                            ));
                        }
                        if sum_total_term_freq < sum_doc_freq {
                            return Err(LuceneError::corrupt_index(
                                format!(
                        "invalid sumTotalTermFreq: {sum_total_term_freq} sumDocFreq: {sum_doc_freq}"
                    ),
                                meta_in.to_java_string(),
                            ));
                        }

                        let number = field_info.number;
                        let reader = FieldReader::new(
                            Arc::clone(&shared),
                            field_info,
                            num_terms,
                            sum_total_term_freq,
                            sum_doc_freq,
                            doc_count,
                            min_term,
                            max_term,
                            meta_in.as_mut(),
                        )?;
                        // `fieldMap.put(fieldInfo.number, ...)`, then `previous != null`
                        // (`Lucene103BlockTreeTermsReader.java:201-217`).
                        if let Some(previous) = fields.put(number, reader) {
                            return Err(LuceneError::corrupt_index(
                                format!("duplicate field: {}", previous.field_info().name),
                                meta_in.to_java_string(),
                            ));
                        }
                    }

                    // The writer records the final length of `.tip` and `.tim` here, after
                    // the field metadata. Both must be read before the footer check, and
                    // they are what lets the checksums of those two files be retrieved
                    // without scanning them.
                    let index_length = meta_in.read_long()?;
                    let terms_length = meta_in.read_long()?;
                    Ok((shared, fields, index_length, terms_length))
                });
                codec_util::check_footer_after(meta_in.as_mut(), read)
            },
            |meta_in| meta_in.close(),
        )?;

        // The metadata checksum has been verified, so the two lengths are
        // trustworthy. Java retrieves the checksums through the same two
        // handles it read the headers with; those have already been shared
        // here, so the check runs on clones of them, which read the same bytes.
        let mut index_check = shared.index_in.clone_input()?;
        codec_util::retrieve_checksum_expected_length(index_check.as_mut(), index_length)?;
        let mut terms_check = shared.terms_in.clone_input()?;
        codec_util::retrieve_checksum_expected_length(terms_check.as_mut(), terms_length)?;

        let field_list = sort_field_names(&fields, state.field_infos);

        Ok(Self {
            shared,
            field_infos: state.field_infos.clone(),
            fields,
            field_list,
            segment,
            segment_suffix,
            version,
        })
    }

    /// Returns the segment name this reader was opened for.
    pub fn segment(&self) -> &str {
        &self.segment
    }

    /// Returns the format version of the underlying files.
    pub fn version(&self) -> i32 {
        self.version
    }

    /// Returns the postings reader that decodes each term's metadata.
    ///
    /// Shared, not exclusive: Java holds one `postingsReader` and hands it to
    /// every `SegmentTermsEnum` it creates.
    pub fn postings_reader(&self) -> &Arc<dyn PostingsReaderBase> {
        &self.shared.postings_reader
    }
}

/// Returns every field the terms dictionary holds, sorted by name.
///
/// Java resolves each key of its field map to `fieldInfos.fieldInfo(number).name`
/// and sorts the names with `String.compareTo`; this port resolves each number
/// to the same `FieldInfo` object (the one its [`FieldReader`] holds when the
/// `FieldInfos` lacks it) and sorts in the same UTF-16 order.
///
/// Equivalent to
/// `org.apache.lucene.codecs.lucene103.blocktree.Lucene103BlockTreeTermsReader#sortFieldNames`
/// (`Lucene103BlockTreeTermsReader.java:260-268`).
fn sort_field_names(
    field_map: &IntObjectHashMap<FieldReader>,
    field_infos: &FieldInfos,
) -> Vec<Arc<FieldInfo>> {
    // PERF: the `FieldInfo` handles, as Java collects references to the names,
    // instead of a copy of each name.
    let mut field_names: Vec<Arc<FieldInfo>> = Vec::with_capacity(field_map.size() as usize);
    for cursor in field_map.values() {
        let reader = cursor.value;
        let number = reader.field_info().number;
        let field_info = field_infos
            .shared_field_info_by_number(number)
            .unwrap_or_else(|| reader.field_info_shared());
        field_names.push(Arc::clone(field_info));
    }
    // `fieldNames.sort(null)`: `String.compareTo`, UTF-16 order.
    field_names.sort_by(|a, b| crate::util::java_collections::java_compare_to(&a.name, &b.name));
    field_names
}

/// Reads a length-prefixed byte string, as the metadata file stores the minimum
/// and maximum term of each field.
///
/// Equivalent to `Lucene103BlockTreeTermsReader.readBytesRef`.
fn read_bytes_ref(input: &mut dyn DataInput) -> Result<BytesRef> {
    let num_bytes = input.read_v_int()?;
    if num_bytes < 0 {
        // `new CorruptIndexException(..., in)` (`Lucene103BlockTreeTermsReader.java:247-251`).
        return Err(LuceneError::corrupt_index(
            format!("invalid bytes length: {num_bytes}"),
            input.to_java_string(),
        ));
    }
    let mut bytes = vec![0u8; num_bytes as usize];
    input.read_bytes(Some(&mut bytes), 0, num_bytes as usize)?;
    Ok(BytesRef::new(bytes))
}

impl Lucene103BlockTreeTermsReader {
    /// The reader of `field`: `fieldInfos.fieldInfo(field)`, then
    /// `fieldMap.get(fieldInfo.number)` (`Lucene103BlockTreeTermsReader.java:292-296`).
    fn field_reader(&self, field: &str) -> Option<&FieldReader> {
        let field_info = self.field_infos.field_info(field)?;
        self.fields.get(field_info.number)
    }

    /// Whether `close()` cleared `fieldMap`.
    fn fields_cleared(&self) -> bool {
        self.shared
            .fields_cleared
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Fields for Lucene103BlockTreeTermsReader {
    fn size(&self) -> i32 {
        if self.fields_cleared() {
            return 0;
        }
        self.fields.size()
    }

    fn terms(&self, field: &str) -> Result<Option<Arc<dyn Terms>>> {
        if self.fields_cleared() {
            return Ok(None);
        }
        // `fieldMap.get(fieldInfo.number)` (`Lucene103BlockTreeTermsReader.java:292-296`):
        // the field's shared reader, not a copy.
        Ok(self.field_reader(field).map(FieldReader::shared_terms))
    }

    fn iterator(&self) -> Box<dyn Iterator<Item = String> + '_> {
        if self.fields_cleared() {
            return Box::new(std::iter::empty());
        }
        Box::new(
            self.field_list
                .iter()
                .map(|field_info| field_info.name.clone()),
        )
    }
}

impl FieldsProducer for Lucene103BlockTreeTermsReader {
    /// `Lucene103BlockTreeTermsReader.toString()`: this producer's [`Display`](std::fmt::Display).
    fn to_java_string(&self) -> String {
        format!("{self}")
    }

    /// Equivalent to `Lucene103BlockTreeTermsReader.checkIntegrity()`
    /// (`Lucene103BlockTreeTermsReader.java:303-313`): the checksums of the
    /// terms index (`.tip`) and the terms dictionary (`.tim`), then the
    /// postings reader's.
    fn check_integrity(&self) -> Result<()> {
        // terms index
        codec_util::checksum_entire_file_shared(&**self.shared.index_in.read())?;

        // term dictionary
        codec_util::checksum_entire_file_shared(&**self.shared.terms_in.read())?;

        // postings
        self.shared.postings_reader.check_integrity()
    }

    /// Returns a reader over the same terms dictionary.
    ///
    /// `Lucene103BlockTreeTermsReader` does not override `getMergeInstance()`,
    /// so Java inherits `FieldsProducer.getMergeInstance()`, which returns
    /// `this` (`FieldsProducer.java:50-53`). Rust hands out an owned box, so
    /// this shares everything the reader holds — the postings reader and the
    /// `.tim`/`.tip` inputs are already behind `Arc`s, and each per-field
    /// [`FieldReader`] is a cheap handle onto them — which is the closest owned
    /// equivalent of returning the reader itself.
    fn get_merge_instance(&self) -> Result<Box<dyn FieldsProducer>> {
        Ok(Box::new(Self {
            shared: Arc::clone(&self.shared),
            field_infos: self.field_infos.clone(),
            fields: self.fields.clone(),
            field_list: self.field_list.clone(),
            segment: self.segment.clone(),
            segment_suffix: self.segment_suffix.clone(),
            version: self.version,
        }))
    }

    /// Equivalent to `Lucene103BlockTreeTermsReader.close()`
    /// (`Lucene103BlockTreeTermsReader.java:275-284`):
    /// `IOUtils.close(indexIn, termsIn, postingsReader)`, then `fieldMap` is
    /// cleared.
    ///
    /// The three are closed in place, whoever else (a merge instance, a terms
    /// enum) still shares them, as in Java; clearing `fieldMap` is the
    /// `fields_cleared` flag, which every holder of the shared state sees.
    fn close(&self) -> Result<()> {
        let shared = &self.shared;
        let closed = IOUtils::close([
            IOUtils::closeable(|| shared.index_in.close()),
            IOUtils::closeable(|| shared.terms_in.close()),
            IOUtils::closeable(|| shared.postings_reader.close()),
        ]);
        // `finally { fieldMap.clear(); }`
        shared
            .fields_cleared
            .store(true, std::sync::atomic::Ordering::SeqCst);
        closed
    }
}

// -----------------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codecs::codec_util::{
        check_footer, check_index_header, footer_length, index_header_length,
    };
    use crate::codecs::postings::FieldsConsumer;
    use crate::codecs::term_state::BlockTermState;
    use crate::error::LuceneErrorKind;
    use crate::index::terms::EmptyFields;
    use crate::index::{PostingsEnum, SeekStatus, SegmentInfo, TermState};
    use crate::store::{ByteBuffersDirectory, Directory, IndexInput, IndexOutput};
    use std::collections::HashMap;
    use std::sync::Arc;

    /// A `(key, fp, has terms, floor data)` row, as `visit` hands it out.
    type VisitedEntry = (Vec<u8>, i64, bool, Option<Vec<u8>>);

    fn trie_output(fp: i64, has_terms: bool, floor_data: Option<&[u8]>) -> Output {
        Output {
            fp,
            has_terms,
            floor_data: floor_data.map(|b| BytesRef::new(b.to_vec())),
        }
    }

    fn visited(trie: &TrieBuilder) -> Vec<VisitedEntry> {
        let mut seen = Vec::new();
        trie.visit(|key, output| {
            seen.push((
                key.slice().to_vec(),
                output.fp,
                output.has_terms,
                output.floor_data.as_ref().map(|b| b.slice().to_vec()),
            ))
        })
        .unwrap();
        seen
    }

    /// `visit` hands back exactly the entries a trie was built from — the
    /// empty key's output first, then every other key in order — which is
    /// the property `TestTrie.testTrieBuilder` asserts (`TestTrie.java:83-108`),
    /// built the same way: `bytesRefToTrie` of the empty key, then one
    /// `append` per key. The rows cover the shapes `EntryIterator` treats
    /// separately: the minimum key held apart from the buffer, keys sharing a
    /// prefix, an output with and without floor data, a byte above `0x7f`,
    /// and a key longer than every earlier one.
    #[test]
    fn visit_returns_every_entry_in_key_order() {
        let long_key = vec![0xffu8; 300];
        let entries: Vec<(Vec<u8>, Output)> = vec![
            (b"a".to_vec(), trie_output(1, true, None)),
            (b"ab".to_vec(), trie_output(2, false, Some(b"x"))),
            (b"abc".to_vec(), trie_output(1 << 40, true, Some(b"floor"))),
            (b"b".to_vec(), trie_output(3, true, None)),
            (vec![0xff, 0x00], trie_output(4, false, None)),
            (long_key.clone(), trie_output(5, true, Some(&[0, 1, 2]))),
        ];
        let empty = trie_output(0, false, Some(b"emptyOutput"));

        let mut trie = TrieBuilder::bytes_ref_to_trie(&BytesRef::new(Vec::new()), empty);
        for (key, output) in &entries {
            trie.append(&TrieBuilder::bytes_ref_to_trie(
                &BytesRef::new(key.clone()),
                output.clone(),
            ))
            .unwrap();
        }

        let mut expected: Vec<VisitedEntry> =
            vec![(Vec::new(), 0, false, Some(b"emptyOutput".to_vec()))];
        for (key, output) in &entries {
            expected.push((
                key.clone(),
                output.fp,
                output.has_terms,
                output.floor_data.as_ref().map(|b| b.slice().to_vec()),
            ));
        }
        assert_eq!(visited(&trie), expected);

        // Without an empty key there is no first row; with a single key the
        // buffer is empty and only the held-apart minimum key is visited.
        let single = TrieBuilder::bytes_ref_to_trie(
            &BytesRef::new(b"only".to_vec()),
            trie_output(7, true, None),
        );
        assert_eq!(visited(&single), vec![(b"only".to_vec(), 7, true, None)]);
        // And a trie holding nothing but the empty key visits just that.
        assert_eq!(
            visited(&TrieBuilder::new(9, true)),
            vec![(Vec::new(), 9, true, None)]
        );
    }

    /// No-op postings writer used to satisfy the terms writer constructor.
    #[derive(Debug, Default, Clone)]
    struct StubPostingsWriter;

    impl PostingsWriterBase for StubPostingsWriter {
        fn init(
            &mut self,
            _terms_out: &mut dyn IndexOutput,
            _state: &SegmentWriteState,
        ) -> Result<()> {
            Ok(())
        }

        fn write_term(
            &mut self,
            _term: &BytesRef,
            _terms_enum: &mut dyn TermsEnum,
            _docs_seen: &mut FixedBitSet,
            _norms: Option<&dyn NormsProducer>,
        ) -> Result<Option<BlockTermState>> {
            Ok(None)
        }

        fn encode_term(
            &mut self,
            _out: &mut dyn crate::store::DataOutput,
            _field_info: &FieldInfo,
            _state: &BlockTermState,
            _absolute: bool,
        ) -> Result<()> {
            Ok(())
        }

        fn set_field(&mut self, _field_info: &FieldInfo) -> Result<()> {
            Ok(())
        }

        fn close(&mut self) -> Result<()> {
            Ok(())
        }
    }

    fn test_segment_info(name: &str, max_doc: i32) -> SegmentInfo {
        SegmentInfo::new(
            Arc::new(ByteBuffersDirectory::default()),
            crate::util::Version::LUCENE_10_5_0,
            Some(crate::util::Version::LUCENE_10_5_0),
            name.to_string(),
            max_doc,
            false,
            false,
            Arc::new(crate::codecs::tests::DummyCodec::new("Dummy")),
            HashMap::new(),
            [0u8; crate::util::string_helper::ID_LENGTH],
            HashMap::new(),
            None,
        )
        .expect("test segment info should be valid")
    }

    fn test_write_state<'a>(
        dir: &'a Arc<dyn Directory>,
        info: &'a SegmentInfo,
        infos: &'a FieldInfos,
    ) -> SegmentWriteState<'a> {
        SegmentWriteState::new(
            &crate::util::NoOutputInfoStream,
            Arc::clone(dir),
            info,
            infos,
            Box::leak(Box::new(crate::codecs::stub::BufferedUpdates::default())),
            &*crate::store::DEFAULT_IO_CONTEXT,
        )
    }

    /// A postings writer that records being closed, and fails to close when
    /// asked to.
    #[derive(Debug)]
    struct ClosingPostingsWriter {
        closed: Arc<std::sync::atomic::AtomicBool>,
        fail_close: bool,
    }

    impl PostingsWriterBase for ClosingPostingsWriter {
        fn init(
            &mut self,
            _terms_out: &mut dyn IndexOutput,
            _state: &SegmentWriteState,
        ) -> Result<()> {
            Ok(())
        }

        fn write_term(
            &mut self,
            _term: &BytesRef,
            _terms_enum: &mut dyn TermsEnum,
            _docs_seen: &mut FixedBitSet,
            _norms: Option<&dyn NormsProducer>,
        ) -> Result<Option<BlockTermState>> {
            Ok(None)
        }

        fn encode_term(
            &mut self,
            _out: &mut dyn crate::store::DataOutput,
            _field_info: &FieldInfo,
            _state: &BlockTermState,
            _absolute: bool,
        ) -> Result<()> {
            Ok(())
        }

        fn set_field(&mut self, _field_info: &FieldInfo) -> Result<()> {
            Ok(())
        }

        fn close(&mut self) -> Result<()> {
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
            if self.fail_close {
                return Err(LuceneError::illegal_state(
                    "postings writer close".to_string(),
                ));
            }
            Ok(())
        }
    }

    /// An output whose `close` fails after closing the output it wraps.
    struct FailOnClose(Box<dyn IndexOutput>);

    impl crate::store::DataOutput for FailOnClose {
        fn write_byte(&mut self, b: u8) -> Result<()> {
            self.0.write_byte(b)
        }

        fn write_bytes(&mut self, b: &[u8], offset: usize, len: usize) -> Result<()> {
            self.0.write_bytes(b, offset, len)
        }
    }

    impl IndexOutput for FailOnClose {
        fn close(&mut self) -> Result<()> {
            self.0.close()?;
            Err(LuceneError::illegal_state(format!(
                "closing {}",
                self.0.name()
            )))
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

    /// A [`ByteBuffersDirectory`] whose `.tmd` output either cannot be created or
    /// fails when it is closed.
    struct FailingTmdDirectory {
        inner: ByteBuffersDirectory,
        fail_create: bool,
    }

    impl Directory for FailingTmdDirectory {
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
            context: &dyn crate::store::IOContext,
        ) -> Result<Box<dyn IndexOutput>> {
            if !name.ends_with(".tmd") {
                return self.inner.create_output(name, context);
            }
            if self.fail_create {
                return Err(LuceneError::illegal_state(format!("creating {name}")));
            }
            Ok(Box::new(FailOnClose(
                self.inner.create_output(name, context)?,
            )))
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
            Ok(())
        }

        fn get_pending_deletions(&self) -> Result<std::collections::HashSet<String>> {
            self.inner.get_pending_deletions()
        }
    }

    fn closing_postings_writer(
        fail_close: bool,
    ) -> (
        Box<dyn PostingsWriterBase>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = ClosingPostingsWriter {
            closed: Arc::clone(&closed),
            fail_close,
        };
        (Box::new(writer), closed)
    }

    /// A constructor that fails closes the postings writer it was handed, as
    /// `Lucene104PostingsFormat.fieldsConsumer` does when Java's constructor
    /// throws (`Lucene104PostingsFormat.java:419-422`), and closes the outputs
    /// it had opened (`Lucene103BlockTreeTermsWriter.java:338-341`).
    #[test]
    fn a_failed_constructor_closes_the_postings_writer_and_its_outputs() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let segment_info = test_segment_info("_0", 10);
        let field_infos = FieldInfos::default();
        let state = test_write_state(&dir, &segment_info, &field_infos);
        let (postings_writer, closed) = closing_postings_writer(false);
        assert!(Lucene103BlockTreeTermsWriter::new(&state, postings_writer, 1, 48).is_err());
        assert!(
            closed.load(std::sync::atomic::Ordering::SeqCst),
            "invalid settings close the postings writer"
        );

        let failing = Arc::new(FailingTmdDirectory {
            inner: ByteBuffersDirectory::default(),
            fail_create: true,
        });
        let failing_dir: Arc<dyn Directory> = Arc::clone(&failing) as Arc<dyn Directory>;
        let state = test_write_state(&failing_dir, &segment_info, &field_infos);
        let (postings_writer, closed) = closing_postings_writer(false);
        let error = Lucene103BlockTreeTermsWriter::new(&state, postings_writer, 25, 48)
            .expect_err("the metadata file cannot be created");
        assert!(
            format!("{error:?}").contains("creating _0.tmd"),
            "{error:?}"
        );
        assert!(closed.load(std::sync::atomic::Ordering::SeqCst));
        // The two outputs already open were closed, so their headers reached
        // the directory.
        for name in ["_0.tim", "_0.tip"] {
            assert!(failing.inner.file_length(name).unwrap() > 0, "{name}");
        }
    }

    /// `close` closes every output and the postings writer even when one of
    /// them fails, and raises the first failure: `IOUtils.close(metaOut,
    /// termsOut, indexOut, postingsWriter)` (`Lucene103BlockTreeTermsWriter.java:1146-1152`).
    #[test]
    fn close_closes_everything_and_raises_the_first_failure() {
        let failing = Arc::new(FailingTmdDirectory {
            inner: ByteBuffersDirectory::default(),
            fail_create: false,
        });
        let segment_info = test_segment_info("_0", 10);
        let field_infos = FieldInfos::default();
        let failing_dir: Arc<dyn Directory> = Arc::clone(&failing) as Arc<dyn Directory>;
        let state = test_write_state(&failing_dir, &segment_info, &field_infos);
        let (postings_writer, closed) = closing_postings_writer(true);
        let mut writer =
            Lucene103BlockTreeTermsWriter::new(&state, postings_writer, 25, 48).unwrap();
        let error = writer.close().expect_err("closing the metadata file fails");
        assert!(format!("{error:?}").contains("closing _0.tmd"), "{error:?}");
        assert!(
            closed.load(std::sync::atomic::Ordering::SeqCst),
            "the postings writer is closed after the metadata file failed"
        );
        for name in ["_0.tim", "_0.tip", "_0.tmd"] {
            let mut input = failing
                .inner
                .open_checksum_input(name)
                .expect("written and closed");
            crate::codecs::codec_util::retrieve_checksum(input.as_mut()).expect("its footer");
        }
    }

    #[test]
    fn writer_creates_empty_terms_files_with_valid_headers_and_footers() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let segment_info = test_segment_info("_0", 10);
        let field_infos = FieldInfos::default();
        let state = test_write_state(&dir, &segment_info, &field_infos);

        let postings_writer: Box<dyn PostingsWriterBase> = Box::new(StubPostingsWriter);
        let mut writer = Lucene103BlockTreeTermsWriter::new(&state, postings_writer, 25, 48)
            .expect("writer should be created");

        writer
            .write(&EmptyFields::new(), None)
            .expect("write should succeed");
        writer.close().expect("close should succeed");

        let expected_files = &[
            ("_0.tim", TERMS_CODEC_NAME),
            ("_0.tmd", TERMS_META_CODEC_NAME),
            ("_0.tip", TERMS_INDEX_CODEC_NAME),
        ];

        let names = dir.list_all().expect("directory should list files");
        for (name, _codec) in expected_files {
            assert!(names.contains(&name.to_string()), "missing file: {name}");
        }

        let segment_id = segment_info.id();
        for (name, codec) in expected_files {
            let mut input = dir
                .open_checksum_input(name)
                .expect("should open checksum input");
            let version = check_index_header(
                &mut *input,
                codec,
                VERSION_START,
                VERSION_CURRENT,
                &segment_id,
                "",
            )
            .expect("header should be valid");
            assert_eq!(version, VERSION_CURRENT);
            let footer_start = input.length() - footer_length() as i64;
            input.seek(footer_start).expect("should seek to footer");
            check_footer(&mut *input).expect("footer should be valid");
        }
    }

    #[test]
    fn validate_settings_rejects_bad_block_sizes() {
        assert!(Lucene103BlockTreeTermsWriter::validate_settings(1, 48).is_err());
        assert!(Lucene103BlockTreeTermsWriter::validate_settings(25, 24).is_err());
        assert!(Lucene103BlockTreeTermsWriter::validate_settings(25, 25).is_err());
        assert!(Lucene103BlockTreeTermsWriter::validate_settings(25, 48).is_ok());
    }

    /// Regression (rmp #252): a field the segment's `FieldInfos` does not
    /// know fails the write, as Java's `new TermsWriter(null)` throws
    /// `NullPointerException` (`Lucene103BlockTreeTermsWriter.java:382, 975`),
    /// instead of being written under a default `FieldInfo`.
    #[test]
    fn write_refuses_a_field_missing_from_the_field_infos() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let segment_info = test_segment_info("_0", 10);
        let field_infos = FieldInfos::default();
        let state = test_write_state(&dir, &segment_info, &field_infos);
        let postings_writer: Box<dyn PostingsWriterBase> = Box::new(StubPostingsWriter);
        let mut writer = Lucene103BlockTreeTermsWriter::new(&state, postings_writer, 25, 48)
            .expect("writer should be created");
        let fields = TestFields {
            field: "unknown".to_string(),
            terms: vec![BytesRef::from_char_sequence("a")],
        };
        let error = writer
            .write(&fields, None)
            .expect_err("no FieldInfo for the field");
        assert!(
            matches!(
                error.kind(),
                LuceneErrorKind::Unchecked {
                    class: "java.lang.NullPointerException",
                    ..
                }
            ),
            "{error:?}"
        );
        let _ = writer.close();
    }

    /// A [`Fields`] implementation that yields a deterministic list of terms.
    #[derive(Debug, Clone)]
    struct TestFields {
        field: String,
        terms: Vec<BytesRef>,
    }

    impl Fields for TestFields {
        fn size(&self) -> i32 {
            1
        }

        fn terms(&self, field: &str) -> Result<Option<Arc<dyn Terms>>> {
            if field == self.field {
                Ok(Some(Arc::new(TestTerms {
                    terms: self.terms.clone(),
                })))
            } else {
                Ok(None)
            }
        }

        fn iterator(&self) -> Box<dyn Iterator<Item = String> + '_> {
            Box::new(std::iter::once(self.field.clone()))
        }
    }

    /// A [`Terms`] implementation backed by a vector of [`BytesRef`] values.
    #[derive(Debug, Clone)]
    struct TestTerms {
        terms: Vec<BytesRef>,
    }

    impl Terms for TestTerms {
        fn iterator(&self) -> Result<Box<dyn TermsEnum>> {
            Ok(Box::new(TestTermsEnum {
                terms: self.terms.clone(),
                pos: 0,
                atts: crate::util::attribute::AttributeSource::new(),
            }))
        }

        fn size(&self) -> Result<i64> {
            Ok(self.terms.len() as i64)
        }

        fn sum_total_term_freq(&self) -> Result<i64> {
            Ok(self.terms.len() as i64)
        }

        fn sum_doc_freq(&self) -> Result<i64> {
            Ok(self.terms.len() as i64)
        }

        fn doc_count(&self) -> Result<i32> {
            Ok(self.terms.len() as i32)
        }

        fn has_freqs(&self) -> bool {
            false
        }

        fn has_offsets(&self) -> bool {
            false
        }

        fn has_positions(&self) -> bool {
            false
        }

        fn has_payloads(&self) -> bool {
            false
        }
    }

    /// A [`TermsEnum`] that walks the terms in a [`TestTerms`].
    #[derive(Debug, Clone)]
    struct TestTermsEnum {
        terms: Vec<BytesRef>,
        pos: usize,
        atts: crate::util::attribute::AttributeSource,
    }

    impl std::fmt::Display for TestTermsEnum {
        /// Test double; it renders under its own name. `Display` is required
        /// because `TermsEnum`/`PostingsEnum` carry it as a supertrait, standing in
        /// for the `toString()` every Java enumeration inherits from `Object`.
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("TestTermsEnum")
        }
    }

    impl TermsEnum for TestTermsEnum {
        fn attributes(&mut self) -> &mut crate::util::attribute::AttributeSource {
            &mut self.atts
        }

        fn term(&self) -> Result<Option<&BytesRef>> {
            /// The empty term lent before the first `next()`.
            static EMPTY: BytesRef = BytesRef {
                bytes: Vec::new(),
                offset: 0,
                length: 0,
            };
            if self.pos == 0 {
                Ok(Some(&EMPTY))
            } else {
                Ok(Some(&self.terms[self.pos - 1]))
            }
        }

        fn next(&mut self) -> Result<Option<&BytesRef>> {
            if self.pos < self.terms.len() {
                self.pos += 1;
                Ok(Some(&self.terms[self.pos - 1]))
            } else {
                Ok(None)
            }
        }

        fn seek_exact(&mut self, _text: &BytesRef) -> Result<bool> {
            Ok(false)
        }

        fn seek_ceil(&mut self, _text: &BytesRef) -> Result<SeekStatus> {
            Ok(SeekStatus::END)
        }

        fn seek_ord(&mut self, _ord: i64) -> Result<()> {
            Ok(())
        }

        fn seek_term_state(&mut self, _text: &BytesRef, _state: &dyn TermState) -> Result<()> {
            Ok(())
        }

        fn ord(&self) -> Result<i64> {
            Ok(self.pos as i64)
        }

        fn doc_freq(&mut self) -> Result<i32> {
            Ok(1)
        }

        fn total_term_freq(&mut self) -> Result<i64> {
            Ok(1)
        }

        fn postings(
            &mut self,
            _reuse: Option<Box<dyn PostingsEnum>>,
            _flags: i32,
        ) -> Result<Option<Box<dyn PostingsEnum>>> {
            Ok(Some(Box::new(
                crate::index::postings_enum::EmptyPostingsEnum::new(),
            )))
        }

        fn impacts(&mut self, _flags: i32) -> Result<Box<dyn crate::index::ImpactsEnum>> {
            Err(LuceneError::unsupported_operation(
                "impacts not supported".to_string(),
            ))
        }

        fn term_state(&mut self) -> Result<Box<dyn TermState>> {
            Ok(Box::new(BlockTermState::default()))
        }
    }

    /// The `body` field the writer tests index. `Lucene103BlockTreeTermsWriter`
    /// only ever sees indexed fields: `TermsWriter` asserts
    /// `fieldInfo.getIndexOptions() != IndexOptions.NONE`
    /// (`Lucene103BlockTreeTermsWriter.java:1086`), so the field carries
    /// postings with frequencies, as the counting writer below reports.
    fn indexed_body_field() -> FieldInfo {
        let mut field = FieldInfo::new("body", 0);
        field.index_options = IndexOptions::DOCS_AND_FREQS;
        field
    }

    /// A postings writer stub that returns a synthetic [`BlockTermState`] for
    /// every term so that the blocktree writer actually writes blocks.
    #[derive(Debug, Default, Clone)]
    struct CountingPostingsWriter;

    impl PostingsWriterBase for CountingPostingsWriter {
        fn init(
            &mut self,
            _terms_out: &mut dyn IndexOutput,
            _state: &SegmentWriteState,
        ) -> Result<()> {
            Ok(())
        }

        fn write_term(
            &mut self,
            _term: &BytesRef,
            _terms_enum: &mut dyn TermsEnum,
            docs_seen: &mut FixedBitSet,
            _norms: Option<&dyn NormsProducer>,
        ) -> Result<Option<BlockTermState>> {
            docs_seen.set(0);
            Ok(Some(BlockTermState {
                doc_freq: 1,
                total_term_freq: 1,
                ..BlockTermState::default()
            }))
        }

        fn encode_term(
            &mut self,
            _out: &mut dyn crate::store::DataOutput,
            _field_info: &FieldInfo,
            _state: &BlockTermState,
            _absolute: bool,
        ) -> Result<()> {
            Ok(())
        }

        fn set_field(&mut self, _field_info: &FieldInfo) -> Result<()> {
            Ok(())
        }

        fn close(&mut self) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn writer_writes_nonempty_terms_file_for_small_field() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let segment_info = test_segment_info("_0", 10);
        let field = indexed_body_field();
        let field_infos = FieldInfos::new(vec![field.clone()]).expect("valid field infos");
        let state = test_write_state(&dir, &segment_info, &field_infos);

        let terms = vec![
            BytesRef::new(b"a".to_vec()),
            BytesRef::new(b"ab".to_vec()),
            BytesRef::new(b"abc".to_vec()),
            BytesRef::new(b"abd".to_vec()),
            BytesRef::new(b"b".to_vec()),
            BytesRef::new(b"c".to_vec()),
        ];
        let fields = TestFields {
            field: "body".to_string(),
            terms,
        };

        let postings_writer: Box<dyn PostingsWriterBase> = Box::new(CountingPostingsWriter);
        let mut writer = Lucene103BlockTreeTermsWriter::new(
            &state,
            postings_writer,
            DEFAULT_MIN_BLOCK_SIZE,
            DEFAULT_MAX_BLOCK_SIZE,
        )
        .expect("writer should be created");

        writer.write(&fields, None).expect("write should succeed");
        writer.close().expect("close should succeed");

        let tim_length = dir.file_length("_0.tim").expect("tim file should exist");
        assert!(
            tim_length
                > (index_header_length(TERMS_CODEC_NAME, "") as i64 + footer_length() as i64),
            ".tim file should contain more than just header and footer"
        );
    }

    /// Postings reader that decodes nothing, for a terms dictionary written
    /// by the no-op postings writers above.
    struct StubPostingsReader;

    impl std::fmt::Display for StubPostingsReader {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("StubPostingsReader")
        }
    }

    impl PostingsReaderBase for StubPostingsReader {
        fn init(
            &mut self,
            _terms_in: &mut dyn IndexInput,
            _state: &SegmentReadState,
        ) -> Result<()> {
            Ok(())
        }

        fn new_term_state(&self) -> Result<BlockTermState> {
            Ok(BlockTermState::default())
        }

        fn decode_term(
            &self,
            _input: &mut dyn crate::store::DataInput,
            _field_info: &FieldInfo,
            _state: &mut BlockTermState,
            _absolute: bool,
        ) -> Result<()> {
            Ok(())
        }

        fn postings(
            &self,
            _field_info: &FieldInfo,
            _state: &BlockTermState,
            _reuse: Option<Box<dyn PostingsEnum>>,
            _flags: i32,
        ) -> Result<Box<dyn PostingsEnum>> {
            Err(LuceneError::unsupported_operation(
                "stub postings reader".to_string(),
            ))
        }

        fn impacts(
            &self,
            _field_info: &FieldInfo,
            _state: &BlockTermState,
            _flags: i32,
        ) -> Result<Box<dyn crate::index::ImpactsEnum>> {
            Err(LuceneError::unsupported_operation(
                "stub postings reader".to_string(),
            ))
        }

        fn check_integrity(&self) -> Result<()> {
            Ok(())
        }

        fn close(&self) -> Result<()> {
            Ok(())
        }
    }

    /// A cursor clones the `.tim` input only when it first loads a block, as
    /// Java's does through `initIndexInput()` (`SegmentTermsEnum.java:81-85`,
    /// called from `SegmentTermsEnumFrame.loadBlock`), so that a consumer that
    /// never reads a block never pays for the clone.
    #[test]
    fn segment_terms_enum_clones_the_terms_input_lazily() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let segment_info = test_segment_info("_0", 10);
        let field_infos = FieldInfos::new(vec![indexed_body_field()]).expect("valid field infos");
        {
            let state = test_write_state(&dir, &segment_info, &field_infos);
            let fields = TestFields {
                field: "body".to_string(),
                terms: vec![
                    BytesRef::new(b"a".to_vec()),
                    BytesRef::new(b"ab".to_vec()),
                    BytesRef::new(b"b".to_vec()),
                ],
            };
            let mut writer = Lucene103BlockTreeTermsWriter::new(
                &state,
                Box::new(CountingPostingsWriter),
                DEFAULT_MIN_BLOCK_SIZE,
                DEFAULT_MAX_BLOCK_SIZE,
            )
            .expect("writer should be created");
            writer.write(&fields, None).expect("write should succeed");
            writer.close().expect("close should succeed");
        }

        let read_state = SegmentReadState::new(
            dir.clone(),
            &segment_info,
            &field_infos,
            &*crate::store::DEFAULT_IO_CONTEXT,
        );
        let reader = Lucene103BlockTreeTermsReader::new(Box::new(StubPostingsReader), &read_state)
            .expect("reader should open");
        let field = reader
            .field_reader("body")
            .expect("the field was written")
            .clone();

        let mut terms =
            crate::codecs::lucene103::segment_terms_enum::SegmentTermsEnum::new(Arc::new(field))
                .expect("cursor should open");
        assert!(
            !terms.index_input_initialized(),
            "opening a cursor must not clone the terms input"
        );
        assert_eq!(
            terms.next().expect("next should succeed"),
            Some(&BytesRef::new(b"a".to_vec()))
        );
        assert!(
            terms.index_input_initialized(),
            "loading the first block clones the terms input"
        );
    }

    /// `next()` and `term()` lend the cursor's own term buffer, as Java's return
    /// `term.get()` (`SegmentTermsEnum.java:962, 968-970`): every call hands
    /// out the same `BytesRef`, rewritten in place, never a copy; and the lent
    /// term holds exactly the term (`offset` 0, `bytes` as long as `length`).
    #[test]
    fn segment_terms_enum_lends_its_own_term_buffer() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let segment_info = test_segment_info("_0", 10);
        let field_infos = FieldInfos::new(vec![indexed_body_field()]).expect("valid field infos");
        {
            let state = test_write_state(&dir, &segment_info, &field_infos);
            let fields = TestFields {
                field: "body".to_string(),
                terms: vec![
                    BytesRef::new(b"a".to_vec()),
                    BytesRef::new(b"ab".to_vec()),
                    BytesRef::new(b"b".to_vec()),
                ],
            };
            let mut writer = Lucene103BlockTreeTermsWriter::new(
                &state,
                Box::new(CountingPostingsWriter),
                DEFAULT_MIN_BLOCK_SIZE,
                DEFAULT_MAX_BLOCK_SIZE,
            )
            .expect("writer should be created");
            writer.write(&fields, None).expect("write should succeed");
            writer.close().expect("close should succeed");
        }
        let read_state = SegmentReadState::new(
            dir.clone(),
            &segment_info,
            &field_infos,
            &*crate::store::DEFAULT_IO_CONTEXT,
        );
        let reader = Lucene103BlockTreeTermsReader::new(Box::new(StubPostingsReader), &read_state)
            .expect("reader should open");
        let field = reader
            .field_reader("body")
            .expect("the field was written")
            .clone();
        let mut terms =
            crate::codecs::lucene103::segment_terms_enum::SegmentTermsEnum::new(Arc::new(field))
                .expect("cursor should open");

        let exact = |term: &BytesRef| term.offset == 0 && term.bytes.len() == term.length;
        let first = terms.next().expect("next").expect("a term");
        assert_eq!(first.slice(), b"a");
        assert!(exact(first));
        let buffer: *const BytesRef = first;
        let current = terms.term().expect("term").expect("positioned");
        assert!(
            std::ptr::eq(current, buffer),
            "term() lends the buffer next() lent"
        );
        let second = terms.next().expect("next").expect("a term");
        assert_eq!(second.slice(), b"ab");
        assert!(exact(second));
        assert!(
            std::ptr::eq(second, buffer),
            "next() rewrites the same buffer"
        );
        assert_eq!(
            terms
                .seek_ceil(&BytesRef::new(b"b".to_vec()))
                .expect("seek"),
            SeekStatus::FOUND
        );
        let sought = terms.term().expect("term").expect("positioned");
        assert_eq!(sought.slice(), b"b");
        assert!(exact(sought));
        assert!(
            std::ptr::eq(sought, buffer),
            "a seek rewrites the same buffer"
        );
        assert_eq!(terms.next().expect("next"), None);
    }

    /// `terms(field)` returns the field map's one `FieldReader`
    /// (`Lucene103BlockTreeTermsReader.java:292-296`), not a copy per call, and
    /// two calls see the same object.
    #[test]
    fn terms_hands_out_one_shared_field_reader() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let segment_info = test_segment_info("_0", 10);
        let field_infos = FieldInfos::new(vec![indexed_body_field()]).expect("valid field infos");
        {
            let state = test_write_state(&dir, &segment_info, &field_infos);
            let fields = TestFields {
                field: "body".to_string(),
                terms: vec![
                    BytesRef::new(b"a".to_vec()),
                    BytesRef::new(b"ab".to_vec()),
                    BytesRef::new(b"b".to_vec()),
                ],
            };
            let mut writer = Lucene103BlockTreeTermsWriter::new(
                &state,
                Box::new(CountingPostingsWriter),
                DEFAULT_MIN_BLOCK_SIZE,
                DEFAULT_MAX_BLOCK_SIZE,
            )
            .expect("writer should be created");
            writer.write(&fields, None).expect("write should succeed");
            writer.close().expect("close should succeed");
        }
        let read_state = SegmentReadState::new(
            dir.clone(),
            &segment_info,
            &field_infos,
            &*crate::store::DEFAULT_IO_CONTEXT,
        );
        let reader = Lucene103BlockTreeTermsReader::new(Box::new(StubPostingsReader), &read_state)
            .expect("reader should open");

        let first = reader
            .terms("body")
            .unwrap()
            .expect("the field was written");
        let second = reader
            .terms("body")
            .unwrap()
            .expect("the field was written");
        let field_reader = |terms: &dyn Terms| -> *const FieldReader {
            terms
                .as_any()
                .and_then(|any| any.downcast_ref::<FieldReader>())
                .expect("the terms are the field's FieldReader")
        };
        assert_eq!(
            field_reader(&*first),
            field_reader(&*second),
            "both calls hand out the same reader"
        );
        let mut terms_enum = second.iterator().expect("cursor should open");
        assert_eq!(first.size().unwrap(), 3);
        assert_eq!(
            terms_enum.next().expect("next should succeed"),
            Some(&BytesRef::new(b"a".to_vec()))
        );
    }

    /// Several fields, each with its own terms, in the order given.
    struct MultiTestFields(Vec<(String, Vec<BytesRef>)>);

    impl Fields for MultiTestFields {
        fn size(&self) -> i32 {
            self.0.len() as i32
        }

        fn terms(&self, field: &str) -> Result<Option<Arc<dyn Terms>>> {
            Ok(self
                .0
                .iter()
                .find(|(name, _)| name == field)
                .map(|(_, terms)| -> Arc<dyn Terms> {
                    Arc::new(TestTerms {
                        terms: terms.clone(),
                    })
                }))
        }

        fn iterator(&self) -> Box<dyn Iterator<Item = String> + '_> {
            Box::new(self.0.iter().map(|(name, _)| name.clone()))
        }
    }

    /// Writes `fields` (all indexed with frequencies, numbered in order) and
    /// opens the terms reader over them.
    fn open_fields(fields: Vec<(&str, Vec<&str>)>) -> Lucene103BlockTreeTermsReader {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let segment_info = test_segment_info("_0", 10);
        let infos = fields
            .iter()
            .enumerate()
            .map(|(number, (name, _))| {
                let mut field = FieldInfo::new(*name, number as i32);
                field.index_options = IndexOptions::DOCS_AND_FREQS;
                field
            })
            .collect();
        let field_infos = FieldInfos::new(infos).expect("valid field infos");
        {
            let state = test_write_state(&dir, &segment_info, &field_infos);
            let fields = MultiTestFields(
                fields
                    .into_iter()
                    .map(|(name, terms)| {
                        (
                            name.to_string(),
                            terms
                                .into_iter()
                                .map(|t| BytesRef::new(t.as_bytes().to_vec()))
                                .collect(),
                        )
                    })
                    .collect(),
            );
            let mut writer = Lucene103BlockTreeTermsWriter::new(
                &state,
                Box::new(CountingPostingsWriter),
                DEFAULT_MIN_BLOCK_SIZE,
                DEFAULT_MAX_BLOCK_SIZE,
            )
            .expect("writer should be created");
            writer.write(&fields, None).expect("write should succeed");
            writer.close().expect("close should succeed");
        }
        let read_state = SegmentReadState::new(
            dir.clone(),
            &segment_info,
            &field_infos,
            &*crate::store::DEFAULT_IO_CONTEXT,
        );
        Lucene103BlockTreeTermsReader::new(Box::new(StubPostingsReader), &read_state)
            .expect("reader should open")
    }

    /// `sortFieldNames` sorts with `String.compareTo`, UTF-16 order
    /// (`Lucene103BlockTreeTermsReader.java:260-268`): U+10000 (UTF-16
    /// `D800 DC00`, UTF-8 `F0 ..`) sorts before U+FFFD (`FFFD`, UTF-8 `EF ..`),
    /// the reverse of their byte order.
    #[test]
    fn fields_iterate_in_java_string_order() {
        // Written in `String.compareTo` order, which this writer's debug
        // assertion checks.
        let reader = open_fields(vec![
            ("a", vec!["t"]),
            ("\u{10000}", vec!["t"]),
            ("\u{FFFD}", vec!["t"]),
        ]);
        let names: Vec<String> = reader.iterator().collect();
        assert_eq!(names, ["a", "\u{10000}", "\u{FFFD}"]);
        assert_eq!(reader.size(), 3);
    }

    /// rmp #570: `write` asserts `lastField.compareTo(field) < 0`
    /// (`Lucene103BlockTreeTermsWriter.java:372`), `String.compareTo` order.
    /// Fields in UTF-16 order pass where their UTF-8 bytes descend — U+10000
    /// and U+1D400 (surrogate pairs; UTF-8 `F0 ..`) before U+E000 and U+FFFD
    /// (UTF-8 `EE ..`, `EF ..`) — as Lucene's own writer, run with `-ea`,
    /// accepts them (task #570 oracle, `E2Oracle.java`).
    #[test]
    fn write_asserts_field_order_in_java_string_order() {
        let reader = open_fields(vec![
            ("a", vec!["t"]),
            ("\u{10000}", vec!["t"]),
            ("\u{1D400}", vec!["t"]),
            ("\u{E000}", vec!["t"]),
            ("\u{FFFD}", vec!["t"]),
        ]);
        let names: Vec<String> = reader.iterator().collect();
        assert_eq!(
            names,
            ["a", "\u{10000}", "\u{1D400}", "\u{E000}", "\u{FFFD}"]
        );
    }

    /// rmp #570: the same assertion rejects fields that ascend in UTF-8 byte
    /// order but descend in `String.compareTo` order: U+E000 then U+10000.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "fields must arrive in increasing order")]
    fn write_rejects_field_order_that_only_bytes_ascend() {
        open_fields(vec![("\u{E000}", vec!["t"]), ("\u{10000}", vec!["t"])]);
    }

    /// A field's reader is found through the field infos, as Java's
    /// `fieldMap.get(fieldInfo.number)` is, and a single-term field answers its
    /// one term as both bounds (`maxTerm = minTerm`,
    /// `Lucene103BlockTreeTermsReader.java:181-185`).
    #[test]
    fn terms_are_found_by_number_and_a_single_term_is_both_bounds() {
        let reader = open_fields(vec![("one", vec!["only"]), ("two", vec!["a", "b"])]);
        assert!(reader.terms("absent").unwrap().is_none());
        let one = reader.terms("one").unwrap().expect("written");
        assert_eq!(one.min().unwrap(), Some(BytesRef::new(b"only".to_vec())));
        assert_eq!(one.max().unwrap(), Some(BytesRef::new(b"only".to_vec())));
        let one = reader.field_reader("one").expect("written");
        assert_eq!(one.get_max(), one.get_min());
        let two = reader.terms("two").unwrap().expect("written");
        assert_eq!(two.min().unwrap(), Some(BytesRef::new(b"a".to_vec())));
        assert_eq!(two.max().unwrap(), Some(BytesRef::new(b"b".to_vec())));
    }

    /// `terms(field)` hands out the field's one shared reader on every call,
    /// as Java returns `fieldMap.get(fieldInfo.number)`
    /// (`Lucene103BlockTreeTermsReader.java:292-296`): no handle is made per
    /// call, and the shared reader's own enums and handle are itself, not a
    /// further copy.
    #[test]
    fn terms_hands_out_the_fields_one_shared_reader() {
        let reader = open_fields(vec![("one", vec!["a", "b"]), ("two", vec!["c"])]);
        let first = reader.terms("one").unwrap().expect("written");
        let second = reader.terms("one").unwrap().expect("written");
        assert!(Arc::ptr_eq(&first, &second));
        let shared = first
            .as_any()
            .and_then(|any| any.downcast_ref::<FieldReader>())
            .expect("a FieldReader");
        assert!(std::ptr::eq(Arc::as_ptr(&shared.handle()), shared));
        let other = reader.terms("two").unwrap().expect("written");
        assert!(!std::ptr::addr_eq(Arc::as_ptr(&first), Arc::as_ptr(&other)));
        let mut terms_enum = first.iterator().unwrap();
        assert_eq!(
            terms_enum.next().unwrap(),
            Some(&BytesRef::new(b"a".to_vec()))
        );
        assert_eq!(
            terms_enum.next().unwrap(),
            Some(&BytesRef::new(b"b".to_vec()))
        );
        assert_eq!(terms_enum.next().unwrap(), None);
    }

    /// Writes `a`, `ab`, `b` into field `body` and opens its `FieldReader`.
    fn three_term_field(dir: &Arc<dyn Directory>, segment_info: &SegmentInfo) -> FieldReader {
        let field_infos = FieldInfos::new(vec![indexed_body_field()]).expect("valid field infos");
        {
            let state = test_write_state(dir, segment_info, &field_infos);
            let fields = TestFields {
                field: "body".to_string(),
                terms: vec![
                    BytesRef::new(b"a".to_vec()),
                    BytesRef::new(b"ab".to_vec()),
                    BytesRef::new(b"b".to_vec()),
                ],
            };
            let mut writer = Lucene103BlockTreeTermsWriter::new(
                &state,
                Box::new(CountingPostingsWriter),
                DEFAULT_MIN_BLOCK_SIZE,
                DEFAULT_MAX_BLOCK_SIZE,
            )
            .expect("writer should be created");
            writer.write(&fields, None).expect("write should succeed");
            writer.close().expect("close should succeed");
        }
        let read_state = SegmentReadState::new(
            dir.clone(),
            segment_info,
            &field_infos,
            &*crate::store::DEFAULT_IO_CONTEXT,
        );
        let reader = Lucene103BlockTreeTermsReader::new(Box::new(StubPostingsReader), &read_state)
            .expect("reader should open");
        reader
            .field_reader("body")
            .expect("the field was written")
            .clone()
    }

    /// `TermStates` and the other callers holding a plain `TermsEnum` reach
    /// `SegmentTermsEnum.prepareSeekExact`, which answers `null` without any
    /// I/O for a term outside the field's `[min, max]` range
    /// (`SegmentTermsEnum.java:253-254`, reached from the override at
    /// `SegmentTermsEnum.java:503-506`), rather than the default
    /// `TermsEnum.prepareSeekExact` supplier, which would always answer.
    #[test]
    fn prepare_seek_exact_through_terms_enum_rules_out_terms_beyond_the_range() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let segment_info = test_segment_info("_0", 10);
        let field = three_term_field(&dir, &segment_info);

        let mut terms: Box<dyn TermsEnum> = Terms::iterator(&field).expect("cursor should open");
        assert!(
            terms
                .prepare_seek_exact(&BytesRef::new(b"z".to_vec()))
                .expect("prepare should succeed")
                .is_none(),
            "a term past the field's max is ruled out by the index"
        );
        let mut supplier = terms
            .prepare_seek_exact(&BytesRef::new(b"ab".to_vec()))
            .expect("prepare should succeed")
            .expect("a term inside the range needs the block");
        assert!(supplier.get().expect("the block should load"));
    }

    /// `CheckIndex` reaches `SegmentTermsEnum.computeBlockStats` through
    /// `Terms.getStats()`, which `FieldReader` overrides
    /// (`FieldReader.java:110-114`); the default would report the generic
    /// `impl=...` line instead of the block-tree statistics.
    #[test]
    fn field_reader_stats_are_the_block_tree_stats() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let segment_info = test_segment_info("_0", 10);
        let field = three_term_field(&dir, &segment_info);

        let stats = Terms::stats(&field)
            .expect("stats should compute")
            .to_string();
        assert!(
            stats.starts_with("  index trie:\n"),
            "expected the block-tree statistics, got: {stats}"
        );
        assert!(stats.contains("    3 terms\n"), "{stats}");
    }
}

impl std::fmt::Display for Lucene103BlockTreeTermsReader {
    /// Port of `Lucene103BlockTreeTermsReader.toString()`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Lucene103BlockTreeTermsReader(fields={},delegate={})",
            self.fields.size(),
            self.shared.postings_reader
        )
    }
}

#[cfg(test)]
mod pending_entry_to_string_tests {
    use super::*;

    fn block(prefix: &[u8]) -> PendingBlock {
        PendingBlock {
            prefix: BytesRef::new(prefix.to_vec()),
            fp: 0,
            has_terms: true,
            is_floor: false,
            floor_lead_byte: -1,
            index: None,
            sub_indices: None,
        }
    }

    /// rmp #311: `PendingTerm.toString()` and `PendingBlock.toString()`
    /// (`Lucene103BlockTreeTermsWriter.java:422-425, 453-456`) render through
    /// `ToStringUtils.bytesRefToString`, and `compileIndex`'s assertion renders
    /// a `List<PendingBlock>`. Measured against `lucene-core-10.5.0.jar`
    /// (`oracle/passD/Oracle.java`, `TSU`): `BLOCK: prefix=ab [61 62]` and
    /// `[BLOCK: prefix=ab [61 62], BLOCK: prefix= []]`.
    #[test]
    fn pending_entries_render_javas_text() {
        let term = PendingTerm::new(&BytesRef::new(b"abc".to_vec()), BlockTermState::default());
        assert_eq!(term.to_string(), "TERM: abc [61 62 63]");
        assert_eq!(block(b"ab").to_string(), "BLOCK: prefix=ab [61 62]");
        assert_eq!(
            pending_blocks_to_string(&[block(b"ab"), block(b"")]),
            "[BLOCK: prefix=ab [61 62], BLOCK: prefix= []]"
        );
    }
}

/// The `IOUtils` close family at the terms dictionary's call sites (#308).
#[cfg(test)]
mod close_family_tests {
    use crate::codecs::lucene104::Lucene104PostingsFormat;
    use crate::codecs::postings::PostingsFormat;
    use crate::codecs::tests::{
        read_state, rewrite_file, test_segment_info, tracking_directory, write_state,
    };
    use crate::index::FieldInfos;

    fn write_empty_terms(
        dir: &std::sync::Arc<dyn crate::store::Directory>,
        info: &crate::index::SegmentInfo,
        fis: &FieldInfos,
    ) {
        let mut consumer = Lucene104PostingsFormat::new()
            .fields_consumer(&write_state(dir, info, fis))
            .unwrap();
        consumer
            .write(&crate::index::terms::EmptyFields::new(), None)
            .unwrap();
        consumer.close().unwrap();
    }

    /// `close()` is `IOUtils.close(indexIn, termsIn, postingsReader)`
    /// (`Lucene103BlockTreeTermsReader.java:275-284`): the `.tip` and `.tim`
    /// inputs and the postings reader, whose `.doc` input it closes, in that
    /// order.
    #[test]
    fn close_closes_index_terms_and_postings_reader_in_order() {
        let (dir, _tracking, log) = tracking_directory();
        let info = test_segment_info("_0", 10);
        let fis = FieldInfos::default();
        write_empty_terms(&dir, &info, &fis);
        let before = log.closed().len();
        let producer = Lucene104PostingsFormat::new()
            .fields_producer(&read_state(&dir, &info, &fis))
            .unwrap();
        producer.close().unwrap();
        let closed: Vec<String> = log.closed()[before..]
            .iter()
            .filter(|n| ["_0.tip", "_0.tim", "_0.doc"].contains(&n.as_str()))
            .cloned()
            .collect();
        assert_eq!(closed, ["_0.tip", "_0.tim", "_0.doc"]);
    }

    /// Java's `getMergeInstance()` is `this`, so `close()` closes the files a
    /// merge instance reads (`FieldsProducer.java:50-53`,
    /// `Lucene103BlockTreeTermsReader.java:275-284`); dropping the merge
    /// instance afterwards closes nothing again.
    #[test]
    fn close_closes_the_files_a_merge_instance_reads() {
        let (dir, _tracking, log) = tracking_directory();
        let info = test_segment_info("_0", 10);
        let fis = FieldInfos::default();
        write_empty_terms(&dir, &info, &fis);
        let before = log.closed().len();
        let producer = Lucene104PostingsFormat::new()
            .fields_producer(&read_state(&dir, &info, &fis))
            .unwrap();
        let merge_instance = producer.get_merge_instance().unwrap();
        producer.close().unwrap();
        drop(producer);
        let count = |name: &str| log.closed()[before..].iter().filter(|n| *n == name).count();
        assert_eq!(
            count("_0.tim"),
            1,
            "closed although a merge instance reads it"
        );
        drop(merge_instance);
        assert_eq!(count("_0.tip"), 1);
        assert_eq!(count("_0.tim"), 1);
        assert_eq!(count("_0.doc"), 1);
    }

    /// A reader closed while it is the only holder closes its files then,
    /// and dropping it later closes nothing again.
    #[test]
    fn dropping_a_closed_reader_closes_nothing_twice() {
        let (dir, _tracking, log) = tracking_directory();
        let info = test_segment_info("_0", 10);
        let fis = FieldInfos::default();
        write_empty_terms(&dir, &info, &fis);
        let before = log.closed().len();
        let producer = Lucene104PostingsFormat::new()
            .fields_producer(&read_state(&dir, &info, &fis))
            .unwrap();
        producer.close().unwrap();
        drop(producer);
        let count = |name: &str| log.closed()[before..].iter().filter(|n| *n == name).count();
        assert_eq!(
            [count("_0.tip"), count("_0.tim"), count("_0.doc")],
            [1, 1, 1]
        );
    }

    /// A constructor that fails runs `IOUtils.closeWhileHandlingException(this)`
    /// (`Lucene103BlockTreeTermsReader.java:240-244`), closing both inputs and
    /// the postings reader, and the caller closes the postings reader again
    /// (`Lucene104PostingsFormat.java:428-438`).
    #[test]
    fn a_failed_constructor_closes_the_inputs_and_the_postings_reader_twice() {
        let (dir, tracking, log) = tracking_directory();
        let info = test_segment_info("_0", 10);
        let fis = FieldInfos::default();
        write_empty_terms(&dir, &info, &fis);
        let before = log.closed().len();
        // A `.tim` one byte longer than the metadata records fails
        // `retrieveChecksum(termsIn, termsLength)`, after everything is open.
        rewrite_file(&tracking, "_0.tim", |bytes| bytes.push(0));
        let Err(error) =
            Lucene104PostingsFormat::new().fields_producer(&read_state(&dir, &info, &fis))
        else {
            panic!("a .tim longer than recorded is refused");
        };
        assert!(
            matches!(
                &error.kind,
                crate::error::LuceneErrorKind::CorruptIndex { .. }
            ),
            "{error:?}"
        );
        let count = |name: &str| log.closed()[before..].iter().filter(|n| *n == name).count();
        assert_eq!(count("_0.tip"), 1);
        assert_eq!(count("_0.tim"), 1);
        assert_eq!(count("_0.doc"), 2);
    }
}
