//! Postings iteration abstractions ported from `org.apache.lucene.index`.
//!
//! This module provides [`PostingsEnum`], the low-level iterator over the
//! inverted index for a single term, plus the impact-related types used by
//! block-max WAND.

#![deny(unsafe_code)]

use crate::error::Result;
use crate::search::DocIdSetIterator;

/// Request no optional information from a postings enum.
///
/// Equivalent to `PostingsEnum.NONE`.
pub const POSTINGS_ENUM_NONE: i32 = 0x00;

/// Request term frequencies.
///
/// Equivalent to `PostingsEnum.FREQS`, `1 << 3` (`PostingsEnum.java:40`).
pub const POSTINGS_ENUM_FREQS: i32 = 1 << 3;

/// Request term positions.
///
/// Equivalent to `PostingsEnum.POSITIONS`, `FREQS | 1 << 4`
/// (`PostingsEnum.java:46`).
pub const POSTINGS_ENUM_POSITIONS: i32 = POSTINGS_ENUM_FREQS | 1 << 4;

/// Request term offsets.
///
/// Equivalent to `PostingsEnum.OFFSETS`, `POSITIONS | 1 << 5`
/// (`PostingsEnum.java:52`).
pub const POSTINGS_ENUM_OFFSETS: i32 = POSTINGS_ENUM_POSITIONS | 1 << 5;

/// Request term payloads.
///
/// Equivalent to `PostingsEnum.PAYLOADS`, `POSITIONS | 1 << 6`
/// (`PostingsEnum.java:58`).
pub const POSTINGS_ENUM_PAYLOADS: i32 = POSTINGS_ENUM_POSITIONS | 1 << 6;

/// Request everything (frequencies, positions, payloads and offsets).
///
/// Equivalent to `PostingsEnum.ALL`.
pub const POSTINGS_ENUM_ALL: i32 = POSTINGS_ENUM_OFFSETS | POSTINGS_ENUM_PAYLOADS;

/// Returns `true` if `feature` is requested in `flags`.
///
/// Equivalent to `PostingsEnum.featureRequested(int, short)`.
pub fn feature_requested(flags: i32, feature: i32) -> bool {
    (flags & feature) == feature
}

/// Iterator over the postings of a single term.
///
/// Equivalent to `org.apache.lucene.index.PostingsEnum`.
///
/// The iterator is initially unpositioned; callers must call [`next_doc`]
/// before using any per-document method.
///
/// [`next_doc`]: crate::search::DocIdSetIterator::next_doc
/// [`Display`](std::fmt::Display) is a supertrait because
/// `MultiPostingsEnum.EnumWithSlice` renders the enumeration it wraps: every
/// Java `PostingsEnum` has a `toString()`, inherited from `Object` unless
/// overridden.
pub trait PostingsEnum: DocIdSetIterator + std::fmt::Display {
    /// Returns the term frequency in the current document, or `1` if the field
    /// was indexed with `IndexOptions::DOCS`.
    fn freq(&self) -> Result<i32>;

    /// Returns the next position, or `-1` if positions were not indexed.
    fn next_position(&mut self) -> Result<i32>;

    /// Returns the start offset for the current position, or `-1` if offsets
    /// were not indexed.
    fn start_offset(&self) -> i32;

    /// Returns the end offset for the current position, or `-1` if offsets were
    /// not indexed.
    fn end_offset(&self) -> i32;

    /// Returns the payload at the current position, or `None` if no payload was
    /// indexed.
    fn get_payload(&self) -> Result<Option<&[u8]>>;

    /// Fills `buffer` with doc IDs and frequencies starting at the current doc
    /// ID and ending before `up_to`.
    ///
    /// The default implementation copies at most 16 `(doc, freq)` pairs.
    fn next_postings(&mut self, up_to: i32, buffer: &mut DocAndFloatFeatureBuffer) -> Result<()> {
        default_next_postings(self, up_to, buffer)
    }

    /// Returns this enum as [`std::any::Any`], so that a caller can test it for
    /// a concrete type and reach that type's members.
    ///
    /// This hook stands for Java's `instanceof` and cast on a `PostingsEnum`.
    /// Lucene's `postings(PostingsEnum reuse, int flags)` implementations test
    /// `reuse instanceof X` and, when it is, cast it and reset it in place:
    /// `FreqProxTermsWriter.SortingTermsEnum` (`FreqProxTermsWriter.java:176-222`),
    /// `MappedMultiFields.MappedMultiTermsEnum` (`MappedMultiFields.java:116-134`),
    /// `MultiTermsEnum` (`MultiTermsEnum.java:315-350`),
    /// `FreqProxFields.FreqProxTermsEnum` (`FreqProxFields.java:226-272`) and
    /// `Lucene104PostingsReader` (`Lucene104PostingsReader.java:256-264`). Rust cannot narrow
    /// a `dyn PostingsEnum` to a concrete type, so the question is asked of the
    /// enum itself, in the same shape as
    /// [`StoredFieldsReader::as_any`](crate::codecs::stored_fields::StoredFieldsReader::as_any).
    ///
    /// The default answers `None`, which is the `false` branch of every
    /// `instanceof`; only the types some Lucene `postings` method tests for
    /// override it, with `Some(self)`. The reference is mutable because every
    /// one of those callers resets the enum it narrowed, and the boxed enum it
    /// came in keeps its allocation: the enum handed back is the very object
    /// that was offered for reuse, exactly as in Java.
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        None
    }

    /// Hands the boxed enum over as `Box<dyn Any>`, so that a caller that
    /// already identified its concrete type (through
    /// [`DocIdSetIterator::disi_as_any`]) can own it as that type.
    ///
    /// **This has no counterpart in Lucene 10.6.1.** It is a devirtualisation
    /// hook (rmp #679–#682): Java's JIT inlines the monomorphic postings calls
    /// of the phrase matchers, which this port can only do by calling the
    /// concrete enum statically. The default answers `None` and drops the
    /// enum, so a caller asks only after `disi_as_any` named the type; only
    /// the core's own enums the fast paths know override it, with
    /// `Some(self)`.
    #[doc(hidden)]
    fn into_any(self: Box<Self>) -> Option<Box<dyn std::any::Any>> {
        None
    }
}

/// The body of `PostingsEnum.nextPostings(int, DocAndFloatFeatureBuffer)`
/// (`PostingsEnum.java:134-144`), which an override reaches as
/// `super.nextPostings(upTo, buffer)`: at most 16 `(doc, freq)` pairs.
///
/// # Errors
///
/// What the enum's `freq` and `next_doc` throw.
pub fn default_next_postings<P: PostingsEnum + ?Sized>(
    pe: &mut P,
    up_to: i32,
    buffer: &mut DocAndFloatFeatureBuffer,
) -> Result<()> {
    let batch_size = 16; // arbitrary
    buffer.grow_no_copy(batch_size);
    let mut size = 0;
    let mut doc = pe.doc_id();
    while doc < up_to && size < batch_size {
        buffer.docs[size] = doc;
        buffer.features[size] = pe.freq()? as f32;
        size += 1;
        doc = pe.next_doc()?;
    }
    buffer.size = size;
    Ok(())
}

/// Buffer of doc IDs paired with float-valued features.
///
/// Equivalent to `org.apache.lucene.search.DocAndFloatFeatureBuffer`.
#[derive(Debug, Default, Clone)]
pub struct DocAndFloatFeatureBuffer {
    /// Doc IDs.
    pub docs: Vec<i32>,
    /// Float-valued features (typically frequencies or scores).
    pub features: Vec<f32>,
    /// Number of valid entries.
    pub size: usize,
}

impl DocAndFloatFeatureBuffer {
    /// Creates an empty buffer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Grows both arrays to store at least `min_size` entries.
    pub fn grow_no_copy(&mut self, min_size: usize) {
        if self.docs.len() < min_size {
            self.docs = vec![0; crate::util::ArrayUtil::oversize(min_size, size_of::<i32>())];
            self.features = vec![0.0; self.docs.len()];
        }
    }

    /// Removes entries whose doc ID is unset in `live_docs`.
    ///
    /// Equivalent to `DocAndFloatFeatureBuffer.apply(Bits)`, whose loop is
    /// [`Bits::retain_set`](crate::util::Bits::retain_set).
    pub fn apply(&mut self, live_docs: &dyn crate::util::Bits) {
        let size = self.size;
        self.size = live_docs.retain_set(&mut self.docs[..size], &mut self.features[..size]);
    }
}

/// Source of upcoming impacts for a postings list.
///
/// Equivalent to `org.apache.lucene.index.ImpactsSource`.
pub trait ImpactsSource {
    /// Shallow-advances to `target`.
    fn advance_shallow(&mut self, target: i32) -> Result<()>;

    /// Returns information about upcoming impacts.
    ///
    /// Java's `getImpacts()` returns either a view the source keeps as a field
    /// (`Lucene104PostingsReader.BlockPostingsEnum.impacts`,
    /// `Lucene104PostingsReader.java:1353-1408`) or a `new Impacts()` built by
    /// the call (`SlowImpactsEnum.java:85-88`, `ExactPhraseMatcher.java:245-251`,
    /// `SynonymQuery.java:441-453`); [`ImpactsRef`] carries either. The view
    /// borrows the source, so the source cannot move while it is read, which
    /// is Java's contract: the impacts are only valid until the source is
    /// advanced.
    fn get_impacts(&mut self) -> Result<ImpactsRef<'_>>;
}

/// The [`Impacts`] an [`ImpactsSource::get_impacts`] call returns.
///
/// Java returns an `Impacts` reference, which is either a field of the source
/// or a new object; Rust names the two cases. Both dereference to the view.
pub enum ImpactsRef<'a> {
    /// A view the source owns and lends: Java's `return impacts;` of a field
    /// (`Lucene104PostingsReader.java:1353-1408`).
    Borrowed(&'a mut (dyn Impacts + 'static)),
    /// A view built by the call: Java's `return new Impacts() { ... }`. It may
    /// borrow the source, as Java's anonymous classes read its fields.
    Owned(Box<dyn Impacts + 'a>),
    /// A view a source shared through a `RefCell` lends, held with the
    /// `RefCell`'s borrow: the
    /// [`SharedPostings`](crate::search::phrase_matcher::SharedPostings)
    /// divergence (Java hands one `ImpactsEnum` object to several
    /// collaborators), with the view of the shared enum itself.
    Guarded(std::cell::RefMut<'a, dyn Impacts + 'static>),
}

impl std::fmt::Debug for ImpactsRef<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self {
            Self::Borrowed(_) => "Borrowed",
            Self::Owned(_) => "Owned",
            Self::Guarded(_) => "Guarded",
        };
        f.debug_tuple("ImpactsRef").field(&kind).finish()
    }
}

impl<'a> std::ops::Deref for ImpactsRef<'a> {
    type Target = dyn Impacts + 'a;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(view) => &**view,
            Self::Owned(view) => &**view,
            Self::Guarded(view) => &**view,
        }
    }
}

impl std::ops::DerefMut for ImpactsRef<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Borrowed(view) => &mut **view,
            Self::Owned(view) => &mut **view,
            Self::Guarded(view) => &mut **view,
        }
    }
}

/// Extension of [`PostingsEnum`] that also exposes impacts.
///
/// Equivalent to `org.apache.lucene.index.ImpactsEnum`.
pub trait ImpactsEnum: PostingsEnum + ImpactsSource {}

/// Information about upcoming impacts, i.e. `(freq, norm)` pairs.
///
/// Equivalent to `org.apache.lucene.index.Impacts`.
pub trait Impacts {
    /// Number of impact levels available.
    fn num_levels(&self) -> i32;

    /// Maximum inclusive doc ID for which [`Self::get_impacts`] at `level` is
    /// valid.
    fn doc_id_up_to(&self, level: i32) -> i32;

    /// Returns the impacts at the given level.
    ///
    /// Equivalent to `Impacts.getImpacts(int)`, which returns a buffer the view
    /// may refill on the next call (`Lucene104PostingsReader.java:1375-1393`
    /// returns the enum's one `impactBuffer`): the borrow keeps the returned
    /// buffer valid exactly that long.
    fn get_impacts(&mut self, level: i32) -> &FreqAndNormBuffer;
}

/// The single impact `(Integer.MAX_VALUE, 1L)` the dummy impacts report: the
/// buffer `SlowImpactsEnum.getImpacts()` (`SlowImpactsEnum.java:85-109`) and
/// `SloppyPhraseMatcher`'s impacts (`SloppyPhraseMatcher.java:111-131`) build
/// for every view and fill with that one constant entry.
///
/// PERF: one shared, never-written buffer instead of one per view; its content
/// is the constant every such buffer holds.
pub(crate) static DUMMY_IMPACT: std::sync::LazyLock<FreqAndNormBuffer> =
    std::sync::LazyLock::new(|| {
        let mut buffer = FreqAndNormBuffer::new();
        buffer.add(i32::MAX, 1);
        buffer
    });

/// Buffer of term frequencies paired with length-normalization factors.
///
/// Equivalent to `org.apache.lucene.index.FreqAndNormBuffer`.
#[derive(Debug, Default, Clone)]
pub struct FreqAndNormBuffer {
    /// Term frequencies.
    pub freqs: Vec<i32>,
    /// Length normalization factors.
    pub norms: Vec<i64>,
    /// Number of valid entries.
    pub size: usize,
}

impl FreqAndNormBuffer {
    /// Creates an empty buffer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Grows both arrays to store at least `min_size` entries.
    pub fn grow_no_copy(&mut self, min_size: usize) {
        if self.freqs.len() < min_size {
            self.freqs = vec![0; crate::util::ArrayUtil::oversize(min_size, size_of::<i32>())];
            self.norms = vec![0; self.freqs.len()];
        }
    }

    /// Adds a `(freq, norm)` pair at the end of the buffer.
    pub fn add(&mut self, freq: i32, norm: i64) {
        if self.freqs.len() == self.size {
            let new_len = (self.size + 1).max(self.freqs.len() * 2 + 1);
            self.freqs.resize(new_len, 0);
            self.norms.resize(new_len, 0);
        }
        self.freqs[self.size] = freq;
        self.norms[self.size] = norm;
        self.size += 1;
    }
}

/// An empty [`PostingsEnum`] instance, for tests only: Lucene has no such
/// class.
#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct EmptyPostingsEnum;

#[cfg(test)]
impl Default for EmptyPostingsEnum {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
impl EmptyPostingsEnum {
    /// Creates an empty postings enum.
    pub(crate) fn new() -> Self {
        Self
    }
}

#[cfg(test)]
impl DocIdSetIterator for EmptyPostingsEnum {
    fn doc_id(&self) -> i32 {
        crate::search::NO_MORE_DOCS
    }

    fn next_doc(&mut self) -> Result<i32> {
        Ok(crate::search::NO_MORE_DOCS)
    }

    fn advance(&mut self, _target: i32) -> Result<i32> {
        Ok(crate::search::NO_MORE_DOCS)
    }

    fn cost(&self) -> i64 {
        0
    }
}

#[cfg(test)]
impl std::fmt::Display for EmptyPostingsEnum {
    /// Port-only: Lucene 10.6.1 has no `PostingsEnum.EMPTY` counterpart —
    /// `TermsEnum.EMPTY` exists, but its postings method throws. Rendered under
    /// its own name.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EmptyPostingsEnum")
    }
}

#[cfg(test)]
impl PostingsEnum for EmptyPostingsEnum {
    fn freq(&self) -> Result<i32> {
        Ok(0)
    }

    fn next_position(&mut self) -> Result<i32> {
        Ok(-1)
    }

    fn start_offset(&self) -> i32 {
        -1
    }

    fn end_offset(&self) -> i32 {
        -1
    }

    fn get_payload(&self) -> Result<Option<&[u8]>> {
        Ok(None)
    }
}

// -----------------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::{DocIdSetIterator, NO_MORE_DOCS};
    use crate::util::BytesRef;

    /// Stub postings enum backed by a list of `(doc, freq, positions, offsets,
    /// payload)` entries.
    struct VecPostingsEnum {
        docs: Vec<i32>,
        freqs: Vec<i32>,
        pos: Vec<Vec<i32>>,
        start_offsets: Vec<Vec<i32>>,
        end_offsets: Vec<Vec<i32>>,
        payloads: Vec<Option<BytesRef>>,
        idx: i32,
        pos_idx: i32,
    }

    impl VecPostingsEnum {
        fn new(
            docs: Vec<i32>,
            freqs: Vec<i32>,
            pos: Vec<Vec<i32>>,
            start_offsets: Vec<Vec<i32>>,
            end_offsets: Vec<Vec<i32>>,
            payloads: Vec<Option<BytesRef>>,
        ) -> Self {
            Self {
                docs,
                freqs,
                pos,
                start_offsets,
                end_offsets,
                payloads,
                idx: -1,
                pos_idx: -1,
            }
        }
    }

    impl DocIdSetIterator for VecPostingsEnum {
        fn doc_id(&self) -> i32 {
            if self.idx < 0 {
                -1
            } else if self.idx as usize >= self.docs.len() {
                NO_MORE_DOCS
            } else {
                self.docs[self.idx as usize]
            }
        }

        fn next_doc(&mut self) -> Result<i32> {
            self.pos_idx = -1;
            self.idx += 1;
            if self.idx as usize >= self.docs.len() {
                Ok(NO_MORE_DOCS)
            } else {
                Ok(self.docs[self.idx as usize])
            }
        }

        fn advance(&mut self, target: i32) -> Result<i32> {
            self.pos_idx = -1;
            let start = (self.idx + 1).max(0) as usize;
            match self.docs[start..].iter().position(|&d| d >= target) {
                Some(p) => {
                    self.idx = (start + p) as i32;
                    Ok(self.docs[start + p])
                }
                None => {
                    self.idx = self.docs.len() as i32;
                    Ok(NO_MORE_DOCS)
                }
            }
        }

        fn cost(&self) -> i64 {
            self.docs.len() as i64
        }
    }

    impl std::fmt::Display for VecPostingsEnum {
        /// Test double; it renders under its own name. `Display` is required
        /// because `TermsEnum`/`PostingsEnum` carry it as a supertrait, standing in
        /// for the `toString()` every Java enumeration inherits from `Object`.
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("VecPostingsEnum")
        }
    }

    impl PostingsEnum for VecPostingsEnum {
        fn freq(&self) -> Result<i32> {
            Ok(self.freqs[self.idx as usize])
        }

        fn next_position(&mut self) -> Result<i32> {
            self.pos_idx += 1;
            if self.pos_idx as usize >= self.pos[self.idx as usize].len() {
                Ok(-1)
            } else {
                Ok(self.pos[self.idx as usize][self.pos_idx as usize])
            }
        }

        fn start_offset(&self) -> i32 {
            if self.pos_idx < 0
                || self.pos_idx as usize >= self.start_offsets[self.idx as usize].len()
            {
                -1
            } else {
                self.start_offsets[self.idx as usize][self.pos_idx as usize]
            }
        }

        fn end_offset(&self) -> i32 {
            if self.pos_idx < 0
                || self.pos_idx as usize >= self.end_offsets[self.idx as usize].len()
            {
                -1
            } else {
                self.end_offsets[self.idx as usize][self.pos_idx as usize]
            }
        }

        fn get_payload(&self) -> Result<Option<&[u8]>> {
            if self.idx < 0 || self.idx as usize >= self.payloads.len() {
                Ok(None)
            } else {
                Ok(self.payloads[self.idx as usize].as_ref().map(|b| b.slice()))
            }
        }
    }

    /// rmp #768: `apply` keeps the pairs whose bit is set, in their order, as
    /// the loop of `DocAndFloatFeatureBuffer.apply(Bits)` does.
    #[test]
    fn apply_keeps_the_entries_whose_bit_is_set() {
        use crate::util::FixedBitSet;
        for (len, step) in [
            (0usize, 1usize),
            (1, 1),
            (1, 2),
            (128, 3),
            (300, 7),
            (300, 1),
        ] {
            let mut bits = FixedBitSet::new(1000);
            (0..1000).step_by(step).for_each(|i| bits.set(i));
            let mut buffer = DocAndFloatFeatureBuffer::new();
            buffer.grow_no_copy(len + 5);
            buffer.size = len;
            for i in 0..len {
                buffer.docs[i] = (i * 3 + 1) as i32;
                buffer.features[i] = i as f32 + 0.5;
            }
            let expected: Vec<(i32, f32)> = (0..len)
                .map(|i| ((i * 3 + 1) as i32, i as f32 + 0.5))
                .filter(|&(doc, _)| (doc as usize).is_multiple_of(step))
                .collect();
            buffer.apply(&bits);
            let kept: Vec<(i32, f32)> = (0..buffer.size)
                .map(|i| (buffer.docs[i], buffer.features[i]))
                .collect();
            assert_eq!(kept, expected, "{len} docs, every {step}th bit");
        }
    }

    #[test]
    fn empty_postings_enum_is_exhausted() {
        let mut it = EmptyPostingsEnum::new();
        assert_eq!(it.doc_id(), NO_MORE_DOCS);
        assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);
        assert_eq!(it.freq().unwrap(), 0);
    }

    #[test]
    fn postings_flags_match_java_values() {
        // The literal values of `PostingsEnum.java:34-64`; the Java oracle
        // comparison lives in `tests/postings_portability.rs`.
        assert_eq!(POSTINGS_ENUM_NONE, 0);
        assert_eq!(POSTINGS_ENUM_FREQS, 8);
        assert_eq!(POSTINGS_ENUM_POSITIONS, 24);
        assert_eq!(POSTINGS_ENUM_OFFSETS, 56);
        assert_eq!(POSTINGS_ENUM_PAYLOADS, 88);
        assert_eq!(POSTINGS_ENUM_ALL, 120);
    }

    #[test]
    fn feature_requested_detects_exact_flag() {
        assert!(feature_requested(POSTINGS_ENUM_FREQS, POSTINGS_ENUM_FREQS));
        assert!(!feature_requested(POSTINGS_ENUM_NONE, POSTINGS_ENUM_FREQS));
        assert!(feature_requested(
            POSTINGS_ENUM_ALL,
            POSTINGS_ENUM_POSITIONS
        ));
    }

    #[test]
    fn vec_postings_enum_iterates_docs_freqs_positions_offsets_payloads() {
        let mut it = VecPostingsEnum::new(
            vec![1, 5, 10],
            vec![2, 1, 3],
            vec![vec![0, 2], vec![0], vec![0, 1, 2]],
            vec![vec![0, 4], vec![0], vec![0, 2, 4]],
            vec![vec![3, 6], vec![5], vec![1, 3, 5]],
            vec![
                Some(BytesRef::new(vec![0x01])),
                None,
                Some(BytesRef::new(vec![0x02, 0x03])),
            ],
        );

        assert_eq!(it.next_doc().unwrap(), 1);
        assert_eq!(it.freq().unwrap(), 2);
        assert_eq!(it.next_position().unwrap(), 0);
        assert_eq!(it.start_offset(), 0);
        assert_eq!(it.end_offset(), 3);
        assert_eq!(it.next_position().unwrap(), 2);
        assert_eq!(it.start_offset(), 4);
        assert_eq!(it.end_offset(), 6);
        assert_eq!(it.get_payload().unwrap(), Some(&[0x01][..]));

        assert_eq!(it.next_doc().unwrap(), 5);
        assert_eq!(it.freq().unwrap(), 1);
        assert_eq!(it.next_position().unwrap(), 0);
        assert_eq!(it.get_payload().unwrap(), None);

        assert_eq!(it.advance(9).unwrap(), 10);
        assert_eq!(it.freq().unwrap(), 3);
        assert_eq!(it.next_position().unwrap(), 0);
        assert_eq!(it.start_offset(), 0);
        assert_eq!(it.end_offset(), 1);
        assert_eq!(it.get_payload().unwrap(), Some(&[0x02, 0x03][..]));

        assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);
    }

    #[test]
    fn next_postings_default_fills_buffer() {
        let mut it = VecPostingsEnum::new(
            vec![0, 2, 4, 6],
            vec![1, 2, 3, 4],
            vec![vec![], vec![], vec![], vec![]],
            vec![vec![], vec![], vec![], vec![]],
            vec![vec![], vec![], vec![], vec![]],
            vec![None, None, None, None],
        );
        it.next_doc().unwrap();
        let mut buffer = DocAndFloatFeatureBuffer::new();
        it.next_postings(100, &mut buffer).unwrap();
        assert_eq!(buffer.size, 4);
        assert_eq!(buffer.docs[..4], [0, 2, 4, 6]);
        assert_eq!(buffer.features[..4], [1.0, 2.0, 3.0, 4.0]);
    }

    #[test]
    fn freq_and_norm_buffer_adds_pairs() {
        let mut buf = FreqAndNormBuffer::new();
        buf.add(1, 10);
        buf.add(2, 20);
        assert_eq!(buf.size, 2);
        assert_eq!(buf.freqs[..2], [1, 2]);
        assert_eq!(buf.norms[..2], [10, 20]);
    }
}
