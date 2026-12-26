//! Lucene 10.4 postings reader.
//!
//! Port of `org.apache.lucene.codecs.lucene104.Lucene104PostingsReader`. This
//! reader decodes the `.psm` (metadata), `.doc`, `.pos` and `.pay` files for
//! the Lucene 10.4 postings format.
//!
//! Lucene Core equivalent: `org.apache.lucene.codecs.lucene104.Lucene104PostingsReader`.

#![deny(unsafe_code)]

use crate::codecs::codec_util::{
    check_footer, check_footer_with_thrown, check_index_header, checksum_entire_file,
    retrieve_checksum_expected_length,
};
use crate::codecs::compressing::MappedDataInput;
use crate::codecs::lucene104::{
    for_util::{ForUtil, BLOCK_SIZE as FOR_BLOCK_SIZE},
    p_for_util::PForUtil,
    postings_format::{
        DOC_CODEC, LEVEL1_NUM_DOCS, META_CODEC, PAY_CODEC, POS_CODEC, TERMS_CODEC, VERSION_CURRENT,
        VERSION_START,
    },
    postings_util::{read_v_int_block, read_v_int_block_mapped},
};
use crate::codecs::postings::{ImpactsEnum, PostingsEnum, PostingsReaderBase};
use crate::codecs::state::SegmentReadState;
use crate::codecs::term_state::BlockTermState;
use crate::error::{LuceneError, Result};
use crate::index::{FieldInfo, IndexOptions};
use crate::index::{FreqAndNormBuffer, Impacts, ImpactsRef, ImpactsSource};
use crate::internal::vectorization::PostingDecodingUtil;
use crate::search::{DocIdSetIterator, NO_MORE_DOCS};
use crate::store::{DataInput, IndexInput, SharedIndexInput};
use crate::util::{BitUtil, FixedBitSet, IOUtils};
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use crate::index::index_file_names::segment_file_name;

/// Number of documents in a packed postings block.
const BS: usize = FOR_BLOCK_SIZE;
/// `BLOCK_SIZE` as `i32`.
const BS_I32: i32 = BS as i32;

/// Source of the number each [`Lucene104PostingsReader`] takes to stand for
/// the identity of its `docIn`; see [`Lucene104PostingsReader::doc_in_identity`].
static NEXT_DOC_IN_IDENTITY: AtomicU64 = AtomicU64::new(0);

/// `Lucene104PostingsReader.VECTORIZATION_PROVIDER`
/// (`Lucene104PostingsReader.java:66`): the provider every enum asks for its
/// `PostingDecodingUtil`s.
static VECTORIZATION_PROVIDER: std::sync::LazyLock<
    std::sync::Arc<dyn crate::internal::vectorization::VectorizationProvider>,
> = std::sync::LazyLock::new(|| crate::internal::vectorization::get_instance());

// ---------------------------------------------------------------------------
// VInt15 / VLong15 helpers (mirrors Lucene104PostingsReader.readVInt15 /
// readVLong15).
// ---------------------------------------------------------------------------

/// `Lucene104PostingsReader.readVInt15`; package-private in Java, `pub` for
/// the core tests.
#[inline(always)]
pub fn read_v_int15<I: DataInput + ?Sized>(in_: &mut I) -> Result<i32> {
    let s = in_.read_short()? as i32;
    if s >= 0 {
        Ok(s)
    } else {
        Ok((s & 0x7FFF) | (in_.read_v_int()? << 15))
    }
}

/// `Lucene104PostingsReader.readVLong15`; package-private in Java, `pub` for
/// the core tests.
#[inline(always)]
pub fn read_v_long15<I: DataInput + ?Sized>(in_: &mut I) -> Result<i64> {
    let s = in_.read_short()? as i64;
    if s >= 0 {
        Ok(s)
    } else {
        Ok((s & 0x7FFF) | (in_.read_v_long()? << 15))
    }
}

fn prefix_sum(buffer: &mut [i32], count: usize, base: i32) {
    let mut sum = base;
    for value in buffer.iter_mut().take(count) {
        sum += *value;
        *value = sum;
    }
}

fn sum_over_range(arr: &[i32], start: usize, end: usize) -> i32 {
    arr[start..end].iter().sum()
}

/// The first index of `[start, end)` whose value in the sorted `arr` is at or
/// above `target`, or `end`.
///
/// Equivalent to the `VectorUtil.findNextGEQ` calls of
/// `Lucene104PostingsReader` (`Lucene104PostingsReader.java:938, 1088`), with
/// the algorithm of `PanamaVectorUtilSupport.findNextGEQ`
/// (`PanamaVectorUtilSupport.java:1164-1184`) over eight `int` lanes: strides
/// of nine values that test the last one only, then the count of the values
/// below `target` in the stride that holds the answer. It is called
/// statically, once per `advance`, where the JIT inlines Java's call.
///
/// PERF: the first stride, where most calls stop, is compiled into the caller.
/// A test of the first value before it would be a branch that no predictor
/// learns when the calls come from a leap-frog of iterators.
#[inline(always)]
fn find_next_geq(arr: &[i32], target: i32, start: usize, end: usize) -> usize {
    // `start` is `end + 1` for an enum advanced again after its last document:
    // Java's loops then compare nothing and return `to`.
    let Some(values) = arr.get(start..end) else {
        return end;
    };
    if let Some(stride) = values.first_chunk::<{ GEQ_LANES + 1 }>() {
        if stride[GEQ_LANES] >= target {
            return start + count_below(stride, target);
        }
        return find_next_geq_by_strides(arr, target, start + GEQ_LANES + 1, end);
    }
    find_next_geq_by_strides(arr, target, start, end)
}

/// `INT_SPECIES.length()` of a 256-bit species.
const GEQ_LANES: usize = 8;

/// `vector.compare(LT, target).trueCount()`, over the first
/// [`GEQ_LANES`] values of `stride`.
///
/// PERF: written lane by lane, which is one vector comparison and one mask; a
/// fold over the range of lanes was left as a call.
#[inline(always)]
fn count_below(stride: &[i32; GEQ_LANES + 1], target: i32) -> usize {
    let bit = |lane: usize| u8::from(stride[lane] < target) << lane;
    let mask = bit(0) | bit(1) | bit(2) | bit(3) | bit(4) | bit(5) | bit(6) | bit(7);
    mask.count_ones() as usize
}

/// The strides of [`find_next_geq`] after the first one, and the values past
/// the last whole stride.
#[inline(never)]
fn find_next_geq_by_strides(arr: &[i32], target: i32, start: usize, end: usize) -> usize {
    let mut from = start;
    while let Some(stride) = arr[from..end].first_chunk::<{ GEQ_LANES + 1 }>() {
        if stride[GEQ_LANES] >= target {
            return from + count_below(stride, target);
        }
        from += GEQ_LANES + 1;
    }
    arr[from..end]
        .iter()
        .position(|&v| v >= target)
        .map_or(end, |p| from + p)
}

/// Decodes the impacts `input` holds into `reuse`, from its first entry.
///
/// Equivalent to `Lucene104PostingsReader.readImpacts(ByteArrayDataInput,
/// FreqAndNormBuffer)` (`Lucene104PostingsReader.java:1449-1472`),
/// package-private in Java and `pub` for the core tests: each entry is stored
/// at its index of `reuse`'s arrays, which the caller grew beforehand (an
/// index past them panics, as Java's store throws
/// `ArrayIndexOutOfBoundsException`), and `reuse.size` is set at the end.
/// Java returns `reuse`; the caller keeps its own borrow of it here.
///
/// # Errors
///
/// What reading `input` raises; Java wraps the `IOException` of `readZLong`
/// in a `RuntimeException` ("cannot happen on a BADI").
pub fn read_impacts(
    input: &mut crate::store::ByteArrayDataInput<'_>,
    reuse: &mut FreqAndNormBuffer,
) -> Result<()> {
    let mut freq = 0i32;
    let mut norm = 0i64;
    let mut size = 0usize;
    // Java's own bound, `while (in.getPosition() < in.length())`
    // (`Lucene104PostingsReader.java:1453`), which stops even if a read has
    // carried the position past the limit.
    while input.position() < input.length() {
        let freq_delta = input.read_v_int()?;
        if (freq_delta & 0x01) != 0 {
            freq += 1 + ((freq_delta as u32) >> 1) as i32;
            norm += 1 + input.read_z_long()?;
        } else {
            freq += 1 + ((freq_delta as u32) >> 1) as i32;
            norm += 1;
        }
        reuse.freqs[size] = freq;
        reuse.norms[size] = norm;
        size += 1;
    }
    reuse.size = size;
    Ok(())
}

/// `FixedBitSet.nextSetBit(int)` as `nextDoc` calls it
/// (`FixedBitSet.java:354-358, 413-434`): `nextSetBitInRange(index,
/// numBits)`, which skips the bound check on the result since the ghost bits
/// are clear. `from_index` is at least 0 (Java asserts it); a negative one
/// reads past the words and answers `None`, where Java throws.
///
/// PERF (rmp #689): the per-document UNARY path without the result bound
/// check and clamp of [`next_set_bit`], which Java's `nextSetBit` does not
/// make either.
#[inline(always)]
fn next_set_bit_unbounded(bits: &FixedBitSet, from_index: i32) -> Option<i32> {
    next_set_bit_and_word(bits, from_index).map(|(next, _)| next)
}

/// [`next_set_bit_unbounded`], with the bits of its word from the one found on.
///
/// `advance` counts those bits to find where the document stands in its block
/// (`Lucene104PostingsReader.java:950-957`): Java loads the word again and
/// shifts it by the index found, which leaves the same bits set as the shift by
/// `from_index` made here, since the bits between the two are clear.
#[inline(always)]
fn next_set_bit_and_word(bits: &FixedBitSet, from_index: i32) -> Option<(i32, u64)> {
    let words = bits.get_bits();
    let start = from_index as u32 as usize;
    let mut i = start >> 6;
    // `long word = bits[i] >> start; if (word != 0) return start + numberOfTrailingZeros(word);`
    let word = words.get(i)?.load(std::sync::atomic::Ordering::Relaxed) >> (start & 0x3f);
    if word != 0 {
        return Some(((start + word.trailing_zeros() as usize) as i32, word));
    }
    loop {
        i += 1;
        let word = words.get(i)?.load(std::sync::atomic::Ordering::Relaxed);
        if word != 0 {
            return Some((((i << 6) + word.trailing_zeros() as usize) as i32, word));
        }
    }
}

// ---------------------------------------------------------------------------
// Reader
// ---------------------------------------------------------------------------

/// Low-level postings reader for the Lucene 10.4 format.
///
/// Lucene Core equivalent: `org.apache.lucene.codecs.lucene104.Lucene104PostingsReader`.
pub struct Lucene104PostingsReader {
    version: i32,
    /// `docIn`, `posIn` and `payIn`: shared by every enum this reader hands
    /// out (as clones), and closed by [`close`](PostingsReaderBase::close)
    /// whoever else still holds the reader, as Java's are.
    doc_in: Option<SharedIndexInput>,
    /// Stands for the identity of `doc_in`, which
    /// `BlockPostingsEnum.canReuse` compares by reference
    /// (`docIn == Lucene104PostingsReader.this.docIn`,
    /// `Lucene104PostingsReader.java:493-500`). A Rust value has no address it
    /// keeps across moves, and every reader opens its own `docIn`, so each
    /// reader takes a number no other reader of the process takes, and the two
    /// are compared on that instead; the comparison answers exactly what the
    /// reference comparison answers.
    doc_in_identity: u64,
    pos_in: Option<SharedIndexInput>,
    pay_in: Option<SharedIndexInput>,
    max_num_impacts_at_level0: i32,
    max_impact_num_bytes_at_level0: i32,
    max_num_impacts_at_level1: i32,
    max_impact_num_bytes_at_level1: i32,
}

impl std::fmt::Debug for Lucene104PostingsReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lucene104PostingsReader")
            .field("version", &self.version)
            .field("has_positions", &self.pos_in.is_some())
            .field("has_payloads_or_offsets", &self.pay_in.is_some())
            .finish_non_exhaustive()
    }
}

impl Lucene104PostingsReader {
    /// `Lucene104PostingsReader.VECTORIZATION_PROVIDER`, the package-private
    /// static field (`Lucene104PostingsReader.java:66`) through which Lucene's
    /// own tests (`TestForUtil`, `TestPForUtil`) build their decoders. Rust
    /// has no package visibility, so it is a public accessor.
    pub fn vectorization_provider(
    ) -> &'static std::sync::Arc<dyn crate::internal::vectorization::VectorizationProvider> {
        &VECTORIZATION_PROVIDER
    }

    /// Creates a postings reader for the given segment read state.
    pub fn new(state: &SegmentReadState<'_>) -> Result<Self> {
        let segment_info = state.segment_info;
        let suffix = &state.segment_suffix;
        let dir = &state.directory;
        let id = segment_info.id();

        let meta_name = segment_file_name(&segment_info.name, suffix, "psm");
        let mut meta_in = dir.open_checksum_input(&meta_name)?;

        // The `try` block, which ends with `CodecUtil.checkFooter(metaIn,
        // null)`; its `catch (Throwable t)` hands any failure — that footer
        // check's too — to `CodecUtil.checkFooter(metaIn, t)`, all inside the
        // try-with-resources (`Lucene104PostingsReader.java:84-118`).
        let (
            version,
            max_num_impacts_at_level0,
            max_impact_num_bytes_at_level0,
            max_num_impacts_at_level1,
            max_impact_num_bytes_at_level1,
            expected_doc_file_length,
            expected_pos_file_length,
            expected_pay_file_length,
        ) = IOUtils::try_with_resource(
            &mut meta_in,
            |meta_in| {
                IOUtils::try_block(|| -> Result<_> {
                    let mut expected_pos_file_length: i64 = -1;
                    let mut expected_pay_file_length: i64 = -1;
                    let version = check_index_header(
                        meta_in.as_mut(),
                        META_CODEC,
                        VERSION_START,
                        VERSION_CURRENT,
                        &id,
                        suffix,
                    )?;
                    let max_num_impacts_at_level0 = meta_in.read_int()?;
                    let max_impact_num_bytes_at_level0 = meta_in.read_int()?;
                    let max_num_impacts_at_level1 = meta_in.read_int()?;
                    let max_impact_num_bytes_at_level1 = meta_in.read_int()?;
                    let expected_doc_file_length = meta_in.read_long()?;
                    if state.field_infos.has_prox() {
                        expected_pos_file_length = meta_in.read_long()?;
                        if state.field_infos.has_payloads() || state.field_infos.has_offsets() {
                            expected_pay_file_length = meta_in.read_long()?;
                        }
                    }
                    check_footer(meta_in.as_mut())?;
                    Ok((
                        version,
                        max_num_impacts_at_level0,
                        max_impact_num_bytes_at_level0,
                        max_num_impacts_at_level1,
                        max_impact_num_bytes_at_level1,
                        expected_doc_file_length,
                        expected_pos_file_length,
                        expected_pay_file_length,
                    ))
                })
                .map_err(|t| check_footer_with_thrown(meta_in.as_mut(), t).rethrow())
            },
            |meta_in| meta_in.close(),
        )?;

        let doc_name = segment_file_name(&segment_info.name, suffix, "doc");
        let pos_name = segment_file_name(&segment_info.name, suffix, "pos");
        let pay_name = segment_file_name(&segment_info.name, suffix, "pay");

        let mut doc_in: Option<Box<dyn IndexInput>> = None;
        let mut pos_in: Option<Box<dyn IndexInput>> = None;
        let mut pay_in: Option<Box<dyn IndexInput>> = None;

        // Each input is held as soon as it is opened, as Java assigns `docIn`,
        // `posIn` and `payIn` before checking their headers.
        let result = IOUtils::try_block(|| -> Result<()> {
            let d = doc_in.insert(
                dir.open_input(
                    &doc_name,
                    /* withHints, `Lucene104PostingsReader.java:137` */
                    state
                        .context
                        .with_hints(&[
                            crate::store::FileTypeHint::Data.shared(),
                            crate::store::FileDataHint::Postings.shared(),
                        ])
                        .as_ref(),
                )?,
            );
            check_index_header(d.as_mut(), DOC_CODEC, version, version, &id, suffix)?;
            retrieve_checksum_expected_length(d.as_mut(), expected_doc_file_length)?;

            if state.field_infos.has_prox() {
                let p = pos_in.insert(
                    dir.open_input(
                        &pos_name,
                        /* withHints, `Lucene104PostingsReader.java:146` */
                        state
                            .context
                            .with_hints(&[crate::store::FileTypeHint::Data.shared()])
                            .as_ref(),
                    )?,
                );
                check_index_header(p.as_mut(), POS_CODEC, version, version, &id, suffix)?;
                retrieve_checksum_expected_length(p.as_mut(), expected_pos_file_length)?;

                if state.field_infos.has_payloads() || state.field_infos.has_offsets() {
                    let y = pay_in.insert(
                        dir.open_input(
                            &pay_name,
                            /* withHints, `Lucene104PostingsReader.java:157` */
                            state
                                .context
                                .with_hints(&[std::sync::Arc::new(
                                    crate::store::FileTypeHint::Data,
                                )])
                                .as_ref(),
                        )?,
                    );
                    check_index_header(y.as_mut(), PAY_CODEC, version, version, &id, suffix)?;
                    retrieve_checksum_expected_length(y.as_mut(), expected_pay_file_length)?;
                }
            }
            Ok(())
        });

        if let Err(error) = result {
            // `IOUtils.closeWhileHandlingException(docIn, posIn, payIn)`
            // (`Lucene104PostingsReader.java:166-172`).
            IOUtils::close_while_handling_exception(
                [doc_in, pos_in, pay_in].map(|i| i.map(|mut i| move || i.close())),
            )?;
            return Err(error.rethrow());
        }

        Ok(Self {
            version,
            doc_in: doc_in.map(SharedIndexInput::new),
            doc_in_identity: NEXT_DOC_IN_IDENTITY.fetch_add(1, AtomicOrdering::Relaxed),
            pos_in: pos_in.map(SharedIndexInput::new),
            pay_in: pay_in.map(SharedIndexInput::new),
            max_num_impacts_at_level0,
            max_impact_num_bytes_at_level0,
            max_num_impacts_at_level1,
            max_impact_num_bytes_at_level1,
        })
    }

    /// Equivalent to `new BlockPostingsEnum(fieldInfo, flags, needsImpacts)`,
    /// the inner class's constructor, which clones the inputs of this reader.
    fn new_block_postings_enum(
        &self,
        field_info: &FieldInfo,
        flags: i32,
        needs_impacts: bool,
    ) -> Result<Box<BlockPostingsEnum>> {
        let pos_in = self.pos_in.as_ref().map(SharedIndexInput::read);
        let pay_in = self.pay_in.as_ref().map(SharedIndexInput::read);
        BlockPostingsEnum::new(
            field_info,
            flags,
            needs_impacts,
            self.doc_in_identity,
            pos_in.as_deref().map(|i| &**i),
            pay_in.as_deref().map(|i| &**i),
            self.max_num_impacts_at_level0,
            self.max_impact_num_bytes_at_level0,
            self.max_num_impacts_at_level1,
            self.max_impact_num_bytes_at_level1,
        )
    }
}

impl PostingsReaderBase for Lucene104PostingsReader {
    fn init(&mut self, terms_in: &mut dyn IndexInput, state: &SegmentReadState) -> Result<()> {
        check_index_header(
            terms_in,
            TERMS_CODEC,
            VERSION_START,
            VERSION_CURRENT,
            &state.segment_info.id(),
            &state.segment_suffix,
        )?;
        let index_block_size = terms_in.read_v_int()?;
        if index_block_size != BS_I32 {
            // `Lucene104PostingsReader.java:186-192`: an `IllegalStateException`.
            return Err(LuceneError::illegal_state(format!(
                "index-time BLOCK_SIZE ({index_block_size}) != read-time BLOCK_SIZE ({BS_I32})"
            )));
        }
        Ok(())
    }

    fn new_term_state(&self) -> Result<BlockTermState> {
        Ok(BlockTermState::default())
    }

    fn decode_term(
        &self,
        input: &mut dyn DataInput,
        field_info: &FieldInfo,
        state: &mut BlockTermState,
        absolute: bool,
    ) -> Result<()> {
        if absolute {
            state.doc_start_fp = 0;
            state.pos_start_fp = 0;
            state.pay_start_fp = 0;
        }

        let l = input.read_v_long()?;
        if (l & 0x01) == 0 {
            // `l >>> 1` (`Lucene104PostingsReader.java:227`).
            state.doc_start_fp += ((l as u64) >> 1) as i64;
            if state.doc_freq == 1 {
                state.singleton_doc_id = input.read_v_int()?;
            } else {
                state.singleton_doc_id = -1;
            }
        } else {
            debug_assert!(!absolute);
            debug_assert!(state.singleton_doc_id != -1);
            // `zigZagDecode(l >>> 1)` (`Lucene104PostingsReader.java:236`).
            // `int += long` narrows the `long` sum, so it wraps.
            state.singleton_doc_id = (i64::from(state.singleton_doc_id)
                + BitUtil::zig_zag_decode_long(((l as u64) >> 1) as i64))
                as i32;
        }

        if field_info
            .index_options
            .subsumes(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS)
        {
            state.pos_start_fp += input.read_v_long()?;
            if field_info
                .index_options
                .subsumes(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS_AND_OFFSETS)
                || field_info.has_payloads()
            {
                state.pay_start_fp += input.read_v_long()?;
            }
            if state.total_term_freq > BS_I32 as i64 {
                state.last_pos_block_offset = input.read_v_long()?;
            } else {
                state.last_pos_block_offset = -1;
            }
        }
        Ok(())
    }

    /// Equivalent to `Lucene104PostingsReader.postings(FieldInfo, BlockTermState, PostingsEnum, int)`
    /// (`Lucene104PostingsReader.java:256-264`): `reuse` is reset in place and
    /// handed back exactly when it is a [`BlockPostingsEnum`]
    /// ([`PostingsEnum::as_any_mut`] standing for `instanceof`) that
    /// `BlockPostingsEnum::can_reuse` accepts for this reader's `docIn`, the
    /// field and `flags`; otherwise a new enum is built.
    fn postings(
        &self,
        field_info: &FieldInfo,
        state: &BlockTermState,
        reuse: Option<Box<dyn PostingsEnum>>,
        flags: i32,
    ) -> Result<Box<dyn PostingsEnum>> {
        // `reuse instanceof BlockPostingsEnum everythingEnum
        //     && everythingEnum.canReuse(docIn, fieldInfo, flags, false)`
        // PERF (rmp #679): one by-value downcast through the hidden
        // `into_any` hook (a merge calls this once per term and segment),
        // instead of a downcast to decide and another to reset; an enum that
        // cannot be reused is dropped, as before.
        // A rejected enum is kept until the new one is built, as Java's
        // caller still holds it: the new enum is a distinct object.
        let offered = reuse
            .and_then(|reuse| reuse.into_any())
            .and_then(|any| any.downcast::<BlockPostingsEnum>().ok());
        let (reused, rejected) = match offered {
            Some(everything_enum)
                if everything_enum.can_reuse(self.doc_in_identity, field_info, flags, false) =>
            {
                (Some(everything_enum), None)
            }
            other => (None, other),
        };
        let mut postings = match reused {
            Some(everything_enum) => everything_enum,
            None => self.new_block_postings_enum(field_info, flags, false)?,
        };
        drop(rejected);
        postings.reset(state, self.doc_in.as_ref())?;
        Ok(postings)
    }

    fn impacts(
        &self,
        field_info: &FieldInfo,
        state: &BlockTermState,
        flags: i32,
    ) -> Result<Box<dyn ImpactsEnum>> {
        let mut enum_ = self.new_block_postings_enum(field_info, flags, true)?;
        enum_.reset(state, self.doc_in.as_ref())?;
        Ok(enum_)
    }

    fn check_integrity(&self) -> Result<()> {
        if let Some(ref doc_in) = self.doc_in {
            let mut clone = doc_in.clone_input()?;
            checksum_entire_file(clone.as_mut())?;
        }
        if let Some(ref pos_in) = self.pos_in {
            let mut clone = pos_in.clone_input()?;
            checksum_entire_file(clone.as_mut())?;
        }
        if let Some(ref pay_in) = self.pay_in {
            let mut clone = pay_in.clone_input()?;
            checksum_entire_file(clone.as_mut())?;
        }
        Ok(())
    }

    /// Equivalent to `Lucene104PostingsReader.close()`
    /// (`Lucene104PostingsReader.java:209-212`): `IOUtils.close(docIn, posIn,
    /// payIn)`.
    fn close(&self) -> Result<()> {
        IOUtils::close(
            [&self.doc_in, &self.pos_in, &self.pay_in]
                .map(|i| i.as_ref().map(|i| move || i.close())),
        )
    }
}

// ---------------------------------------------------------------------------
// Block postings enum
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeltaEncoding {
    Packed,
    Unary,
}

/// Postings enumerator that decodes Lucene 10.4 packed doc/freq/position blocks.
///
/// Lucene Core equivalent:
/// `org.apache.lucene.codecs.lucene104.Lucene104PostingsReader.BlockPostingsEnum`.
pub struct BlockPostingsEnum {
    for_util: ForUtil,
    pfor_util: Option<PForUtil>,

    encoding: DeltaEncoding,
    doc: i32,

    doc_buffer: [i32; BS],
    doc_bit_set: FixedBitSet,
    doc_bit_set_base: i32,

    level0_last_doc_id: i32,
    level0_doc_end_fp: i64,

    level1_last_doc_id: i32,
    level1_doc_end_fp: i64,
    level1_doc_count_upto: i32,

    doc_freq: i32,
    total_term_freq: i64,
    singleton_doc_id: i32,
    doc_count_left: i32,
    prev_doc_id: i32,
    doc_buffer_size: i32,
    doc_buffer_upto: i32,

    /// `docIn` and `docInUtil` (`Lucene104PostingsReader.java:334-335`): the
    /// decoder the provider built over this enum's clone of the reader's
    /// `docIn`, which it owns; `docIn` is `docInUtil.in`. Both are `null`
    /// until the first term with more than one document
    /// ([`reset`](Self::reset)). The cell lets [`freq`](PostingsEnum::freq),
    /// which takes `&self`, decode through it as Java's `freq()` does; every
    /// other access goes through `get_mut`.
    doc_in_util: RefCell<Option<PostingDecodingUtil>>,

    /// The frequencies of the current block. A full block's are decoded on
    /// the first [`freq`](PostingsEnum::freq), which takes `&self`, hence the
    /// cell; everything else reaches them through `get_mut`.
    freq_buffer: RefCell<[i32; BS]>,
    /// `posDeltaBuffer`, `payloadLengthBuffer`, `offsetStartDeltaBuffer` and
    /// `offsetLengthBuffer`: allocated only when the enum reads what they
    /// hold, as Java's `new int[BLOCK_SIZE]` is
    /// (`Lucene104PostingsReader.java:454-490`), so that an enum that reads
    /// docs and freqs carries none of them.
    pos_delta_buffer: Option<Box<[i32; BS]>>,
    payload_length_buffer: Option<Box<[i32; BS]>>,
    offset_start_delta_buffer: Option<Box<[i32; BS]>>,
    offset_length_buffer: Option<Box<[i32; BS]>>,

    payload_bytes: Vec<u8>,
    payload_byte_upto: i32,
    payload_length: i32,
    /// Where the current payload starts in `payload_bytes`.
    ///
    /// Equivalent to `payload.offset` (`Lucene104PostingsReader.java:1278-1285`):
    /// Java keeps the payload as a `BytesRef` view that
    /// `accumulatePayloadAndOffsets` re-points at each position and nothing
    /// else touches, so a reused enum still answers `getPayload()` with the
    /// previous term's payload until its first position is read, although
    /// `reset` rewinds `payloadByteUpto` to zero.
    payload_offset: i32,

    last_start_offset: i32,
    start_offset: i32,
    end_offset: i32,

    pos_buffer_upto: i32,

    /// `posIn` and `posInUtil` (`Lucene104PostingsReader.java:354-355`): the
    /// decoder, owning `posIn`, built in the constructor when positions are
    /// needed.
    pos_in_util: Option<PostingDecodingUtil>,
    /// `payIn` and `payInUtil` (`Lucene104PostingsReader.java:356-357`): the
    /// decoder, owning `payIn`, built in the constructor when offsets or
    /// payloads are needed.
    pay_in_util: Option<PostingDecodingUtil>,

    index_has_freq: bool,
    index_has_pos: bool,
    index_has_offsets: bool,
    index_has_payloads: bool,
    index_has_offsets_or_payloads: bool,
    /// Java's `final IndexOptions options`, which
    /// [`can_reuse`](Self::can_reuse) compares.
    options: IndexOptions,
    /// Java's `final int flags`, which [`can_reuse`](Self::can_reuse)
    /// compares.
    flags: i32,
    /// The identity of the `docIn` of the reader that built this enum: Java
    /// reaches it as `Lucene104PostingsReader.this.docIn`, through the inner
    /// class's enclosing instance. See
    /// [`Lucene104PostingsReader::doc_in_identity`].
    parent_doc_in_identity: u64,

    needs_freq: bool,
    needs_pos: bool,
    needs_offsets: bool,
    needs_payloads: bool,
    needs_offsets_or_payloads: bool,
    needs_impacts: bool,
    /// `needsDocsAndFreqsOnly = needsPos == false && needsImpacts == false`
    /// (`Lucene104PostingsReader.java:428`).
    needs_docs_and_freqs_only: bool,

    /// Where the current full block's frequencies start, or `-1` once they
    /// are decoded. Equivalent to `BlockPostingsEnum.freqFP`.
    freq_fp: Cell<i64>,
    position: i32,
    pos_doc_buffer_upto: i32,
    pos_pending_count: i32,
    last_pos_block_fp: i64,

    level0_pos_end_fp: i64,
    level0_block_pos_upto: i32,
    level0_pay_end_fp: i64,
    level0_block_pay_upto: i32,

    level1_pos_end_fp: i64,
    level1_block_pos_upto: i32,
    level1_pay_end_fp: i64,
    level1_block_pay_upto: i32,

    /// Java's `impacts` field (`Lucene104PostingsReader.java:1353-1408`), the
    /// view [`ImpactsSource::get_impacts`] lends, with the enum fields it reads:
    /// `level0SerializedImpacts`, `level1SerializedImpacts` and `impactBuffer`
    /// live in it.
    impacts: BlockImpacts,

    needs_refilling: bool,
}

/// `docIn`, `posIn` or `payIn` of a [`BlockPostingsEnum`]: the input its
/// decoder owns (`xxxInUtil.in`). A `null` input dereferenced is the JVM's
/// `NullPointerException`.
#[inline]
fn input_of(util: &mut Option<PostingDecodingUtil>) -> Result<&mut (dyn IndexInput + 'static)> {
    util.as_mut()
        .map(|util| util.r#in.as_mut())
        .ok_or_else(LuceneError::null_pointer)
}

/// The memory-mapped bytes of a decoder's input from its file pointer to its
/// end, as a statically dispatched [`MappedDataInput`] over the input, when
/// the input is memory-mapped in one segment
/// ([`PostingDecodingUtil::mapped`]) and its arena is open; `None` otherwise.
///
/// **Internal deviation from Lucene 10.6.1, no observable difference**
/// (rmp #691, F22-5-5): Java reads `posIn.readVInt()` and the group varints of
/// `docIn` through calls the JIT inlines into plain loads; here each would be
/// a dynamic call on the boxed input. The mapped input reads the same bytes at
/// the same positions, hands any read it cannot serve to the input itself
/// (which then raises what Java raises), and
/// [`finish`](MappedDataInput::finish) leaves the input where Java's reads
/// leave it.
#[inline]
fn mapped_input(util: &mut PostingDecodingUtil) -> Result<Option<MappedDataInput<'_>>> {
    #[cfg(feature = "mmap")]
    if util.mapped.as_ref().is_some_and(|s| s.is_alive()) {
        let fp = util.r#in.file_pointer()?;
        return Ok(mapped_input_at(util, fp));
    }
    #[cfg(not(feature = "mmap"))]
    let _ = util;
    Ok(None)
}

/// [`mapped_input`] when the caller already holds the input's file pointer
/// `fp` (`refillPositions` reads `posIn.getFilePointer()` to choose the tail
/// path).
#[inline]
fn mapped_input_at(util: &mut PostingDecodingUtil, fp: i64) -> Option<MappedDataInput<'_>> {
    #[cfg(feature = "mmap")]
    if let Some(segment) = util.mapped.as_ref().filter(|s| s.is_alive()) {
        if let Some(bytes) = usize::try_from(fp)
            .ok()
            .and_then(|at| segment.bytes().get(at..))
        {
            return Some(MappedDataInput::new(bytes, fp, util.r#in.as_mut()));
        }
    }
    #[cfg(not(feature = "mmap"))]
    let _ = (util, fp);
    None
}

/// The fewest positions a last position block must hold for
/// `refillLastPositionBlock` to read it through [`mapped_input_at`].
///
/// PERF (rmp #691, F22-5-5): a cost bound, not a format bound — both paths
/// read the same bytes to the same values. The mapped path makes one dynamic
/// call per block (the closing `seek`), the direct path at least one
/// `readVInt` per position, so the mapped path only pays from two positions
/// on; a one-position tail (short documents) is read directly.
const MAPPED_MIN_TAIL_POSITIONS: usize = 2;

/// The fewest documents a remainder doc block must hold for `refillRemainder`
/// to read it through [`mapped_input`].
///
/// PERF (rmp #691, F22-5-5): a cost bound, not a format bound, as
/// [`MAPPED_MIN_TAIL_POSITIONS`]: the mapped path makes two dynamic calls per
/// block (`getFilePointer` and the closing `seek`), the direct path at least
/// one read per document.
const MAPPED_MIN_TAIL_DOCS: usize = 3;

/// An input that answers `getFilePointer()`: a boxed [`IndexInput`], or a
/// [`MappedDataInput`] over one (see [`mapped_input`]).
trait PositionedInput: DataInput {
    /// `getFilePointer()`.
    fn position(&self) -> Result<i64>;
}

impl PositionedInput for dyn IndexInput + '_ {
    #[inline]
    fn position(&self) -> Result<i64> {
        self.file_pointer()
    }
}

impl PositionedInput for MappedDataInput<'_> {
    #[inline]
    fn position(&self) -> Result<i64> {
        self.file_pointer()
    }
}

/// `docInUtil`, `posInUtil` or `payInUtil` of a [`BlockPostingsEnum`]. A
/// `null` decoder dereferenced is the JVM's `NullPointerException`.
#[inline]
fn util_of(util: &mut Option<PostingDecodingUtil>) -> Result<&mut PostingDecodingUtil> {
    util.as_mut().ok_or_else(LuceneError::null_pointer)
}

impl std::fmt::Debug for BlockPostingsEnum {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockPostingsEnum")
            .field("doc", &self.doc)
            .field("doc_freq", &self.doc_freq)
            .finish_non_exhaustive()
    }
}

impl BlockPostingsEnum {
    #[allow(clippy::too_many_arguments)]
    fn new(
        field_info: &FieldInfo,
        flags: i32,
        needs_impacts: bool,
        parent_doc_in_identity: u64,
        parent_pos_in: Option<&dyn IndexInput>,
        parent_pay_in: Option<&dyn IndexInput>,
        max_num_impacts_at_level0: i32,
        max_impact_num_bytes_at_level0: i32,
        max_num_impacts_at_level1: i32,
        max_impact_num_bytes_at_level1: i32,
    ) -> Result<Box<Self>> {
        let index_options = field_info.index_options;
        let index_has_freq = index_options.subsumes(IndexOptions::DOCS_AND_FREQS);
        let index_has_pos = index_options.subsumes(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS);
        let index_has_offsets =
            index_options.subsumes(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS_AND_OFFSETS);
        let index_has_payloads = field_info.has_payloads();
        let index_has_offsets_or_payloads = index_has_offsets || index_has_payloads;

        let needs_freq = index_has_freq
            && crate::index::feature_requested(flags, crate::index::POSTINGS_ENUM_FREQS);
        let needs_pos = index_has_pos
            && crate::index::feature_requested(flags, crate::index::POSTINGS_ENUM_POSITIONS);
        let needs_offsets = index_has_offsets
            && crate::index::feature_requested(flags, crate::index::POSTINGS_ENUM_OFFSETS);
        let needs_payloads = index_has_payloads
            && crate::index::feature_requested(flags, crate::index::POSTINGS_ENUM_PAYLOADS);
        let needs_offsets_or_payloads = needs_offsets || needs_payloads;

        let pos_delta_buffer = if needs_pos {
            Some(Box::new([0i32; BS]))
        } else {
            None
        };
        let payload_length_buffer = if index_has_payloads {
            Some(Box::new([0i32; BS]))
        } else {
            None
        };
        let (offset_start_delta_buffer, offset_length_buffer) = if needs_offsets {
            (Some(Box::new([0i32; BS])), Some(Box::new([0i32; BS])))
        } else {
            (None, None)
        };

        let payload_bytes = if index_has_payloads {
            vec![0u8; 128]
        } else {
            Vec::new()
        };

        // `impactBuffer = new FreqAndNormBuffer(); impactBuffer.growNoCopy(capacity)`
        // when impacts are needed, `null` otherwise
        // (`Lucene104PostingsReader.java:434-444`).
        let mut impact_buffer = FreqAndNormBuffer::new();
        if needs_impacts {
            let mut capacity = 1; // for dummy impacts
            if needs_freq {
                capacity = max_num_impacts_at_level0.max(capacity);
                capacity = max_num_impacts_at_level1.max(capacity);
            }
            impact_buffer.grow_no_copy(capacity as usize);
        }

        let level0_serialized_impacts = if needs_impacts && needs_freq {
            vec![0u8; max_impact_num_bytes_at_level0 as usize]
        } else {
            Vec::new()
        };
        let level1_serialized_impacts = if needs_impacts && needs_freq {
            vec![0u8; max_impact_num_bytes_at_level1 as usize]
        } else {
            Vec::new()
        };

        // `this.posIn = Lucene104PostingsReader.this.posIn.clone(); posInUtil =
        // VECTORIZATION_PROVIDER.newPostingDecodingUtil(posIn)`, and the same
        // for `payIn` (`Lucene104PostingsReader.java:454-470`).
        let pos_in_util = if needs_pos {
            parent_pos_in
                .map(|input| VECTORIZATION_PROVIDER.new_posting_decoding_util(input.clone_input()?))
                .transpose()?
        } else {
            None
        };
        let pay_in_util = if needs_offsets_or_payloads {
            parent_pay_in
                .map(|input| VECTORIZATION_PROVIDER.new_posting_decoding_util(input.clone_input()?))
                .transpose()?
        } else {
            None
        };

        let doc_bit_set = FixedBitSet::new(BS * 32);

        // PERF: Java constructs the enum in place (`new BlockPostingsEnum(...)`,
        // `Lucene104PostingsReader.java:434-470`). `Box::new(Self { .. })` built
        // the 4 688-byte value on the stack and then copied it into the heap
        // (cycle 5, #588 item 5). Allocating the box first and writing a struct
        // literal whose fields are plain values (every call is made above)
        // lets the value be stored straight into the allocation.
        let boxed = Box::<Self>::new_uninit();
        Ok(Box::write(
            boxed,
            Self {
                for_util: ForUtil::new(),
                pfor_util: Some(PForUtil::new()),
                encoding: DeltaEncoding::Packed,
                doc: -1,
                doc_buffer: [0i32; BS],
                doc_bit_set,
                doc_bit_set_base: 0,
                level0_last_doc_id: -1,
                level0_doc_end_fp: 0,
                level1_last_doc_id: -1,
                level1_doc_end_fp: 0,
                level1_doc_count_upto: 0,
                doc_freq: 0,
                total_term_freq: 0,
                singleton_doc_id: -1,
                doc_count_left: 0,
                prev_doc_id: -1,
                doc_buffer_size: BS_I32,
                doc_buffer_upto: BS_I32,
                doc_in_util: RefCell::new(None),
                freq_buffer: RefCell::new([1i32; BS]),
                pos_delta_buffer,
                payload_length_buffer,
                offset_start_delta_buffer,
                offset_length_buffer,
                payload_bytes,
                payload_byte_upto: 0,
                payload_length: 0,
                payload_offset: 0,
                last_start_offset: 0,
                // Java leaves both at the `int` default of zero when the enum
                // reads offsets, and sets them to -1 only when it does not
                // (`Lucene104PostingsReader.java:472-480`), where `startOffset()`
                // and `endOffset()` answer -1 regardless.
                start_offset: if needs_offsets { 0 } else { -1 },
                end_offset: if needs_offsets { 0 } else { -1 },
                pos_buffer_upto: BS_I32,
                pos_in_util,
                pay_in_util,
                index_has_freq,
                index_has_pos,
                index_has_offsets,
                index_has_payloads,
                index_has_offsets_or_payloads,
                options: index_options,
                flags,
                parent_doc_in_identity,
                needs_freq,
                needs_pos,
                needs_offsets,
                needs_payloads,
                needs_offsets_or_payloads,
                needs_impacts,
                needs_docs_and_freqs_only: !needs_pos && !needs_impacts,
                freq_fp: Cell::new(-1),
                position: 0,
                pos_doc_buffer_upto: BS_I32,
                pos_pending_count: 0,
                last_pos_block_fp: 0,
                level0_pos_end_fp: 0,
                level0_block_pos_upto: 0,
                level0_pay_end_fp: 0,
                level0_block_pay_upto: 0,
                level1_pos_end_fp: 0,
                level1_block_pos_upto: 0,
                level1_pay_end_fp: 0,
                level1_block_pay_upto: 0,
                impacts: BlockImpacts {
                    index_has_freq,
                    level0_last_doc_id: 0,
                    level1_last_doc_id: 0,
                    level0_serialized_impacts,
                    // `new BytesRef(capacity)` has length 0.
                    level0_serialized_impacts_length: 0,
                    level1_serialized_impacts,
                    level1_serialized_impacts_length: 0,
                    impact_buffer,
                },
                needs_refilling: false,
            },
        ))
    }

    /// Equivalent to `BlockPostingsEnum.canReuse(IndexInput, FieldInfo, int, boolean)`
    /// (`Lucene104PostingsReader.java:493-500`): this enum serves the next term
    /// exactly when the reader asking built it — its `docIn` is the one this
    /// enum cloned — for the same index options, payloads, flags and need for
    /// impacts.
    fn can_reuse(
        &self,
        doc_in_identity: u64,
        field_info: &FieldInfo,
        flags: i32,
        needs_impacts: bool,
    ) -> bool {
        doc_in_identity == self.parent_doc_in_identity
            && self.options == field_info.index_options
            && self.index_has_payloads == field_info.has_payloads()
            && self.flags == flags
            && self.needs_impacts == needs_impacts
    }

    /// Equivalent to `BlockPostingsEnum.reset(IntBlockTermState, int)`
    /// (`Lucene104PostingsReader.java:502-575`), which resets exactly the
    /// fields below and leaves every other one — the position, offsets and
    /// payload length of the last position read, `needsRefilling`,
    /// `level0DocEndFP`, the serialized impacts — as the previous term left
    /// it: a reused enum answers `startOffset()` before `nextDoc()` with the
    /// previous term's offset (observed with the 10.5.0 oracle).
    ///
    /// `parent_doc_in` is the reader's `docIn`, which Java reaches as
    /// `Lucene104PostingsReader.this.docIn` through the inner class's
    /// enclosing instance; the reader passes it, as it passes its identity to
    /// [`can_reuse`](Self::can_reuse).
    #[inline(always)]
    fn reset(
        &mut self,
        term_state: &BlockTermState,
        parent_doc_in: Option<&SharedIndexInput>,
    ) -> Result<()> {
        self.doc_freq = term_state.doc_freq;
        self.singleton_doc_id = term_state.singleton_doc_id;

        self.total_term_freq = if self.index_has_freq {
            term_state.total_term_freq
        } else {
            term_state.doc_freq as i64
        };

        if self.doc_freq > 1 {
            let doc_in_util = self.doc_in_util.get_mut();
            if doc_in_util.is_none() {
                // lazy init (`Lucene104PostingsReader.java:506-510`): `docIn =
                // Lucene104PostingsReader.this.docIn.clone(); docInUtil =
                // VECTORIZATION_PROVIDER.newPostingDecodingUtil(docIn)`. A
                // `null` reader `docIn` dereferenced is the JVM's
                // `NullPointerException`.
                let parent = parent_doc_in.ok_or_else(LuceneError::null_pointer)?;
                let doc_in = parent.read().clone_input()?;
                *doc_in_util = Some(VECTORIZATION_PROVIDER.new_posting_decoding_util(doc_in)?);
            }
            let doc_in_util = doc_in_util
                .as_ref()
                .expect("INVARIANT: doc_in_util was just set");
            Self::prefetch_postings(doc_in_util.r#in.as_ref(), term_state)?;
        }

        let pos_term_start_fp = term_state.pos_start_fp;
        let pay_term_start_fp = term_state.pay_start_fp;
        if let Some(pos_in_util) = self.pos_in_util.as_mut() {
            pos_in_util.r#in.seek(pos_term_start_fp)?;
            if let Some(pay_in_util) = self.pay_in_util.as_mut() {
                pay_in_util.r#in.seek(pay_term_start_fp)?;
            }
        }
        self.level1_pos_end_fp = pos_term_start_fp;
        self.level1_pay_end_fp = pay_term_start_fp;
        self.level0_pos_end_fp = pos_term_start_fp;
        self.level0_pay_end_fp = pay_term_start_fp;
        self.pos_pending_count = 0;
        self.payload_byte_upto = 0;
        // Java tests the term state's own `totalTermFreq` here, not the field
        // it just derived (`Lucene104PostingsReader.java:539-545`).
        if term_state.total_term_freq < BS_I32 as i64 {
            self.last_pos_block_fp = pos_term_start_fp;
        } else if term_state.total_term_freq == BS_I32 as i64 {
            self.last_pos_block_fp = -1;
        } else {
            self.last_pos_block_fp = pos_term_start_fp + term_state.last_pos_block_offset;
        }

        self.level1_block_pos_upto = 0;
        self.level1_block_pay_upto = 0;
        self.level0_block_pos_upto = 0;
        self.level0_block_pay_upto = 0;
        self.pos_buffer_upto = BS_I32;

        self.doc = -1;
        self.prev_doc_id = -1;
        self.doc_count_left = self.doc_freq;
        self.freq_fp.set(-1);
        self.level0_last_doc_id = -1;
        if self.doc_freq < LEVEL1_NUM_DOCS {
            self.level1_last_doc_id = NO_MORE_DOCS;
            if self.doc_freq > 1 {
                if let Some(doc_in) = self.doc_in_util.get_mut() {
                    doc_in.r#in.seek(term_state.doc_start_fp)?;
                }
            }
        } else {
            self.level1_last_doc_id = -1;
            self.level1_doc_end_fp = term_state.doc_start_fp;
        }
        self.level1_doc_count_upto = 0;
        self.doc_buffer_size = BS_I32;
        self.doc_buffer_upto = BS_I32;
        self.pos_doc_buffer_upto = BS_I32;

        Ok(())
    }

    /// Prefetches the start of this term's postings in the `.doc` file.
    ///
    /// Nothing is prefetched when the input already sits at the right offset:
    /// that suggests the caller is streaming the whole inverted index (for
    /// example while merging), and the read-ahead logic does a better job.
    /// Note that this heuristic does not work for terms that have skip data,
    /// since skip data is stored after the last term, but handling every term
    /// with fewer than 256 docs is already a good start. Positions and offsets
    /// are deliberately not prefetched: they are less likely to be needed.
    ///
    /// Equivalent to
    /// `org.apache.lucene.codecs.lucene104.Lucene104PostingsReader#prefetchPostings`.
    fn prefetch_postings(doc_in: &dyn IndexInput, state: &BlockTermState) -> Result<()> {
        // Singletons are inlined in the terms dict, nothing to prefetch.
        debug_assert!(state.doc_freq > 1);
        if doc_in.file_pointer()? != state.doc_start_fp {
            doc_in.prefetch(state.doc_start_fp, 1)?;
        }
        Ok(())
    }

    fn refill_full_block(&mut self) -> Result<()> {
        let doc_in_util = util_of(self.doc_in_util.get_mut())?;
        // Java's `readByte()` is signed (`Lucene104PostingsReader.java:594`): a
        // negative value is the number of longs of a bit-set block.
        let bits_per_value = i32::from(doc_in_util.r#in.read_byte()? as i8);
        if bits_per_value > 0 {
            self.for_util
                .decode(bits_per_value, doc_in_util, &mut self.doc_buffer)?;
            prefix_sum(&mut self.doc_buffer, BS, self.prev_doc_id);
            self.encoding = DeltaEncoding::Packed;
        } else {
            // block is encoded as a bit set
            debug_assert!(self.level0_last_doc_id != NO_MORE_DOCS);
            self.doc_bit_set_base = self.prev_doc_id + 1;
            // PERF: as Java, the block's words are written in place and the
            // set is never cleared (`Lucene104PostingsReader.java:600-612`).
            // The words past the block keep an earlier block's bits; no
            // reader reaches them, since every read stops at
            // `level0_last_doc_id`, the block's last set bit.
            if bits_per_value == 0 {
                // A full 256-doc block: no bitset longs are written; Java's
                // `docBitSet.set(0, BLOCK_SIZE)` writes words 0..4.
                self.doc_bit_set.set_range(0, BS);
                if self.needs_freq {
                    // The cumulative pop counts of the words of the bit set,
                    // written over `docBuffer` as Java's
                    // `docCumulativeWordPopCounts = docBuffer` does
                    // (`Lucene104PostingsReader.java:312, 614-622`).
                    for (i, slot) in self.doc_buffer[..BS / 64].iter_mut().enumerate() {
                        *slot = ((i + 1) * 64) as i32;
                    }
                }
            } else {
                let num_longs = (-bits_per_value) as usize;
                // PERF: Java reads the longs straight into
                // `docBitSet.getBits()` (`Lucene104PostingsReader.java:611`).
                // The set's words are atomics (see `FixedBitSet`), which
                // `read_longs` cannot fill, so the longs pass through a stack
                // array, then one store per word writes words `[0, numLongs)`.
                // PERF: 32 longs hold the set of every block whose deltas take
                // up to 7 bits (`Lucene104PostingsWriter.java:440-444`); an
                // array as long as the word array was a kilobyte cleared per
                // block (rmp #786). A longer set takes several reads.
                let mut words = [0i64; BS * 8 / 64];
                let mut ones = 0;
                let mut start = 0;
                while start < num_longs {
                    let count = words.len().min(num_longs - start);
                    doc_in_util.r#in.read_longs(Some(&mut words), 0, count)?;
                    for (i, &l) in (start..).zip(&words[..count]) {
                        self.doc_bit_set.set_word(i, l as u64);
                        if self.needs_freq {
                            // The cumulative pop counts, over `docBuffer` as in
                            // Java.
                            ones += (l as u64).count_ones() as i32;
                            self.doc_buffer[i] = ones;
                        }
                    }
                    start += count;
                }
                if self.needs_freq {
                    debug_assert_eq!(self.doc_buffer[num_longs - 1], BS_I32);
                    self.doc_buffer[num_longs - 1] = BS_I32;
                }
            }
            self.encoding = DeltaEncoding::Unary;
        }

        if self.index_has_freq {
            if self.needs_freq {
                // Decoded lazily, on the first `freq()` of the block
                // (`Lucene104PostingsReader.java:628-633`).
                self.freq_fp.set(doc_in_util.r#in.file_pointer()?);
            }
            PForUtil::skip(doc_in_util.r#in.as_mut())?;
        }

        self.doc_count_left -= BS_I32;
        self.prev_doc_id = self.doc_buffer[BS - 1];
        self.doc_buffer_upto = 0;
        self.pos_doc_buffer_upto = 0;
        Ok(())
    }

    fn refill_remainder(&mut self) -> Result<()> {
        debug_assert!(self.doc_count_left >= 0 && self.doc_count_left < BS_I32);
        if self.doc_freq == 1 {
            self.doc_buffer[0] = self.singleton_doc_id;
            self.freq_buffer.get_mut()[0] = self.total_term_freq as i32;
            self.doc_buffer[1] = NO_MORE_DOCS;
            self.doc_count_left = 0;
            self.doc_buffer_size = 1;
            debug_assert_eq!(self.freq_fp.get(), -1);
        } else {
            let doc_in_util = util_of(self.doc_in_util.get_mut())?;
            let count = self.doc_count_left as usize;
            // PERF (rmp #691, F22-5-5): see `mapped_input`.
            let mapped = if count >= MAPPED_MIN_TAIL_DOCS {
                mapped_input(doc_in_util)?
            } else {
                None
            };
            match mapped {
                Some(mut doc_in) => {
                    let outcome = read_v_int_block_mapped(
                        &mut doc_in,
                        &mut self.doc_buffer,
                        self.freq_buffer.get_mut(),
                        count,
                        self.index_has_freq,
                        self.needs_freq,
                    );
                    let finished = doc_in.finish();
                    outcome.and(finished)?;
                }
                None => read_v_int_block(
                    doc_in_util.r#in.as_mut(),
                    &mut self.doc_buffer,
                    self.freq_buffer.get_mut(),
                    count,
                    self.index_has_freq,
                    self.needs_freq,
                )?,
            }
            prefix_sum(&mut self.doc_buffer, count, self.prev_doc_id);
            self.doc_buffer[count] = NO_MORE_DOCS;
            self.freq_fp.set(-1);
            self.doc_buffer_size = count as i32;
            self.doc_count_left = 0;
        }
        self.prev_doc_id = self.doc_buffer[BS - 1];
        self.doc_buffer_upto = 0;
        self.pos_doc_buffer_upto = 0;
        self.encoding = DeltaEncoding::Packed;
        debug_assert!(self.doc_buffer[self.doc_buffer_size as usize] == NO_MORE_DOCS);
        Ok(())
    }

    fn refill_docs(&mut self) -> Result<()> {
        debug_assert!(self.doc_count_left >= 0);
        if self.doc_count_left >= BS_I32 {
            self.refill_full_block()
        } else {
            self.refill_remainder()
        }
    }

    fn skip_level1_to(&mut self, target: i32) -> Result<()> {
        loop {
            self.prev_doc_id = self.level1_last_doc_id;
            self.level0_last_doc_id = self.level1_last_doc_id;
            if let Some(doc_in) = self.doc_in_util.get_mut() {
                doc_in.r#in.seek(self.level1_doc_end_fp)?;
            }
            self.level0_pos_end_fp = self.level1_pos_end_fp;
            self.level0_block_pos_upto = self.level1_block_pos_upto;
            self.level0_pay_end_fp = self.level1_pay_end_fp;
            self.level0_block_pay_upto = self.level1_block_pay_upto;
            self.doc_count_left = self.doc_freq - self.level1_doc_count_upto;
            self.level1_doc_count_upto += LEVEL1_NUM_DOCS;

            if self.doc_count_left < LEVEL1_NUM_DOCS {
                self.level1_last_doc_id = NO_MORE_DOCS;
                break;
            }

            let doc_in = input_of(self.doc_in_util.get_mut())?;
            self.level1_last_doc_id += doc_in.read_v_int()?;
            let delta = doc_in.read_v_long()?;
            self.level1_doc_end_fp = delta + doc_in.file_pointer()?;

            if self.index_has_freq {
                let skip1_end_fp = doc_in.read_short()? as i64 + doc_in.file_pointer()?;
                let num_impact_bytes = doc_in.read_short()? as usize;
                if self.needs_impacts && self.level1_last_doc_id >= target {
                    doc_in.read_bytes(
                        Some(&mut self.impacts.level1_serialized_impacts),
                        0,
                        num_impact_bytes,
                    )?;
                    self.impacts.level1_serialized_impacts_length = num_impact_bytes;
                } else {
                    doc_in.skip_bytes(num_impact_bytes as i64)?;
                }
                if self.index_has_pos {
                    self.level1_pos_end_fp += doc_in.read_v_long()?;
                    self.level1_block_pos_upto = doc_in.read_byte()? as i32;
                    if self.index_has_offsets_or_payloads {
                        self.level1_pay_end_fp += doc_in.read_v_long()?;
                        self.level1_block_pay_upto = doc_in.read_v_int()?;
                    }
                }
                debug_assert_eq!(doc_in.file_pointer()?, skip1_end_fp);
            }

            if self.level1_last_doc_id >= target {
                break;
            }
        }
        Ok(())
    }

    fn do_move_to_next_level0_block(&mut self) -> Result<()> {
        debug_assert_eq!(self.doc, self.level0_last_doc_id);
        if self.pos_in_util.is_some() {
            if self.level0_pos_end_fp >= input_of(&mut self.pos_in_util)?.file_pointer()? {
                input_of(&mut self.pos_in_util)?.seek(self.level0_pos_end_fp)?;
                self.pos_pending_count = self.level0_block_pos_upto;
                if self.pay_in_util.is_some() {
                    debug_assert!(
                        self.level0_pay_end_fp
                            >= input_of(&mut self.pay_in_util)?.file_pointer()?
                    );
                    input_of(&mut self.pay_in_util)?.seek(self.level0_pay_end_fp)?;
                    self.payload_byte_upto = self.level0_block_pay_upto;
                }
                self.pos_buffer_upto = BS_I32;
            } else {
                debug_assert_eq!(self.freq_fp.get(), -1);
                self.pos_pending_count += sum_over_range(
                    self.freq_buffer.get_mut(),
                    self.pos_doc_buffer_upto as usize,
                    BS,
                );
            }
        }

        if self.doc_count_left >= BS_I32 {
            // PERF (rmp #691, F22-5-5): the level-0 skip entry is read through
            // the mapped bytes of `docIn` when it has them (see
            // `mapped_input`). The decoder is lent out of `self` for the
            // reads, which write the other fields.
            let mut doc_in_util = self
                .doc_in_util
                .get_mut()
                .take()
                .ok_or_else(LuceneError::null_pointer)?;
            let outcome = match mapped_input(&mut doc_in_util) {
                Ok(Some(mut doc_in)) => {
                    let outcome = self.read_level0_skip_entry(&mut doc_in);
                    let finished = doc_in.finish();
                    outcome.and(finished)
                }
                Ok(None) => self.read_level0_skip_entry(doc_in_util.r#in.as_mut()),
                Err(error) => Err(error),
            };
            *self.doc_in_util.get_mut() = Some(doc_in_util);
            outcome?;
            self.refill_full_block()
        } else {
            self.level0_last_doc_id = NO_MORE_DOCS;
            self.refill_remainder()
        }
    }

    /// The level-0 skip entry `doMoveToNextLevel0Block` reads from `docIn`
    /// (`Lucene104PostingsReader.java:743-777`), over any input. Out of line:
    /// one call per level-0 block, each read inside it static for the mapped
    /// input.
    #[inline(never)]
    fn read_level0_skip_entry<I: PositionedInput + ?Sized>(
        &mut self,
        doc_in: &mut I,
    ) -> Result<()> {
        doc_in.read_v_long()?; // level0NumBytes
        let doc_delta = read_v_int15(doc_in)?;
        self.level0_last_doc_id += doc_delta;
        let block_length = read_v_long15(doc_in)?;
        self.level0_doc_end_fp = doc_in.position()? + block_length;

        if self.index_has_freq {
            let num_impact_bytes = doc_in.read_v_int()? as usize;
            if self.needs_impacts {
                doc_in.read_bytes(
                    Some(&mut self.impacts.level0_serialized_impacts),
                    0,
                    num_impact_bytes,
                )?;
                self.impacts.level0_serialized_impacts_length = num_impact_bytes;
            } else {
                doc_in.skip_bytes(num_impact_bytes as i64)?;
            }

            if self.index_has_pos {
                self.level0_pos_end_fp += doc_in.read_v_long()?;
                self.level0_block_pos_upto = doc_in.read_byte()? as i32;
                if self.index_has_offsets_or_payloads {
                    self.level0_pay_end_fp += doc_in.read_v_long()?;
                    self.level0_block_pay_upto = doc_in.read_v_int()?;
                }
            }
        }
        Ok(())
    }

    fn move_to_next_level0_block(&mut self) -> Result<()> {
        if self.doc == self.level1_last_doc_id {
            self.skip_level1_to(self.doc + 1)?;
        }
        self.prev_doc_id = self.level0_last_doc_id;

        if self.needs_docs_and_freqs_only && self.doc_count_left >= BS_I32 {
            // Optimize the common path for exhaustive evaluation
            // (`Lucene104PostingsReader.java:780-786`): skip the rest of the
            // level-0 skip data in one seek.
            let doc_delta = {
                let doc_in_util = util_of(self.doc_in_util.get_mut())?;
                // PERF (rmp #691, F22-5-5): see `mapped_input`.
                let (doc_delta, level0_end) = match mapped_input(doc_in_util)? {
                    Some(mut doc_in) => {
                        let level0_num_bytes = doc_in.read_v_long()?;
                        let level0_end = doc_in.file_pointer()? + level0_num_bytes;
                        (read_v_int15(&mut doc_in)?, level0_end)
                    }
                    None => {
                        let doc_in = doc_in_util.r#in.as_mut();
                        let level0_num_bytes = doc_in.read_v_long()?;
                        let level0_end = doc_in.file_pointer()? + level0_num_bytes;
                        (read_v_int15(doc_in)?, level0_end)
                    }
                };
                doc_in_util.r#in.seek(level0_end)?;
                doc_delta
            };
            self.level0_last_doc_id += doc_delta;
            self.refill_full_block()
        } else {
            self.do_move_to_next_level0_block()
        }
    }

    /// Reads the position and payload file pointers of the next level-0 block.
    ///
    /// Equivalent to `readLevel0PosData()` (`Lucene104PostingsReader.java:792-799`).
    /// The skip data is interleaved with the doc blocks, so every field is
    /// read from the **doc** file; the positions and payloads files are only
    /// seeked to afterwards, by [`seek_pos_data`](Self::seek_pos_data).
    fn read_level0_pos_data(&mut self) -> Result<()> {
        let index_has_offsets_or_payloads = self.index_has_offsets_or_payloads;
        let doc_in = input_of(self.doc_in_util.get_mut())?;
        let pos_delta = doc_in.read_v_long()?;
        let block_pos_upto = i32::from(doc_in.read_byte()?);
        let pay = if index_has_offsets_or_payloads {
            Some((doc_in.read_v_long()?, doc_in.read_v_int()?))
        } else {
            None
        };
        self.level0_pos_end_fp += pos_delta;
        self.level0_block_pos_upto = block_pos_upto;
        if let Some((pay_delta, block_pay_upto)) = pay {
            self.level0_pay_end_fp += pay_delta;
            self.level0_block_pay_upto = block_pay_upto;
        }
        Ok(())
    }

    fn seek_pos_data(
        &mut self,
        pos_fp: i64,
        pos_upto: i32,
        pay_fp: i64,
        pay_upto: i32,
    ) -> Result<()> {
        if pos_fp >= input_of(&mut self.pos_in_util)?.file_pointer()? {
            input_of(&mut self.pos_in_util)?.seek(pos_fp)?;
            self.pos_pending_count = pos_upto;
            if self.pay_in_util.is_some() {
                // needs payloads or offsets
                debug_assert!(
                    self.level0_pay_end_fp >= input_of(&mut self.pay_in_util)?.file_pointer()?
                );
                input_of(&mut self.pay_in_util)?.seek(pay_fp)?;
                self.payload_byte_upto = pay_upto;
            }
            self.pos_buffer_upto = BS_I32;
        } else {
            self.pos_pending_count += sum_over_range(
                self.freq_buffer.get_mut(),
                self.pos_doc_buffer_upto as usize,
                BS,
            );
        }
        Ok(())
    }

    fn skip_level0_to(&mut self, target: i32) -> Result<()> {
        let mut pos_fp: i64;
        let mut pos_upto: i32;
        let mut pay_fp: i64;
        let mut pay_upto: i32;

        loop {
            self.prev_doc_id = self.level0_last_doc_id;
            pos_fp = self.level0_pos_end_fp;
            pos_upto = self.level0_block_pos_upto;
            pay_fp = self.level0_pay_end_fp;
            pay_upto = self.level0_block_pay_upto;

            if self.doc_count_left >= BS_I32 {
                let doc_in = input_of(self.doc_in_util.get_mut())?;
                let num_skip_bytes = doc_in.read_v_long()?;
                let skip0_end = doc_in.file_pointer()? + num_skip_bytes;
                let doc_delta = read_v_int15(doc_in)?;
                self.level0_last_doc_id += doc_delta;
                let found = target <= self.level0_last_doc_id;
                let block_length = read_v_long15(doc_in)?;
                self.level0_doc_end_fp = doc_in.file_pointer()? + block_length;

                if self.index_has_freq {
                    if !found && !self.needs_pos {
                        doc_in.seek(skip0_end)?;
                    } else {
                        let num_impact_bytes = doc_in.read_v_int()? as usize;
                        if self.needs_impacts && found {
                            doc_in.read_bytes(
                                Some(&mut self.impacts.level0_serialized_impacts),
                                0,
                                num_impact_bytes,
                            )?;
                            self.impacts.level0_serialized_impacts_length = num_impact_bytes;
                        } else {
                            doc_in.skip_bytes(num_impact_bytes as i64)?;
                        }

                        if self.needs_pos {
                            self.read_level0_pos_data()?;
                        } else {
                            doc_in.seek(skip0_end)?;
                        }
                    }
                }

                if found {
                    break;
                }

                input_of(self.doc_in_util.get_mut())?.seek(self.level0_doc_end_fp)?;
                self.doc_count_left -= BS_I32;
            } else {
                self.level0_last_doc_id = NO_MORE_DOCS;
                break;
            }
        }

        if self.pos_in_util.is_some() {
            self.seek_pos_data(pos_fp, pos_upto, pay_fp, pay_upto)?;
        }
        Ok(())
    }

    fn do_advance_shallow(&mut self, target: i32) -> Result<()> {
        if target > self.level1_last_doc_id {
            self.skip_level1_to(target)?;
        } else if self.needs_refilling {
            if let Some(doc_in) = self.doc_in_util.get_mut() {
                doc_in.r#in.seek(self.level0_doc_end_fp)?;
            }
            self.doc_count_left -= BS_I32;
        }
        self.skip_level0_to(target)
    }

    #[inline(never)]
    fn skip_positions(&mut self, freq: i32) -> Result<()> {
        let mut to_skip = self.pos_pending_count - freq;
        let left_in_block = BS_I32 - self.pos_buffer_upto;
        if to_skip < left_in_block {
            let end = (self.pos_buffer_upto + to_skip) as usize;
            if self.needs_payloads {
                self.payload_byte_upto += sum_over_range(
                    &self.payload_length_buffer.as_ref().unwrap()[..],
                    self.pos_buffer_upto as usize,
                    end,
                );
            }
            self.pos_buffer_upto = end as i32;
        } else {
            to_skip -= left_in_block;
            let pos_in = input_of(&mut self.pos_in_util)?;
            // `if (payIn != null)` (`Lucene104PostingsReader.java:1153`): the
            // payloads file is only open when offsets or payloads are
            // requested, which a field that indexes them need not be.
            let mut pay_in = if self.pay_in_util.is_some() {
                Some(input_of(&mut self.pay_in_util)?)
            } else {
                None
            };
            while to_skip >= BS_I32 {
                debug_assert_ne!(pos_in.file_pointer()?, self.last_pos_block_fp);
                PForUtil::skip(pos_in)?;

                if let Some(pay_in) = pay_in.as_mut() {
                    let pay_in: &mut dyn IndexInput = &mut **pay_in;
                    if self.index_has_payloads {
                        PForUtil::skip(pay_in)?;
                        let num_bytes = pay_in.read_v_int()?;
                        pay_in.seek(pay_in.file_pointer()? + num_bytes as i64)?;
                    }
                    if self.index_has_offsets {
                        PForUtil::skip(pay_in)?;
                        PForUtil::skip(pay_in)?;
                    }
                }
                to_skip -= BS_I32;
            }
            self.refill_positions()?;
            if self.needs_payloads {
                self.payload_byte_upto = sum_over_range(
                    &self.payload_length_buffer.as_ref().unwrap()[..],
                    0,
                    to_skip as usize,
                );
            }
            self.pos_buffer_upto = to_skip;
        }
        Ok(())
    }

    /// `refillLastPositionBlock()`; `fp` is `posIn.getFilePointer()`, which
    /// [`refill_positions`](Self::refill_positions) has just read.
    fn refill_last_position_block(&mut self, fp: i64) -> Result<()> {
        let count = (self.total_term_freq % BS_I32 as i64) as usize;
        self.payload_byte_upto = 0;
        // PERF (rmp #691, F22-5-5): the tail is read through the mapped bytes
        // of `posIn` when it has them (see `mapped_input`). The decoder is
        // lent out of `self` for the loop, which writes the other fields.
        let mut pos_in_util = self
            .pos_in_util
            .take()
            .ok_or_else(LuceneError::null_pointer)?;
        let mapped = if count >= MAPPED_MIN_TAIL_POSITIONS {
            mapped_input_at(&mut pos_in_util, fp)
        } else {
            None
        };
        let outcome = match mapped {
            Some(mut pos_in) => {
                let outcome = self.read_last_position_block(&mut pos_in, count);
                let finished = pos_in.finish();
                outcome.and(finished)
            }
            None => self.read_last_position_block(pos_in_util.r#in.as_mut(), count),
        };
        self.pos_in_util = Some(pos_in_util);
        outcome?;
        self.payload_byte_upto = 0;
        Ok(())
    }

    /// The loop of `refillLastPositionBlock`
    /// (`Lucene104PostingsReader.java:1178-1215`) over `posIn`. Out of line:
    /// one call per tail block, each read inside it static for the mapped
    /// input.
    #[inline(never)]
    fn read_last_position_block<I: DataInput + ?Sized>(
        &mut self,
        pos_in: &mut I,
        count: usize,
    ) -> Result<()> {
        let mut payload_length = 0i32;
        let mut offset_length = 0i32;
        for i in 0..count {
            let code = pos_in.read_v_int()?;
            if self.index_has_payloads {
                if (code & 1) != 0 {
                    payload_length = pos_in.read_v_int()?;
                }
                if let Some(ref mut payload_length_buffer) = self.payload_length_buffer {
                    payload_length_buffer[i] = payload_length;
                    // `code >>> 1` (`Lucene104PostingsReader.java:1191`).
                    self.pos_delta_buffer.as_mut().unwrap()[i] = ((code as u32) >> 1) as i32;
                    if payload_length != 0 {
                        let needed = self.payload_byte_upto as usize + payload_length as usize;
                        if needed > self.payload_bytes.len() {
                            self.payload_bytes
                                .resize(needed.max(self.payload_bytes.len() * 2).max(128), 0);
                        }
                        pos_in.read_bytes(
                            Some(&mut self.payload_bytes),
                            self.payload_byte_upto as usize,
                            payload_length as usize,
                        )?;
                        self.payload_byte_upto += payload_length;
                    }
                } else {
                    pos_in.skip_bytes(payload_length as i64)?;
                }
            } else {
                self.pos_delta_buffer.as_mut().unwrap()[i] = code;
            }

            if self.index_has_offsets {
                let delta_code = pos_in.read_v_int()?;
                if (delta_code & 1) != 0 {
                    offset_length = pos_in.read_v_int()?;
                }
                if let Some(ref mut offset_start_delta_buffer) = self.offset_start_delta_buffer {
                    // `deltaCode >>> 1` (`Lucene104PostingsReader.java:1212`): a
                    // delta past 2^30 was written as a negative `deltaCode`.
                    offset_start_delta_buffer[i] = ((delta_code as u32) >> 1) as i32;
                    self.offset_length_buffer.as_mut().unwrap()[i] = offset_length;
                }
            }
        }
        Ok(())
    }

    fn refill_offsets_or_payloads(&mut self) -> Result<()> {
        if self.index_has_payloads {
            if self.needs_payloads {
                self.pfor_util.as_mut().unwrap().decode(
                    util_of(&mut self.pay_in_util)?,
                    self.payload_length_buffer.as_mut().unwrap(),
                )?;
                let pay_in = input_of(&mut self.pay_in_util)?;
                let num_bytes = pay_in.read_v_int()? as usize;
                if num_bytes > self.payload_bytes.len() {
                    self.payload_bytes.resize(num_bytes, 0);
                }
                pay_in.read_bytes(Some(&mut self.payload_bytes), 0, num_bytes)?;
            } else if self.pay_in_util.is_some() {
                // Needs offsets: skip the payload lengths and bytes
                // (`Lucene104PostingsReader.java:1230-1235`).
                let pay_in = input_of(&mut self.pay_in_util)?;
                PForUtil::skip(pay_in)?;
                let num_bytes = pay_in.read_v_int()?;
                pay_in.seek(pay_in.file_pointer()? + num_bytes as i64)?;
            }
            self.payload_byte_upto = 0;
        }

        if self.index_has_offsets {
            if self.needs_offsets {
                let pay_in_util = util_of(&mut self.pay_in_util)?;
                let pfor_util = self.pfor_util.as_mut().unwrap();
                pfor_util.decode(
                    pay_in_util,
                    self.offset_start_delta_buffer.as_mut().unwrap(),
                )?;
                pfor_util.decode(pay_in_util, self.offset_length_buffer.as_mut().unwrap())?;
            } else if self.pay_in_util.is_some() {
                // Needs payloads: skip the offset starts and lengths
                // (`Lucene104PostingsReader.java:1244-1248`).
                let pay_in = input_of(&mut self.pay_in_util)?;
                PForUtil::skip(pay_in)?;
                PForUtil::skip(pay_in)?;
            }
        }
        Ok(())
    }

    fn refill_positions(&mut self) -> Result<()> {
        let fp = input_of(&mut self.pos_in_util)?.file_pointer()?;
        if fp == self.last_pos_block_fp {
            self.refill_last_position_block(fp)
        } else {
            self.pfor_util.as_mut().unwrap().decode(
                util_of(&mut self.pos_in_util)?,
                self.pos_delta_buffer.as_mut().unwrap(),
            )?;

            if self.index_has_offsets_or_payloads {
                self.refill_offsets_or_payloads()?;
            }
            Ok(())
        }
    }

    /// The `ArrayIndexOutOfBoundsException` of `freqBuffer[docBufferUpto - 1]`,
    /// out of line of [`PostingsEnum::freq`].
    #[cold]
    #[inline(never)]
    fn freq_out_of_bounds(upto: i32) -> LuceneError {
        LuceneError::unchecked(
            "java.lang.ArrayIndexOutOfBoundsException",
            format!(
                "Index {} out of bounds for length {BS}",
                upto.wrapping_sub(1)
            ),
        )
    }

    #[inline(always)]
    fn accumulate_pending_positions(&mut self) -> Result<()> {
        // Trigger the lazy decoding of the frequencies.
        let freq = self.freq_exclusive()?;
        // Java adds the frequencies up to the current document's to the pending
        // count, and skips the count's excess over that last one. PERF: the
        // excess is added up alone, which is nothing for a document that
        // follows the previous one read.
        let freqs = &self.freq_buffer.get_mut()
            [self.pos_doc_buffer_upto as usize..self.doc_buffer_upto as usize - 1];
        let mut to_skip = self.pos_pending_count;
        for &skipped in freqs {
            to_skip += skipped;
        }
        self.pos_pending_count = to_skip + freq;
        self.pos_doc_buffer_upto = self.doc_buffer_upto;

        debug_assert!(self.pos_pending_count > 0);

        if to_skip > 0 {
            if to_skip < BS_I32 - self.pos_buffer_upto && !self.needs_payloads {
                // The first branch of `skipPositions`.
                self.pos_buffer_upto += to_skip;
            } else {
                self.skip_positions(freq)?;
            }
            self.pos_pending_count = freq;
        }
        Ok(())
    }

    /// [`freq`](PostingsEnum::freq) for a caller that has the enum to itself,
    /// so the frequencies need no borrow check.
    #[inline(always)]
    pub(crate) fn freq_exclusive(&mut self) -> Result<i32> {
        let freq_fp = self.freq_fp.get();
        if freq_fp != -1 {
            self.decode_pending_freqs(freq_fp)?;
        }
        let upto = self.doc_buffer_upto;
        match self
            .freq_buffer
            .get_mut()
            .get(upto.wrapping_sub(1) as usize)
        {
            Some(&freq) => Ok(freq),
            None => Err(Self::freq_out_of_bounds(upto)),
        }
    }

    /// `docIn.seek(freqFP); pforUtil.decode(docInUtil, freqBuffer); freqFP =
    /// -1` (`Lucene104PostingsReader.java:585-587`), the lazy decode of a full
    /// block's frequencies [`PostingsEnum::freq`] does on its first call.
    #[inline(never)]
    fn decode_pending_freqs(&self, freq_fp: i64) -> Result<()> {
        let mut doc_in_util = self.doc_in_util.borrow_mut();
        let doc_in_util = doc_in_util.as_mut().ok_or_else(LuceneError::null_pointer)?;
        doc_in_util.r#in.seek(freq_fp)?;
        PForUtil::new().decode(doc_in_util, &mut self.freq_buffer.borrow_mut())?;
        self.freq_fp.set(-1);
        Ok(())
    }

    /// The body of `BlockPostingsEnum.nextPosition()`
    /// (`Lucene104PostingsReader.java`) once positions are needed: the
    /// out-of-line part of [`PostingsEnum::next_position`] for this enum.
    #[inline(never)]
    fn next_position_slow(&mut self) -> Result<i32> {
        self.next_position_inlined()
    }

    /// The body of `nextPosition()` for an enum that needs positions, forced
    /// inline into the phrase loop that calls it per position through the
    /// concrete type (`PhrasePostings::next_position`), as Java's JIT inlines
    /// the monomorphic call; the block refill stays out of line.
    #[inline(always)]
    pub(crate) fn next_position_inlined(&mut self) -> Result<i32> {
        if !self.needs_pos {
            return Ok(-1);
        }
        debug_assert!(self.pos_doc_buffer_upto <= self.doc_buffer_upto);
        if self.pos_doc_buffer_upto != self.doc_buffer_upto {
            self.accumulate_pending_positions()?;
            self.position = 0;
            self.last_start_offset = 0;
        }

        if self.pos_buffer_upto == BS_I32 {
            self.refill_positions()?;
            self.pos_buffer_upto = 0;
        }
        self.position += self.pos_delta_buffer.as_ref().unwrap()[self.pos_buffer_upto as usize];

        if self.needs_offsets_or_payloads {
            self.accumulate_payload_and_offsets();
        }

        self.pos_buffer_upto += 1;
        self.pos_pending_count -= 1;
        Ok(self.position)
    }

    // PERF: the common step (positions of the current document already
    // pending, the block not exhausted, no offsets or payloads) is a few
    // field updates; it is kept small and inlinable, and the rest is out of
    // line in `next_position_slow`, as the JIT inlines only the hot path of
    // Java's `nextPosition()` (rmp #681). Same steps, same results.
    #[inline(always)]
    pub(crate) fn next_position_in_doc(&mut self) -> Result<i32> {
        if !self.needs_pos {
            return Ok(-1);
        }
        if self.pos_doc_buffer_upto != self.doc_buffer_upto
            || self.pos_buffer_upto == BS_I32
            || self.needs_offsets_or_payloads
        {
            return self.next_position_slow();
        }
        let deltas = self
            .pos_delta_buffer
            .as_deref()
            .expect("INVARIANT: an enum that needs positions has a position buffer");
        self.position += deltas[self.pos_buffer_upto as usize];
        self.pos_buffer_upto += 1;
        self.pos_pending_count -= 1;
        Ok(self.position)
    }

    /// Calls `nextPosition()` until it returns a position at or above `target`,
    /// at least once and at most `max_calls` times: the loop of
    /// `ExactPhraseMatcher.advancePosition` (`ExactPhraseMatcher.java:141-152`).
    /// Returns the last position and the number of calls.
    ///
    /// PERF: the first call of a document accumulates its pending positions;
    /// the calls after it add up buffered deltas, in locals.
    #[inline(always)]
    pub(crate) fn advance_position(&mut self, target: i32, max_calls: u32) -> Result<(i32, u32)> {
        debug_assert!(max_calls > 0);
        let mut calls = 0;
        loop {
            let mut position = self.next_position_inlined()?;
            calls += 1;
            if position >= target || calls == max_calls {
                return Ok((position, calls));
            }
            if !self.needs_pos || self.needs_offsets_or_payloads {
                continue;
            }
            let deltas = self
                .pos_delta_buffer
                .as_deref()
                .expect("INVARIANT: an enum that needs positions has a position buffer");
            let mut read = 0;
            for &delta in &deltas[self.pos_buffer_upto as usize..] {
                position += delta;
                read += 1;
                if position >= target || calls + read == max_calls {
                    break;
                }
            }
            self.position = position;
            self.pos_buffer_upto += read as i32;
            self.pos_pending_count -= read as i32;
            calls += read;
            if position >= target || calls == max_calls {
                return Ok((position, calls));
            }
        }
    }

    fn accumulate_payload_and_offsets(&mut self) {
        if self.needs_payloads {
            self.payload_length =
                self.payload_length_buffer.as_ref().unwrap()[self.pos_buffer_upto as usize];
            self.payload_offset = self.payload_byte_upto;
            self.payload_byte_upto += self.payload_length;
        }

        if self.needs_offsets {
            self.start_offset = self.last_start_offset
                + self.offset_start_delta_buffer.as_ref().unwrap()[self.pos_buffer_upto as usize];
            self.end_offset = self.start_offset
                + self.offset_length_buffer.as_ref().unwrap()[self.pos_buffer_upto as usize];
            self.last_start_offset = self.start_offset;
        }
    }
}

impl BlockPostingsEnum {
    /// Equivalent to `BlockPostingsEnum.computeBufferEndBoundary(int)`
    /// (`Lucene104PostingsReader.java:1082-1090`): the index of the first
    /// buffered doc at or above `up_to`.
    fn compute_buffer_end_boundary(&self, up_to: i32) -> usize {
        let size = self.doc_buffer_size as usize;
        if size != 0 && self.doc_buffer[size - 1] < up_to {
            // All docs in the buffer are under upTo
            size
        } else {
            // Find the index of the first doc that is greater than or equal to upTo
            find_next_geq(&self.doc_buffer, up_to, self.doc_buffer_upto as usize, size)
        }
    }
}

impl BlockPostingsEnum {
    /// The block-boundary branch of `nextDoc`
    /// (`Lucene104PostingsReader.java:901-908`), out of line.
    /// The body of `nextDoc` (`Lucene104PostingsReader.java:900-923`),
    /// forced inline into the one loop that calls it per document through
    /// the concrete type (`TermScorer::next_doc_in_window`), as Java's JIT
    /// inlines the monomorphic call; the block refill stays out of line.
    /// Other callers keep `next_doc`, whose own inlining is left to the
    /// compiler (forcing it everywhere cost the phrase matchers 3 % cycles).
    #[inline(always)]
    pub(crate) fn next_doc_inlined(&mut self) -> Result<i32> {
        if self.doc == self.level0_last_doc_id || self.needs_refilling {
            self.next_doc_refill()?;
        }

        match self.encoding {
            DeltaEncoding::Packed => {
                self.doc = self.doc_buffer[self.doc_buffer_upto as usize];
            }
            DeltaEncoding::Unary => {
                // Java only asserts that the bit set has a next document
                // (`Lucene104PostingsReader.java:916`); without assertions it
                // adds `NO_MORE_DOCS` to the base, as here.
                let next =
                    next_set_bit_unbounded(&self.doc_bit_set, self.doc - self.doc_bit_set_base + 1);
                debug_assert!(next.is_some());
                let next = next.unwrap_or(NO_MORE_DOCS);
                self.doc = self.doc_bit_set_base.wrapping_add(next);
            }
        }

        self.doc_buffer_upto += 1;
        Ok(self.doc)
    }

    #[cold]
    #[inline(never)]
    fn next_doc_refill(&mut self) -> Result<()> {
        if self.needs_refilling {
            self.refill_docs()?;
            self.needs_refilling = false;
        } else {
            self.move_to_next_level0_block()?;
        }
        Ok(())
    }

    /// The block-boundary branch of `advance`
    /// (`Lucene104PostingsReader.java:927-934`), out of line.
    #[cold]
    #[inline(never)]
    fn advance_refill(&mut self, target: i32) -> Result<()> {
        if target > self.level0_last_doc_id {
            self.do_advance_shallow(target)?;
        }
        self.refill_docs()?;
        self.needs_refilling = false;
        Ok(())
    }

    /// The body of `advance` (`Lucene104PostingsReader.java:926-968`),
    /// forced inline into the conjunction loop that calls it per document
    /// through the concrete type (`TermScorer::advance_static`), as Java's
    /// JIT inlines the monomorphic call; the block refill stays out of line
    /// (`advance_refill`). Other callers go through
    /// [`DocIdSetIterator::advance`], which calls this.
    #[inline(always)]
    pub(crate) fn advance_inlined(&mut self, target: i32) -> Result<i32> {
        if target > self.level0_last_doc_id || self.needs_refilling {
            self.advance_refill(target)?;
        }

        match self.encoding {
            DeltaEncoding::Packed => self.advance_packed(target),
            DeltaEncoding::Unary => self.advance_unary(target),
        }

        Ok(self.doc)
    }

    /// [`advance_inlined`](Self::advance_inlined) for a loop that advances
    /// several enums to one target.
    ///
    /// PERF: the search of a packed block stays out of line. Compiled into such
    /// a loop, the vector of eight copies of the target is built before the
    /// loop, and stored and loaded around the calls in it, whether an enum
    /// needs it or not.
    #[inline(always)]
    pub(crate) fn advance_among(&mut self, target: i32) -> Result<i32> {
        #[inline(never)]
        fn advance_packed(postings: &mut BlockPostingsEnum, target: i32) {
            postings.advance_packed(target);
        }

        if target > self.level0_last_doc_id || self.needs_refilling {
            self.advance_refill(target)?;
        }
        match self.encoding {
            DeltaEncoding::Packed => advance_packed(self, target),
            DeltaEncoding::Unary => self.advance_unary(target),
        }
        Ok(self.doc)
    }

    #[inline(always)]
    fn advance_packed(&mut self, target: i32) {
        let next = find_next_geq(
            &self.doc_buffer,
            target,
            self.doc_buffer_upto as usize,
            self.doc_buffer_size as usize,
        );
        self.doc = self.doc_buffer[next];
        self.doc_buffer_upto = next as i32 + 1;
    }

    #[inline(always)]
    fn advance_unary(&mut self, target: i32) {
        // Java only asserts this (`Lucene104PostingsReader.java:946`).
        let next = next_set_bit_and_word(&self.doc_bit_set, target - self.doc_bit_set_base);
        debug_assert!(next.is_some());
        let (next, word) = next.unwrap_or((NO_MORE_DOCS, 0));
        self.doc = self.doc_bit_set_base.wrapping_add(next);
        if self.needs_freq {
            // Take the cumulative pop count for the given word, held in
            // `docBuffer`, and subtract the bits on the left of the
            // current doc.
            self.doc_buffer_upto =
                1 + self.doc_buffer[(next >> 6) as usize] - word.count_ones() as i32;
        } else {
            self.doc_buffer_upto = 1;
        }
    }
}

impl DocIdSetIterator for BlockPostingsEnum {
    /// The class identity `ScorerUtil.likelyImpactsEnum` compares with
    /// `Lucene104PostingsFormat.getImpactsEnumImpl()` (`ScorerUtil.java:70`).
    fn disi_as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn doc_id(&self) -> i32 {
        self.doc
    }

    #[inline]
    fn next_doc(&mut self) -> Result<i32> {
        self.next_doc_inlined()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.advance_inlined(target)
    }

    fn cost(&self) -> i64 {
        self.doc_freq as i64
    }

    /// Equivalent to `BlockPostingsEnum.intoBitSet(int, FixedBitSet, int)`
    /// (`Lucene104PostingsReader.java:970-1033`): the current doc, then whole
    /// blocks at a time, the docs of a packed block through the buffer, those
    /// of a unary block by `FixedBitSet.orRange`; the enum is left on the
    /// first doc at or above `up_to`.
    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        if self.doc >= up_to {
            return Ok(());
        }

        // Handle the current doc separately, it may be on the previous docBuffer.
        bit_set.set((self.doc - offset) as usize);

        loop {
            if self.doc == self.level0_last_doc_id {
                // refill
                self.move_to_next_level0_block()?;
            }

            match self.encoding {
                DeltaEncoding::Packed => {
                    let start = self.doc_buffer_upto as usize;
                    let end = self.compute_buffer_end_boundary(up_to);
                    if end != 0 {
                        self.buffer_into_bit_set(start, end, bit_set, offset);
                        self.doc = self.doc_buffer[end - 1];
                    }
                    self.doc_buffer_upto = end as i32;
                    if end != BS {
                        // Either the block is a tail block, or the block did not fully match,
                        // we're done.
                        self.next_doc()?;
                        debug_assert!(self.doc >= up_to);
                        return Ok(());
                    }
                }
                DeltaEncoding::Unary => {
                    let source_from = if self.doc_buffer_upto == 0 {
                        // start from beginning
                        0
                    } else {
                        // start after the current doc
                        self.doc - self.doc_bit_set_base + 1
                    };

                    let dest_from = self.doc_bit_set_base - offset + source_from;

                    debug_assert!(self.level0_last_doc_id != NO_MORE_DOCS);
                    let source_to = up_to.min(self.level0_last_doc_id + 1) - self.doc_bit_set_base;

                    if source_to > source_from {
                        FixedBitSet::or_range(
                            &self.doc_bit_set,
                            source_from as usize,
                            bit_set,
                            dest_from as usize,
                            (source_to - source_from) as usize,
                        );
                    }
                    if self.doc_bit_set_base + source_to <= self.level0_last_doc_id {
                        // We stopped before the end of the current bit set, which means that
                        // we're done. Set the current doc before returning.
                        self.advance(self.doc_bit_set_base + source_to)?;
                        return Ok(());
                    }
                    self.doc = self.level0_last_doc_id;
                    self.doc_buffer_upto = BS as i32;
                }
            }
        }
    }

    /// Equivalent to `BlockPostingsEnum.docIDRunEnd()`
    /// (`Lucene104PostingsReader.java:1101-1128`): in a dense unary block,
    /// the end of the level-1 block when that is dense too, else of the
    /// level-0 block; otherwise `DocIdSetIterator.docIDRunEnd()`.
    fn doc_id_run_end(&mut self) -> Result<i32> {
        if self.encoding == DeltaEncoding::Unary {
            // Note: this assumes that BLOCK_SIZE == 256, this bit of the code would need to be
            // changed if the block size was changed.
            debug_assert_eq!(BS as i64, 4 * 64);
            let bits = self.doc_bit_set.get_bits();
            let level0_is_dense =
                (0..4).all(|i| bits[i].load(std::sync::atomic::Ordering::Relaxed) == u64::MAX);
            if level0_is_dense {
                let level0_doc_count_upto = self.doc_freq - self.doc_count_left;
                let level1_is_dense = self.level1_last_doc_id - self.level0_last_doc_id
                    == self.level1_doc_count_upto - level0_doc_count_upto;
                if level1_is_dense {
                    return Ok(self.level1_last_doc_id + 1);
                }
                return Ok(self.level0_last_doc_id + 1);
            }
        }

        debug_assert!(self.doc != NO_MORE_DOCS);
        Ok(self.doc + 1)
    }
}

impl BlockPostingsEnum {
    /// `PostingsEnum.nextPostings(int, DocAndFloatFeatureBuffer)`
    /// (`PostingsEnum.java:134-144`), which `nextPostings` falls back to when
    /// the frequencies are not needed: up to 16 documents, each with `freq()`
    /// and `nextDoc()`.
    fn next_postings_without_freqs(
        &mut self,
        up_to: i32,
        buffer: &mut crate::index::postings_enum::DocAndFloatFeatureBuffer,
    ) -> Result<()> {
        const BATCH_SIZE: usize = 16; // arbitrary
        buffer.grow_no_copy(BATCH_SIZE);
        let docs = &mut buffer.docs[..BATCH_SIZE];
        let features = &mut buffer.features[..BATCH_SIZE];
        let mut size = 0;
        while self.doc < up_to && size < BATCH_SIZE {
            docs[size] = self.doc;
            features[size] = self.freq()? as f32;
            size += 1;
            self.next_doc_inlined()?;
            size += self.copy_docs_in_block(up_to, &mut docs[size..], &mut features[size..]);
        }
        buffer.size = size;
        Ok(())
    }

    /// The steps of [`next_postings_without_freqs`](Self::next_postings_without_freqs)
    /// that `freq()` and `nextDoc()` make inside the current block, from the
    /// current document on; returns how many documents were copied. It stops at
    /// the last document of the block, or at one these calls would fail on, and
    /// leaves it current.
    ///
    /// PERF: the position in the block is kept in locals. Through the fields,
    /// the search of each document waits for the store of the previous one.
    #[inline(always)]
    fn copy_docs_in_block(&mut self, up_to: i32, docs: &mut [i32], features: &mut [f32]) -> usize {
        if self.freq_fp.get() != -1 {
            return 0;
        }
        let freqs: &[i32; BS] = self.freq_buffer.get_mut();
        let base = self.doc_bit_set_base;
        let words = self.doc_bit_set.get_bits();
        let word_at = |i: usize| {
            words
                .get(i)
                .map(|word| word.load(std::sync::atomic::Ordering::Relaxed))
        };
        let unary = self.encoding == DeltaEncoding::Unary;
        let (mut doc, mut upto) = (self.doc, self.doc_buffer_upto);
        // The word of the next document, without the documents up to `doc`.
        let mut word_index = 0;
        let mut word = 0;
        if unary {
            let from = doc.wrapping_sub(base).wrapping_add(1) as u32;
            word_index = (from >> 6) as usize;
            word = word_at(word_index).unwrap_or(0) & (u64::MAX << (from & 0x3f));
        }
        let mut size = 0;
        'docs: for (doc_slot, feature) in docs.iter_mut().zip(features) {
            if doc >= up_to || doc == self.level0_last_doc_id {
                break;
            }
            let Some(&freq) = freqs.get(upto.wrapping_sub(1) as usize) else {
                break;
            };
            let next = if unary {
                while word == 0 {
                    word_index += 1;
                    match word_at(word_index) {
                        Some(next) => word = next,
                        None => break 'docs,
                    }
                }
                let next = (word_index << 6) as i32 + word.trailing_zeros() as i32;
                word &= word - 1;
                base.wrapping_add(next)
            } else {
                let Some(&next) = self.doc_buffer.get(upto as usize) else {
                    break;
                };
                next
            };
            *doc_slot = doc;
            *feature = freq as f32;
            size += 1;
            doc = next;
            upto += 1;
        }
        self.doc = doc;
        self.doc_buffer_upto = upto;
        size
    }

    /// Equivalent to `BlockPostingsEnum.bufferIntoBitSet(int, int,
    /// FixedBitSet, int)` (`Lucene104PostingsReader.java:1092-1098`).
    fn buffer_into_bit_set(
        &self,
        start: usize,
        end: usize,
        bit_set: &mut FixedBitSet,
        offset: i32,
    ) {
        // bitSet#set and `doc - offset` get auto-vectorized
        for &doc in &self.doc_buffer[start..end] {
            bit_set.set((doc - offset) as usize);
        }
    }
}

impl std::fmt::Display for BlockPostingsEnum {
    /// `BlockPostingsEnum` declares no `toString()` in Lucene 10.6.1, so
    /// `java.lang.Object`'s applies: the binary class name, `@`, and the
    /// identity hash. See
    /// [`java_object_to_string`](crate::index::index_reader::java_object_to_string)
    /// for why only the hexadecimal suffix diverges.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&crate::index::index_reader::java_object_to_string(
            "org.apache.lucene.codecs.lucene104.Lucene104PostingsReader$BlockPostingsEnum",
            self,
        ))
    }
}

impl PostingsEnum for BlockPostingsEnum {
    /// Equivalent to `BlockPostingsEnum.freq()` (`Lucene104PostingsReader.java:584-591`):
    /// a full block's frequencies are decoded on the first call, from where
    /// `refill_full_block` recorded them.
    ///
    /// Java seeks `docIn` there and decodes through `docInUtil`, which leaves
    /// `docIn` where the block's skip had already left it, at the end of the
    /// frequencies; this does the same through the cell that holds
    /// `docInUtil`, since the method takes `&self`.
    ///
    /// A document position that a corrupt bit-set block put outside the block
    /// raises the `ArrayIndexOutOfBoundsException` Java throws.
    // PERF: the block decode is out of line (`decode_pending_freqs`), so the
    // common read is small and inlinable (rmp #681). Same steps.
    #[inline]
    fn freq(&self) -> Result<i32> {
        let freq_fp = self.freq_fp.get();
        if freq_fp != -1 {
            self.decode_pending_freqs(freq_fp)?;
        }
        let upto = self.doc_buffer_upto;
        // `freqBuffer[docBufferUpto - 1]` on a `long[BLOCK_SIZE]`: the JVM's
        // `ArrayIndexOutOfBoundsException` outside the block.
        if !(1..=BS_I32).contains(&upto) {
            return Err(Self::freq_out_of_bounds(upto));
        }
        Ok(self.freq_buffer.borrow()[upto as usize - 1])
    }

    #[inline]
    fn next_position(&mut self) -> Result<i32> {
        self.next_position_in_doc()
    }

    fn start_offset(&self) -> i32 {
        if !self.needs_offsets {
            -1
        } else {
            self.start_offset
        }
    }

    fn end_offset(&self) -> i32 {
        if !self.needs_offsets {
            -1
        } else {
            self.end_offset
        }
    }

    fn get_payload(&self) -> Result<Option<&[u8]>> {
        if !self.needs_payloads || self.payload_length == 0 {
            Ok(None)
        } else {
            // `return payload;`, the view `accumulatePayloadAndOffsets` last
            // set (`Lucene104PostingsReader.java:1340-1346`).
            let start = self.payload_offset as usize;
            let end = start + self.payload_length as usize;
            Ok(Some(&self.payload_bytes[start..end]))
        }
    }

    /// Equivalent to `BlockPostingsEnum.nextPostings(int,
    /// DocAndFloatFeatureBuffer)` (`Lucene104PostingsReader.java:1036-1080`):
    /// without frequencies, the default batches of 16; otherwise the docs and
    /// frequencies of the current block that are below `up_to`, after which
    /// the enum advances to `up_to`.
    fn next_postings(
        &mut self,
        up_to: i32,
        buffer: &mut crate::index::postings_enum::DocAndFloatFeatureBuffer,
    ) -> Result<()> {
        debug_assert!(!self.needs_refilling);

        if !self.needs_freq {
            return self.next_postings_without_freqs(up_to, buffer);
        }

        buffer.size = 0;
        if self.doc >= up_to {
            return Ok(());
        }

        // Only return docs from the current block
        // +1 to make FixedBitSet#intoArray perform a bit faster, it uses a slower path if it doesn't
        // have a free slot after the last element
        buffer.grow_no_copy(BS + 1);
        let up_to = i64::from(up_to).min(i64::from(self.level0_last_doc_id) + 1) as i32;

        // Frequencies are decoded lazily, calling freq() makes sure that the freq block is decoded
        self.freq()?;

        let start = (self.doc_buffer_upto - 1) as usize;
        match self.encoding {
            DeltaEncoding::Packed => {
                let end = self.compute_buffer_end_boundary(up_to);
                buffer.size = end - start;
                buffer.docs[..buffer.size].copy_from_slice(&self.doc_buffer[start..end]);
            }
            DeltaEncoding::Unary => {
                buffer.size = self.doc_bit_set.into_array(
                    (self.doc - self.doc_bit_set_base) as usize,
                    (up_to - self.doc_bit_set_base) as usize,
                    self.doc_bit_set_base,
                    &mut buffer.docs,
                );
                // buffer's capacity is BLOCK_SIZE+1
                debug_assert!(buffer.size < buffer.docs.len());
            }
        }

        debug_assert!(buffer.size > 0);
        {
            let freqs = self.freq_buffer.borrow();
            let freqs = &freqs[start..start + buffer.size];
            for (feature, &freq) in buffer.features[..buffer.size].iter_mut().zip(freqs) {
                *feature = freq as f32;
            }
        }

        self.advance(up_to)?;
        Ok(())
    }

    /// This enum answers with itself: it is the `true` arm of Java's
    /// `reuse instanceof BlockPostingsEnum` (`Lucene104PostingsReader.java:259`).
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }

    /// The phrase matchers' static fast path owns this enum as itself
    /// ([`SharedPostings`](crate::search::phrase_matcher::SharedPostings)).
    fn into_any(self: Box<Self>) -> Option<Box<dyn std::any::Any>> {
        Some(self)
    }
}

impl ImpactsSource for BlockPostingsEnum {
    fn advance_shallow(&mut self, target: i32) -> Result<()> {
        if target > self.level0_last_doc_id {
            self.do_advance_shallow(target)?;
            self.needs_refilling = true;
        }
        Ok(())
    }

    /// Java returns its `impacts` field, a view of the enum's own fields
    /// (`Lucene104PostingsReader.java:1353-1408`). The view lends the enum's
    /// `BlockImpacts`; the two last doc IDs it reads are the enum's, copied
    /// in because the enum's skip code owns them: the returned borrow freezes
    /// the enum, so they cannot change while the view is read.
    fn get_impacts(&mut self) -> Result<ImpactsRef<'_>> {
        debug_assert!(self.needs_impacts);
        self.impacts.index_has_freq = self.index_has_freq;
        self.impacts.level0_last_doc_id = self.level0_last_doc_id;
        self.impacts.level1_last_doc_id = self.level1_last_doc_id;
        Ok(ImpactsRef::Borrowed(&mut self.impacts))
    }
}

impl ImpactsEnum for BlockPostingsEnum {}

/// The impacts view of a [`BlockPostingsEnum`]: Java's anonymous `Impacts`
/// over the enum's fields (`Lucene104PostingsReader.java:1353-1408`), with the
/// fields only it reads.
#[derive(Debug)]
struct BlockImpacts {
    index_has_freq: bool,
    /// The enum's `level0LastDocID` when the view was lent.
    level0_last_doc_id: i32,
    /// The enum's `level1LastDocID` when the view was lent.
    level1_last_doc_id: i32,
    /// Java's `level0SerializedImpacts.bytes`.
    level0_serialized_impacts: Vec<u8>,
    /// `level0SerializedImpacts.length`: how many leading bytes of
    /// [`level0_serialized_impacts`](Self::level0_serialized_impacts) the
    /// last read filled (`Lucene104PostingsReader.java:751, 850`).
    level0_serialized_impacts_length: usize,
    /// Java's `level1SerializedImpacts.bytes`.
    level1_serialized_impacts: Vec<u8>,
    /// `level1SerializedImpacts.length` (`Lucene104PostingsReader.java:702`).
    level1_serialized_impacts_length: usize,
    /// Java's `impactBuffer` (`Lucene104PostingsReader.java:406, 434-444`),
    /// refilled by every [`Impacts::get_impacts`] call.
    impact_buffer: FreqAndNormBuffer,
}

impl Impacts for BlockImpacts {
    fn num_levels(&self) -> i32 {
        if !self.index_has_freq || self.level1_last_doc_id == NO_MORE_DOCS {
            1
        } else {
            2
        }
    }

    fn doc_id_up_to(&self, level: i32) -> i32 {
        if !self.index_has_freq {
            return NO_MORE_DOCS;
        }
        if level == 0 {
            self.level0_last_doc_id
        } else if level == 1 {
            self.level1_last_doc_id
        } else {
            NO_MORE_DOCS
        }
    }

    fn get_impacts(&mut self, level: i32) -> &FreqAndNormBuffer {
        let buffer = &mut self.impact_buffer;
        if !self.index_has_freq {
            // Max freq is 1 since freqs are not indexed.
            buffer.size = 1;
            buffer.freqs[0] = 1;
            buffer.norms[0] = 1;
            return buffer;
        }
        if level == 0 && self.level0_last_doc_id != NO_MORE_DOCS {
            // `scratch.reset(serialized.bytes, 0, serialized.length)`
            // (`Lucene104PostingsReader.java:1398`): only the bytes the last
            // read filled, never the stale tail of the buffer.
            read_impacts(
                &mut crate::store::ByteArrayDataInput::new(
                    &self.level0_serialized_impacts[..self.level0_serialized_impacts_length],
                ),
                buffer,
            )
            .expect("impacts from memory");
            return buffer;
        }
        if level == 1 {
            read_impacts(
                &mut crate::store::ByteArrayDataInput::new(
                    &self.level1_serialized_impacts[..self.level1_serialized_impacts_length],
                ),
                buffer,
            )
            .expect("impacts from memory");
            return buffer;
        }
        buffer.size = 1;
        buffer.freqs[0] = i32::MAX;
        buffer.norms[0] = 1;
        buffer
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codecs::lucene104::Lucene104PostingsWriter;
    use crate::codecs::postings::PushPostingsWriterBase;
    use crate::codecs::state::SegmentWriteState;
    use crate::error::LuceneErrorKind;
    use crate::index::{FieldInfo, FieldInfos, IndexOptions};
    use crate::search::DocIdSetIterator;
    use crate::store::{
        ByteBuffersDataOutput, ByteBuffersDirectory, ByteBuffersIndexOutput, Directory,
        MockIndexInput,
    };
    use std::sync::Arc;

    /// #786: the stride search of `find_next_geq` answers the first index at or
    /// above the target, for every bound around a stride of nine values.
    #[test]
    fn find_next_geq_is_the_first_value_at_or_above_the_target() {
        let sorted: Vec<i32> = (0..60).map(|i| i * 3 + i % 2).collect();
        for start in 0..sorted.len() {
            for end in start..=sorted.len() {
                for target in (-1..185).chain([i32::MIN, i32::MAX]) {
                    let expected = (start..end).find(|&i| sorted[i] >= target).unwrap_or(end);
                    assert_eq!(
                        find_next_geq(&sorted, target, start, end),
                        expected,
                        "{target} in {start}..{end}"
                    );
                }
            }
        }
    }

    /// Java's `getImpacts()` returns the enum's own `impacts` field, and its
    /// `getImpacts(level)` refills the enum's one `impactBuffer`
    /// (`Lucene104PostingsReader.java:406, 434-444, 1353-1393`): the view is
    /// lent, not built, and every read lands in the same buffer, across views
    /// and across `advanceShallow`.
    #[test]
    fn impacts_view_lends_the_enum_and_its_one_buffer() {
        use crate::document::{Document, Store, TextField};
        use crate::index::index_writer::IndexWriter;
        use crate::index::{
            ImpactsRef, IndexWriterConfig, SegmentInfos, SegmentReader, POSTINGS_ENUM_FREQS,
        };
        use crate::util::BytesRef;

        let _ = crate::codecs::register_codec("Lucene104", crate::codecs::Lucene104Codec::new());
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let writer = IndexWriter::new(Arc::clone(&dir), IndexWriterConfig::new()).unwrap();
        // 600 documents: the postings of `a` have full blocks, hence
        // serialized impacts on level 0.
        for i in 0..600 {
            let mut doc = Document::new();
            let text = format!("{}b{}", "a ".repeat(i % 5 + 1), " c".repeat(i % 7));
            doc.add(TextField::new("body", text, Store::NO).unwrap());
            writer.add_document(&doc).unwrap();
        }
        writer.force_merge(1).unwrap();
        writer.commit().unwrap();
        writer.close().unwrap();
        let infos = SegmentInfos::read_latest_commit(Arc::clone(&dir)).unwrap();
        let reader = SegmentReader::new(
            infos.info(0).clone(),
            infos.index_created_version_major(),
            &*crate::store::DEFAULT_IO_CONTEXT,
        )
        .unwrap();
        let postings = reader.get_postings_reader().unwrap().unwrap();
        let terms = postings.terms("body").unwrap().unwrap();
        let mut terms_enum = terms.iterator().unwrap();
        assert!(terms_enum
            .seek_exact(&BytesRef::new(b"a".to_vec()))
            .unwrap());
        let mut impacts_enum = terms_enum.impacts(POSTINGS_ENUM_FREQS).unwrap();

        let mut buffers = Vec::new();
        for target in [0, 130, 300, 599] {
            impacts_enum.advance_shallow(target).unwrap();
            let mut view = impacts_enum.get_impacts().unwrap();
            assert!(matches!(view, ImpactsRef::Borrowed(_)), "{view:?}");
            assert!(view.doc_id_up_to(0) >= target);
            for level in 0..view.num_levels() {
                let impacts = view.get_impacts(level);
                assert!(impacts.size > 0);
                buffers.push((impacts.freqs.as_ptr(), impacts.norms.as_ptr()));
            }
        }
        assert_eq!(buffers.len(), 4, "one level per target");
        assert!(
            buffers.iter().all(|pointers| *pointers == buffers[0]),
            "every read refills the enum's one impact buffer"
        );
    }

    fn test_segment_info(name: &str, max_doc: i32) -> crate::index::SegmentInfo {
        crate::codecs::tests::test_segment_info(name, max_doc)
    }

    fn test_write_state<'a>(
        dir: &'a Arc<dyn Directory>,
        info: &'a crate::index::SegmentInfo,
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

    fn test_read_state<'a>(
        dir: &Arc<dyn Directory>,
        info: &'a crate::index::SegmentInfo,
        infos: &'a FieldInfos,
    ) -> crate::codecs::state::SegmentReadState<'a> {
        crate::codecs::state::SegmentReadState::new(
            Arc::clone(dir),
            info,
            infos,
            &*crate::store::DEFAULT_IO_CONTEXT,
        )
    }

    /// Per document, its `(position, payload, start_offset, end_offset)` entries.
    type TestPositions = Vec<Vec<(i32, Option<&'static [u8]>, i32, i32)>>;

    #[derive(Debug, Clone, Default)]
    struct TestPostingsEnum {
        docs: Vec<i32>,
        freqs: Vec<i32>,
        positions: TestPositions,
    }

    impl TestPostingsEnum {
        fn new(docs: Vec<i32>, freqs: Vec<i32>, positions: TestPositions) -> Self {
            Self {
                docs,
                freqs,
                positions,
            }
        }
    }

    fn field_infos_with_freqs() -> FieldInfos {
        FieldInfos::new(vec![FieldInfo::new("body", 0).with_postings_options(
            IndexOptions::DOCS_AND_FREQS,
            false,
            false,
        )])
        .expect("valid field infos")
    }

    fn field_infos_with_positions() -> FieldInfos {
        FieldInfos::new(vec![FieldInfo::new("body", 0).with_postings_options(
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS_AND_OFFSETS,
            false,
            true,
        )])
        .expect("valid field infos")
    }

    fn write_term_and_open_reader(
        dir: &Arc<dyn Directory>,
        field_infos: &FieldInfos,
        field_info: &FieldInfo,
        postings: &TestPostingsEnum,
    ) -> Result<(Lucene104PostingsReader, BlockTermState)> {
        write_term_and_open_reader_with(dir, field_infos, field_info, postings, |_, _| {})
    }

    /// [`write_term_and_open_reader`] that runs `before_open` on the written
    /// files, with the term's state, before the reader opens them.
    fn write_term_and_open_reader_with(
        dir: &Arc<dyn Directory>,
        field_infos: &FieldInfos,
        field_info: &FieldInfo,
        postings: &TestPostingsEnum,
        before_open: impl FnOnce(&Arc<dyn Directory>, &BlockTermState),
    ) -> Result<(Lucene104PostingsReader, BlockTermState)> {
        let max_doc = postings.docs.last().map(|d| d + 1).unwrap_or(1).max(1);
        let segment_info = test_segment_info("_0", max_doc);
        let write_state = test_write_state(dir, &segment_info, field_infos);

        let mut writer = Lucene104PostingsWriter::new(&write_state)?;
        let mut terms_out =
            ByteBuffersIndexOutput::new(ByteBuffersDataOutput::new(), "terms", "terms");
        writer.init(&mut terms_out, &write_state)?;
        writer.set_field(field_info)?;

        let mut state = writer.new_term_state()?;
        // A norm of one for every document, as the flush hands the writer.
        let norms = crate::codecs::norms::NormsProducer::get_norms(
            &crate::index::indexing_chain::EmptyNormsProducer::new(max_doc),
            field_info,
        )?;
        writer.start_term(norms)?;
        for (doc_idx, &doc_id) in postings.docs.iter().enumerate() {
            writer.start_doc(doc_id, postings.freqs[doc_idx])?;
            for &(pos, payload, start, end) in &postings.positions[doc_idx] {
                writer.add_position(pos, payload, start, end)?;
            }
            writer.finish_doc()?;
        }
        state.doc_freq = postings.docs.len() as i32;
        state.total_term_freq = postings.freqs.iter().map(|f| *f as i64).sum();
        writer.finish_term(&mut state)?;
        writer.close()?;
        before_open(dir, &state);

        let read_state = test_read_state(dir, &segment_info, field_infos);
        let mut reader = Lucene104PostingsReader::new(&read_state)?;
        let terms_bytes = terms_out.to_array_copy()?;
        let mut terms_in = MockIndexInput::new(terms_bytes, "terms");
        reader.init(&mut terms_in, &read_state)?;
        Ok((reader, state))
    }

    #[test]
    fn singleton_doc_round_trip() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let field_infos = field_infos_with_freqs();
        let field_info = field_infos.field_info("body").unwrap();
        let postings = TestPostingsEnum::new(vec![0], vec![1], vec![vec![]]);

        let (reader, state) = write_term_and_open_reader(&dir, &field_infos, field_info, &postings)
            .expect("reader builds");

        let mut it = reader
            .postings(field_info, &state, None, crate::index::POSTINGS_ENUM_FREQS)
            .expect("postings exist");

        assert_eq!(it.next_doc().unwrap(), 0);
        assert_eq!(it.freq().unwrap(), 1);
        assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);
        reader.close().expect("close succeeds");
    }

    #[test]
    fn multi_doc_round_trip() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let field_infos = field_infos_with_freqs();
        let field_info = field_infos.field_info("body").unwrap();
        let postings = TestPostingsEnum::new(
            vec![0, 2, 5, 7],
            vec![3, 1, 2, 1],
            vec![vec![], vec![], vec![], vec![]],
        );

        let (reader, state) = write_term_and_open_reader(&dir, &field_infos, field_info, &postings)
            .expect("reader builds");

        let mut it = reader
            .postings(field_info, &state, None, crate::index::POSTINGS_ENUM_FREQS)
            .expect("postings exist");

        assert_eq!(it.next_doc().unwrap(), 0);
        assert_eq!(it.freq().unwrap(), 3);
        assert_eq!(it.next_doc().unwrap(), 2);
        assert_eq!(it.freq().unwrap(), 1);
        assert_eq!(it.next_doc().unwrap(), 5);
        assert_eq!(it.freq().unwrap(), 2);
        assert_eq!(it.next_doc().unwrap(), 7);
        assert_eq!(it.freq().unwrap(), 1);
        assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);

        let mut it = reader
            .postings(field_info, &state, None, crate::index::POSTINGS_ENUM_FREQS)
            .expect("postings exist");
        assert_eq!(it.advance(4).unwrap(), 5);
        assert_eq!(it.freq().unwrap(), 2);
        reader.close().expect("close succeeds");
    }

    #[test]
    fn positions_payloads_offsets_round_trip() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let field_infos = field_infos_with_positions();
        let field_info = field_infos.field_info("body").unwrap();
        let postings = TestPostingsEnum::new(
            vec![0, 2, 3],
            vec![2, 1, 3],
            vec![
                vec![(0, Some(b"p0".as_slice()), 0, 2), (3, None, 5, 8)],
                vec![(1, Some(b"p2".as_slice()), 0, 3)],
                vec![
                    (0, None, 0, 4),
                    (4, Some(b"p3".as_slice()), 5, 7),
                    (6, None, 8, 10),
                ],
            ],
        );

        let (reader, state) = write_term_and_open_reader(&dir, &field_infos, field_info, &postings)
            .expect("reader builds");

        let mut it = reader
            .postings(field_info, &state, None, crate::index::POSTINGS_ENUM_ALL)
            .expect("postings exist");

        assert_eq!(it.next_doc().unwrap(), 0);
        assert_eq!(it.freq().unwrap(), 2);
        assert_eq!(it.next_position().unwrap(), 0);
        assert_eq!(it.start_offset(), 0);
        assert_eq!(it.end_offset(), 2);
        assert_eq!(it.get_payload().unwrap(), Some(b"p0".as_slice()));
        assert_eq!(it.next_position().unwrap(), 3);
        assert_eq!(it.start_offset(), 5);
        assert_eq!(it.end_offset(), 8);
        assert_eq!(it.get_payload().unwrap(), None);

        assert_eq!(it.next_doc().unwrap(), 2);
        assert_eq!(it.freq().unwrap(), 1);
        assert_eq!(it.next_position().unwrap(), 1);
        assert_eq!(it.start_offset(), 0);
        assert_eq!(it.end_offset(), 3);
        assert_eq!(it.get_payload().unwrap(), Some(b"p2".as_slice()));

        assert_eq!(it.next_doc().unwrap(), 3);
        assert_eq!(it.freq().unwrap(), 3);
        assert_eq!(it.next_position().unwrap(), 0);
        assert_eq!(it.start_offset(), 0);
        assert_eq!(it.end_offset(), 4);
        assert_eq!(it.get_payload().unwrap(), None);
        assert_eq!(it.next_position().unwrap(), 4);
        assert_eq!(it.start_offset(), 5);
        assert_eq!(it.end_offset(), 7);
        assert_eq!(it.get_payload().unwrap(), Some(b"p3".as_slice()));
        assert_eq!(it.next_position().unwrap(), 6);
        assert_eq!(it.start_offset(), 8);
        assert_eq!(it.end_offset(), 10);
        assert_eq!(it.get_payload().unwrap(), None);

        assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);
        reader.close().expect("close succeeds");
    }

    /// rmp #691 (F22-5-5): over memory-mapped files the enum reads its
    /// position tails, doc remainders (group varints) and level-0 skip
    /// entries through the mapped bytes ([`mapped_input`]); every document,
    /// frequency, position, offset and payload, and every `advance` target,
    /// equals what the same postings read from heap files give, on both
    /// sides of the cost bounds ([`MAPPED_MIN_TAIL_POSITIONS`],
    /// [`MAPPED_MIN_TAIL_DOCS`]) and on the docs-and-freqs skip path.
    #[cfg(feature = "mmap")]
    #[test]
    fn mapped_reads_match_heap_reads() {
        use crate::store::mmap::MMapDirectory;
        const PAYLOADS: [&[u8]; 3] = [b"a", b"payload", b"xyz"];
        let field_infos = field_infos_with_positions();
        let field_info = field_infos.field_info("body").unwrap();
        // (documents, frequency cycle): 300 docs = two full blocks, two
        // level-0 entries and a 44-doc remainder; 2 docs = a remainder under
        // the bound; 130 / 129 docs of frequency one = position tails of two
        // and of one position, with remainders of two and one doc.
        let shapes: [(i32, &[i32]); 4] = [
            (300, &[1, 2, 3, 1, 4]),
            (2, &[1, 3]),
            (130, &[1]),
            (129, &[1]),
        ];
        for (num_docs, freq_cycle) in shapes {
            let docs: Vec<i32> = (0..num_docs).map(|d| d * 3 + d % 2).collect();
            let freqs: Vec<i32> = (0..num_docs as usize)
                .map(|d| freq_cycle[d % freq_cycle.len()])
                .collect();
            let positions: TestPositions = freqs
                .iter()
                .enumerate()
                .map(|(d, &f)| {
                    (0..f)
                        .map(|p| {
                            let payload = ((d as i32 + p) % 4 != 0)
                                .then(|| PAYLOADS[(d + p as usize) % PAYLOADS.len()]);
                            (
                                p * 3 + d as i32 % 5,
                                payload,
                                p * 10,
                                p * 10 + 1 + d as i32 % 7,
                            )
                        })
                        .collect()
                })
                .collect();
            let postings = TestPostingsEnum::new(docs.clone(), freqs, positions);

            let temp = tempfile::TempDir::new().unwrap();
            let mapped_dir: Arc<dyn Directory> =
                Arc::new(MMapDirectory::open(temp.path().canonicalize().unwrap()).unwrap());
            let heap_dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
            let (mapped, mapped_state) =
                write_term_and_open_reader(&mapped_dir, &field_infos, field_info, &postings)
                    .unwrap();
            let (heap, heap_state) =
                write_term_and_open_reader(&heap_dir, &field_infos, field_info, &postings).unwrap();

            let trace = |reader: &Lucene104PostingsReader,
                         state: &BlockTermState,
                         flags: i32,
                         targets: Option<&[i32]>,
                         expect_mapped: bool|
             -> Vec<String> {
                let mut it = reader.postings(field_info, state, None, flags).unwrap();
                let mut out = Vec::new();
                let mut next_target = targets.map(|t| t.iter());
                loop {
                    let doc = match next_target.as_mut() {
                        Some(t) => match t.next() {
                            Some(&target) => it.advance(target).unwrap(),
                            None => break,
                        },
                        None => it.next_doc().unwrap(),
                    };
                    if doc == NO_MORE_DOCS {
                        break;
                    }
                    let freq = it.freq().unwrap();
                    out.push(format!("doc {doc} freq {freq}"));
                    if flags == crate::index::POSTINGS_ENUM_ALL {
                        for _ in 0..freq {
                            let pos = it.next_position().unwrap();
                            out.push(format!(
                                "  pos {pos} {}..{} {:?}",
                                it.start_offset(),
                                it.end_offset(),
                                it.get_payload().unwrap()
                            ));
                        }
                    }
                }
                // Positive control: the mapped bytes are there exactly for
                // the memory-mapped files.
                let e = it
                    .as_any_mut()
                    .and_then(|a| a.downcast_mut::<BlockPostingsEnum>())
                    .unwrap();
                if let Some(util) = e.pos_in_util.as_ref() {
                    assert_eq!(util.mapped.is_some(), expect_mapped);
                }
                if let Some(util) = e.doc_in_util.get_mut().as_ref() {
                    assert_eq!(util.mapped.is_some(), expect_mapped);
                }
                out
            };
            let targets: Vec<i32> = docs.iter().step_by(37).map(|d| d + 1).collect();
            for (flags, t) in [
                (crate::index::POSTINGS_ENUM_ALL, None),
                (crate::index::POSTINGS_ENUM_FREQS, None),
                (crate::index::POSTINGS_ENUM_ALL, Some(targets.as_slice())),
            ] {
                let m = trace(&mapped, &mapped_state, flags, t, true);
                let h = trace(&heap, &heap_state, flags, t, false);
                assert!(!m.is_empty(), "{num_docs} {flags}");
                assert_eq!(m, h, "{num_docs} docs, flags {flags}, targets {t:?}");
            }
            mapped.close().unwrap();
            heap.close().unwrap();
        }
    }

    #[test]
    fn full_block_256_round_trip() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let field_infos = field_infos_with_freqs();
        let field_info = field_infos.field_info("body").unwrap();
        let postings = TestPostingsEnum::new((0..256).collect(), vec![1; 256], vec![vec![]; 256]);

        let (reader, state) = write_term_and_open_reader(&dir, &field_infos, field_info, &postings)
            .expect("reader builds");

        let mut it = reader
            .postings(field_info, &state, None, crate::index::POSTINGS_ENUM_FREQS)
            .expect("postings exist");

        for expected in 0..256 {
            assert_eq!(it.next_doc().unwrap(), expected);
            assert_eq!(it.freq().unwrap(), 1);
        }
        assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);

        let mut it = reader
            .postings(field_info, &state, None, crate::index::POSTINGS_ENUM_FREQS)
            .expect("postings exist");
        assert_eq!(it.advance(128).unwrap(), 128);
        assert_eq!(it.freq().unwrap(), 1);
        reader.close().expect("close succeeds");
    }

    /// rmp #241: a full block whose width byte is past `ForUtil`'s mask table
    /// fails as Java does — `ForUtil.decode` throws
    /// `ArrayIndexOutOfBoundsException` from `MASKS32[bitsPerValue]`
    /// (`ForUtil.java:168-170`), reached from `refillFullBlock`
    /// (`Lucene104PostingsReader.java:594-597`) — instead of panicking.
    #[test]
    fn a_corrupt_full_block_width_is_an_error_not_a_panic() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let field_infos = field_infos_with_freqs();
        let field_info = field_infos.field_info("body").unwrap();
        // Deltas of 1000 pack in 10 bits, so the block is PACKED, not a bit set.
        let postings = TestPostingsEnum::new(
            (0..512).map(|i| i * 1000).collect(),
            vec![1; 512],
            vec![vec![]; 512],
        );

        let corrupt = |dir: &Arc<dyn Directory>, state: &BlockTermState| {
            let name = dir
                .list_all()
                .unwrap()
                .into_iter()
                .find(|name| name.ends_with(".doc"))
                .expect("the postings writer wrote a .doc file");
            let length = dir.file_length(&name).unwrap() as usize;
            let mut bytes = vec![0u8; length];
            dir.open_input(&name, &*crate::store::DEFAULT_IO_CONTEXT)
                .unwrap()
                .read_bytes(Some(&mut bytes), 0, length)
                .unwrap();
            // Walk the first block's level-0 skip data the way
            // `doMoveToNextLevel0Block` reads it
            // (`Lucene104PostingsReader.java:741-753`); the width byte follows.
            let mut input = MockIndexInput::new(bytes.clone(), "doc");
            input.seek(state.doc_start_fp).unwrap();
            input.read_v_long().unwrap(); // level0NumBytes
            read_v_int15(&mut input).unwrap(); // docDelta
            read_v_long15(&mut input).unwrap(); // blockLength
            let num_impact_bytes = input.read_v_int().unwrap();
            input.skip_bytes(i64::from(num_impact_bytes)).unwrap();
            let width_at = input.file_pointer().unwrap() as usize;
            assert_eq!(bytes[width_at], 10, "the width byte of the first block");
            bytes[width_at] = 40;
            dir.delete_file(&name).unwrap();
            let mut out = dir
                .create_output(&name, &*crate::store::DEFAULT_IO_CONTEXT)
                .unwrap();
            out.write_bytes(&bytes, 0, bytes.len()).unwrap();
            out.close().unwrap();
        };
        let (reader, state) =
            write_term_and_open_reader_with(&dir, &field_infos, field_info, &postings, corrupt)
                .expect("reader builds");

        let mut it = reader
            .postings(field_info, &state, None, crate::index::POSTINGS_ENUM_FREQS)
            .expect("postings exist");
        match it.next_doc() {
            Err(ref __lerr)
                if let LuceneErrorKind::Unchecked {
                    class: "java.lang.ArrayIndexOutOfBoundsException",
                    message: Some(message),
                    ..
                } = &__lerr.kind =>
            {
                assert_eq!(message, "Index 40 out of bounds for length 32")
            }
            other => panic!("expected Java's index-out-of-bounds failure, got {other:?}"),
        }
        reader.close().expect("close succeeds");
    }

    /// Java builds one `PostingDecodingUtil` per input, through the provider,
    /// and reuses it across refills (`Lucene104PostingsReader.java:66, 454-470,
    /// 506-510`): `docInUtil` on the first term with more than one document,
    /// `posInUtil` and `payInUtil` in the constructor. A term of 1000
    /// documents with three positions each, payloads and offsets, decoded in
    /// full — four doc blocks, eleven position blocks — and then the same enum
    /// reused for the term again, asks the provider exactly three times.
    #[test]
    fn decoders_come_from_the_provider_once_per_input() {
        use crate::internal::vectorization::vectorization_provider::NEW_POSTING_DECODING_UTIL_CALLS;
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let field_infos = field_infos_with_positions();
        let field_info = field_infos.field_info("body").unwrap();
        let docs: Vec<i32> = (0..1000).map(|d| d * 2).collect();
        let positions: TestPositions = (0..1000)
            .map(|d| {
                (0..3)
                    .map(|p| (p * 2 + d % 3, Some(b"pl".as_slice()), p * 4, p * 4 + 2))
                    .collect()
            })
            .collect();
        let postings = TestPostingsEnum::new(docs.clone(), vec![3; 1000], positions);
        let (reader, state) = write_term_and_open_reader(&dir, &field_infos, field_info, &postings)
            .expect("reader builds");

        NEW_POSTING_DECODING_UTIL_CALLS.with(|calls| calls.set(0));
        let mut it = reader
            .postings(field_info, &state, None, crate::index::POSTINGS_ENUM_ALL)
            .expect("postings exist");
        for round in 0..2 {
            for (d, &doc) in docs.iter().enumerate() {
                assert_eq!(it.next_doc().unwrap(), doc);
                assert_eq!(it.freq().unwrap(), 3);
                for p in 0..3 {
                    assert_eq!(it.next_position().unwrap(), p * 2 + d as i32 % 3);
                    assert_eq!(it.start_offset(), p * 4);
                    assert_eq!(it.get_payload().unwrap(), Some(b"pl".as_slice()));
                }
            }
            assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);
            if round == 0 {
                it = reader
                    .postings(
                        field_info,
                        &state,
                        Some(it),
                        crate::index::POSTINGS_ENUM_ALL,
                    )
                    .expect("postings exist");
            }
        }
        assert_eq!(NEW_POSTING_DECODING_UTIL_CALLS.with(|calls| calls.get()), 3);
        reader.close().expect("close succeeds");
    }

    #[test]
    fn level1_skip_8193_round_trip() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let field_infos = field_infos_with_freqs();
        let field_info = field_infos.field_info("body").unwrap();
        let postings =
            TestPostingsEnum::new((0..8193).collect(), vec![1; 8193], vec![vec![]; 8193]);

        let (reader, state) = write_term_and_open_reader(&dir, &field_infos, field_info, &postings)
            .expect("reader builds");

        let mut it = reader
            .postings(field_info, &state, None, crate::index::POSTINGS_ENUM_FREQS)
            .expect("postings exist");

        for expected in 0..8193 {
            assert_eq!(it.next_doc().unwrap(), expected);
            assert_eq!(it.freq().unwrap(), 1);
        }
        assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);

        let mut it = reader
            .postings(field_info, &state, None, crate::index::POSTINGS_ENUM_FREQS)
            .expect("postings exist");
        assert_eq!(it.advance(8192).unwrap(), 8192);
        assert_eq!(it.freq().unwrap(), 1);
        assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);
        reader.close().expect("close succeeds");
    }

    /// rmp #566: a bit-set block writes only its own words, as Java's
    /// `docIn.readLongs(docBitSet.getBits(), 0, numLongs)` and
    /// `docBitSet.set(0, BLOCK_SIZE)` do, with no clear
    /// (`Lucene104PostingsReader.java:600-612`); the words past the block keep
    /// an earlier block's bits. `nextDoc`, `advance`, `intoBitSet`,
    /// `nextPostings` and `docIDRunEnd` all stop at the block's last doc, so
    /// none of them observes those words.
    #[test]
    fn bit_set_blocks_never_observe_an_earlier_blocks_words() {
        use std::sync::atomic::Ordering::Relaxed;

        const ALTERNATE: u64 = 0x5555_5555_5555_5555;
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let field_infos = field_infos_with_freqs();
        let field_info = field_infos.field_info("body").unwrap();
        // Block 1: every second doc of 0..=510, a bit set of 8 words.
        let mut docs: Vec<i32> = (0..=510).step_by(2).collect();
        // Block 2: 511..=765 and 767, a bit set of 5 words.
        docs.extend(511..=765);
        docs.push(767);
        // Block 3: 768..=1023, the all-ones block (words 0..4).
        docs.extend(768..=1023);
        // A tail of two docs.
        docs.extend([1030, 1040]);
        assert_eq!(docs.len(), 3 * BS + 2);
        let freqs: Vec<i32> = (0..docs.len()).map(|i| (i % 5) as i32 + 1).collect();
        let postings = TestPostingsEnum::new(docs.clone(), freqs.clone(), vec![vec![]; docs.len()]);
        let freq_of = |doc: i32| freqs[docs.binary_search(&doc).unwrap()];
        let expected_next = |target: i32| {
            docs.iter()
                .copied()
                .find(|&doc| doc >= target)
                .unwrap_or(NO_MORE_DOCS)
        };

        let (reader, state) = write_term_and_open_reader(&dir, &field_infos, field_info, &postings)
            .expect("reader builds");
        let open = |flags: i32| {
            reader
                .postings(field_info, &state, None, flags)
                .expect("postings exist")
        };
        let words_of = |it: &mut Box<dyn PostingsEnum>| -> Vec<u64> {
            let block = it
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<BlockPostingsEnum>())
                .expect("a BlockPostingsEnum");
            assert!(block.encoding == DeltaEncoding::Unary);
            let words = block.doc_bit_set.get_bits();
            words[..8].iter().map(|word| word.load(Relaxed)).collect()
        };

        // `nextDoc` and `freq` over every doc. Non-vacuity: blocks 2 and 3
        // hold stale words of the blocks before them.
        let mut it = open(crate::index::POSTINGS_ENUM_FREQS);
        for (i, &doc) in docs.iter().enumerate() {
            assert_eq!(it.next_doc().unwrap(), doc);
            assert_eq!(it.freq().unwrap(), freqs[i]);
            if doc == 767 {
                let words = words_of(&mut it);
                assert_eq!(words[3], u64::MAX >> 1, "doc 766 is missing");
                assert_eq!(words[4], 1);
                assert_eq!(words[5..8], [ALTERNATE; 3], "block 1's words");
                assert_eq!(it.doc_id_run_end().unwrap(), 768);
            }
            if doc == 1000 {
                let words = words_of(&mut it);
                assert_eq!(words[..4], [u64::MAX; 4]);
                assert_eq!(words[4], 1, "block 2's word");
                assert_eq!(words[5..8], [ALTERNATE; 3], "block 1's words");
                assert_eq!(it.doc_id_run_end().unwrap(), 1024);
            }
        }
        assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);

        // `advance` then `nextDoc`, with and without freqs: within a block,
        // into a gap, to a block's last doc, and across blocks (a refill).
        let target_lists: [&[i32]; 2] = [
            &[3, 505, 511, 700, 766, 1000, 1023, 1035],
            &[3, 600, 800, 1024],
        ];
        for flags in [
            crate::index::POSTINGS_ENUM_FREQS,
            crate::index::POSTINGS_ENUM_NONE,
        ] {
            for targets in target_lists {
                let mut it = open(flags);
                for &target in targets {
                    let expected = expected_next(target);
                    assert_eq!(it.advance(target).unwrap(), expected, "advance({target})");
                    if flags == crate::index::POSTINGS_ENUM_FREQS {
                        assert_eq!(it.freq().unwrap(), freq_of(expected));
                    }
                    let after = expected_next(expected + 1);
                    assert_eq!(it.next_doc().unwrap(), after, "next_doc after {expected}");
                }
            }
        }

        // `intoBitSet` up to the middle of block 2, then past the blocks.
        let mut it = open(crate::index::POSTINGS_ENUM_FREQS);
        assert_eq!(it.next_doc().unwrap(), 0);
        let mut bits = FixedBitSet::new(1100);
        it.into_bit_set(600, &mut bits, 0).unwrap();
        assert_eq!(it.doc_id(), 600);
        it.into_bit_set(1035, &mut bits, 0).unwrap();
        assert_eq!(it.doc_id(), 1040);
        for doc in 0..1100 {
            let expected = doc < 1035 && docs.binary_search(&(doc as i32)).is_ok();
            assert_eq!(bits.get(doc), expected, "bit {doc}");
        }

        // `nextPostings` from inside block 2: its docs only, then block 3.
        let mut it = open(crate::index::POSTINGS_ENUM_FREQS);
        assert_eq!(it.advance(600).unwrap(), 600);
        let mut buffer = crate::index::postings_enum::DocAndFloatFeatureBuffer::new();
        it.next_postings(NO_MORE_DOCS, &mut buffer).unwrap();
        let expected: Vec<i32> = (600..=765).chain([767]).collect();
        assert_eq!(buffer.docs[..buffer.size], expected[..]);
        let expected_freqs: Vec<f32> = expected.iter().map(|&doc| freq_of(doc) as f32).collect();
        assert_eq!(buffer.features[..buffer.size], expected_freqs[..]);
        assert_eq!(it.doc_id(), 768);
        reader.close().expect("close succeeds");
    }

    /// rmp #786: without frequencies, `nextPostings` returns the batches of
    /// `PostingsEnum.nextPostings` (`PostingsEnum.java:134-144`), at most 16
    /// documents across blocks, and leaves the enum on the same document.
    #[test]
    fn next_postings_without_freqs_is_the_default_one() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let field_infos = field_infos_with_freqs();
        let field_info = field_infos.field_info("body").unwrap();
        // Two bit-set blocks (every second doc, then all of them), a packed
        // block and a tail.
        let mut docs: Vec<i32> = (0..=510).step_by(2).collect();
        docs.extend(600..856);
        docs.extend((0..BS_I32).map(|i| 1000 + i * 97));
        docs.extend([30_000, 30_001, 40_000]);
        let count = docs.len();
        let postings = TestPostingsEnum::new(docs.clone(), vec![3; count], vec![vec![]; count]);
        let (reader, state) = write_term_and_open_reader(&dir, &field_infos, field_info, &postings)
            .expect("reader builds");
        let open = || {
            let mut it = reader
                .postings(field_info, &state, None, crate::index::POSTINGS_ENUM_NONE)
                .expect("postings exist");
            it.next_doc().unwrap();
            it
        };

        for step in [1, 7, 64, 500, 5_000, NO_MORE_DOCS] {
            let (mut it, mut expected) = (open(), open());
            let mut buffer = crate::index::postings_enum::DocAndFloatFeatureBuffer::new();
            let mut expected_buffer = buffer.clone();
            let mut all = Vec::new();
            let mut encodings = [false; 2];
            let mut up_to = 0i32;
            while it.doc_id() != NO_MORE_DOCS {
                let block = it
                    .as_any_mut()
                    .and_then(|any| any.downcast_mut::<BlockPostingsEnum>())
                    .expect("a BlockPostingsEnum");
                encodings[usize::from(block.encoding == DeltaEncoding::Unary)] = true;
                if it.doc_id() >= up_to {
                    up_to = up_to.saturating_add(step);
                }
                it.next_postings(up_to, &mut buffer).unwrap();
                crate::index::postings_enum::default_next_postings(
                    &mut *expected,
                    up_to,
                    &mut expected_buffer,
                )
                .unwrap();
                let size = expected_buffer.size;
                assert_eq!(buffer.size, size, "step {step} up to {up_to}");
                assert_eq!(buffer.docs[..size], expected_buffer.docs[..size]);
                assert_eq!(buffer.features[..size], expected_buffer.features[..size]);
                assert_eq!(it.doc_id(), expected.doc_id());
                all.extend_from_slice(&buffer.docs[..size]);
            }
            assert_eq!(all, docs, "step {step}");
            assert_eq!(encodings, [true; 2], "both encodings were read");
        }
        reader.close().expect("close succeeds");
    }

    /// rmp #786: a bit-set block longer than one read of its longs keeps every
    /// document and cumulative count: `nextDoc` and `advance` stop on the same
    /// documents, with their frequencies.
    #[test]
    fn long_bit_set_blocks_keep_every_document() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let field_infos = field_infos_with_freqs();
        let field_info = field_infos.field_info("body").unwrap();
        // Two blocks of 256 documents over some 2300 and 2900: one delta of 11
        // bits, so that packed deltas would take more bits than the set.
        let mut docs: Vec<i32> = (0..100).map(|i| i * 3).collect();
        docs.extend((0..156).map(|i| 2_000 + i * 2));
        docs.extend((0..250).map(|i| 3_000 + i * 5));
        docs.extend((0..6).map(|i| 5_300 + i));
        docs.extend([9_000, 9_001]);
        let freqs: Vec<i32> = (0..docs.len() as i32).map(|i| 1 + i % 13).collect();
        let count = docs.len();
        let postings = TestPostingsEnum::new(docs.clone(), freqs.clone(), vec![vec![]; count]);
        let (reader, state) = write_term_and_open_reader(&dir, &field_infos, field_info, &postings)
            .expect("reader builds");
        for stride in [1, 2, 7, 60, 255] {
            let mut it = reader
                .postings(field_info, &state, None, crate::index::POSTINGS_ENUM_FREQS)
                .expect("postings exist");
            for i in (0..count).step_by(stride) {
                let previous = it.doc_id();
                let doc = if stride == 1 {
                    it.next_doc().unwrap()
                } else {
                    it.advance(docs[i].max(previous + 1)).unwrap()
                };
                assert_eq!(doc, docs[i], "stride {stride}");
                assert_eq!(it.freq().unwrap(), freqs[i], "stride {stride}, doc {doc}");
                if i < 512 {
                    let block = it
                        .as_any_mut()
                        .and_then(|any| any.downcast_mut::<BlockPostingsEnum>())
                        .expect("a BlockPostingsEnum");
                    assert!(matches!(block.encoding, DeltaEncoding::Unary));
                    assert!((block.level0_last_doc_id - block.doc_bit_set_base) / 64 >= 32);
                }
            }
        }
        reader.close().expect("close succeeds");
    }

    /// rmp #786: `advance_position` is `nextPosition()` called until the
    /// target or the last call: across position blocks, after documents whose
    /// positions were not all read, and with offsets, which take every step.
    #[test]
    fn advance_position_is_next_position_repeated() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let field_infos = field_infos_with_positions();
        let field_info = field_infos.field_info("body").unwrap();
        let docs: Vec<i32> = (0..40).map(|i| i * 3).collect();
        let freqs: Vec<i32> = (0..40).map(|i| 1 + (i * 53) % 300).collect();
        let positions: TestPositions = freqs
            .iter()
            .map(|&freq| {
                (0..freq)
                    .map(|i| (i * 2 + i % 2, None, i * 4, i * 4 + 3))
                    .collect()
            })
            .collect();
        let postings = TestPostingsEnum::new(docs, freqs, positions);
        let (reader, state) = write_term_and_open_reader(&dir, &field_infos, field_info, &postings)
            .expect("reader builds");

        for flags in [
            crate::index::POSTINGS_ENUM_POSITIONS,
            crate::index::POSTINGS_ENUM_OFFSETS,
        ] {
            let open = || {
                reader
                    .postings(field_info, &state, None, flags)
                    .expect("postings exist")
            };
            let (mut it, mut expected) = (open(), open());
            let mut runs = 0;
            while expected.next_doc().unwrap() != NO_MORE_DOCS {
                it.next_doc().unwrap();
                let block = it
                    .as_any_mut()
                    .and_then(|any| any.downcast_mut::<BlockPostingsEnum>())
                    .expect("a BlockPostingsEnum");
                let mut left = expected.freq().unwrap() as u32;
                // Every third document keeps some positions unread.
                if expected.doc_id() % 9 == 0 {
                    left = left.div_ceil(2);
                }
                let mut target = i32::MIN;
                let mut step = 1;
                while left > 0 {
                    let mut calls = 0;
                    let position = loop {
                        let position = expected.next_position().unwrap();
                        calls += 1;
                        if position >= target || calls == left {
                            break position;
                        }
                    };
                    assert_eq!(
                        block.advance_position(target, left).unwrap(),
                        (position, calls),
                        "doc {} target {target}",
                        expected.doc_id()
                    );
                    assert_eq!(block.start_offset(), expected.start_offset());
                    left -= calls;
                    runs += usize::from(calls > 1);
                    target = position + step;
                    step = step * 3 % 101;
                }
            }
            assert!(runs > 100, "{runs} runs of several positions");
        }
        reader.close().expect("close succeeds");
    }
}

impl std::fmt::Display for Lucene104PostingsReader {
    /// Port of `Lucene104PostingsReader.toString()`, which reports whether the
    /// `.pos` and `.pay` files were opened as Java's `boolean` literals `true`
    /// and `false`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Lucene104PostingsReader(positions={},payloads={})",
            self.pos_in.is_some(),
            self.pay_in.is_some()
        )
    }
}

/// The `IOUtils` close family at the postings reader's call sites (#308).
#[cfg(test)]
mod close_family_tests {
    use super::Lucene104PostingsReader;
    use crate::codecs::lucene104::Lucene104PostingsFormat;
    use crate::codecs::postings::{PostingsFormat, PostingsReaderBase};
    use crate::codecs::tests::{
        read_state, rewrite_file, test_segment_info, tracking_directory, write_state,
    };
    use crate::index::{FieldInfo, FieldInfos, IndexOptions};

    fn positions() -> FieldInfos {
        FieldInfos::new(vec![FieldInfo::new("body", 0).with_postings_options(
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS_AND_OFFSETS,
            false,
            true,
        )])
        .unwrap()
    }

    fn write_empty(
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

    /// `docIn` is held before its header is checked, so a bad header closes
    /// it: `IOUtils.closeWhileHandlingException(docIn, posIn, payIn)`
    /// (`Lucene104PostingsReader.java:166-172`).
    #[test]
    fn a_bad_doc_header_closes_the_doc_input() {
        let (dir, tracking, log) = tracking_directory();
        let info = test_segment_info("_0", 10);
        let fis = FieldInfos::default();
        write_empty(&dir, &info, &fis);
        let before = log.closed().len();
        rewrite_file(&tracking, "_0.doc", |bytes| bytes[6] ^= 0xff);
        Lucene104PostingsReader::new(&read_state(&dir, &info, &fis)).unwrap_err();
        // The metadata input is closed first, by its try-with-resources.
        assert_eq!(log.closed()[before..], ["_0.psm", "_0.doc"]);
    }

    /// `close()` is `IOUtils.close(docIn, posIn, payIn)`
    /// (`Lucene104PostingsReader.java:209-212`): a failing `.doc` does not
    /// keep `.pos` and `.pay` open, and its failure is the one raised.
    #[test]
    fn close_closes_every_input_past_a_failure() {
        let (dir, _tracking, log) = tracking_directory();
        let info = test_segment_info("_0", 10);
        let fis = positions();
        write_empty(&dir, &info, &fis);
        let reader = Lucene104PostingsReader::new(&read_state(&dir, &info, &fis)).unwrap();
        let before = log.closed().len();
        log.fail_close("_0.doc");
        let error = reader.close().unwrap_err();
        assert!(format!("{error}").contains("_0.doc"), "{error}");
        assert_eq!(log.closed()[before..], ["_0.doc", "_0.pos", "_0.pay"]);
    }
}
