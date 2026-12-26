//! Base doc-id iteration abstractions ported from `org.apache.lucene.search`.
//!
//! This module provides [`DocIdSetIterator`], the fundamental iterator over a
//! non-decreasing sequence of document identifiers, and [`AcceptDocs`], the
//! higher-level filtering abstraction used by codec producers to respect live
//! documents.

#![deny(unsafe_code)]

use std::sync::Arc;

use crate::error::{LuceneError, LuceneErrorKind, Result};
use crate::search::conjunction_disi::{ConjunctionOp, ConjunctionParts};
use crate::util::{bit_set_of, BitSet, BitSetIterator, Bits, FixedBitSet};

/// Sentinel returned by [`DocIdSetIterator`] methods when no more documents
/// are available.
///
/// Equivalent to `DocIdSetIterator.NO_MORE_DOCS` in Java Lucene.
pub const NO_MORE_DOCS: i32 = i32::MAX;

/// Port of `org.apache.lucene.search.DocIdSetIterator`.
///
/// Iterator over a non-decreasing set of doc IDs.
///
/// The contract mirrors `org.apache.lucene.search.DocIdSetIterator`:
/// - On construction the iterator is unpositioned and [`doc_id`](Self::doc_id)
///   returns `-1`.
/// - [`next_doc`](Self::next_doc) and [`advance`](Self::advance) move forward
///   and return the new current doc ID or [`NO_MORE_DOCS`].
/// - Once exhausted, the iterator must not be used again.
pub trait DocIdSetIterator {
    /// This object's `toString()`, as the `ExitableDirectoryReader` messages
    /// render it.
    ///
    /// The default is `java.lang.Object.toString()`, which applies to every
    /// Lucene class that declares no `toString()`: see
    /// [`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in).
    /// It names the Rust type; an implementation porting a Lucene class
    /// overrides it with that class's binary name or its own `toString()`.
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(std::any::type_name::<Self>())
    }

    /// Whether this iterator is the view of a two-phase iterator that
    /// `TwoPhaseIterator.asDocIdSetIterator` returns, which is when
    /// `TwoPhaseIterator.unwrap(DocIdSetIterator)` (`TwoPhaseIterator.java`)
    /// returns non-null.
    ///
    /// Java tests the iterator's class with `instanceof`; the wrapper declares
    /// itself here. The default answers `false`.
    fn wraps_two_phase_iterator(&self) -> bool {
        false
    }

    /// Returns the current doc ID.
    ///
    /// Returns `-1` if the iterator has not yet been positioned, and
    /// [`NO_MORE_DOCS`] if it has been exhausted.
    fn doc_id(&self) -> i32;

    /// Advances to the next document in the set and returns it.
    ///
    /// Returns [`NO_MORE_DOCS`] if there are no more documents.
    fn next_doc(&mut self) -> Result<i32>;

    /// Advances to the first document whose doc ID is greater than or equal to
    /// `target` and returns it.
    ///
    /// Returns [`NO_MORE_DOCS`] if `target` is past the highest matching doc.
    fn advance(&mut self, target: i32) -> Result<i32>;

    /// Returns an estimate of the number of documents this iterator might
    /// match.
    fn cost(&self) -> i64;

    /// Slow (linear) implementation of [`Self::advance`] relying on
    /// [`Self::next_doc`].
    fn slow_advance(&mut self, target: i32) -> Result<i32> {
        debug_assert!(self.doc_id() < target);
        loop {
            let doc = self.next_doc()?;
            if doc >= target {
                return Ok(doc);
            }
        }
    }

    /// Loads doc IDs in `[doc_id(), up_to)` into `bit_set` at indices
    /// `doc - offset`.
    ///
    /// The default implementation is functionally equivalent to:
    ///
    /// ```text
    /// for (int doc = docID(); doc < upTo; doc = nextDoc()) {
    ///   bitSet.set(doc - offset);
    /// }
    /// ```
    ///
    /// The iterator is advanced to the first doc ID that is `>= up_to`.
    #[allow(clippy::wrong_self_convention)]
    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        default_into_bit_set(self, up_to, bit_set, offset)
    }

    /// Copies doc IDs of this iterator into `docs`, starting at the current
    /// [`doc_id`](Self::doc_id) and stopping before `up_to`, and returns the
    /// number of copied doc IDs.
    ///
    /// Equivalent to `DocIdSetIterator.intoArray(int, int[])`. At most
    /// `docs.len()` doc IDs are copied, so callers must call this method
    /// repeatedly in order to consume all doc IDs below `up_to`. Upon return,
    /// this iterator is positioned on the first doc ID that has not been
    /// copied.
    ///
    /// A return value of `0` means that this iterator has no doc ID left below
    /// `up_to`: implementations must never return `0` while doc IDs below
    /// `up_to` remain.
    ///
    /// `docs` must not be empty, and the behaviour is undefined if this
    /// iterator is unpositioned.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while iterating.
    // Lucene's name; the method fills a caller-supplied array rather than
    // consuming the iterator, so it takes `&mut self`.
    #[allow(clippy::wrong_self_convention)]
    fn into_array(&mut self, up_to: i32, docs: &mut [i32]) -> Result<usize> {
        default_into_array(self, up_to, docs)
    }

    /// Returns one past the end of the current run of consecutive matching doc
    /// IDs.
    ///
    /// The returned value is greater than [`Self::doc_id`], and every doc ID in
    /// `[doc_id(), doc_id_run_end())` matches the iterator.
    fn doc_id_run_end(&mut self) -> Result<i32> {
        debug_assert!(self.doc_id() != NO_MORE_DOCS);
        Ok(self.doc_id() + 1)
    }

    /// Returns this iterator as [`std::any::Any`], so that a caller can test
    /// it for a concrete type and reach that type's members.
    ///
    /// This hook stands for Java's `instanceof` and cast on a
    /// `DocIdSetIterator`, which Lucene uses to recognise a bit-set-backed
    /// iterator: `BitSetIterator.getBitSet(DocIdSetIterator, Class)`
    /// (`BitSetIterator.java:34-44`), `FixedBitSet.andNot(DocIdSetIterator)`
    /// (`FixedBitSet.java:670`), `AcceptDocs.createBitSet`
    /// (`AcceptDocs.java:95`) and `ConjunctionDISI.createConjunction`
    /// (`ConjunctionDISI.java:117`). Rust cannot narrow a
    /// `dyn DocIdSetIterator`, so the question is asked of the iterator itself,
    /// in the shape of
    /// [`PostingsEnum::as_any_mut`](crate::index::PostingsEnum::as_any_mut).
    /// The name differs from that hook's so that a `PostingsEnum`, which is
    /// also a `DocIdSetIterator`, has no two methods of one name.
    ///
    /// The default answers `None`, the `false` branch of every `instanceof`;
    /// only the types some Lucene `instanceof` tests for override it — and a
    /// wrapper Java does not have forwards it.
    fn disi_as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }

    /// The mutable form of [`disi_as_any`](Self::disi_as_any), for the
    /// callers that move a narrowed iterator: `BitSetConjunctionDISI` sets the
    /// current doc of the `BitSetIterator`s it narrowed
    /// (`ConjunctionDISI.java:326-328`).
    fn disi_as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        None
    }

    /// The owning form of [`disi_as_any_mut`](Self::disi_as_any_mut).
    ///
    /// **This has no counterpart in Lucene 10.6.1.** It is a devirtualisation
    /// hook (rmp #689), the norms counterpart of
    /// [`PostingsEnum::into_any`](crate::index::PostingsEnum::into_any):
    /// Java's JIT inlines the monomorphic `norms.advanceExact(doc)` and
    /// `norms.longValue()` calls of `TermScorer.score()`
    /// (`TermScorer.java:96-105`), which this port can only do by holding
    /// the concrete norms iterator. The default answers `None` and drops the
    /// iterator, so a caller asks only after `disi_as_any_mut` named the
    /// type; only the core's norms iterators override it, with `Some(self)`.
    #[doc(hidden)]
    fn disi_into_any(self: Box<Self>) -> Option<Box<dyn std::any::Any>> {
        None
    }

    /// The iterators and two-phase iterators this iterator adds to the
    /// conjunction it is a clause of.
    ///
    /// Equivalent to `ConjunctionDISI.addIterator`, whose class tests
    /// (`TwoPhaseIterator.unwrap`, `ConjunctionDISI`, `BitSetConjunctionDISI`)
    /// are asked of the iterator itself; see
    /// [`conjunction_disi`](crate::search::conjunction_disi). The default is
    /// the iterator as it is. An iterator whose class those tests recognise
    /// overrides it, together with [`conjunction_part`](Self::conjunction_part)
    /// and [`conjunction_confirm`](Self::conjunction_confirm), and a wrapper
    /// Java does not have forwards the three.
    fn conjunction_parts(&mut self) -> ConjunctionParts {
        ConjunctionParts::opaque(self)
    }

    /// Moves the iterator named `part` by
    /// [`conjunction_parts`](Self::conjunction_parts), and returns the
    /// document it is then on; `None` is this iterator.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while moving.
    fn conjunction_part(&mut self, _part: Option<usize>, op: ConjunctionOp<'_>) -> Result<i32> {
        op.apply_to(self)
    }

    /// `matches()` of the two-phase iterator named `two_phase` by
    /// [`conjunction_parts`](Self::conjunction_parts).
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while confirming; the default, for an
    /// iterator that names none, returns an
    /// [`IllegalState`](crate::error::LuceneErrorKind::IllegalState) error.
    fn conjunction_confirm(&mut self, _two_phase: usize) -> Result<bool> {
        Err(LuceneError::illegal_state(
            "this iterator adds no two-phase iterator to a conjunction".to_string(),
        ))
    }
}

/// The default body of [`DocIdSetIterator::into_bit_set`], which an override
/// reaches as Java's does through `super.intoBitSet`.
pub(crate) fn default_into_bit_set<T: DocIdSetIterator + ?Sized>(
    iterator: &mut T,
    up_to: i32,
    bit_set: &mut FixedBitSet,
    offset: i32,
) -> Result<()> {
    let mut doc = iterator.doc_id();
    debug_assert!(offset <= doc, "offset={offset} docID()={doc} upTo={up_to}");
    while doc < up_to {
        bit_set.set((doc - offset) as usize);
        doc = iterator.next_doc()?;
    }
    Ok(())
}

/// The default body of [`DocIdSetIterator::into_array`], which an override
/// reaches as Java's does through `super.intoArray`.
pub(crate) fn default_into_array<T: DocIdSetIterator + ?Sized>(
    iterator: &mut T,
    up_to: i32,
    docs: &mut [i32],
) -> Result<usize> {
    let mut size = 0;
    let mut doc = iterator.doc_id();
    while doc < up_to && size < docs.len() {
        docs[size] = doc;
        size += 1;
        doc = iterator.next_doc()?;
    }
    Ok(size)
}

/// An empty [`DocIdSetIterator`] instance.
///
/// Equivalent to `DocIdSetIterator.empty()`.
#[derive(Debug, Clone)]
pub struct EmptyDocIdSetIterator {
    range: RangeDocIdSetIterator,
}

impl Default for EmptyDocIdSetIterator {
    fn default() -> Self {
        Self::new()
    }
}

impl EmptyDocIdSetIterator {
    /// Creates an empty iterator.
    pub fn new() -> Self {
        Self {
            range: RangeDocIdSetIterator::new(0, 0),
        }
    }
}

impl DocIdSetIterator for EmptyDocIdSetIterator {
    /// `DocIdSetIterator.empty()` is a `RangeDocIdSetIterator(0, 0)` in Java.
    fn java_to_string(&self) -> String {
        self.range.java_to_string()
    }

    fn disi_as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn doc_id(&self) -> i32 {
        self.range.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.range.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.range.advance(target)
    }

    fn cost(&self) -> i64 {
        self.range.cost()
    }

    fn into_bit_set(
        &mut self,
        up_to: i32,
        bit_set: &mut crate::util::FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        self.range.into_bit_set(up_to, bit_set, offset)
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        self.range.doc_id_run_end()
    }
}

/// A [`DocIdSetIterator`] that matches all documents in `[0, max_doc)`.
///
/// Equivalent to `DocIdSetIterator.all(int)`.
#[derive(Debug, Clone)]
pub struct AllDocIdSetIterator {
    range: RangeDocIdSetIterator,
}

impl AllDocIdSetIterator {
    /// Creates an iterator matching all docs in `[0, max_doc)`.
    ///
    /// # Errors
    ///
    /// Returns `LuceneErrorKind::IllegalArgument` if `max_doc` is negative.
    pub fn new(max_doc: i32) -> Result<Self> {
        if max_doc < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "maxDoc must be >= 0, but got maxDoc={max_doc}"
            )));
        }
        Ok(Self {
            range: RangeDocIdSetIterator::new(0, max_doc),
        })
    }
}

impl DocIdSetIterator for AllDocIdSetIterator {
    /// `DocIdSetIterator$RangeDocIdSetIterator` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.search.DocIdSetIterator$RangeDocIdSetIterator",
        )
    }
    /// Java tests the class of this iterator (`TestPointQueries.java:2153, 2164`).
    fn disi_as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn doc_id(&self) -> i32 {
        self.range.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.range.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.range.advance(target)
    }

    fn cost(&self) -> i64 {
        self.range.cost()
    }

    /// `DocIdSetIterator.all(int)` is a `RangeDocIdSetIterator`, so its
    /// `intoBitSet` override applies (`DocIdSetIterator.java:92-100`).
    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        self.range.into_bit_set(up_to, bit_set, offset)
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        self.range.doc_id_run_end()
    }
}

/// A [`DocIdSetIterator`] that matches documents in `[min_doc, max_doc)`.
///
/// Equivalent to `DocIdSetIterator.range(int, int)`.
#[derive(Debug, Clone)]
pub struct RangeDocIdSetIterator {
    min_doc: i32,
    max_doc: i32,
    doc: i32,
}

impl RangeDocIdSetIterator {
    fn new(min_doc: i32, max_doc: i32) -> Self {
        debug_assert!(min_doc <= max_doc);
        Self {
            min_doc,
            max_doc,
            doc: -1,
        }
    }

    /// Creates an iterator over `[min_doc, max_doc)`.
    ///
    /// # Errors
    ///
    /// Returns `LuceneErrorKind::IllegalArgument` if `min_doc` is negative or
    /// `min_doc >= max_doc`.
    pub fn range(min_doc: i32, max_doc: i32) -> Result<Self> {
        if min_doc >= max_doc {
            return Err(LuceneError::illegal_argument(format!(
                "minDoc must be < maxDoc but got minDoc={min_doc} maxDoc={max_doc}"
            )));
        }
        if min_doc < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "minDoc must be >= 0 but got minDoc={min_doc}"
            )));
        }
        Ok(Self::new(min_doc, max_doc))
    }
}

impl DocIdSetIterator for RangeDocIdSetIterator {
    /// `DocIdSetIterator$RangeDocIdSetIterator` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.search.DocIdSetIterator$RangeDocIdSetIterator",
        )
    }
    /// Java tests the class of this iterator (`TestPointQueries.java:2153, 2164`).
    fn disi_as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn doc_id(&self) -> i32 {
        self.doc
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.advance(self.doc + 1)
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        if target >= self.max_doc {
            self.doc = NO_MORE_DOCS;
        } else if target < self.min_doc {
            self.doc = self.min_doc;
        } else {
            self.doc = target;
        }
        Ok(self.doc)
    }

    fn cost(&self) -> i64 {
        (self.max_doc - self.min_doc) as i64
    }

    /// Sets the whole run `[doc_id(), min(up_to, max_doc))` with one range
    /// fill, then advances past it.
    ///
    /// Equivalent to `RangeDocIdSetIterator.intoBitSet(int, FixedBitSet, int)`
    /// (`DocIdSetIterator.java:92-100`).
    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        debug_assert!(
            offset <= self.doc,
            "offset={offset} docID()={} upTo={up_to}",
            self.doc
        );
        // PERF: one word-level fill instead of one `set` and one `next_doc`
        // per document.
        let up_to = up_to.min(self.max_doc);
        if up_to > self.doc {
            bit_set.set_range((self.doc - offset) as usize, (up_to - offset) as usize);
            self.advance(up_to)?;
        }
        Ok(())
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        debug_assert!(self.doc != NO_MORE_DOCS);
        Ok(self.max_doc)
    }
}

/// Returns an empty [`DocIdSetIterator`].
///
/// Convenience equivalent to `DocIdSetIterator.empty()`.
pub fn empty() -> EmptyDocIdSetIterator {
    EmptyDocIdSetIterator::new()
}

/// Returns a [`DocIdSetIterator`] matching all documents in `[0, max_doc)`.
///
/// Convenience equivalent to `DocIdSetIterator.all(int)`.
pub fn all(max_doc: i32) -> Result<AllDocIdSetIterator> {
    AllDocIdSetIterator::new(max_doc)
}

/// Returns a [`DocIdSetIterator`] matching documents in `[min_doc, max_doc)`.
///
/// Convenience equivalent to `DocIdSetIterator.range(int, int)`.
pub fn range(min_doc: i32, max_doc: i32) -> Result<RangeDocIdSetIterator> {
    RangeDocIdSetIterator::range(min_doc, max_doc)
}

/// Supplier of [`DocIdSetIterator`] instances.
///
/// Equivalent to Lucene's `IOSupplier<DocIdSetIterator>`.
pub trait DocIdSetIteratorSupplier {
    /// Returns a new iterator, or `None` for Java's `null`, which
    /// `AcceptDocs` rejects with a `NullPointerException`
    /// (`AcceptDocs.java:204`).
    fn get(&mut self) -> Result<Option<Box<dyn DocIdSetIterator>>>;
}

impl<F> DocIdSetIteratorSupplier for F
where
    F: FnMut() -> Result<Box<dyn DocIdSetIterator>>,
{
    fn get(&mut self) -> Result<Option<Box<dyn DocIdSetIterator>>> {
        (self)().map(Some)
    }
}

/// `Objects.requireNonNull(value)`: a `NullPointerException` with a `null`
/// message for `None`.
fn require_non_null<T>(value: Option<T>) -> Result<T> {
    value.ok_or(LuceneError::from(LuceneErrorKind::Unchecked {
        class: "java.lang.NullPointerException",
        message: None,
        cause: None,
    }))
}

/// Higher-level abstraction for document acceptance filtering.
///
/// Equivalent to `org.apache.lucene.search.AcceptDocs`.
pub trait AcceptDocs {
    /// Random access to accepted docs, or `None` if all documents are accepted.
    ///
    /// The bits are shared, as Java's `AcceptDocs.bits()` hands out a reference
    /// that callers may keep and wrap.
    fn bits(&mut self) -> Result<Option<Arc<dyn Bits>>>;

    /// Sequential access to accepted docs.
    fn iterator(&mut self) -> Result<Box<dyn DocIdSetIterator>>;

    /// Approximate number of accepted docs.
    fn cost(&mut self) -> Result<i64>;
}

/// AcceptDocs backed by a [`Bits`] instance representing live documents.
///
/// Equivalent to `AcceptDocs.BitsAcceptDocs`.
#[derive(Clone)]
pub struct BitsAcceptDocs {
    bits: Option<Arc<dyn Bits>>,
    /// `bits` narrowed to a `BitSet`, when it is one: Java's
    /// `bits instanceof BitSet bitSet` (`AcceptDocs.java:130, 144`).
    bit_set: Option<Arc<dyn BitSet>>,
    /// Java's `maxDoc` field: the segment's `maxDoc`, or the cardinality of
    /// `bits` when it is a `BitSet` (`AcceptDocs.java:130-134`).
    max_doc: i32,
}

impl std::fmt::Debug for BitsAcceptDocs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BitsAcceptDocs")
            .field("max_doc", &self.max_doc)
            .field("has_bits", &self.bits.is_some())
            .finish()
    }
}

impl BitsAcceptDocs {
    /// Creates [`AcceptDocs`] from a [`Bits`] instance.
    ///
    /// `bits == None` is interpreted as matching all documents, like
    /// `LeafReader.getLiveDocs()` returning `null`.
    ///
    /// # Errors
    ///
    /// Returns `LuceneErrorKind::IllegalArgument` if the provided bits have a
    /// length different from `max_doc`.
    pub fn from_live_docs(bits: Option<Box<dyn Bits>>, max_doc: i32) -> Result<Self> {
        if let Some(bits) = bits.as_ref() {
            if bits.length() != max_doc as usize {
                return Err(LuceneError::illegal_argument(format!(
                    "Bits length = {} != maxDoc = {max_doc}",
                    bits.length()
                )));
            }
        }
        let bits: Option<Arc<dyn Bits>> = bits.map(Arc::from);
        let bit_set = bits
            .as_ref()
            .and_then(|bits| Arc::clone(bits).as_shared_bit_set());
        // `this.maxDoc = Objects.requireNonNull(bitSet).cardinality()` for a
        // `BitSet`, `maxDoc` otherwise (`AcceptDocs.java:130-134`).
        let max_doc = match bit_set.as_ref() {
            Some(bit_set) => bit_set.cardinality() as i32,
            None => max_doc,
        };
        Ok(Self {
            bits,
            bit_set,
            max_doc,
        })
    }

    fn predicate(&self) -> Option<FilterPredicate> {
        self.bits.as_ref().map(|bits| {
            let bits = Arc::clone(bits);
            Box::new(move |doc: i32| Ok(bits.get(doc as usize))) as FilterPredicate
        })
    }
}

impl AcceptDocs for BitsAcceptDocs {
    fn bits(&mut self) -> Result<Option<Arc<dyn Bits>>> {
        Ok(self.bits.as_ref().map(Arc::clone))
    }

    fn iterator(&mut self) -> Result<Box<dyn DocIdSetIterator>> {
        // `if (bits instanceof BitSet bitSet) return new BitSetIterator(bitSet,
        // maxDoc);` (`AcceptDocs.java:144-146`), `maxDoc` being the
        // cardinality here.
        if let Some(bit_set) = self.bit_set.as_ref() {
            return Ok(Box::new(BitSetIterator::new(
                Arc::clone(bit_set),
                self.max_doc as i64,
            )?));
        }
        let base = Box::new(AllDocIdSetIterator::new(self.max_doc)?);
        match self.predicate() {
            None => Ok(base),
            Some(predicate) => Ok(Box::new(FilteredDocIdSetIterator::new(
                base,
                predicate,
                ACCEPT_DOCS_FILTERED_ITERATOR,
            ))),
        }
    }

    fn cost(&mut self) -> Result<i64> {
        // `return maxDoc;` (`AcceptDocs.java:151-155`): the segment's maxDoc,
        // or the cardinality of a `BitSet`.
        Ok(self.max_doc as i64)
    }
}

/// AcceptDocs backed by a [`DocIdSetIterator`] supplier, optionally filtered
/// by live documents.
///
/// Equivalent to `AcceptDocs.DocIdSetIteratorAcceptDocs`.
pub struct IteratorAcceptDocs<S: DocIdSetIteratorSupplier> {
    supplier: S,
    live_docs: Option<Arc<dyn Bits>>,
    max_doc: i32,
    /// The lazily built accept bit set; `None` until `bits()` or `cost()` is
    /// first called. Java's `acceptBitSet`.
    accept_bit_set: Option<Arc<dyn BitSet>>,
    /// The cardinality of `accept_bit_set` once built. Java's `cardinality`.
    cardinality: usize,
}

impl<S: DocIdSetIteratorSupplier + std::fmt::Debug> std::fmt::Debug for IteratorAcceptDocs<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IteratorAcceptDocs")
            .field("supplier", &self.supplier)
            .field("max_doc", &self.max_doc)
            .field("has_live_docs", &self.live_docs.is_some())
            .field("has_accept_bit_set", &self.accept_bit_set.is_some())
            .field("cardinality", &self.cardinality)
            .finish()
    }
}

impl<S: DocIdSetIteratorSupplier> IteratorAcceptDocs<S> {
    /// Creates [`AcceptDocs`] from an iterator supplier.
    ///
    /// `live_docs == None` means there are no deleted documents.
    ///
    /// # Errors
    ///
    /// Returns the `NullPointerException` of `Objects.requireNonNull` when
    /// `supplier` is `None` (`AcceptDocs.java:172`).
    pub fn from_iterator_supplier(
        supplier: Option<S>,
        live_docs: Option<Box<dyn Bits>>,
        max_doc: i32,
    ) -> Result<Self> {
        // `Objects.requireNonNull(iteratorSupplier)` (`AcceptDocs.java:172`).
        let supplier = require_non_null(supplier)?;
        // Java checks no live-docs length here (`AcceptDocs.java:170-175`);
        // only `BitsAcceptDocs` compares it with `maxDoc`.
        Ok(Self {
            supplier,
            live_docs: live_docs.map(Arc::from),
            max_doc,
            accept_bit_set: None,
            cardinality: 0,
        })
    }

    fn filtered_iterator(&mut self) -> Result<Box<dyn DocIdSetIterator>> {
        // `Objects.requireNonNull(iteratorSupplier.get())`
        // (`AcceptDocs.java:204`).
        let base = require_non_null(self.supplier.get()?)?;
        Ok(get_filtered_doc_id_set_iterator(
            base,
            self.live_docs.as_ref().map(Arc::clone),
        ))
    }

    /// Equivalent to `DocIdSetIteratorAcceptDocs.createBitSetAcceptDocsIfNecessary()`.
    fn ensure_cached_bits(&mut self) -> Result<()> {
        if self.accept_bit_set.is_none() {
            // The raw iterator is passed: `create_bit_set` applies the live
            // docs itself, and filtering upfront would hide
            // `DocIdSetIterator::into_bit_set` behind a wrapper that has no
            // bulk implementation.
            let iterator = require_non_null(self.supplier.get()?)?;
            let bit_set: Arc<dyn BitSet> = create_bit_set(
                iterator,
                self.live_docs.as_ref().map(Arc::clone),
                self.max_doc,
            )?;
            self.cardinality = bit_set.cardinality();
            self.accept_bit_set = Some(bit_set);
        }
        Ok(())
    }
}

impl<S: DocIdSetIteratorSupplier> AcceptDocs for IteratorAcceptDocs<S> {
    fn bits(&mut self) -> Result<Option<Arc<dyn Bits>>> {
        self.ensure_cached_bits()?;
        // Java returns the `BitSet` itself, which is a `Bits`.
        Ok(self
            .accept_bit_set
            .as_ref()
            .map(|bit_set| Arc::clone(bit_set) as Arc<dyn Bits>))
    }

    fn iterator(&mut self) -> Result<Box<dyn DocIdSetIterator>> {
        if let Some(bit_set) = self.accept_bit_set.as_ref() {
            Ok(Box::new(BitSetIterator::new(
                Arc::clone(bit_set),
                self.cardinality as i64,
            )?))
        } else {
            self.filtered_iterator()
        }
    }

    fn cost(&mut self) -> Result<i64> {
        self.ensure_cached_bits()?;
        Ok(self.cardinality as i64)
    }
}

/// Free function creating [`AcceptDocs`] from live docs.
///
/// Equivalent to `AcceptDocs.fromLiveDocs(Bits, int)`.
pub fn from_live_docs(bits: Option<Box<dyn Bits>>, max_doc: i32) -> Result<BitsAcceptDocs> {
    BitsAcceptDocs::from_live_docs(bits, max_doc)
}

/// Free function creating [`AcceptDocs`] from an iterator supplier.
///
/// Equivalent to `AcceptDocs.fromIteratorSupplier(IOSupplier<DocIdSetIterator>, Bits, int)`.
pub fn from_iterator_supplier<S: DocIdSetIteratorSupplier>(
    supplier: Option<S>,
    live_docs: Option<Box<dyn Bits>>,
    max_doc: i32,
) -> Result<IteratorAcceptDocs<S>> {
    IteratorAcceptDocs::from_iterator_supplier(supplier, live_docs, max_doc)
}

/// Builds the bit set of the documents `iterator` accepts, honouring
/// `live_docs`.
///
/// Equivalent to the private static `AcceptDocs.createBitSet(DocIdSetIterator,
/// Bits, int)` (`AcceptDocs.java:93-114`): when there are no deletions and
/// the iterator is a [`BitSetIterator`](crate::util::BitSetIterator), its own
/// bit set is handed back; otherwise a dense [`FixedBitSet`] is filled through
/// [`BitSet::or`](crate::util::BitSet::or) when the iterator's cost reaches
/// `max_doc >> 7` — the same threshold as `BitSet.of` — and a sparse set is
/// built with [`bit_set_of`] otherwise.
///
/// # Errors
///
/// Propagates iteration errors, and rejects an already-positioned iterator.
fn create_bit_set(
    iterator: Box<dyn DocIdSetIterator>,
    live_docs: Option<Arc<dyn Bits>>,
    max_doc: i32,
) -> Result<Arc<dyn BitSet>> {
    if live_docs.is_none() {
        if let Some(bit_set_iterator) = iterator
            .disi_as_any()
            .and_then(|any| any.downcast_ref::<crate::util::BitSetIterator>())
        {
            // If we already have a BitSet and no deletions, reuse the BitSet.
            return Ok(Arc::clone(bit_set_iterator.get_bit_set()));
        }
    }
    let threshold = i64::from(max_doc >> 7); // same as BitSet#of
    if iterator.cost() >= threshold {
        // take advantage of DocIdSetIterator#into_bit_set and Bits#apply_mask
        let mut iterator = iterator;
        let mut bit_set = FixedBitSet::new(max_doc.max(0) as usize);
        BitSet::or(&mut bit_set, iterator.as_mut())?;
        if let Some(live_docs) = live_docs.as_ref() {
            live_docs.apply_mask(&mut bit_set, 0)?;
        }
        Ok(Arc::new(bit_set))
    } else {
        // create a sparse bitset
        let mut filtered = get_filtered_doc_id_set_iterator(iterator, live_docs);
        Ok(Arc::from(bit_set_of(filtered.as_mut(), max_doc)?))
    }
}

// -----------------------------------------------------------------------------
// Internal helpers
// -----------------------------------------------------------------------------

/// The anonymous `FilteredDocIdSetIterator` of
/// `AcceptDocs.getFilteredDocIdSetIterator` (`AcceptDocs.java:209-221`).
const ACCEPT_DOCS_FILTERED_ITERATOR: &str = "org.apache.lucene.search.AcceptDocs$1";

/// The `match(int)` body of a [`FilteredDocIdSetIterator`]: Java's
/// `protected abstract boolean match(int doc) throws IOException`.
pub(crate) type FilterPredicate = Box<dyn FnMut(i32) -> Result<bool>>;

/// Port of `org.apache.lucene.search.FilteredDocIdSetIterator`.
///
/// Iterator that wraps another iterator and only returns doc IDs satisfying a
/// predicate.
pub(crate) struct FilteredDocIdSetIterator {
    inner: Box<dyn DocIdSetIterator>,
    predicate: FilterPredicate,
    /// The binary name of the anonymous Java subclass this instance stands
    /// for: Java's class is abstract, so every instance is a subclass's.
    java_class: &'static str,
}

impl FilteredDocIdSetIterator {
    /// Equivalent to `FilteredDocIdSetIterator(DocIdSetIterator)`, with the
    /// subclass's `match(int)` as `predicate` and the subclass's binary Java
    /// name as `java_class` (what its `toString()` names).
    pub(crate) fn new(
        inner: Box<dyn DocIdSetIterator>,
        predicate: FilterPredicate,
        java_class: &'static str,
    ) -> Self {
        Self {
            inner,
            predicate,
            java_class,
        }
    }

    /// Returns the wrapped [`DocIdSetIterator`].
    ///
    /// Equivalent to `FilteredDocIdSetIterator.getDelegate()`.
    #[allow(dead_code)]
    fn get_delegate(&self) -> &dyn DocIdSetIterator {
        self.inner.as_ref()
    }

    /// Validation method determining whether `doc` should be in the result set.
    ///
    /// Equivalent to the `protected abstract`
    /// `FilteredDocIdSetIterator.match(int)`.
    ///
    /// **Divergence from Lucene 10.6.1.** Java leaves the method abstract and
    /// expects a subclass to implement it. Rust has no inheritance, so this
    /// port takes the test as the `predicate` the iterator is built with and
    /// this method applies it, which is what every subclass body amounts to.
    fn matches(&mut self, doc: i32) -> Result<bool> {
        (self.predicate)(doc)
    }

    fn do_next(&mut self, mut doc: i32) -> Result<i32> {
        loop {
            if doc == NO_MORE_DOCS {
                return Ok(NO_MORE_DOCS);
            }
            if self.matches(doc)? {
                return Ok(doc);
            }
            doc = self.inner.next_doc()?;
        }
    }
}

impl DocIdSetIterator for FilteredDocIdSetIterator {
    /// The anonymous subclass declares no `toString()`, so
    /// `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(self.java_class)
    }

    fn doc_id(&self) -> i32 {
        self.inner.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        let doc = self.inner.next_doc()?;
        self.do_next(doc)
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        let doc = self.inner.advance(target)?;
        self.do_next(doc)
    }

    fn cost(&self) -> i64 {
        self.inner.cost()
    }
}

// -----------------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// `AcceptDocs.createBitSet` builds a dense iterator into a `FixedBitSet`
    /// and applies the live docs with `liveDocs.applyMask(bitSet, 0)`
    /// (`AcceptDocs.java:101-105`).
    #[test]
    fn create_bit_set_applies_the_live_docs_mask() {
        #[derive(Debug)]
        struct Even;
        impl Bits for Even {
            fn get(&self, index: usize) -> bool {
                index.is_multiple_of(2)
            }
            fn length(&self) -> usize {
                1024
            }
        }
        let all: Vec<i32> = (0..1024).collect();
        let bit_set = create_bit_set(
            Box::new(VecDocIdSetIterator::new(all)),
            Some(Arc::new(Even)),
            1024,
        )
        .unwrap();
        assert_eq!(bit_set.cardinality(), 512);
        assert!(bit_set.get(2) && !bit_set.get(3));
    }

    /// Sparse iterator backed by a sorted list of doc IDs.
    struct VecDocIdSetIterator {
        docs: Vec<i32>,
        idx: i32,
    }

    impl VecDocIdSetIterator {
        fn new(docs: Vec<i32>) -> Self {
            Self { docs, idx: -1 }
        }
    }

    impl DocIdSetIterator for VecDocIdSetIterator {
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
            self.idx += 1;
            if self.idx as usize >= self.docs.len() {
                Ok(NO_MORE_DOCS)
            } else {
                Ok(self.docs[self.idx as usize])
            }
        }

        fn advance(&mut self, target: i32) -> Result<i32> {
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

    /// Bits implementation accepting only even doc IDs.
    #[derive(Debug)]
    struct EvenBits {
        max_doc: i32,
    }

    impl Bits for EvenBits {
        fn get(&self, index: usize) -> bool {
            index.is_multiple_of(2)
        }

        fn length(&self) -> usize {
            self.max_doc as usize
        }
    }

    #[test]
    fn empty_iterator_is_immediately_exhausted() {
        let mut it = empty();
        assert_eq!(it.doc_id(), -1);
        assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);
        assert_eq!(it.doc_id(), NO_MORE_DOCS);
        assert_eq!(it.cost(), 0);
    }

    #[test]
    fn all_iterator_visits_every_doc() {
        let mut it = all(5).unwrap();
        assert_eq!(it.doc_id(), -1);
        for expected in 0..5 {
            assert_eq!(it.next_doc().unwrap(), expected);
        }
        assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);
        assert_eq!(it.cost(), 5);
    }

    #[test]
    fn range_iterator_visits_subrange() {
        let mut it = range(2, 7).unwrap();
        for expected in 2..7 {
            assert_eq!(it.next_doc().unwrap(), expected);
        }
        assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);
        assert_eq!(it.cost(), 5);
    }

    #[test]
    fn range_advance_matches_java_semantics() {
        let mut it = range(2, 10).unwrap();
        assert_eq!(it.advance(5).unwrap(), 5);
        assert_eq!(it.advance(6).unwrap(), 6);
        assert_eq!(it.advance(9).unwrap(), 9);
        assert_eq!(it.advance(10).unwrap(), NO_MORE_DOCS);
    }

    #[test]
    fn advance_before_min_positions_at_min() {
        let mut it = range(3, 8).unwrap();
        assert_eq!(it.advance(0).unwrap(), 3);
    }

    #[test]
    fn sparse_advance_jumps_to_target() {
        let mut it = VecDocIdSetIterator::new(vec![1, 5, 10, 20]);
        assert_eq!(it.advance(6).unwrap(), 10);
        assert_eq!(it.advance(20).unwrap(), 20);
        assert_eq!(it.advance(21).unwrap(), NO_MORE_DOCS);
    }

    #[test]
    fn slow_advance_default_matches_next_doc_loop() {
        let mut it = VecDocIdSetIterator::new(vec![2, 5, 8]);
        assert_eq!(it.next_doc().unwrap(), 2);
        assert_eq!(it.slow_advance(6).unwrap(), 8);
    }

    /// `slowAdvance` (`DocIdSetIterator.java:169-176`) reads `docID()` in its
    /// assertion only, and always moves past the current document.
    #[test]
    fn slow_advance_reads_the_doc_id_only_in_its_assertion() {
        struct Counting {
            doc: i32,
            doc_id_calls: std::cell::Cell<usize>,
        }
        impl DocIdSetIterator for Counting {
            fn doc_id(&self) -> i32 {
                self.doc_id_calls.set(self.doc_id_calls.get() + 1);
                self.doc
            }
            fn next_doc(&mut self) -> Result<i32> {
                self.doc += 1;
                Ok(self.doc)
            }
            fn advance(&mut self, target: i32) -> Result<i32> {
                self.slow_advance(target)
            }
            fn cost(&self) -> i64 {
                0
            }
        }
        let mut it = Counting {
            doc: -1,
            doc_id_calls: std::cell::Cell::new(0),
        };
        assert_eq!(it.advance(3).unwrap(), 3);
        assert_eq!(it.doc_id_calls.get(), usize::from(cfg!(debug_assertions)));
    }

    #[test]
    fn into_bit_set_loads_matching_docs() {
        let mut it = VecDocIdSetIterator::new(vec![0, 3, 4, 7]);
        let mut bit_set = FixedBitSet::new(10);
        assert_eq!(it.next_doc().unwrap(), 0);
        it.into_bit_set(10, &mut bit_set, 0).unwrap();
        assert!(bit_set.get(0));
        assert!(!bit_set.get(1));
        assert!(!bit_set.get(2));
        assert!(bit_set.get(3));
        assert!(bit_set.get(4));
        assert!(!bit_set.get(5));
        assert!(!bit_set.get(6));
        assert!(bit_set.get(7));
        assert!(!bit_set.get(8));
        assert!(!bit_set.get(9));
    }

    /// `intoBitSet` starts at `docID()` (`DocIdSetIterator.java:205-210`), so
    /// an iterator still at -1 trips `assert offset <= docID()`, and without
    /// assertions sets bit -1, an `ArrayIndexOutOfBoundsException`: the
    /// iterator is not moved to its first document.
    #[test]
    #[should_panic]
    fn into_bit_set_of_an_unpositioned_iterator_fails() {
        let mut it = VecDocIdSetIterator::new(vec![0, 3]);
        let _ = it.into_bit_set(10, &mut FixedBitSet::new(10), 0);
    }

    /// As [`into_bit_set_of_an_unpositioned_iterator_fails`], for the bulk
    /// fill of a range (`DocIdSetIterator.java:92-100`).
    #[test]
    #[should_panic]
    fn into_bit_set_of_an_unpositioned_range_fails() {
        let _ = range(0, 5)
            .unwrap()
            .into_bit_set(10, &mut FixedBitSet::new(10), 0);
    }

    /// A range iterator seen through the trait's default `into_bit_set`: it
    /// forwards the moves only, so the bulk fill runs the per-document loop.
    struct DefaultIntoBitSet(RangeDocIdSetIterator);

    impl DocIdSetIterator for DefaultIntoBitSet {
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

    /// `RangeDocIdSetIterator.intoBitSet` (`DocIdSetIterator.java:92-100`)
    /// fills the run with one range set; it must leave exactly the bits and
    /// the position the per-document default leaves, from every start
    /// (first, inside, at the end), for every `up_to` and offset.
    #[test]
    fn range_into_bit_set_matches_the_per_document_default() {
        for (min, max) in [(0, 1), (0, 70), (3, 9), (60, 200), (64, 128)] {
            for start in [min, (min + max) / 2, max - 1] {
                for up_to in [
                    0,
                    min,
                    min + 1,
                    (min + max) / 2,
                    max - 1,
                    max,
                    max + 5,
                    NO_MORE_DOCS,
                ] {
                    for offset in [0, min] {
                        let mut fast = range(min, max).unwrap();
                        let mut slow = DefaultIntoBitSet(range(min, max).unwrap());
                        fast.advance(start).unwrap();
                        slow.advance(start).unwrap();
                        let mut fast_bits = FixedBitSet::new(256);
                        let mut slow_bits = FixedBitSet::new(256);
                        fast.into_bit_set(up_to, &mut fast_bits, offset).unwrap();
                        slow.into_bit_set(up_to, &mut slow_bits, offset).unwrap();
                        let case = format!(
                            "range [{min}, {max}) start {start} upTo {up_to} offset {offset}"
                        );
                        assert_eq!(fast.doc_id(), slow.doc_id(), "position: {case}");
                        for bit in 0..256 {
                            assert_eq!(fast_bits.get(bit), slow_bits.get(bit), "bit {bit}: {case}");
                        }
                    }
                }
            }
        }
        // `DocIdSetIterator.all(int)` is the same class.
        let mut all = AllDocIdSetIterator::new(100).unwrap();
        let mut bits = FixedBitSet::new(100);
        assert_eq!(all.next_doc().unwrap(), 0);
        all.into_bit_set(40, &mut bits, 0).unwrap();
        assert_eq!(all.doc_id(), 40);
        assert_eq!(bits.cardinality(), 40);
        assert!(bits.get(0) && bits.get(39) && !bits.get(40));
    }

    #[test]
    fn doc_id_run_end_for_range_is_max_doc() {
        let mut it = range(2, 10).unwrap();
        it.next_doc().unwrap();
        assert_eq!(it.doc_id_run_end().unwrap(), 10);
    }

    #[test]
    fn range_constructor_rejects_invalid_arguments() {
        assert!(all(-1).is_err());
        assert!(range(5, 5).is_err());
        assert!(range(-1, 5).is_err());
    }

    #[test]
    fn accept_docs_match_all_iterates_everything() {
        let mut accept = from_live_docs(None, 5).unwrap();
        assert!(accept.bits().unwrap().is_none());
        let mut it = accept.iterator().unwrap();
        for d in 0..5 {
            assert_eq!(it.next_doc().unwrap(), d);
        }
        assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);
        assert_eq!(accept.cost().unwrap(), 5);
    }

    #[test]
    fn accept_docs_from_bits_filters_iterator() {
        let bits: Box<dyn Bits> = Box::new(EvenBits { max_doc: 8 });
        let mut accept = from_live_docs(Some(bits), 8).unwrap();
        let bits_ref = accept.bits().unwrap().unwrap();
        assert_eq!(bits_ref.length(), 8);
        let mut it = accept.iterator().unwrap();
        for expected in [0, 2, 4, 6] {
            assert_eq!(it.next_doc().unwrap(), expected);
        }
        assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);
    }

    /// Regression (#436): `BitsAcceptDocs` over a `BitSet` takes Java's
    /// `BitSet` branch (`AcceptDocs.java:130-134, 143-146, 151-155`): its
    /// `maxDoc` is the cardinality, its iterator is a `BitSetIterator` over
    /// that bit set costing the cardinality, and its cost is the cardinality.
    /// Bits that are not a `BitSet` keep the filtered all-docs iterator.
    #[test]
    fn bits_accept_docs_over_a_bit_set_iterates_a_bit_set_iterator() {
        for sparse in [false, true] {
            let bits: Box<dyn Bits> = if sparse {
                let mut set = crate::util::SparseFixedBitSet::new(10).unwrap();
                for doc in [1, 4, 9] {
                    set.set(doc);
                }
                Box::new(set)
            } else {
                let mut set = FixedBitSet::new(10);
                for doc in [1, 4, 9] {
                    set.set(doc);
                }
                Box::new(set)
            };
            let mut accept = from_live_docs(Some(bits), 10).unwrap();
            assert_eq!(accept.cost().unwrap(), 3);
            let mut it = accept.iterator().unwrap();
            assert_eq!(
                it.java_to_string(),
                crate::index::index_reader::java_object_to_string_stand_in(
                    "org.apache.lucene.util.BitSetIterator"
                )
            );
            assert!(it
                .disi_as_any()
                .is_some_and(|any| any.is::<BitSetIterator>()));
            assert_eq!(it.cost(), 3);
            for expected in [1, 4, 9] {
                assert_eq!(it.next_doc().unwrap(), expected);
            }
            assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);
        }

        let bits: Box<dyn Bits> = Box::new(EvenBits { max_doc: 8 });
        let mut accept = from_live_docs(Some(bits), 8).unwrap();
        assert_eq!(accept.cost().unwrap(), 8);
        let it = accept.iterator().unwrap();
        assert!(!it
            .disi_as_any()
            .is_some_and(|any| any.is::<BitSetIterator>()));
        assert_eq!(it.cost(), 8);
    }

    #[test]
    fn accept_docs_from_iterator_supplier_builds_bits_and_cost() {
        let supplier = || -> Result<Box<dyn DocIdSetIterator>> {
            Ok(Box::new(VecDocIdSetIterator::new(vec![1, 3, 5, 7])))
        };
        let mut accept = from_iterator_supplier(Some(supplier), None, 10).unwrap();
        assert_eq!(accept.cost().unwrap(), 4);

        let bits = accept.bits().unwrap().unwrap();
        assert!(bits.get(1));
        assert!(bits.get(3));
        assert!(bits.get(5));
        assert!(bits.get(7));
        assert!(!bits.get(0));
        assert!(!bits.get(2));

        let mut it = accept.iterator().unwrap();
        for expected in [1, 3, 5, 7] {
            assert_eq!(it.next_doc().unwrap(), expected);
        }
        assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);
    }

    #[test]
    fn accept_docs_from_iterator_with_live_docs_combines_filters() {
        let supplier = || -> Result<Box<dyn DocIdSetIterator>> {
            Ok(Box::new(VecDocIdSetIterator::new(vec![0, 2, 4, 6, 8])))
        };
        let live: Box<dyn Bits> = Box::new(EvenBits { max_doc: 10 });
        let mut accept = from_iterator_supplier(Some(supplier), Some(live), 10).unwrap();
        let mut it = accept.iterator().unwrap();
        for expected in [0, 2, 4, 6, 8] {
            assert_eq!(it.next_doc().unwrap(), expected);
        }
        assert_eq!(it.next_doc().unwrap(), NO_MORE_DOCS);

        let bits = accept.bits().unwrap().unwrap();
        assert!(bits.get(0));
        assert!(!bits.get(1));
        assert!(bits.get(2));
        assert!(bits.get(4));
        assert!(bits.get(6));
        assert!(bits.get(8));
        assert_eq!(accept.cost().unwrap(), 5);
    }

    #[test]
    fn bits_accept_docs_rejects_length_mismatch() {
        let bits: Box<dyn Bits> = Box::new(EvenBits { max_doc: 5 });
        assert!(from_live_docs(Some(bits), 8).is_err());
    }

    /// Java's `DocIdSetIteratorAcceptDocs` does not compare the live-docs
    /// length with `maxDoc` (`AcceptDocs.java:170-175`).
    #[test]
    fn iterator_accept_docs_accepts_length_mismatch() {
        let supplier = || -> Result<Box<dyn DocIdSetIterator>> {
            Ok(Box::new(VecDocIdSetIterator::new(vec![])))
        };
        let live: Box<dyn Bits> = Box::new(EvenBits { max_doc: 5 });
        assert!(from_iterator_supplier(Some(supplier), Some(live), 8).is_ok());
    }
}

/// Wraps `iterator` so that it only produces documents `live_docs` accepts, or
/// returns it unchanged when there are none.
///
/// Equivalent to the private static
/// `AcceptDocs.getFilteredDocIdSetIterator(DocIdSetIterator, Bits)`.
pub fn get_filtered_doc_id_set_iterator(
    iterator: Box<dyn DocIdSetIterator>,
    live_docs: Option<Arc<dyn Bits>>,
) -> Box<dyn DocIdSetIterator> {
    match live_docs {
        None => iterator,
        Some(bits) => {
            let predicate: FilterPredicate = Box::new(move |doc: i32| Ok(bits.get(doc as usize)));
            Box::new(FilteredDocIdSetIterator::new(
                iterator,
                predicate,
                ACCEPT_DOCS_FILTERED_ITERATOR,
            ))
        }
    }
}

#[cfg(test)]
mod accept_docs_reuse_tests {
    use super::*;
    use crate::util::{BitSetIterator, FixedBitSet};

    /// rmp #297: with no deletions, `AcceptDocs.createBitSet` hands back the
    /// bit set of a `BitSetIterator` instead of building one
    /// (`AcceptDocs.java:95-97`).
    #[test]
    fn a_bit_set_iterator_lends_its_bit_set() {
        let mut set = FixedBitSet::new(100);
        set.set(3);
        set.set(64);
        let set: Arc<dyn BitSet> = Arc::new(set);
        let shared = Arc::clone(&set);
        let supplier = move || -> Result<Box<dyn DocIdSetIterator>> {
            Ok(Box::new(BitSetIterator::new(Arc::clone(&shared), 2)?))
        };
        let mut accept = from_iterator_supplier(Some(supplier), None, 100).unwrap();
        let bits = accept.bits().unwrap().unwrap();
        assert_eq!(
            Arc::as_ptr(&bits) as *const (),
            Arc::as_ptr(&set) as *const ()
        );
        assert_eq!(accept.cost().unwrap(), 2);
    }
}
