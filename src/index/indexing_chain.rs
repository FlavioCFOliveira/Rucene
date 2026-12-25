//! Per-segment indexing pipeline ported from `org.apache.lucene.index`.
//!
//! | Rucene | Apache Lucene Core 10.5.0 |
//! | --- | --- |
//! | [`FieldInvertState`] | `FieldInvertState` |
//! | [`DefaultIndexingChain`] | `IndexingChain` |
//! | `PerField` (private) | `IndexingChain.PerField` |
//!
//! At flush the chain hands the postings writer the segment's real norms, read
//! back from the files it has just written, as Lucene does
//! (`IndexingChain.java:358-370`).
//!
//! The chain turns a [`Document`](crate::document::Document) into buffered postings, a stored-fields
//! stream and a term-vectors stream: it registers each field in the segment's
//! [`FieldInfosBuilder`], runs the analysis pipeline, validates positions and
//! offsets, feeds every token to [`FreqProxTermsWriter`] and — for the fields
//! that ask for them — to the [`TermVectorsConsumer`], and hands every stored
//! value to the [`StoredFieldsConsumer`]. At flush time it streams the buffered
//! postings through the codec's postings format, producing the `.doc`, `.pos`,
//! `.pay`, `.tim`, `.tip` and `.tmd` files of the segment, finishes the
//! stored-fields stream, producing `.fdt`, `.fdx` and `.fdm`, and finishes the
//! term-vectors stream, producing `.tvd`, `.tvx` and `.tvm`.
//!
//! # The two term hashes
//!
//! Lucene chains `FreqProxTermsWriter` and `TermVectorsConsumer` as two
//! `TermsHash` instances and lets `TermsHashPerField.add` forward each token
//! from the first to the second. This port makes the chain explicit: the token
//! loop feeds [`FreqProxTermsWriter`], takes back the pool offset the token was
//! interned at, and forwards that offset to the [`TermVectorsConsumer`] when the
//! field asked for vectors — which is precisely the `nextPerField.add(int, int)`
//! call Lucene makes.
//!
//! # Java to Rust adaptations
//!
//! * **Per-field state lives in a `Vec`, chained by index.** Lucene chains
//!   `PerField` objects through `PerField.next` in its `PerField[] fieldHash`,
//!   bucketed by `fieldName.hashCode() & hashMask`, with its own `rehash()`.
//!   The port keeps the same table and chains, holding indices into a
//!   `Vec<PerField>` instead of references, which lets the borrow checker
//!   prove that the per-field state and the shared byte pool are disjoint.
//! * **Attribute handles are resolved per field instance, not cached in
//!   `FieldInvertState`.** Lucene caches five `Attribute` references in
//!   `setAttributeSource`. Rucene's `AttributeSource` hands out `Ref<'_, T>`
//!   guards borrowed from the stream, which cannot be stored next to the stream
//!   they borrow from, so this port resolves which attributes are present once
//!   per field instance and reads their values per token.
//! # Scope
//!
//! Lucene's `IndexingChain` also drives doc values, points, vectors and norms.
//! Those consumers are separate ports; this chain implements the
//! inverted-index, stored-fields and term-vectors paths, so a flushed segment
//! currently contains its postings files, its stored-fields files and — when a
//! field asked for them — its term-vectors files, and nothing else.
//!
//! # Index sorting
//!
//! When the segment has an index sort, [`DefaultIndexingChain::bind_segment`]
//! picks `SortingStoredFieldsConsumer` and `SortingTermVectorsConsumer`, as
//! `IndexingChain.java:136-156` does, and the flush computes the sort map
//! before any file is written and hands it to every consumer — norms, doc
//! values, points, vectors, stored fields, term vectors and postings
//! (`IndexingChain.java:298-370`) — so every file of the segment is written in
//! the sorted order.

#![deny(unsafe_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use crate::analysis::owned::{analyzed_text, OwnedTokenChain};
use crate::analysis::tokenattributes::{
    OffsetAttribute, PackedTokenAttributeImpl, PayloadAttribute, PositionIncrementAttribute,
    TermFrequencyAttribute, TermToBytesRefAttribute,
};
use crate::analysis::{Analyzer, AttributeHandle, SharedTokenStream, TokenStream};
use crate::codecs::doc_values::DocValuesConsumer;
use crate::codecs::knn_vectors::FieldVectorWriter;
use crate::codecs::points::PointsWriter;
use crate::codecs::state::SegmentWriteState;
use crate::document::column::{
    create_column_field_adapter, BinaryColumn, ColumnBatch, ColumnFieldAdapter, ColumnValidation,
    Density, DictionaryColumn, LongColumn, NumericKind, TypedColumn, VectorColumn,
};
use crate::document::{InvertableType, NumericDocValuesField, StoredValueType};
use crate::error::{LuceneError, LuceneErrorKind, Result};
use crate::index::doc_values_writer::DocValuesWriter;
use crate::index::documents_writer::{
    IndexingChain, SharedIndexingScratch, MAX_STORED_STRING_LENGTH,
};
use crate::index::field_infos::FieldInfosBuilder;
use crate::index::freq_prox_terms_writer::{FreqProxTermsWriter, InvertedToken, TermsHashAddError};
use crate::index::index_sorter::{DocComparator, Sorter, SorterDocMap};
use crate::index::index_writer_config::LiveIndexWriterConfig;
use crate::index::norms_writer::NormValuesWriter;
use crate::index::point_values_writer::PointValuesWriter;
use crate::index::sorting_consumers::{SortingStoredFieldsConsumer, SortingTermVectorsConsumer};
use crate::index::stored_fields_consumer::StoredFieldsConsumer;
use crate::index::term_vectors_consumer::TermVectorsConsumer;
use crate::index::vector_values_consumer::VectorValuesConsumer;
use crate::index::NumericValue;
use crate::index::{
    DocValuesType, FieldInfo, FieldsIter, IndexOptions, IndexableField, IndexableFieldIterable,
    IndexableFieldType, SegmentInfo, StoredValueRef,
};
use crate::search::Similarity;
use crate::search::{DocIdSetIterator, NO_MORE_DOCS};
use crate::store::TrackingDirectoryWrapper;
use crate::util::attribute::{AttributeImpl, AttributeInterface};
use crate::util::byte_block_pool::MAX_TERM_LENGTH;
use crate::util::java_collections::JavaStringMap;
use crate::util::NumericUtils;
use crate::util::{
    Accountable, ByteBlockPool, BytesRef, IOUtils, InfoStream, NullAccountable, Version,
};

/// Highest position a token may occupy.
///
/// Equivalent to `IndexWriter.MAX_POSITION`.
pub const MAX_POSITION: i32 = i32::MAX - 128;

/// Computes the hash bucket Lucene's open `PerField[] fieldHash` uses for
/// `name`, exactly `fieldName.hashCode() & hashMask`: Java hashes the string's
/// UTF-16 code units with `h = 31*h + unit`, in 32-bit wrapping arithmetic.
fn java_string_hashcode(name: &str) -> i32 {
    let bytes = name.as_bytes();
    if bytes.is_ascii() {
        // PERF: an ASCII byte is one UTF-16 code unit of the same value, so the
        // bytes hash as Java's code units do without decoding UTF-8.
        return bytes.iter().fold(0i32, |hash, &byte| {
            hash.wrapping_mul(31).wrapping_add(i32::from(byte))
        });
    }
    name.encode_utf16().fold(0i32, |hash, unit| {
        hash.wrapping_mul(31).wrapping_add(i32::from(unit))
    })
}

/// Replays Lucene's `PerField[] fieldHash` over the per-field state and
/// returns the per-field indices in the order the flush loops visit them.
///
/// `IndexingChain` starts with two buckets (`fieldHash = new PerField[2],
/// hashMask = 1`), chains a new field at the *head* of its bucket
/// (`IndexingChain.java:1466-1467`), doubles the table once
/// `totalFieldCount >= fieldHash.length / 2` and rehashes by walking the old
/// buckets in order, head to tail, re-inserting each field at the head of its
/// new bucket — which reverses the within-bucket order
/// (`IndexingChain.java:546-566`).
///
/// Both `writeDocValues` (`IndexingChain.java:439-497`) and `writePoints`
/// (`IndexingChain.java:396-435`) walk that same table, buckets in order and
/// each chain head to tail, so one function serves both. The resulting
/// sequence fixes the order of the per-field entries inside the `.dvm` and the
/// `.kdm`. `writeNorms` is different: it iterates the field infos, so norms
/// are in field-number order.
///
/// When the configuration names a parent field, Java's constructor adds its
/// `PerField` to the table before any document arrives
/// (`IndexingChain.java:163-167`), whereas this port creates it with the first
/// document that ends a block (see `get_or_add_parent_per_field`). The replay
/// therefore inserts `parent_field` first, whatever its position in `fields`,
/// so that the chains and the growth points are Java's; a parent field with no
/// per-field state occupies its slot and is skipped in the result, as Java's
/// flush loops skip a `PerField` without a writer.
fn field_hash_flush_order(fields: &[PerField], parent_field: Option<&str>) -> Vec<usize> {
    let parent_index = parent_field.and_then(|name| {
        fields
            .iter()
            .position(|per_field| per_field.field_name == name)
    });
    let mut names: Vec<&str> = Vec::with_capacity(fields.len() + 1);
    let mut indices: Vec<Option<usize>> = Vec::with_capacity(fields.len() + 1);
    if let Some(name) = parent_field {
        names.push(name);
        indices.push(parent_index);
    }
    for (index, per_field) in fields.iter().enumerate() {
        if Some(index) == parent_index {
            continue;
        }
        names.push(per_field.field_name.as_str());
        indices.push(Some(index));
    }
    field_hash_order(&names)
        .into_iter()
        .filter_map(|position| indices[position])
        .collect()
}

/// The core of [`field_hash_flush_order`], over the field names alone.
///
/// Split out so the order can be asserted directly: it depends on nothing but
/// the names and the sequence they were first seen in, and getting it wrong
/// reorders the metadata entries of the `.dvm` without changing a single value.
fn field_hash_order(names: &[&str]) -> Vec<usize> {
    let mut table: Vec<Vec<usize>> = vec![Vec::new(); 2];
    let mut total_field_count = 0usize;
    for (index, name) in names.iter().enumerate() {
        // `hashMask` is re-read from the live table on every insert, because
        // `rehash` replaces both the array and the mask
        // (`IndexingChain.java:565-566`). Holding the initial mask across a
        // growth would bucket every later field as if the table were still two
        // wide, which changes the order the entries reach the `.dvm`.
        let mask = table.len() - 1;
        table[java_string_hashcode(name) as u32 as usize & mask].insert(0, index);
        total_field_count += 1;
        // At most 50% load factor: grow *after* the insert, as Lucene does.
        if total_field_count >= table.len() / 2 {
            table = rehash(&table, names);
        }
    }
    table.into_iter().flatten().collect()
}

/// Doubles the field-hash table and re-inserts every field into its new bucket.
///
/// Equivalent to `IndexingChain.rehash()` (`IndexingChain.java:546-566`): the
/// old buckets are walked in order, head to tail, and each field is chained at
/// the *head* of its new bucket, which reverses the within-bucket order. Java
/// mutates `fieldHash` and `hashMask` in place; here the new table is returned
/// and its mask is read back off its length, which is the same pair of values.
fn rehash(table: &[Vec<usize>], names: &[&str]) -> Vec<Vec<usize>> {
    let new_hash_size = table.len() * 2;
    debug_assert!(new_hash_size > table.len());
    let mut new_hash_array: Vec<Vec<usize>> = vec![Vec::new(); new_hash_size];
    let new_hash_mask = new_hash_size - 1;
    for chain in table {
        for &index in chain {
            new_hash_array[java_string_hashcode(names[index]) as u32 as usize & new_hash_mask]
                .insert(0, index);
        }
    }
    new_hash_array
}

/// How many bytes of an over-long term are shown in the error message.
///
/// Equivalent to the literal `30` both
/// `ArrayUtil.copyOfSubArray(bigTerm.bytes, bigTerm.offset, bigTerm.offset + 30)`
/// calls in `IndexingChain` use.
const IMMENSE_TERM_PREFIX: usize = 30;

// ---------------------------------------------------------------------------
// FieldInvertState
// ---------------------------------------------------------------------------

/// Statistics gathered while one field of one document is inverted.
///
/// Equivalent to `org.apache.lucene.index.FieldInvertState`. The values survive
/// across the instances of a multi-valued field and are reset when the field is
/// first seen in a document.
#[derive(Debug, Clone)]
pub struct FieldInvertState {
    index_created_version_major: i32,
    name: String,
    index_options: IndexOptions,
    position: i32,
    length: i32,
    num_overlap: i32,
    offset: i32,
    max_term_frequency: i32,
    unique_term_count: i32,
    last_start_offset: i32,
    last_position: i32,
    /// The attribute source of the token stream being inverted.
    ///
    /// Equivalent to `FieldInvertState.attributeSource`
    /// (`FieldInvertState.java:47`).
    attribute_source: Option<crate::util::attribute::AttributeSource>,
    /// The attributes Java caches from `attributeSource`
    /// (`FieldInvertState.java:49-53`), resolved when the source changes;
    /// `None` with no source.
    attributes: Option<InvertAttributes>,
}

/// `FieldInvertState`'s cached attributes (`FieldInvertState.java:49-53`):
/// every token is read through these instances, never through the source's
/// attribute map.
#[derive(Debug, Clone)]
struct InvertAttributes {
    /// `termAttribute = attributeSource.getAttribute(TermToBytesRefAttribute.class)`,
    /// `None` where Java's is `null`.
    term: Option<AttributeHandle<dyn TermToBytesRefAttribute>>,
    /// `termFreqAttribute = attributeSource.addAttribute(TermFrequencyAttribute.class)`.
    term_freq: AttributeHandle<dyn TermFrequencyAttribute>,
    /// `posIncrAttribute = attributeSource.addAttribute(PositionIncrementAttribute.class)`.
    pos_incr: AttributeHandle<dyn PositionIncrementAttribute>,
    /// `offsetAttribute = attributeSource.addAttribute(OffsetAttribute.class)`.
    offset: AttributeHandle<dyn OffsetAttribute>,
    /// `payloadAttribute = attributeSource.getAttribute(PayloadAttribute.class)`,
    /// `None` where Java's is `null`.
    payload: Option<AttributeHandle<dyn PayloadAttribute>>,
    /// Whether one implementation instance provides the term, term-frequency,
    /// position-increment and offset attributes and the payload attribute when
    /// present (the default factory's `PackedTokenAttributeImpl`).
    ///
    /// PERF: [`read_token`] then reads the token under one borrow of that
    /// instance instead of one borrow per attribute (rmp #679).
    packed: bool,
}

impl FieldInvertState {
    /// Creates the state of a field, with every statistic at zero.
    pub fn new(
        index_created_version_major: i32,
        name: String,
        index_options: IndexOptions,
    ) -> Self {
        Self {
            index_created_version_major,
            name,
            index_options,
            position: 0,
            length: 0,
            num_overlap: 0,
            offset: 0,
            max_term_frequency: 0,
            unique_term_count: 0,
            last_start_offset: 0,
            last_position: 0,
            attribute_source: None,
            attributes: None,
        }
    }

    /// Creates the state of a field with the given statistics.
    ///
    /// Equivalent to the nine-argument `FieldInvertState(int, String,
    /// IndexOptions, int, int, int, int, int, int)` constructor
    /// (`FieldInvertState.java:63-80`), which tests use to feed
    /// `Similarity.computeNorm` directly.
    #[allow(clippy::too_many_arguments)]
    pub fn with_statistics(
        index_created_version_major: i32,
        name: String,
        index_options: IndexOptions,
        position: i32,
        length: i32,
        num_overlap: i32,
        offset: i32,
        max_term_frequency: i32,
        unique_term_count: i32,
    ) -> Self {
        let mut state = Self::new(index_created_version_major, name, index_options);
        state.position = position;
        state.length = length;
        state.num_overlap = num_overlap;
        state.offset = offset;
        state.max_term_frequency = max_term_frequency;
        state.unique_term_count = unique_term_count;
        state
    }

    /// Re-initialises every statistic for a new document.
    ///
    /// Equivalent to `FieldInvertState.reset()`. `position` starts at `-1` so
    /// that the first token's position increment of one lands on position zero.
    pub fn reset(&mut self) {
        self.position = -1;
        self.length = 0;
        self.num_overlap = 0;
        self.offset = 0;
        self.max_term_frequency = 0;
        self.unique_term_count = 0;
        self.last_start_offset = 0;
        self.last_position = 0;
    }

    /// Returns the field name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Sets the attribute source of the token stream being inverted, and
    /// caches its term, term-frequency, position-increment, offset and payload
    /// attributes (`None` clears them).
    ///
    /// Equivalent to `org.apache.lucene.index.FieldInvertState.setAttributeSource(AttributeSource)`
    /// (`FieldInvertState.java:96-113`): when the source changes, the
    /// position-increment, offset and term-frequency attributes are added to
    /// it (`addAttribute`), while the term and payload attributes are only
    /// looked up (`getAttribute`). The cached attribute fields of Java are
    /// read through the stored source, which shares its attribute cells with
    /// the token stream's source.
    ///
    /// # Errors
    ///
    /// What `addAttribute` raises for an interface the source's factory
    /// cannot implement.
    pub fn set_attribute_source(
        &mut self,
        attribute_source: Option<crate::util::attribute::AttributeSource>,
    ) -> Result<()> {
        // `if (this.attributeSource != attributeSource)`: identity of the
        // source, which this port compares through its shared attribute maps.
        let unchanged = match (&self.attribute_source, &attribute_source) {
            (None, None) => true,
            (Some(current), Some(new)) => current.shares_attributes_with(new),
            _ => false,
        };
        if unchanged {
            return Ok(());
        }
        match attribute_source {
            None => {
                self.attribute_source = None;
                self.attributes = None;
            }
            Some(mut source) => {
                let term = AttributeHandle::get(&source);
                let term_freq = AttributeHandle::add(&mut source)?;
                let pos_incr = AttributeHandle::add(&mut source)?;
                let offset = AttributeHandle::add(&mut source)?;
                let payload = AttributeHandle::get(&source);
                let packed = term.as_ref().is_some_and(|term| {
                    term.same_impl_as(&term_freq)
                        && term.same_impl_as(&pos_incr)
                        && term.same_impl_as(&offset)
                        && payload
                            .as_ref()
                            .is_none_or(|payload| term.same_impl_as(payload))
                });
                self.attributes = Some(InvertAttributes {
                    term,
                    term_freq,
                    pos_incr,
                    offset,
                    payload,
                    packed,
                });
                self.attribute_source = Some(source);
            }
        }
        Ok(())
    }

    /// [`set_attribute_source`](Self::set_attribute_source) with the token
    /// stream's own source, which is copied only when it is not the source
    /// already set: `invertState.setAttributeSource(stream)`
    /// (`IndexingChain.java:1911`) for a reused stream is a no-op in Java.
    ///
    /// # Errors
    ///
    /// What `addAttribute` raises for an interface the source's factory
    /// cannot implement.
    fn set_stream_attribute_source(
        &mut self,
        source: &crate::util::attribute::AttributeSource,
    ) -> Result<()> {
        // PERF: the identity test first, so that a reused stream's source
        // (every instance of a field after the first) is not cloned.
        if self
            .attribute_source
            .as_ref()
            .is_some_and(|current| current.shares_attributes_with(source))
        {
            return Ok(());
        }
        self.set_attribute_source(Some(source.clone()))
    }

    /// Returns the attribute source of the token stream being inverted.
    ///
    /// Equivalent to `org.apache.lucene.index.FieldInvertState.getAttributeSource()`
    /// (`FieldInvertState.java:176-179`).
    pub fn get_attribute_source(&self) -> Option<&crate::util::attribute::AttributeSource> {
        self.attribute_source.as_ref()
    }

    /// The attributes `setAttributeSource` cached, which `invert_token_stream`
    /// reads every token through.
    fn attributes(&self) -> Result<&InvertAttributes> {
        // A `null` `attributeSource` throws `NullPointerException` where Java
        // dereferences one of the attributes it caches.
        self.attributes
            .as_ref()
            .ok_or_else(LuceneError::null_pointer)
    }

    /// Returns the index options the field is inverted with.
    pub fn index_options(&self) -> IndexOptions {
        self.index_options
    }

    /// Returns the major version that created the index.
    pub fn index_created_version_major(&self) -> i32 {
        self.index_created_version_major
    }

    /// Returns the position of the last processed token.
    pub fn position(&self) -> i32 {
        self.position
    }

    /// Returns the number of tokens in the field, counting custom term
    /// frequencies.
    pub fn length(&self) -> i32 {
        self.length
    }

    /// Overrides the token count.
    pub fn set_length(&mut self, length: i32) {
        self.length = length;
    }

    /// Returns the number of tokens whose position increment was zero.
    pub fn num_overlap(&self) -> i32 {
        self.num_overlap
    }

    /// Overrides the overlap count.
    pub fn set_num_overlap(&mut self, num_overlap: i32) {
        self.num_overlap = num_overlap;
    }

    /// Returns the end offset of the last processed token.
    pub fn offset(&self) -> i32 {
        self.offset
    }

    /// Moves the running position to `position`.
    ///
    /// Java mutates the package-private `FieldInvertState.position` field
    /// directly from `IndexingChain`; Rust needs an explicit setter for the
    /// per-field writers and their tests, which live in another module.
    pub fn set_position(&mut self, position: i32) {
        self.position = position;
    }

    /// Moves the running offset accumulator to `offset`.
    ///
    /// See [`Self::set_position`] for why this setter exists.
    pub fn set_offset(&mut self, offset: i32) {
        self.offset = offset;
    }

    /// Returns the highest frequency any single term reached in this field.
    pub fn max_term_frequency(&self) -> i32 {
        self.max_term_frequency
    }

    /// Overrides the highest per-term frequency.
    pub fn set_max_term_frequency(&mut self, max_term_frequency: i32) {
        self.max_term_frequency = max_term_frequency;
    }

    /// Returns the number of distinct terms seen in this field.
    pub fn unique_term_count(&self) -> i32 {
        self.unique_term_count
    }

    /// Records one more distinct term.
    pub fn increment_unique_term_count(&mut self) {
        self.unique_term_count += 1;
    }

    /// Returns the start offset of the last processed token.
    pub fn last_start_offset(&self) -> i32 {
        self.last_start_offset
    }

    /// Returns the position of the previous token.
    pub fn last_position(&self) -> i32 {
        self.last_position
    }
}

// ---------------------------------------------------------------------------
// Norms
// ---------------------------------------------------------------------------

/// A norms source that reports a norm of one for every document, for tests
/// that drive the postings writer without norms files. Lucene has no such
/// class.
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct EmptyNormsProducer {
    max_doc: i32,
}

#[cfg(test)]
impl EmptyNormsProducer {
    /// Creates the producer for a segment of `max_doc` documents.
    pub(crate) fn new(max_doc: i32) -> Self {
        Self { max_doc }
    }
}

/// Dense norms that report a norm of one for every document.
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
struct ConstantNorms {
    max_doc: i32,
    doc: i32,
}

#[cfg(test)]
impl DocIdSetIterator for ConstantNorms {
    fn doc_id(&self) -> i32 {
        self.doc
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.advance(self.doc + 1)
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.doc = if target >= self.max_doc {
            NO_MORE_DOCS
        } else {
            target
        };
        Ok(self.doc)
    }

    fn cost(&self) -> i64 {
        i64::from(self.max_doc)
    }
}

#[cfg(test)]
impl crate::index::doc_values::DocValuesIterator for ConstantNorms {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.doc = target;
        Ok(target < self.max_doc)
    }
}

#[cfg(test)]
impl crate::index::NumericDocValues for ConstantNorms {
    fn long_value(&self) -> Result<i64> {
        Ok(1)
    }
}

#[cfg(test)]
impl crate::codecs::norms::NormsProducer for EmptyNormsProducer {
    fn get_norms(
        &self,
        _field_info: &FieldInfo,
    ) -> Result<Option<Box<dyn crate::index::NumericDocValues>>> {
        let values: Result<Box<dyn crate::index::NumericDocValues>> = {
            Ok(Box::new(ConstantNorms {
                max_doc: self.max_doc,
                doc: -1,
            }))
        };
        Ok(Some(values?))
    }

    fn check_integrity(&self) -> Result<()> {
        Ok(())
    }

    fn get_merge_instance(&self) -> Result<Box<dyn crate::codecs::norms::NormsProducer>> {
        Ok(Box::new(*self))
    }

    fn close(&self) -> Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// PerField
// ---------------------------------------------------------------------------

/// Per-field state kept for the whole segment.
///
/// Equivalent to `IndexingChain.PerField`, restricted to the inverted-index
/// path.
#[derive(Debug)]
struct PerField {
    /// Equivalent to `PerField.fieldName`.
    field_name: String,
    /// The next per-field state in this one's `field_hash` bucket.
    ///
    /// Equivalent to `PerField.next`, as an index into
    /// [`DefaultIndexingChain::per_fields`].
    next: Option<usize>,
    /// The field's `FieldInfo`, `None` until
    /// [`initialize_field_info`](DefaultIndexingChain::initialize_field_info)
    /// creates it the first time a document of the segment carries the field.
    ///
    /// Equivalent to `PerField.fieldInfo`, which Java also leaves `null` until
    /// `initializeFieldInfo` calls `setFieldInfo` (`IndexingChain.java:1344`).
    field_info: Option<FieldInfo>,
    /// The schema the current document declares for this field.
    ///
    /// Equivalent to `PerField.schema`.
    schema: FieldSchema,
    /// The frozen identity of the field type this field was last validated
    /// with, which lets a document using that very type skip the schema check.
    ///
    /// Equivalent to `PerField.validatedFrozenFieldType`
    /// (`IndexingChain.java:1780-1784`); see
    /// [`IndexableFieldType::frozen_field_type_identity`] for why an identity
    /// stands for Java's reference.
    validated_frozen_field_type: Option<u64>,
    /// The frozen identity of the type of the field's first instance in the
    /// current document, `None` when there is none or it is not a frozen
    /// `FieldType`.
    ///
    /// Equivalent to `PerField.candidateFieldType`. Java keeps the reference
    /// and tests `instanceof FieldType ft && ft.isFrozen()` when it is
    /// promoted; a type that fails that test is never promoted, so recording
    /// `None` for it is the same thing.
    candidate_field_type: Option<u64>,
    /// The field's inversion statistics.
    ///
    /// Java creates `PerField.invertState` in `setInvertState()`, for indexed
    /// fields only, and leaves it `null` otherwise. This port holds a
    /// placeholder over `IndexOptions::NONE` until
    /// [`initialize_field_info`](DefaultIndexingChain::initialize_field_info)
    /// replaces it for an indexed field; only an indexed field is inverted, so
    /// the placeholder only ever reports a field that was never inverted.
    invert_state: FieldInvertState,
    /// Index of this field's writer inside [`FreqProxTermsWriter`], or `None`
    /// for a field that is stored but not indexed.
    ///
    /// Lucene creates the per-field writer in `PerField.setInvertState()`,
    /// which `initializeFieldInfo` only calls for indexed fields.
    writer_index: Option<usize>,
    /// Index of this field's table inside the [`TermVectorsConsumer`], or
    /// `None` for a field that is not indexed or for a chain that is not bound
    /// to a segment yet.
    ///
    /// Lucene creates it in the same `PerField.setInvertState()` call, through
    /// `TermsHash.addField`, which forwards to the next hash of the chain.
    vectors_index: Option<usize>,
    /// Whether the current field instance's tokens must also reach the
    /// term-vectors consumer. Equivalent to `TermsHashPerField.doNextCall`,
    /// which Lucene sets from the return value of the next hash's `start`.
    do_vectors: bool,
    /// Generation of the document this field was last seen in.
    field_gen: i64,
    /// `true` until the first instance of this field is inverted in the current
    /// document; multi-valued fields see it `false` from the second value on.
    first: bool,
    /// Buffered norms of this field, or `None` when the field omits norms or is
    /// not indexed.
    ///
    /// Lucene creates it in `PerField.setInvertState()`, guarded by
    /// `fieldInfo.omitsNorms() == false` (`IndexingChain.java:1837-1841`), and
    /// keeps it for the whole segment.
    norms: Option<NormValuesWriter>,
    /// Buffered doc values of this field, or `None` when the field declares no
    /// doc-values type.
    ///
    /// Lucene creates it in `PerField.setFieldInfo()` — the `DocValuesType`
    /// switch of `initializeFieldInfo` (`IndexingChain.java:1351-1369`) — and
    /// keeps it for the whole segment.
    doc_values: Option<DocValuesWriter>,
    /// Buffered point values of this field, or `None` when the field declares
    /// no point dimensions.
    ///
    /// Lucene creates it in `initializeFieldInfo` when
    /// `fi.getPointDimensionCount() != 0` (`IndexingChain.java:1372-1374`) and
    /// keeps it for the whole segment.
    point_values: Option<PointValuesWriter>,
    /// The codec's per-field vectors writer, or `None` when the field declares
    /// no vector dimensions.
    ///
    /// Equivalent to `IndexingChain.PerField.knnFieldVectorsWriter`, which
    /// Lucene obtains from `vectorValuesConsumer.addField(fi)` in
    /// `initializeFieldInfo` (`IndexingChain.java:1375-1382`). Unlike the norms,
    /// doc-values and point buffers beside it, this one is **not** a buffer this
    /// crate owns: it is a handle into the codec's vectors writer, which does
    /// the buffering itself.
    knn_field_vectors_writer: Option<FieldVectorWriter>,
    /// Which indexing features the columns of the current batch have claimed
    /// for this field.
    ///
    /// Equivalent to `IndexingChain.PerField.columnFeatures`, which
    /// `processBatch` uses to refuse two columns of one field claiming the same
    /// feature.
    column_features: u8,
    /// The token stream this field produced last, handed back to the next
    /// instance's [`IndexableField::token_stream`] as `reuse`.
    ///
    /// Equivalent to `PerField.tokenStream` ("reused",
    /// `IndexingChain.java:1774-1775`), which `invertTokenStream` assigns from
    /// `field.tokenStream(analyzer, tokenStream)` (`IndexingChain.java:1908`).
    token_stream: Option<Box<dyn TokenStream>>,
    /// The buffer every token's term is encoded into, kept across the field's
    /// instances.
    ///
    /// Java encodes it into the term attribute's own `BytesRefBuilder`
    /// (`CharTermAttributeImpl.java:39, 92-95`), which lives as long as the
    /// reused token stream and only grows to the longest term.
    term_bytes: BytesRef,
}

impl PerField {
    /// Equivalent to `PerField.compareTo(PerField)`:
    /// `this.fieldName.compareTo(other.fieldName)`, Java's UTF-16 order.
    #[allow(dead_code)] // `PerField implements Comparable`; Lucene 10.5.0 never sorts them.
    fn compare_to(&self, other: &PerField) -> std::cmp::Ordering {
        crate::util::java_collections::java_compare_to(&self.field_name, &other.field_name)
    }

    /// Starts the field's first instance in a document.
    ///
    /// Equivalent to `PerField.reset(int, IndexableFieldType)`
    /// (`IndexingChain.java:1803-1813`): a field whose type is the frozen
    /// type it was validated with keeps its schema and only moves to the new
    /// document; any other type drops the validation shortcut and starts the
    /// schema afresh.
    fn reset(&mut self, doc_id: i32, field_type: FieldTypeRef<'_>) {
        self.first = true;
        let identity = field_type.frozen_field_type_identity();
        self.candidate_field_type = identity;
        if identity.is_some() && identity == self.validated_frozen_field_type {
            self.schema.reset_just_doc_id(doc_id);
        } else {
            // Encountered new FieldType. Deoptimize the schema validation skip.
            self.validated_frozen_field_type = None;
            self.schema.reset(doc_id);
        }
    }

    /// Whether a further instance of the field in the same document has a type
    /// other than the frozen one validated, which forces the schema check.
    ///
    /// Equivalent to `PerField.multiValueForcesDeoptimize(IndexableFieldType)`
    /// (`IndexingChain.java:1815-1817`).
    fn multi_value_forces_deoptimize(&self, field_type: FieldTypeRef<'_>) -> bool {
        self.validated_frozen_field_type.is_some()
            && field_type.frozen_field_type_identity() != self.validated_frozen_field_type
    }

    /// Records the candidate type as validated when it is a frozen
    /// `FieldType`, and clears the candidate.
    ///
    /// Equivalent to `PerField.trySetValidatedFrozenFieldType()`
    /// (`IndexingChain.java:1819-1825`).
    fn try_set_validated_frozen_field_type(&mut self) {
        debug_assert!(self.field_info.is_some());
        if let Some(identity) = self.candidate_field_type.take() {
            self.validated_frozen_field_type = Some(identity);
        }
    }

    /// The field's `FieldInfo`, which every document-processing step after
    /// [`initialize_field_info`](DefaultIndexingChain::initialize_field_info)
    /// can rely on.
    ///
    /// # Panics
    ///
    /// When the field info was never initialized, which the indexing chain
    /// rules out by initializing every field of a document before processing
    /// it, as Java's `initAndValidateFields` does.
    fn field_info(&self) -> &FieldInfo {
        initialized(&self.field_info)
    }
}

/// A field's type as `processDocument` reads it: the concrete
/// [`FieldType`](crate::document::FieldType) when the field holds one (its
/// getters are static calls), the trait object otherwise.
///
/// PERF: internal deviation P2 (see
/// [`IndexableField::concrete_field_type`]); the values read are those of
/// `field.fieldType()`, as in `IndexingChain.processDocument`.
#[derive(Clone, Copy)]
enum FieldTypeRef<'a> {
    Concrete(&'a crate::document::FieldType),
    Dyn(&'a dyn IndexableFieldType),
}

impl<'a> FieldTypeRef<'a> {
    /// `field.fieldType()`.
    #[inline]
    fn of(field: &'a dyn IndexableField) -> Self {
        match field.concrete_field_type() {
            Some(field_type) => Self::Concrete(field_type),
            None => Self::Dyn(field.field_type()),
        }
    }

    #[inline]
    fn as_dyn(self) -> &'a dyn IndexableFieldType {
        match self {
            Self::Concrete(field_type) => field_type,
            Self::Dyn(field_type) => field_type,
        }
    }

    #[inline]
    fn index_options(self) -> IndexOptions {
        match self {
            Self::Concrete(field_type) => field_type.index_options(),
            Self::Dyn(field_type) => field_type.index_options(),
        }
    }

    #[inline]
    fn stored(self) -> bool {
        match self {
            Self::Concrete(field_type) => field_type.stored(),
            Self::Dyn(field_type) => field_type.stored(),
        }
    }

    #[inline]
    fn doc_values_type(self) -> DocValuesType {
        match self {
            Self::Concrete(field_type) => field_type.doc_values_type(),
            Self::Dyn(field_type) => field_type.doc_values_type(),
        }
    }

    #[inline]
    fn point_dimension_count(self) -> i32 {
        match self {
            Self::Concrete(field_type) => field_type.point_dimension_count(),
            Self::Dyn(field_type) => field_type.point_dimension_count(),
        }
    }

    #[inline]
    fn vector_dimension(self) -> i32 {
        match self {
            Self::Concrete(field_type) => field_type.vector_dimension(),
            Self::Dyn(field_type) => field_type.vector_dimension(),
        }
    }

    #[inline]
    fn frozen_field_type_identity(self) -> Option<u64> {
        match self {
            Self::Concrete(field_type) => field_type.frozen_field_type_identity(),
            Self::Dyn(field_type) => field_type.frozen_field_type_identity(),
        }
    }
}

/// The `FieldInfo` of a field the chain has initialized; see
/// [`PerField::field_info`]. A free function so that it can borrow the one
/// member while another member of the same `PerField` is borrowed mutably.
///
/// # Panics
///
/// When the field info was never initialized.
fn initialized(field_info: &Option<FieldInfo>) -> &FieldInfo {
    field_info
        .as_ref()
        .expect("INVARIANT: initAndValidateFields initializes a field before it is processed")
}

// ---------------------------------------------------------------------------
// FieldSchema
// ---------------------------------------------------------------------------

/// The schema the instances of one field name declare in one document.
///
/// Equivalent to `IndexingChain.FieldSchema` (`IndexingChain.java:2136-2287`).
/// The first pass of `processDocument` folds every instance of a field name
/// into the field's schema; a field seen for the first time in the segment
/// then gets its `FieldInfo` built from the schema, and any other is checked
/// against its `FieldInfo`. Accumulating first is what lets one document
/// carry, say, a stored field and a sorted doc-values field under one name.
///
/// As in Java, [`reset`](Self::reset) leaves `doc_values_skip_index` and
/// `attributes` alone: the skip index is only ever set together with a
/// doc-values type, and the attributes accumulate for the whole segment.
#[derive(Debug)]
struct FieldSchema {
    name: String,
    doc_id: i32,
    attributes: crate::util::java_collections::JavaHashMap<String>,
    omit_norms: bool,
    store_term_vector: bool,
    index_options: IndexOptions,
    doc_values_type: DocValuesType,
    doc_values_skip_index: crate::index::DocValuesSkipIndexType,
    point_dimension_count: i32,
    point_index_dimension_count: i32,
    point_num_bytes: i32,
    vector_dimension: i32,
    vector_encoding: crate::index::VectorEncoding,
    vector_similarity_function: crate::index::VectorSimilarityFunction,
}

impl FieldSchema {
    /// Equivalent to `FieldSchema(String)`.
    fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            doc_id: 0,
            attributes: crate::util::java_collections::JavaHashMap::new(),
            omit_norms: false,
            store_term_vector: false,
            index_options: IndexOptions::NONE,
            doc_values_type: DocValuesType::NONE,
            doc_values_skip_index: crate::index::DocValuesSkipIndexType::NONE,
            point_dimension_count: 0,
            point_index_dimension_count: 0,
            point_num_bytes: 0,
            vector_dimension: 0,
            vector_encoding: crate::index::VectorEncoding::FLOAT32,
            vector_similarity_function: crate::index::VectorSimilarityFunction::EUCLIDEAN,
        }
    }

    /// Fails when `expected` and `given` differ.
    ///
    /// Equivalent to the three `FieldSchema.assertSame` overloads, which
    /// render booleans, ints and enum constants the way `Debug` renders their
    /// Rust counterparts.
    fn assert_same<T: PartialEq + std::fmt::Debug>(
        &self,
        label: &str,
        expected: T,
        given: T,
    ) -> Result<()> {
        if expected != given {
            return Err(self.raise_not_same(label, &expected, &given));
        }
        Ok(())
    }

    /// Equivalent to `FieldSchema.raiseNotSame(String, Object, Object)`; the
    /// message is Java's, verbatim.
    fn raise_not_same(
        &self,
        label: &str,
        expected: &dyn std::fmt::Debug,
        given: &dyn std::fmt::Debug,
    ) -> LuceneError {
        LuceneError::illegal_argument(format!(
            "Inconsistency of field data structures across documents for field [{}] of doc \
             [{}]. {label}: expected '{expected:?}', but it has '{given:?}'.",
            self.name, self.doc_id
        ))
    }

    /// Equivalent to `FieldSchema.updateAttributes(Map)`.
    fn update_attributes(&mut self, attrs: &crate::util::java_collections::JavaHashMap<String>) {
        for (key, value) in attrs.iter() {
            self.attributes.insert(key.clone(), value.clone());
        }
    }

    /// Equivalent to `FieldSchema.setIndexOptions(IndexOptions, boolean,
    /// boolean)`.
    fn set_index_options(
        &mut self,
        new_index_options: IndexOptions,
        new_omit_norms: bool,
        new_store_term_vector: bool,
    ) -> Result<()> {
        if self.index_options == IndexOptions::NONE {
            self.index_options = new_index_options;
            self.omit_norms = new_omit_norms;
            self.store_term_vector = new_store_term_vector;
        } else {
            self.assert_same("index options", self.index_options, new_index_options)?;
            self.assert_same("omit norms", self.omit_norms, new_omit_norms)?;
            self.assert_same(
                "store term vector",
                self.store_term_vector,
                new_store_term_vector,
            )?;
        }
        Ok(())
    }

    /// Equivalent to `FieldSchema.setDocValues(DocValuesType,
    /// DocValuesSkipIndexType)`.
    fn set_doc_values(
        &mut self,
        new_doc_values_type: DocValuesType,
        new_doc_values_skip_index: crate::index::DocValuesSkipIndexType,
    ) -> Result<()> {
        if self.doc_values_type == DocValuesType::NONE {
            self.doc_values_type = new_doc_values_type;
            self.doc_values_skip_index = new_doc_values_skip_index;
        } else {
            self.assert_same("doc values type", self.doc_values_type, new_doc_values_type)?;
            self.assert_same(
                "doc values skip index type",
                self.doc_values_skip_index,
                new_doc_values_skip_index,
            )?;
        }
        Ok(())
    }

    /// Equivalent to `FieldSchema.setPoints(int, int, int)`.
    fn set_points(
        &mut self,
        dimension_count: i32,
        index_dimension_count: i32,
        num_bytes: i32,
    ) -> Result<()> {
        if self.point_index_dimension_count == 0 {
            self.point_dimension_count = dimension_count;
            self.point_index_dimension_count = index_dimension_count;
            self.point_num_bytes = num_bytes;
        } else {
            self.assert_same(
                "point dimension",
                self.point_dimension_count,
                dimension_count,
            )?;
            self.assert_same(
                "point index dimension",
                self.point_index_dimension_count,
                index_dimension_count,
            )?;
            self.assert_same("point num bytes", self.point_num_bytes, num_bytes)?;
        }
        Ok(())
    }

    /// Equivalent to `FieldSchema.setVectors(VectorEncoding,
    /// VectorSimilarityFunction, int)`.
    fn set_vectors(
        &mut self,
        encoding: crate::index::VectorEncoding,
        similarity_function: crate::index::VectorSimilarityFunction,
        dimension: i32,
    ) -> Result<()> {
        if self.vector_dimension == 0 {
            self.vector_encoding = encoding;
            self.vector_similarity_function = similarity_function;
            self.vector_dimension = dimension;
        } else {
            self.assert_same("vector encoding", self.vector_encoding, encoding)?;
            self.assert_same(
                "vector similarity function",
                self.vector_similarity_function,
                similarity_function,
            )?;
            self.assert_same("vector dimension", self.vector_dimension, dimension)?;
        }
        Ok(())
    }

    /// Equivalent to `FieldSchema.resetJustDocId(int)`.
    fn reset_just_doc_id(&mut self, doc: i32) {
        self.doc_id = doc;
    }

    /// Equivalent to `FieldSchema.reset(int)`.
    fn reset(&mut self, doc: i32) {
        self.reset_just_doc_id(doc);
        self.omit_norms = false;
        self.store_term_vector = false;
        self.index_options = IndexOptions::NONE;
        self.doc_values_type = DocValuesType::NONE;
        self.point_dimension_count = 0;
        self.point_index_dimension_count = 0;
        self.point_num_bytes = 0;
        self.vector_dimension = 0;
        self.vector_encoding = crate::index::VectorEncoding::FLOAT32;
        self.vector_similarity_function = crate::index::VectorSimilarityFunction::EUCLIDEAN;
    }

    /// Checks the schema the current document declares against the field's
    /// `FieldInfo`.
    ///
    /// Equivalent to `FieldSchema.assertSameSchema(FieldInfo)`
    /// (`IndexingChain.java:2272-2286`), in Java's order.
    fn assert_same_schema(&self, fi: &FieldInfo) -> Result<()> {
        self.assert_same("index options", fi.get_index_options(), self.index_options)?;
        self.assert_same("omit norms", fi.omits_norms(), self.omit_norms)?;
        self.assert_same(
            "store term vector",
            fi.has_term_vectors(),
            self.store_term_vector,
        )?;
        self.assert_same(
            "doc values type",
            fi.get_doc_values_type(),
            self.doc_values_type,
        )?;
        self.assert_same(
            "doc values skip index type",
            fi.doc_values_skip_index_type(),
            self.doc_values_skip_index,
        )?;
        self.assert_same(
            "vector similarity function",
            fi.get_vector_similarity_function(),
            self.vector_similarity_function,
        )?;
        self.assert_same(
            "vector encoding",
            fi.get_vector_encoding(),
            self.vector_encoding,
        )?;
        self.assert_same(
            "vector dimension",
            fi.get_vector_dimension(),
            self.vector_dimension,
        )?;
        self.assert_same(
            "point dimension",
            fi.get_point_dimension_count(),
            self.point_dimension_count,
        )?;
        self.assert_same(
            "point index dimension",
            fi.get_point_index_dimension_count(),
            self.point_index_dimension_count,
        )?;
        self.assert_same(
            "point num bytes",
            fi.get_point_num_bytes(),
            self.point_num_bytes,
        )?;
        Ok(())
    }
}

/// One token as read from the attributes of a token stream.
#[derive(Debug)]
struct RawToken {
    /// Whether the stream has a `TermToBytesRefAttribute`: `false` where
    /// Java's `getAttribute` gives `null`. When it does, the term
    /// (`invertState.termAttribute.getBytesRef()`) is in the buffer the
    /// caller passed to [`read_token`].
    has_term: bool,
    position_increment: i32,
    start_offset: i32,
    end_offset: i32,
    payload: Option<BytesRef>,
    term_freq: i32,
    has_term_freq_attribute: bool,
}

/// The indexing chain's owned token chains (rmp #679 owned chain; see
/// [`DefaultIndexingChain::invert_owned`]), built on first use for the
/// analyzer of that use and shared by the fields that share the analyzer's
/// components: every field under the global reuse strategy, one field under
/// the per-field strategy. A consumer reading the attribute source (a
/// similarity's `computeNorm`, after every field of the document) then sees
/// the state the shared components hold.
#[derive(Debug, Default)]
struct OwnedChainSlot {
    /// The chain of an analyzer whose components serve every field: the
    /// analyzer (its address) and its chain, `None` when it has none.
    global: Option<(usize, Option<OwnedTokenChain>)>,
    /// Per field (the index of its [`PerField`]), under the per-field
    /// strategy.
    per_field: Vec<Option<(usize, Option<OwnedTokenChain>)>>,
}

impl OwnedChainSlot {
    /// The owned chain field `index` uses with `analyzer`, built (or found
    /// missing) once per analyzer.
    fn chain(
        &mut self,
        index: usize,
        analyzer: &dyn Analyzer,
        field_name: &str,
    ) -> Option<&mut OwnedTokenChain> {
        let key = analyzer as *const dyn Analyzer as *const () as usize;
        // PERF: the global chain of this analyzer, found without asking the
        // reuse strategy again (one `dyn` call per value saved).
        if matches!(&self.global, Some((built_for, _)) if *built_for == key) {
            return self.global.as_mut().and_then(|(_, chain)| chain.as_mut());
        }
        let entry = match analyzer
            .analyzer_state()
            .reuse_strategy()
            .shares_components_across_fields()?
        {
            true => &mut self.global,
            false => {
                if self.per_field.len() <= index {
                    self.per_field.resize_with(index + 1, || None);
                }
                &mut self.per_field[index]
            }
        };
        if !matches!(entry, Some((built_for, _)) if *built_for == key) {
            *entry = Some((key, OwnedTokenChain::build(analyzer, Some(field_name))));
        }
        entry.as_mut().and_then(|(_, chain)| chain.as_mut())
    }
}

/// Reads the current token off the attributes `FieldInvertState` cached.
///
/// Lucene reaches for `TermToBytesRefAttribute`, `PositionIncrementAttribute`,
/// `OffsetAttribute`, `PayloadAttribute` and `TermFrequencyAttribute` through
/// the fields `setAttributeSource` set (`FieldInvertState.java:107-111`); the
/// position-increment, offset and term-frequency attributes were added to
/// the stream there, so only the term and the payload may be absent.
fn read_token(attributes: &InvertAttributes, term: &mut BytesRef) -> Result<RawToken> {
    if attributes.packed {
        return Ok(read_packed_token(attributes, term));
    }
    // `termAttribute = attributeSource.getAttribute(...)` is `null` without
    // the attribute (`FieldInvertState.java:106`); the dereference happens in
    // `termsHashPerField.add(invertState.termAttribute.getBytesRef(), docID)`
    // (`IndexingChain.java:2002`), which reads the attribute's own `BytesRef`.
    // The term is written into `term`, a buffer reused across tokens, instead
    // of into a new `BytesRef` per token.
    if let Some(term_attribute) = &attributes.term {
        term_attribute.borrow().copy_bytes_ref_to(term);
    }

    let position_increment = attributes.pos_incr.borrow().get_position_increment();

    let (start_offset, end_offset) = {
        let attribute = attributes.offset.borrow();
        (attribute.start_offset(), attribute.end_offset())
    };

    let payload = attributes
        .payload
        .as_ref()
        .and_then(|attribute| attribute.borrow().get_payload().cloned());

    let term_freq = attributes.term_freq.borrow().get_term_frequency();

    Ok(RawToken {
        has_term: attributes.term.is_some(),
        position_increment,
        start_offset,
        end_offset,
        payload,
        term_freq,
        // `addAttribute` never returns `null`, so a token stream always has a
        // `TermFrequencyAttribute` (`FieldInvertState.java:107`); only
        // `invertTerm`, which passes no attribute source, leaves it `null`.
        has_term_freq_attribute: true,
    })
}

/// [`read_token`] for attributes one implementation provides: the same reads,
/// in the same order, under one borrow of that implementation.
fn read_packed_token(attributes: &InvertAttributes, term: &mut BytesRef) -> RawToken {
    fn cast<I: AttributeInterface + ?Sized>(att: &dyn AttributeImpl) -> &I {
        I::cast(att).expect("INVARIANT: an implementation answers the casts it is keyed by")
    }
    let term_attribute = attributes
        .term
        .as_ref()
        .expect("INVARIANT: packed attributes have a term attribute");
    let att = term_attribute.borrow_impl();
    let att: &dyn AttributeImpl = &**att;
    // PERF: the default factory's `PackedTokenAttributeImpl` is read through
    // its concrete type, statically and inlined, as the JIT inlines Java's
    // monomorphic attribute reads (rmp #679 devirtualisation; same reads,
    // same order). Any other implementation takes the `dyn` path below.
    if let Some(packed) = att.as_any().downcast_ref::<PackedTokenAttributeImpl>() {
        packed.copy_bytes_ref_to(term);
        let position_increment = packed.get_position_increment();
        let (start_offset, end_offset) = (packed.start_offset(), packed.end_offset());
        let payload = attributes
            .payload
            .as_ref()
            .and_then(|_| cast::<dyn PayloadAttribute>(att).get_payload().cloned());
        let term_freq = packed.get_term_frequency();
        return RawToken {
            has_term: true,
            position_increment,
            start_offset,
            end_offset,
            payload,
            term_freq,
            has_term_freq_attribute: true,
        };
    }
    cast::<dyn TermToBytesRefAttribute>(att).copy_bytes_ref_to(term);
    let position_increment = cast::<dyn PositionIncrementAttribute>(att).get_position_increment();
    let offset = cast::<dyn OffsetAttribute>(att);
    let (start_offset, end_offset) = (offset.start_offset(), offset.end_offset());
    let payload = attributes
        .payload
        .as_ref()
        .and_then(|_| cast::<dyn PayloadAttribute>(att).get_payload().cloned());
    let term_freq = cast::<dyn TermFrequencyAttribute>(att).get_term_frequency();
    RawToken {
        has_term: true,
        position_increment,
        start_offset,
        end_offset,
        payload,
        term_freq,
        has_term_freq_attribute: true,
    }
}

/// Reads the end-of-stream position increment and end offset.
fn read_stream_end(attributes: &InvertAttributes) -> (i32, i32) {
    (
        attributes.pos_incr.borrow().get_position_increment(),
        attributes.offset.borrow().end_offset(),
    )
}

/// Keeps `error` as the chain's aborting exception unless one is already
/// recorded.
///
/// The body of `IndexingChain.onAbortingException(Throwable)`
/// (`IndexingChain.java:173-177`), shared by the methods that take `&mut self`
/// and by the associated inversion functions, which only borrow the slot. The
/// first failure is kept because the consumer `DocumentsWriterPerThread`
/// installs asserts it is called once (`DocumentsWriterPerThread.java:56-60`).
fn record_aborting_error(slot: &mut Option<LuceneError>, error: LuceneError) {
    if slot.is_none() {
        *slot = Some(error);
    }
}

// ---------------------------------------------------------------------------
// DefaultIndexingChain
// ---------------------------------------------------------------------------

/// The inverted-index pipeline of one `DocumentsWriterPerThread`.
///
/// Equivalent to `org.apache.lucene.index.IndexingChain`.
#[derive(Debug)]
pub struct DefaultIndexingChain {
    config: Arc<LiveIndexWriterConfig>,
    bytes_used: Arc<AtomicI64>,
    scratch: SharedIndexingScratch,
    terms_writer: FreqProxTermsWriter,
    /// The pool the sorted and sorted-set doc-values writers intern their
    /// values into, shared by every field of the segment and charging its
    /// blocks to [`Self::bytes_used`].
    ///
    /// Equivalent to `IndexingChain.docValuesBytePool`, built over the chain's
    /// `DirectTrackingAllocator(bytesUsed)` (`IndexingChain.java:89-90,161`).
    /// It is reference-counted so that the producers the writers hand out at
    /// flush read it in place, as Java's do; the writers mutate it through
    /// `Arc::get_mut` while documents are added (see the
    /// [`doc_values_writer`](crate::index::doc_values_writer) module
    /// documentation).
    doc_values_byte_pool: Arc<ByteBlockPool>,
    per_fields: Vec<PerField>,
    /// The heads of the per-field chains, bucketed by
    /// `java_string_hashcode(field_name) & (field_hash.len() - 1)`.
    ///
    /// Equivalent to `IndexingChain.fieldHash` and `hashMask`
    /// (`IndexingChain.java:101-102`), which start two buckets wide; the mask
    /// is read off the length, and Java's `totalFieldCount` is
    /// `per_fields.len()`.
    field_hash: Vec<Option<usize>>,
    /// For each position of a document's field list, the per-field index the
    /// field at that position resolved to in the previous document.
    ///
    /// PERF: Java's `getOrAddPerField` costs a cached `String.hashCode` and an
    /// identity `equals` (the benchmark's field names are the same `String`
    /// constants every document); the port re-hashed the name per field per
    /// document. A document usually repeats the previous one's field order,
    /// so the first pass first compares the name with the per-field at the
    /// hinted index and uses it on equality; names are unique among
    /// `per_fields`, so that is the entry the hash lookup would find. A miss,
    /// or an out-of-range hint after `per_fields` is cleared, takes the
    /// hash path. Lookup only: the table, its order and every per-field are
    /// unchanged.
    field_position_hints: Vec<usize>,
    next_field_gen: i64,
    /// `IndexingChain.fields` (`IndexingChain.java:108`): the indices into
    /// [`per_fields`](Self::per_fields) of a document's unique fields whose
    /// `FieldInfo` must be initialized or validated, then of its fields
    /// indexed with postings; kept across documents, as Java keeps the array.
    fields: Vec<usize>,
    /// `IndexingChain.docFields` (`IndexingChain.java:109`): the index into
    /// [`per_fields`](Self::per_fields) of each field instance of a
    /// document, in document order; kept across documents, as Java keeps the
    /// array.
    doc_fields: Vec<usize>,
    aborting_error: Option<LuceneError>,
    /// The chain's own `StandardAnalyzer` token stream (rmp #679 ownership
    /// prototype), built on first use.
    owned_standard: OwnedChainSlot,
    /// The stored-fields half of the chain, present once the chain knows which
    /// segment it writes. Equivalent to `IndexingChain.storedFieldsConsumer`,
    /// which Lucene builds in the constructor because it already has the
    /// directory and the `SegmentInfo` there.
    stored_fields_consumer: Option<ChainStoredFields>,
    /// The term-vectors half of the chain, present once the chain knows which
    /// segment it writes. Equivalent to `IndexingChain.termVectorsWriter`,
    /// which Lucene builds in the constructor because it already has the
    /// directory and the `SegmentInfo` there.
    term_vectors_consumer: Option<ChainTermVectors>,
    /// The KNN-vectors half of the chain, present once the chain knows which
    /// segment it writes. Equivalent to `IndexingChain.vectorValuesConsumer`,
    /// which Lucene builds in the constructor (`IndexingChain.java:134-135`).
    vector_values_consumer: Option<VectorValuesConsumer>,
    /// The reserved field that marks the last document of a block, present when
    /// `IndexWriterConfig.setParentField` names one.
    ///
    /// Equivalent to `IndexingChain.parentField`, which Lucene builds in the
    /// constructor as `new NumericDocValuesField(parentFieldName, -1)`
    /// (`IndexingChain.java:164`).
    parent_field: Option<NumericDocValuesField>,
    /// Index into [`per_fields`](Self::per_fields) of the parent field's
    /// per-field state, created the first time a document actually needs it.
    ///
    /// Equivalent to `IndexingChain.parentPf`.
    parent_pf: Option<usize>,
    /// The analyzer, info stream and similarity every document uses, read
    /// from the configuration once, when the chain is built.
    ///
    /// Equivalent to `IndexingChain.infoStream` (`IndexingChain.java:132`)
    /// and to the `similarity`, `infoStream` and `analyzer` each `PerField`
    /// takes from the configuration when it is created
    /// (`IndexingChain.java:1460-1465`); the configuration's values are fixed
    /// for the life of the chain, so one read serves every field. Taken out
    /// of the chain for the duration of a document (`None` meanwhile).
    doc_services: Option<DocServices>,
}

/// See [`DefaultIndexingChain::doc_services`].
struct DocServices {
    analyzer: Option<Arc<dyn Analyzer>>,
    info_stream: Arc<dyn InfoStream>,
    similarity: Arc<dyn Similarity>,
}

impl std::fmt::Debug for DocServices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DocServices")
    }
}

impl DocServices {
    fn of(config: &LiveIndexWriterConfig) -> Self {
        Self {
            analyzer: config.analyzer_arc(),
            info_stream: config.info_stream(),
            similarity: config.similarity(),
        }
    }
}

impl DefaultIndexingChain {
    /// Creates a chain bound to the given live configuration.
    pub fn new(config: Arc<LiveIndexWriterConfig>) -> Self {
        let bytes_used = Arc::new(AtomicI64::new(0));
        // `IndexingChain.java:163-167` also builds the parent field's `PerField`
        // and seeds its schema here; this port defers that to the first document
        // — see `get_or_add_parent_per_field`.
        let parent_field = config
            .parent_field()
            .map(|name| NumericDocValuesField::new(&name, -1));
        let owned_standard = OwnedChainSlot::default();
        let doc_services = Some(DocServices::of(&config));
        Self {
            doc_services,
            owned_standard,
            scratch: SharedIndexingScratch::new(Arc::clone(&bytes_used)),
            terms_writer: FreqProxTermsWriter::new(Arc::clone(&bytes_used)),
            doc_values_byte_pool: Arc::new(ByteBlockPool::new(Arc::clone(&bytes_used))),
            config,
            bytes_used,
            per_fields: Vec::new(),
            // `fieldHash = new PerField[2]`.
            field_hash: vec![None; 2],
            field_position_hints: Vec::new(),
            next_field_gen: 0,
            fields: Vec::new(),
            doc_fields: Vec::new(),
            aborting_error: None,
            stored_fields_consumer: None,
            term_vectors_consumer: None,
            vector_values_consumer: None,
            parent_field,
            parent_pf: None,
        }
    }

    /// Creates a chain already bound to the segment it will write.
    ///
    /// This is the shape of Lucene's `IndexingChain` constructor, which takes
    /// the directory and the `SegmentInfo` up front. Prefer it whenever the
    /// segment is known at construction time; the `DocumentsWriterPerThread`
    /// cannot, because it builds both after the chain, and calls
    /// [`IndexingChain::bind_segment`] instead.
    pub fn new_for_segment(
        config: Arc<LiveIndexWriterConfig>,
        directory: Arc<TrackingDirectoryWrapper>,
        segment_info: &SegmentInfo,
    ) -> Result<Self> {
        let mut chain = Self::new(config);
        <Self as IndexingChain>::bind_segment(&mut chain, directory, segment_info)?;
        Ok(chain)
    }

    /// Returns the stored-fields consumer, if the chain is bound to a segment.
    pub fn stored_fields_consumer(&self) -> Option<&StoredFieldsConsumer> {
        self.stored_fields_consumer.as_deref()
    }

    /// Returns the term-vectors consumer, if the chain is bound to a segment.
    pub fn term_vectors_consumer(&self) -> Option<&TermVectorsConsumer> {
        self.term_vectors_consumer.as_deref()
    }

    /// Opens the stored-fields frame of `doc_id`.
    ///
    /// Equivalent to `IndexingChain.startStoredFields(int)`: a failure here
    /// leaves the stored-fields stream misaligned, so it aborts the whole
    /// segment rather than just the document.
    fn start_stored_fields(&mut self, doc_id: i32) -> Result<()> {
        let Some(consumer) = self.stored_fields_consumer.as_mut() else {
            return Ok(());
        };
        consumer.start_document(doc_id).inspect_err(|error| {
            // Java hands the throwable itself to `onAbortingException`.
            self.on_aborting_exception(error.duplicate());
        })
    }

    /// Closes the stored-fields frame of the current document.
    ///
    /// Equivalent to `IndexingChain.finishStoredFields()`.
    fn finish_stored_fields(&mut self) -> Result<()> {
        let Some(consumer) = self.stored_fields_consumer.as_mut() else {
            return Ok(());
        };
        consumer.finish_document().inspect_err(|error| {
            // Java hands the throwable itself to `onAbortingException`.
            self.on_aborting_exception(error.duplicate());
        })
    }

    /// Validates and writes the stored value of one field instance.
    ///
    /// Equivalent to the `fieldType.stored()` half of
    /// `IndexingChain.invertAndStore`. The two validation failures are
    /// document-level — the document is rejected and indexing continues — while
    /// a failure inside the consumer is aborting, because it may have left the
    /// stored-fields stream half written.
    fn store_field(&mut self, per_field: usize, field: &dyn IndexableField) -> Result<()> {
        // Aborting is deliberate, and it is where Lucene ends up too, one step
        // later. `IndexableField.storedValue()` declares no `IOException`
        // (`IndexableField.java:77`) and `IndexingChain.java:1422` calls it
        // *outside* the try/catch that reaches `onAbortingException`
        // (`:1434-1437`) — because at that point Java has read nothing: its
        // `StoredFieldDataInput` is still a live cursor, drained later inside
        // `StoredFieldsWriter.writeField`, which *is* inside that try/catch.
        // This port drains the cursor eagerly in `stored_value()`, so the same
        // read failure surfaces one call earlier and must be routed to the same
        // place: a half-read stored value leaves the segment untrustworthy.
        // PERF: the value is read through `stored_value_ref`, so a string or
        // binary value is written from the field without a copy.
        let value = field.stored_value_ref().inspect_err(|error| {
            // Java hands the throwable itself to `onAbortingException`.
            self.on_aborting_exception(error.duplicate());
        })?;
        let Some(value) = value else {
            // Lucene reaches this when `Field.storedValue()` returns null.
            return Err(LuceneError::illegal_argument(
                "Cannot store a null value".to_string(),
            ));
        };
        if value.value_type() == StoredValueType::STRING {
            let text = value
                .string_value()
                .expect("INVARIANT: the value was just typed as STRING");
            // `String.length()` counts UTF-16 code units and is O(1) in Java.
            // A string never has more UTF-16 units than UTF-8 bytes, so the
            // cheap byte test settles every realistic case; the exact count
            // only runs for the few hundred megabytes above the limit.
            if text.len() > MAX_STORED_STRING_LENGTH {
                let length = text.encode_utf16().count();
                if length > MAX_STORED_STRING_LENGTH {
                    return Err(LuceneError::illegal_argument(format!(
                        "stored field \"{}\" is too large ({length} characters) to store",
                        field.name()
                    )));
                }
            }
        }
        // `storedFieldsConsumer.writeField(pf.fieldInfo, storedValue)`
        // (`IndexingChain.java:1435`): the consumer reads the per-field
        // `FieldInfo` in place, so it is borrowed, not copied. The borrows of
        // `per_fields` and `stored_fields_consumer` are disjoint, and both end
        // before the error path needs `&mut self`.
        let info = self.per_fields[per_field].field_info();
        let Some(consumer) = self.stored_fields_consumer.as_mut() else {
            return Err(LuceneError::illegal_state(format!(
                "the indexing chain is not bound to a segment, so the stored field \"{}\" \
                 cannot be written; call bind_segment first",
                field.name()
            )));
        };
        let written = consumer.write_field(info, &value);
        if let Err(error) = &written {
            // Java hands the throwable itself to `onAbortingException`.
            self.on_aborting_exception(error.duplicate());
        }
        written
    }

    /// Returns the shared scratch buffers of this chain.
    pub fn scratch(&mut self) -> &mut SharedIndexingScratch {
        &mut self.scratch
    }

    /// Returns the inversion statistics of `field`, if it was indexed.
    ///
    /// The values are those of the last document in which the field appeared,
    /// which is exactly what `IndexingChain` keeps in its `PerField`.
    pub fn field_invert_state(&self, field: &str) -> Option<&FieldInvertState> {
        self.get_per_field(field)
            .map(|index| &self.per_fields[index].invert_state)
    }

    /// Returns the number of distinct terms buffered for `field`.
    pub fn field_term_count(&self, field: &str) -> i32 {
        self.terms_writer
            .field_by_name(field)
            .map_or(0, |writer| writer.num_terms())
    }

    /// Registers `field_info` and returns the index of its [`PerField`].
    ///
    /// This is the body of `IndexingChain.initializeFieldInfo`
    /// (`IndexingChain.java:1302-1384`) that runs once per field per segment:
    /// Lucene reaches it from the first pass of `processDocument`, for every
    /// field it has not seen in this segment yet, in **document field order**.
    ///
    /// # Errors
    ///
    /// Returns whatever
    /// [`VectorValuesConsumer::add_field`](crate::index::vector_values_consumer::VectorValuesConsumer::add_field)
    /// raises for a field that declares vector dimensions. Java wraps exactly
    /// that one call in `try { .. } catch (Throwable th) { onAbortingException(th); throw th; }`
    /// (`IndexingChain.java:1375-1381`): it is the only part of
    /// `initializeFieldInfo` that can leave a half-written file behind, because
    /// it is the only part that opens one.
    /// Records the failure that makes the whole segment untrustworthy.
    ///
    /// Equivalent to `IndexingChain.onAbortingException(Throwable)`, which sets
    /// `hasHitAbortingException` and hands the cause to the consumer the
    /// `DocumentsWriterPerThread` installed. This port keeps the first such
    /// failure and reports it at the end of the document, which is where the
    /// caller can act on it.
    fn on_aborting_exception(&mut self, error: LuceneError) {
        record_aborting_error(&mut self.aborting_error, error);
    }

    /// Fails when a field the index sort names is indexed with the wrong
    /// doc-values type.
    ///
    /// Equivalent to `IndexingChain.validateIndexSortDVType(Sort, String, DocValuesType)`.
    /// Java asks each sorter for a comparator over a reader that answers only
    /// for the field being validated and throws from the accessor of the wrong
    /// kind; the check that reaches is exactly the one made directly here — the
    /// sort field's type must agree with the doc-values type the field carries.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`] when a sort field cannot sort an
    /// index at all, and [`LuceneErrorKind::IllegalArgument`] when it names this
    /// field with the wrong doc-values type.
    fn validate_index_sort_dv_type(
        index_sort: &crate::search::Sort,
        field_to_validate: &str,
        dv_type: DocValuesType,
    ) -> Result<()> {
        for sort_field in index_sort.fields() {
            if sort_field.get_index_sorter().is_none() {
                return Err(LuceneError::illegal_state(format!(
                    "Cannot sort index with sort order {sort_field}"
                )));
            }
            if sort_field.field() != Some(field_to_validate) {
                continue;
            }
            // The accessor each sorter's `getDocComparator` calls decides the
            // type: `BinarySorter` reads binary doc values, `StringSorter`
            // sorted ones, the numeric sorters numeric ones.
            let expected = match (sort_field.kind(), sort_field.field_type()) {
                (crate::search::SortFieldKind::Binary { .. }, _) => DocValuesType::BINARY,
                // `SortedSetSortField` reads `DocValues.getSortedSet` and
                // `SortedNumericSortField` `DocValues.getSortedNumeric`, whose
                // first call is the reader's `getSortedSetDocValues` /
                // `getSortedNumericDocValues` (`IndexingChain.java:1620-1648`).
                (crate::search::SortFieldKind::SortedSet { .. }, _) => DocValuesType::SORTED_SET,
                (crate::search::SortFieldKind::SortedNumeric { .. }, _) => {
                    DocValuesType::SORTED_NUMERIC
                }
                (_, crate::search::SortFieldType::String) => DocValuesType::SORTED,
                (
                    _,
                    crate::search::SortFieldType::Int
                    | crate::search::SortFieldType::Long
                    | crate::search::SortFieldType::Float
                    | crate::search::SortFieldType::Double,
                ) => DocValuesType::NUMERIC,
                _ => continue,
            };
            if dv_type != expected {
                return Err(LuceneError::illegal_argument(format!(
                    "SortField {sort_field} expected field [{field_to_validate}] to be \
                     {expected:?} but it is [{dv_type:?}]"
                )));
            }
        }
        Ok(())
    }

    /// Frees the blocks of the doc-values pool and gives their bytes back to
    /// the counter, as `ByteBlockPool.reset` does.
    ///
    /// The flush's producers are dropped before the chain resets, so the pool
    /// is not shared here; should a caller still hold one, the chain gives
    /// back the old pool's block bytes exactly as `reset` would and starts a
    /// new pool, and the old blocks are freed with the last producer.
    fn reset_doc_values_byte_pool(&mut self) {
        match Arc::get_mut(&mut self.doc_values_byte_pool) {
            Some(pool) => pool.reset(false, false),
            None => {
                self.bytes_used.fetch_sub(
                    self.doc_values_byte_pool.charged_block_bytes(),
                    Ordering::AcqRel,
                );
                self.doc_values_byte_pool =
                    Arc::new(ByteBlockPool::new(Arc::clone(&self.bytes_used)));
            }
        }
    }

    /// Returns a leaf reader over the doc values buffered so far, which is all
    /// the index sorter has to compare at flush time.
    ///
    /// Equivalent to `IndexingChain.getDocValuesLeafReader()`
    /// (`IndexingChain.java:179-246`), whose anonymous
    /// `DocValuesLeafReader` answers each of the five doc-values kinds from the
    /// per-field writer — calling `docValuesWriter.getDocValues()`, which
    /// finishes that writer, only for a field it is asked for — and `null` for
    /// a field that either does not exist or carries a different kind.
    ///
    /// The writers move into the reader for as long as it lives, because a
    /// [`LeafReader`](crate::index::LeafReader) owns what it reads; the caller
    /// hands them back with
    /// [`restore_doc_values_writers`](Self::restore_doc_values_writers).
    ///
    /// The reader answers `getFieldInfos()` with `field_infos`, the flush
    /// state's: Java's returns `fieldInfos.finish()` (`IndexingChain.java:243`),
    /// and the flush state was built from that same builder's `finish()`
    /// (`DocumentsWriterPerThread.java:452`), with no field added since.
    /// `DocValues.checkField` reads them, so a sort over a field indexed
    /// without doc values fails the flush (`DocValues.java:206-222`).
    fn get_doc_values_leaf_reader(
        &mut self,
        max_doc: i32,
        field_infos: &crate::index::FieldInfos,
    ) -> BufferedDocValuesReader {
        let mut writers = HashMap::new();
        for (index, per_field) in self.per_fields.iter_mut().enumerate() {
            if per_field.field_info.is_none() {
                // A field whose only document failed validation keeps its
                // `PerField`, without a `FieldInfo` (`IndexingChain.java:
                // 1449-1481`). Java's getters answer `null` for it
                // (`pf == null || pf.fieldInfo == null`), as this reader does
                // for a field that is not among its writers.
                continue;
            }
            if let Some(writer) = per_field.doc_values.take() {
                writers.insert(
                    per_field.field_name.clone(),
                    (index, per_field.field_info().clone(), writer),
                );
            }
        }
        BufferedDocValuesReader {
            max_doc,
            writers: std::sync::Mutex::new(writers),
            field_infos: field_infos.clone(),
            pool: Arc::clone(&self.doc_values_byte_pool),
        }
    }

    /// Puts back the writers [`get_doc_values_leaf_reader`]
    /// (Self::get_doc_values_leaf_reader) lent to `reader`.
    fn restore_doc_values_writers(&mut self, reader: BufferedDocValuesReader) {
        let writers = reader
            .writers
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (_, (index, _, writer)) in writers {
            self.per_fields[index].doc_values = Some(writer);
        }
    }

    /// Returns the document map that puts this segment in the configured index
    /// sort, or `None` when there is no sort or the documents already satisfy
    /// it. The map is left unpacked.
    ///
    /// Equivalent to `IndexingChain.maybeSortSegment(SegmentWriteState)`
    /// (`IndexingChain.java:248-296`). When the segment holds document blocks
    /// and the index declares a parent field, every comparator compares the
    /// parent (last) document of each block, so that a block's documents sort
    /// together and stay contiguous, in their original order; a blocked segment
    /// of an index created by Lucene 10 or later that declares no parent field
    /// is refused.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::UnsupportedOperation`] when the sort names a
    /// field no [`IndexSorter`](crate::index::index_sorter::IndexSorter) can
    /// read, and [`LuceneErrorKind::CorruptIndex`] when the parent field has no
    /// doc values or a blocked segment declares no parent field.
    fn maybe_sort_segment(
        &mut self,
        state: &SegmentWriteState<'_>,
    ) -> Result<Option<SorterDocMap>> {
        // `if (indexSort == null) return null` (`IndexingChain.java:249-252`).
        if state.segment_info.index_sort().is_none() {
            return Ok(None);
        }

        let max_doc = state.segment_info.max_doc()?;
        let doc_values_reader = self.get_doc_values_leaf_reader(max_doc, state.field_infos);
        let sorted = self.sort_buffered_segment(state, &doc_values_reader, max_doc);
        self.restore_doc_values_writers(doc_values_reader);
        sorted
    }

    /// The body of [`maybe_sort_segment`](Self::maybe_sort_segment) once the
    /// buffered doc-values reader is open (`IndexingChain.java:254-292`).
    fn sort_buffered_segment(
        &self,
        state: &SegmentWriteState<'_>,
        doc_values_reader: &BufferedDocValuesReader,
        max_doc: i32,
    ) -> Result<Option<SorterDocMap>> {
        let index_sort = state
            .segment_info
            .index_sort()
            .expect("INVARIANT: maybe_sort_segment checked the index sort");
        let mut parents: Option<Arc<dyn crate::util::bit_set::BitSet>> = None;

        if state.segment_info.get_has_blocks() {
            if let Some(parent_field) = state.field_infos.get_parent_field() {
                let Some(mut reader_values) = crate::index::LeafReader::get_numeric_doc_values(
                    doc_values_reader,
                    parent_field,
                )?
                else {
                    return Err(LuceneError::corrupt_index(
                        format!("missing doc values for parent field \"{parent_field}\""),
                        "IndexingChain",
                    ));
                };
                // `BitSet.of(readerValues, maxDoc)` (`IndexingChain.java:266`):
                // a sparse set when the values are fewer than `maxDoc >>> 7`, a
                // fixed one otherwise.
                parents = Some(Arc::from(crate::util::bit_set::bit_set_of(
                    reader_values.as_mut(),
                    max_doc,
                )?));
            }
        }
        let index_created_version_major = self.config.index_created_version_major();
        if state.segment_info.get_has_blocks()
            && state.field_infos.get_parent_field().is_none()
            && index_created_version_major >= Version::LUCENE_10_0_0.major as i32
        {
            return Err(LuceneError::corrupt_index(
                format!(
                    "parent field is not set but the index has blocks and uses index sorting. \
                     indexCreatedVersionMajor: {index_created_version_major}"
                ),
                "IndexingChain",
            ));
        }
        let mut comparators: Vec<DocComparator> = Vec::with_capacity(index_sort.fields().len());
        for sort_field in index_sort.fields() {
            let sorter = sort_field.get_index_sorter().ok_or_else(|| {
                LuceneError::unsupported_operation(format!(
                    "Cannot sort index using sort field {sort_field}"
                ))
            })?;
            let doc_comparator = sorter.get_doc_comparator(doc_values_reader, max_doc)?;
            // `comparatorWrapper.apply(docComparator)`: compare the parents of
            // the two documents' blocks.
            comparators.push(match &parents {
                None => doc_comparator,
                Some(parents) => {
                    let parents = Arc::clone(parents);
                    Box::new(move |doc_id1: i32, doc_id2: i32| {
                        doc_comparator(
                            crate::util::bit_set::BitSet::next_set_bit(parents.as_ref(), doc_id1),
                            crate::util::bit_set::BitSet::next_set_bit(parents.as_ref(), doc_id2),
                        )
                    })
                }
            });
        }
        // `Sorter sorter = new Sorter(indexSort)` (`IndexingChain.java:292`);
        // returns null if the documents are already sorted
        let sorter = Sorter::new(index_sort.clone())?;
        Ok(sorter.sort_and_leave_unpacked(max_doc, comparators))
    }

    /// Returns the per-field state of `field_name`, creating it — without a
    /// `FieldInfo` — the first time the segment sees the name.
    ///
    /// Equivalent to `IndexingChain.getOrAddPerField(String)`
    /// (`IndexingChain.java:1449-1481`). The `FieldInfo` and the per-field
    /// writers are created later, by
    /// [`initialize_field_info`](Self::initialize_field_info), once the whole
    /// document has declared the field's schema.
    fn get_or_add_per_field(&mut self, field_name: &str) -> usize {
        // PERF: `fieldName.hashCode() & hashMask`, then `equals` along the
        // chain, instead of a SipHash of the name per field per document.
        let hash_pos =
            java_string_hashcode(field_name) as u32 as usize & (self.field_hash.len() - 1);
        let mut pf = self.field_hash[hash_pos];
        while let Some(index) = pf {
            if self.per_fields[index].field_name == field_name {
                return index;
            }
            pf = self.per_fields[index].next;
        }
        // first time we encounter field with this name in this segment
        let index = self.per_fields.len();
        self.per_fields.push(PerField {
            field_name: field_name.to_string(),
            // `pf.next = fieldHash[hashPos]; fieldHash[hashPos] = pf;`
            next: self.field_hash[hash_pos],
            field_info: None,
            schema: FieldSchema::new(field_name),
            validated_frozen_field_type: None,
            candidate_field_type: None,
            invert_state: FieldInvertState::new(
                self.config.index_created_version_major(),
                field_name.to_string(),
                IndexOptions::NONE,
            ),
            writer_index: None,
            vectors_index: None,
            do_vectors: false,
            field_gen: -1,
            first: false,
            norms: None,
            doc_values: None,
            point_values: None,
            knn_field_vectors_writer: None,
            column_features: 0,
            token_stream: None,
            term_bytes: BytesRef::default(),
        });
        self.field_hash[hash_pos] = Some(index);
        // `totalFieldCount++`; at most 50% load factor.
        if self.per_fields.len() >= self.field_hash.len() / 2 {
            self.rehash();
        }
        index
    }

    /// Returns the per-field state of `name`, or `None` when the segment has
    /// not seen the name.
    ///
    /// Equivalent to `IndexingChain.getPerField(String)`
    /// (`IndexingChain.java:1709-1716`).
    fn get_per_field(&self, name: &str) -> Option<usize> {
        let hash_pos = java_string_hashcode(name) as u32 as usize & (self.field_hash.len() - 1);
        let mut fp = self.field_hash[hash_pos];
        while let Some(index) = fp {
            if self.per_fields[index].field_name == name {
                return Some(index);
            }
            fp = self.per_fields[index].next;
        }
        None
    }

    /// Doubles the field-hash table and re-chains every per-field state.
    ///
    /// Equivalent to `IndexingChain.rehash()` (`IndexingChain.java:546-566`):
    /// the old buckets are walked in order, head to tail, and each state is
    /// chained at the head of its new bucket.
    fn rehash(&mut self) {
        let new_hash_size = self.field_hash.len() * 2;
        debug_assert!(new_hash_size > self.field_hash.len());
        let mut new_hash_array: Vec<Option<usize>> = vec![None; new_hash_size];
        let new_hash_mask = new_hash_size - 1;
        for j in 0..self.field_hash.len() {
            let mut fp0 = self.field_hash[j];
            while let Some(index) = fp0 {
                let hash_pos2 = java_string_hashcode(&self.per_fields[index].field_name) as u32
                    as usize
                    & new_hash_mask;
                let next_fp0 = self.per_fields[index].next;
                self.per_fields[index].next = new_hash_array[hash_pos2];
                new_hash_array[hash_pos2] = Some(index);
                fp0 = next_fp0;
            }
        }
        self.field_hash = new_hash_array;
    }

    /// Initializes the `FieldInfo` of each field in `fields` seen for the
    /// first time in this segment, and checks the schema of every other one
    /// against its `FieldInfo`.
    ///
    /// Equivalent to `IndexingChain.initAndValidateFields(int)`
    /// (`IndexingChain.java:688-702`).
    ///
    /// # Errors
    ///
    /// Propagates whatever initializing a field raises, and returns
    /// [`LuceneErrorKind::IllegalArgument`] when a schema differs from the field's
    /// `FieldInfo`.
    fn init_and_validate_fields(
        &mut self,
        fields: &[usize],
        field_infos: &mut FieldInfosBuilder,
    ) -> Result<()> {
        for &pf in fields {
            if self.per_fields[pf].field_info.is_none() {
                self.initialize_field_info(pf, field_infos)?;
            } else {
                let per_field = &self.per_fields[pf];
                per_field
                    .schema
                    .assert_same_schema(per_field.field_info())?;
            }
            self.per_fields[pf].try_set_validated_frozen_field_type();
        }
        Ok(())
    }

    /// Equivalent to `PerField.setInvertState()` (`IndexingChain.java:1832-1846`),
    /// called for an indexed field once its `FieldInfo` is set. It is a method
    /// of the chain because the consumers it registers the field with
    /// (`termsHash.addField`) and the RAM counter belong to the chain, which
    /// Java's inner class reaches through its enclosing instance.
    fn set_invert_state(&mut self, pf: usize, field_info: &FieldInfo) {
        // `PerField.setInvertState()` builds *both* per-field consumers
        // through `TermsHash.addField`, and tells the term-vectors consumer
        // that the segment has vectors as soon as a field says so
        // (`IndexingChain.java:1836-1845`).
        let writer_index = self.terms_writer.add_field(field_info);
        let vectors_index = match self.term_vectors_consumer.as_mut() {
            Some(consumer) => {
                let index = consumer.add_field(field_info);
                if field_info.has_term_vectors() {
                    consumer.set_has_vectors();
                }
                Some(index)
            }
            None => None,
        };
        let per_field = &mut self.per_fields[pf];
        per_field.invert_state = FieldInvertState::new(
            self.config.index_created_version_major(),
            field_info.name.clone(),
            field_info.index_options,
        );
        per_field.writer_index = Some(writer_index);
        per_field.vectors_index = vectors_index;
        // `PerField.setInvertState()` creates the norms buffer for every
        // indexed field that does not omit norms, *before* any document is
        // seen: "Even if no documents actually succeed in setting a norm,
        // we still write norms for this segment"
        // (`IndexingChain.java:1837-1841`). `has_norms()` is exactly Java's
        // `indexOptions != NONE && omitNorms == false`.
        debug_assert!(per_field.norms.is_none());
        per_field.norms = field_info
            .has_norms()
            .then(|| NormValuesWriter::new(field_info.clone(), Arc::clone(&self.bytes_used)));
    }

    /// Creates the field's `FieldInfo` from its accumulated schema, registers
    /// it with the segment, and builds the per-field writers it calls for.
    ///
    /// Equivalent to `IndexingChain.initializeFieldInfo(PerField)`
    /// (`IndexingChain.java:1302-1383`): the index-sort and vector-dimension
    /// checks run before the `FieldInfo` is registered, so a refused field
    /// takes no field number.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when the index sort or the
    /// codec refuses the schema, and propagates whatever registering the
    /// `FieldInfo` or creating the vectors writer raises.
    fn initialize_field_info(
        &mut self,
        pf: usize,
        field_infos: &mut FieldInfosBuilder,
    ) -> Result<()> {
        let field_name = self.per_fields[pf].field_name.clone();
        let described = {
            let s = &self.per_fields[pf].schema;
            // Java validates the field against the index sort here, the first
            // time it is seen with a doc-values type: a sort that names a field
            // indexed with the wrong kind cannot order the segment, and finding
            // that out at flush would waste the whole segment
            // (`IndexingChain.java:1312-1315`).
            if s.doc_values_type != DocValuesType::NONE {
                if let Some(index_sort) = self.config.index_sort() {
                    Self::validate_index_sort_dv_type(&index_sort, &field_name, s.doc_values_type)?;
                }
            }
            // `initializeFieldInfo` asks the codec how many dimensions it can
            // take for this field name and rejects anything larger, *before*
            // the `FieldInfo` is built and registered
            // (`IndexingChain.java:1316-1321`).
            if s.vector_dimension != 0 {
                Self::validate_max_vector_dimension(
                    &field_name,
                    s.vector_dimension,
                    self.config
                        .codec()
                        .knn_vectors_format()
                        .get_max_dimensions(&field_name),
                )?;
            }
            let soft_deletes = field_infos.soft_deletes_field_name() == Some(field_name.as_str());
            let parent = field_infos.parent_field_name() == Some(field_name.as_str());
            FieldInfo::new_full(
                field_name.clone(),
                -1,
                s.store_term_vector,
                s.omit_norms,
                // storePayloads is set up during indexing, if payloads were seen
                false,
                s.index_options,
                s.doc_values_type,
                s.doc_values_skip_index,
                -1,
                JavaStringMap::Hash(s.attributes.clone()),
                s.point_dimension_count,
                s.point_index_dimension_count,
                s.point_num_bytes,
                s.vector_dimension,
                s.vector_encoding,
                s.vector_similarity_function,
                soft_deletes,
                parent,
            )?
        };
        // The *live* entry of the builder, not a copy of it. Java's
        // `initializeFieldInfo` hands `pf.setFieldInfo` the very object
        // `fieldInfos.add` returned (`IndexingChain.java:1324-1345`), and the
        // codec writes into it: `PerFieldKnnVectorsFormat.FieldsWriter` stamps
        // `PerFieldKnnVectorsFormat.format` and `.suffix` onto the field info
        // it is given, and the reader refuses a segment whose `.fnm` lacks
        // them. Handing the codec a clone would leave those attributes on a
        // copy nobody writes out, and produce an index Lucene cannot open.
        let field_info = field_infos.add(&described)?;
        // `pf.setFieldInfo(fi)`.
        debug_assert!(self.per_fields[pf].field_info.is_none());
        self.per_fields[pf].field_info = Some(field_info.clone());
        let indexed = field_info.index_options != IndexOptions::NONE;
        if indexed {
            // `pf.setInvertState()` (`IndexingChain.java:1345-1347`).
            self.set_invert_state(pf, field_info);
        }
        // `initializeFieldInfo`'s `DocValuesType` switch creates the doc-values
        // writer of every field that declares one, indexed or not
        // (`IndexingChain.java:1351-1369`); the `NONE` arm creates nothing and
        // the `default` arm is unreachable for a valid [`DocValuesType`].
        self.per_fields[pf].doc_values = match field_info.doc_values_type {
            DocValuesType::NONE => None,
            _ => Some(DocValuesWriter::new(
                field_info.clone(),
                Arc::clone(&self.bytes_used),
            )),
        };
        // `initializeFieldInfo` creates the point-values writer for every field
        // that declares point dimensions, indexed or not
        // (`IndexingChain.java:1372-1374`).
        if field_info.point_dimension_count != 0 {
            self.per_fields[pf].point_values = Some(PointValuesWriter::new(
                field_info.clone(),
                Arc::clone(&self.bytes_used),
            ));
        }
        // `initializeFieldInfo` ends by asking the vectors consumer for this
        // field's writer, which creates the codec's vectors writer — and with
        // it the segment's vector files — the first time any field asks
        // (`IndexingChain.java:1375-1382`). A failure here is aborting: the
        // consumer may have created and half-written a `.vec`, `.vemf`, `.vex`
        // or `.vem` that only `abort()` can remove.
        if field_info.vector_dimension != 0 {
            let Some(consumer) = self.vector_values_consumer.as_mut() else {
                // Without a bound segment there is nowhere to write vectors.
                // The term-vectors path raises the same kind of error for the
                // same reason.
                return Err(LuceneError::illegal_state(format!(
                    "the indexing chain is not bound to a segment, so the vectors of field \"{}\" cannot be written",
                    field_info.name
                )));
            };
            match consumer.add_field(field_info) {
                Ok(writer) => self.per_fields[pf].knn_field_vectors_writer = Some(writer),
                Err(error) => {
                    // Java hands the throwable itself to `onAbortingException`.
                    self.on_aborting_exception(error.duplicate());
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// Returns the per-field state of the reserved parent field, creating it
    /// the first time the segment needs it, or `None` when the configuration
    /// names no parent field.
    ///
    /// Equivalent to the tail of the `IndexingChain` constructor
    /// (`IndexingChain.java:163-167`), which creates `parentPf` and seeds its
    /// schema from the parent field's type once; the parent's `FieldInfo` is
    /// initialized later, like any other field's, the first time a document
    /// carries it.
    ///
    /// **Divergence from Lucene 10.5.0.** Java creates the `PerField` in the
    /// constructor, so it is the first entry of the per-field hash even in a
    /// segment that never sees a document block; this port creates it with
    /// the first document that needs it. [`field_hash_flush_order`] replays
    /// Java's table with the parent field inserted first, so the flush still
    /// visits the fields in Java's order.
    ///
    /// # Errors
    ///
    /// None in practice: the parent field's schema is a single numeric
    /// doc-values type, which [`update_doc_field_schema`](Self::update_doc_field_schema)
    /// always accepts; its result is propagated all the same.
    fn get_or_add_parent_per_field(&mut self) -> Result<Option<usize>> {
        if let Some(index) = self.parent_pf {
            return Ok(Some(index));
        }
        let Some(name) = self
            .parent_field
            .as_ref()
            .map(|field| field.name().to_string())
        else {
            return Ok(None);
        };
        let index = self.get_or_add_per_field(&name);
        let parent_field = self
            .parent_field
            .as_ref()
            .expect("INVARIANT: the parent field was just read");
        Self::update_doc_field_schema(
            &name,
            &mut self.per_fields[index].schema,
            parent_field.field_type(),
        )?;
        self.parent_pf = Some(index);
        Ok(Some(index))
    }

    /// Folds one field instance's type into the schema of its field.
    ///
    /// Equivalent to `IndexingChain.updateDocFieldSchema(String, FieldSchema,
    /// IndexableFieldType)` (`IndexingChain.java:1484-1519`); the messages are
    /// Java's.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when the instance contradicts
    /// another instance of the same field in the document, asks for term
    /// vectors without being indexed, or asks for a doc-values skip index
    /// without doc values.
    fn update_doc_field_schema(
        field_name: &str,
        schema: &mut FieldSchema,
        field_type: &dyn IndexableFieldType,
    ) -> Result<()> {
        if field_type.index_options() != IndexOptions::NONE {
            schema.set_index_options(
                field_type.index_options(),
                field_type.omit_norms(),
                field_type.store_term_vectors(),
            )?;
        } else {
            Self::verify_un_indexed_field_type(field_name, field_type)?;
        }
        if field_type.doc_values_type() != DocValuesType::NONE {
            schema.set_doc_values(
                field_type.doc_values_type(),
                field_type.doc_values_skip_index_type(),
            )?;
        } else if field_type.doc_values_skip_index_type()
            != crate::index::DocValuesSkipIndexType::NONE
        {
            return Err(LuceneError::illegal_argument(format!(
                "field '{}' cannot have docValuesSkipIndexType={:?} without doc values",
                schema.name,
                field_type.doc_values_skip_index_type()
            )));
        }
        if field_type.point_dimension_count() != 0 {
            schema.set_points(
                field_type.point_dimension_count(),
                field_type.point_index_dimension_count(),
                field_type.point_num_bytes(),
            )?;
        }
        if field_type.vector_dimension() != 0 {
            schema.set_vectors(
                field_type.vector_encoding(),
                field_type.vector_similarity_function(),
                field_type.vector_dimension(),
            )?;
        }
        let attributes = field_type.attributes();
        if !attributes.is_empty() {
            schema.update_attributes(&attributes);
        }
        Ok(())
    }

    /// Rejects a document field that carries the reserved parent field's name.
    ///
    /// Equivalent to the `pf == parentPf` check of
    /// `IndexingChain.processDocument` (`IndexingChain.java:622-626`) and
    /// `IndexingChain.processBatch` (`IndexingChain.java:750-753`). Java
    /// compares the `PerField` returned for the name against `parentPf`, which
    /// it created up front; this port compares the names, which selects exactly
    /// the same fields and — unlike the identity test — does not force the
    /// parent field's `FieldInfo` to be registered in a segment that has no
    /// document block.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when `field_name` is the
    /// configured parent field.
    fn reject_reserved_parent_field(&self, field_name: &str) -> Result<()> {
        if let Some(parent_field) = self.parent_field.as_ref() {
            if parent_field.name() == field_name {
                return Err(LuceneError::illegal_argument(format!(
                    "\"{field_name}\" is a reserved field and should not be added to any document"
                )));
            }
        }
        Ok(())
    }

    /// Indexes one instance of one field, and reports whether it is the first
    /// instance of an indexed field with postings in this document.
    ///
    /// Equivalent to `IndexingChain.processField(int, IndexableField,
    /// PerField)`.
    ///
    /// The per-field loop of [`process_document`](IndexingChain::process_document)
    /// keeps the same four steps written out rather than calling this method,
    /// because it also has to decide, for each of them, whether a failure is a
    /// document-level problem or one that leaves the segment's buffers corrupt;
    /// Java makes that decision inside the chain, through the
    /// `abortingExceptionConsumer` its collaborators call. This method is the
    /// plain form, used where no such classification applies.
    ///
    /// # Errors
    ///
    /// Propagates whatever inverting, storing or buffering the field raises.
    fn process_field(
        &mut self,
        doc_id: i32,
        field: &dyn IndexableField,
        pf: usize,
        analyzer: Option<&dyn Analyzer>,
        info_stream: &dyn InfoStream,
        field_infos: &mut FieldInfosBuilder,
    ) -> Result<bool> {
        let indexed_field =
            self.invert_and_store(doc_id, field, pf, analyzer, info_stream, field_infos)?;
        let field_type_dv = field.field_type().doc_values_type();
        if field_type_dv != DocValuesType::NONE {
            self.per_fields[pf]
                .doc_values
                .as_mut()
                .expect(
                    "INVARIANT: every field with a doc-values type gets a writer in get_or_add_per_field",
                )
                .add_value(doc_id, field, &mut self.doc_values_byte_pool)?;
        }
        if field.field_type().point_dimension_count() != 0 {
            match field.binary_value_ref() {
                Some(value) => self.per_fields[pf]
                    .point_values
                    .as_mut()
                    .expect(
                        "INVARIANT: every field with point dimensions gets a writer in get_or_add_per_field",
                    )
                    .add_packed_value(doc_id, &value)?,
                None => {
                    return Err(LuceneError::illegal_argument(format!(
                        "field={}: point value must not be null",
                        field.name()
                    )))
                }
            }
        }
        if field.field_type().vector_dimension() != 0 {
            Self::index_vector_value(doc_id, &mut self.per_fields[pf], field)?;
        }
        Ok(indexed_field)
    }

    /// Writes the parent-field value of every document of a column batch.
    ///
    /// Equivalent to `IndexingChain.processParentFieldForColumnBatch(int,
    /// int)`. Each document of a batch is an individual document rather than
    /// part of a block, so every one of them is its own parent.
    ///
    /// # Errors
    ///
    /// Propagates whatever registering the field info or buffering the values
    /// raises.
    fn process_parent_field_for_column_batch(
        &mut self,
        base_doc_id: i32,
        num_docs: i32,
        field_infos: &mut FieldInfosBuilder,
    ) -> Result<()> {
        let Some(parent_pf) = self.get_or_add_parent_per_field()? else {
            return Ok(());
        };
        if self.per_fields[parent_pf].field_info.is_none() {
            self.initialize_field_info(parent_pf, field_infos)?;
            self.per_fields[parent_pf].try_set_validated_frozen_field_type();
        }
        let value = match self
            .parent_field
            .as_ref()
            .expect("INVARIANT: the per-field only exists when the parent field does")
            .numeric_value()
        {
            // `parentField` is the `NumericDocValuesField` the constructor
            // builds (`IndexingChain.java:164`).
            Some(NumericValue::Long(value)) => value,
            _ => unreachable!("INVARIANT: the parent field is a NumericDocValuesField"),
        };
        // `(NumericDocValuesWriter) parentPf.docValuesWriter`: the parent field
        // info is a NUMERIC doc-values field.
        match self.per_fields[parent_pf].doc_values.as_mut() {
            Some(DocValuesWriter::Numeric(writer)) => {
                writer.add_repeat_values(base_doc_id, value, num_docs)
            }
            _ => unreachable!("INVARIANT: the parent field has a numeric doc-values writer"),
        }
    }

    /// Rejects a vector field whose dimension count the codec cannot store.
    ///
    /// Equivalent to `IndexingChain.validateMaxVectorDimension`
    /// (`IndexingChain.java:1552-1562`); the message is Java's, verbatim.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when `vector_dim` exceeds
    /// `max_vector_dim`.
    fn validate_max_vector_dimension(
        field_name: &str,
        vector_dim: i32,
        max_vector_dim: i32,
    ) -> Result<()> {
        if vector_dim > max_vector_dim {
            return Err(LuceneError::illegal_argument(format!(
                "Field [{field_name}] vector's dimensions must be <= [{max_vector_dim}]; got {vector_dim}"
            )));
        }
        Ok(())
    }

    /// Rejects a field type that asks for term vectors without being indexed.
    ///
    /// Equivalent to `IndexingChain.verifyUnIndexedFieldType(String,
    /// IndexableFieldType)`, which `updateDocFieldSchema` runs for every field
    /// whose index options are `NONE`. Without it the four flags would be
    /// silently dropped when the `FieldInfo` is built, and a caller asking for
    /// term vectors on a stored-only field would never learn that it got none.
    fn verify_un_indexed_field_type(name: &str, field_type: &dyn IndexableFieldType) -> Result<()> {
        for (requested, what) in [
            (field_type.store_term_vectors(), "term vectors"),
            (
                field_type.store_term_vector_positions(),
                "term vector positions",
            ),
            (
                field_type.store_term_vector_offsets(),
                "term vector offsets",
            ),
            (
                field_type.store_term_vector_payloads(),
                "term vector payloads",
            ),
        ] {
            if requested {
                return Err(LuceneError::illegal_argument(format!(
                    "cannot store {what} for a field that is not indexed (field=\"{name}\")"
                )));
            }
        }
        Ok(())
    }

    /// Inverts one instance of one field.
    ///
    /// Equivalent to `IndexingChain.PerField.invert`. It takes its collaborators
    /// explicitly so that the borrow checker can see that the per-field state
    /// and the shared byte pool are disjoint.
    #[allow(clippy::too_many_arguments)]
    fn invert(
        analyzer: Option<&dyn Analyzer>,
        info_stream: &dyn InfoStream,
        terms_writer: &mut FreqProxTermsWriter,
        term_vectors: Option<&mut TermVectorsConsumer>,
        per_field: &mut PerField,
        doc_id: i32,
        field: &dyn IndexableField,
        first: bool,
        aborting_error: &mut Option<LuceneError>,
        (owned, field_index): (&mut OwnedChainSlot, usize),
    ) -> Result<()> {
        debug_assert!(field
            .field_type()
            .index_options()
            .subsumes(IndexOptions::DOCS));
        if first {
            per_field.invert_state.reset();
        }
        match field.invertable_type() {
            Some(InvertableType::BINARY) => Self::invert_term(
                info_stream,
                terms_writer,
                term_vectors,
                per_field,
                doc_id,
                field,
                first,
            ),
            Some(InvertableType::TOKEN_STREAM) => {
                // rmp #679 owned chain: the analyzer's stages, owned by this
                // indexing chain, for a field whose `tokenStream` would be
                // `analyzer.tokenStream(name, value)` (`Field.java:465-498`).
                if let Some(analyzer) =
                    analyzer.filter(|analyzer| !analyzer.analyzer_state().is_closed())
                {
                    if let Some(text) = analyzed_text(field) {
                        if let Some(chain) =
                            owned.chain(field_index, analyzer, &per_field.field_name)
                        {
                            // The analyzer's reusable components, created as
                            // `tokenStream` creates them; a failure is
                            // `field.tokenStream`'s, logged as the shared
                            // path logs it.
                            let bound = chain
                                .bind(analyzer, Some(&per_field.field_name))
                                .inspect_err(|_| {
                                    if info_stream.is_enabled("DW") {
                                        info_stream.message(
                                            "DW",
                                            &format!(
                                                "An exception was thrown while processing field {}",
                                                per_field.field_name
                                            ),
                                        );
                                    }
                                })?;
                            if bound {
                                return Self::invert_owned(
                                    analyzer,
                                    &text,
                                    chain,
                                    info_stream,
                                    terms_writer,
                                    term_vectors,
                                    per_field,
                                    doc_id,
                                    field,
                                    first,
                                    aborting_error,
                                );
                            }
                        }
                    }
                }
                Self::invert_token_stream(
                    analyzer,
                    info_stream,
                    terms_writer,
                    term_vectors,
                    per_field,
                    doc_id,
                    field,
                    first,
                    aborting_error,
                )
            }
            None => Err(LuceneError::illegal_argument(format!(
                "field \"{}\" is not indexed but reached the inverter",
                field.name()
            ))),
        }
    }

    /// Inverts a field that indexes its binary value as a single term.
    ///
    /// Equivalent to `IndexingChain.PerField.invertTerm`.
    #[allow(clippy::too_many_arguments)]
    fn invert_term(
        info_stream: &dyn InfoStream,
        terms_writer: &mut FreqProxTermsWriter,
        mut term_vectors: Option<&mut TermVectorsConsumer>,
        per_field: &mut PerField,
        doc_id: i32,
        field: &dyn IndexableField,
        first: bool,
    ) -> Result<()> {
        // `field.binaryValue()` (`IndexingChain.java:2055`), lent by the
        // field when it holds the value, as Java's reference is.
        let binary_value = field.binary_value_ref().ok_or_else(|| {
            LuceneError::illegal_argument(format!(
                "Field {} returns TERM for invertableType() and null for binaryValue(), which is illegal",
                field.name()
            ))
        })?;
        let field_type = field.field_type();
        if field_type.tokenized()
            || field_type
                .index_options()
                .subsumes(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS)
            || field_type.store_term_vector_positions()
            || field_type.store_term_vector_offsets()
            || field_type.store_term_vector_payloads()
        {
            return Err(LuceneError::illegal_argument(format!(
                "Fields that are tokenized or index proximity data must produce a non-null TokenStream, but {} did not",
                field.name()
            )));
        }

        // `invertState.setAttributeSource(null)` (`IndexingChain.java:2073`).
        per_field.invert_state.set_attribute_source(None)?;
        per_field.invert_state.position += 1;
        // Lucene 10.5.0 increments `length` twice here — once before and once
        // after `TermsHashPerField.start` — so a single-valued binary field
        // reports a length of two. Verified against
        // `lucene/core/src/java/org/apache/lucene/index/IndexingChain.java`
        // lines 2074-2078 at tag `releases/lucene/10.5.0`. Functional parity
        // requires reproducing it: the value reaches user code through
        // `Similarity.computeNorm(FieldInvertState)`.
        per_field.invert_state.length += 2;

        let token = InvertedToken {
            start_offset: 0,
            end_offset: 0,
            payload: None,
            term_freq: 1,
            has_term_freq_attribute: false,
        };
        let writer_index = per_field.writer_index.ok_or_else(|| {
            LuceneError::illegal_state(format!("field \"{}\" has no postings writer", field.name()))
        })?;
        Self::start_vectors(term_vectors.as_deref_mut(), per_field, field, first)?;
        let (pool, int_pool, writer) = terms_writer.pool_and_field(writer_index);
        // `invertTerm` catches only `MaxBytesLengthExceededException`
        // (`IndexingChain.java:2077-2096`): a duplicate term or any other
        // failure of `termsHashPerField.add` leaves with its own class, and is
        // a document-level failure, not an aborting one.
        writer
            .add(
                pool,
                int_pool,
                &mut per_field.invert_state,
                binary_value.slice(),
                doc_id,
                &token,
            )
            .and_then(|text_start| {
                Self::add_to_vectors(term_vectors, per_field, text_start, &token)
            })
            .map_err(|error| {
                Self::map_add_error(
                    info_stream,
                    field.name(),
                    binary_value.slice(),
                    false,
                    error,
                )
            })
    }

    /// Wraps the error an over-long term raises with the field name and a
    /// readable prefix of the offending bytes.
    ///
    /// Equivalent to the two `catch (MaxBytesLengthExceededException e)` blocks
    /// of `IndexingChain`: `invertTokenStream` (`:2003-2021`), whose message
    /// names the UTF-8 encoding and asks the operator to correct the analyzer,
    /// and `invertTerm` (`:2079-2095`), whose message names the length. Both
    /// render the first thirty bytes with `Arrays.toString`, i.e. as signed
    /// decimals, and both log the message to the `IW` info stream before
    /// throwing. Without the wrapping the operator sees only
    /// `bytes can be at most 32766 in length; got 40000`, which names neither
    /// the field nor the term.
    fn immense_term_error(
        info_stream: &dyn InfoStream,
        field_name: &str,
        term: &[u8],
        analyzed: bool,
        original: LuceneError,
    ) -> LuceneError {
        // Java appends `e.getMessage()`, the bare text, not the exception's
        // `toString()`. Rucene's `Display` prefixes every variant with its kind,
        // so the carried string is used directly to keep the two messages
        // identical.
        let original_message = match &original {
            __lerr if let LuceneErrorKind::MaxBytesLengthExceeded(message) = &__lerr.kind => {
                message.clone()
            }
            other => other.to_string(),
        };
        let prefix: Vec<String> = term
            .iter()
            .take(IMMENSE_TERM_PREFIX)
            .map(|byte| (*byte as i8).to_string())
            .collect();
        let prefix = format!("[{}]", prefix.join(", "));
        let message = if analyzed {
            format!(
                "Document contains at least one immense term in field=\"{field_name}\" (whose \
                 UTF8 encoding is longer than the max length {MAX_TERM_LENGTH}), all of which \
                 were skipped.  Please correct the analyzer to not produce such terms.  The \
                 prefix of the first immense term is: '{prefix}...', original message: {original_message}"
            )
        } else {
            format!(
                "Document contains at least one immense term in field=\"{field_name}\" (whose \
                 length is longer than the max length {MAX_TERM_LENGTH}), all of which were \
                 skipped. The prefix of the first immense term is: '{prefix}...'"
            )
        };
        if info_stream.is_enabled("IW") {
            info_stream.message("IW", &format!("ERROR: {message}"));
        }
        // `throw new IllegalArgumentException(msg, e)`
        // (`IndexingChain.java:2021, 2095`): the `MaxBytesLengthExceededException`
        // is the cause.
        LuceneError::illegal_argument_with_cause(message, Arc::new(original))
    }

    /// Rejects a term above [`MAX_TERM_LENGTH`] with Lucene's message.
    ///
    /// The per-field writer reports the same condition as
    /// `MaxBytesLengthExceededException` does — `bytes can be at most … in
    /// length` — but the useful message is assembled one level up, where the
    /// field name is known.
    fn map_add_error(
        info_stream: &dyn InfoStream,
        field_name: &str,
        term: &[u8],
        analyzed: bool,
        error: LuceneError,
    ) -> LuceneError {
        if term.len() > MAX_TERM_LENGTH {
            return Self::immense_term_error(info_stream, field_name, term, analyzed, error);
        }
        error
    }

    /// Routes a failure of `termsHashPerField.add` in a token-stream field the
    /// way the `catch` clauses of `invertTokenStream` do
    /// (`IndexingChain.java:2001-2027`), and returns the error to throw.
    ///
    /// * `MaxBytesLengthExceededException` — an over-long term — is rethrown as
    ///   the document-level [`Self::immense_term_error`].
    /// * `TermsHashPerField.DuplicateTermException` is rethrown as
    ///   `new IllegalArgumentException("Document update skipped due to
    ///   duplicate termdoc term", e)`, also document-level.
    /// * Any other failure may have left the terms hash corrupt: it is handed to
    ///   `onAbortingException(th)` and rethrown unchanged (`catch (Throwable th)
    ///   { onAbortingException(th); throw th; }`), so the segment is aborted
    ///   and the writer closes on it as its tragedy.
    #[cold]
    #[inline(never)]
    fn catch_terms_hash_add_error(
        info_stream: &dyn InfoStream,
        aborting_error: &mut Option<LuceneError>,
        field_name: &str,
        term: &[u8],
        error: TermsHashAddError,
    ) -> LuceneError {
        match error {
            // `BytesRefHash.add` throws it before touching any state, for a
            // term longer than `BYTE_BLOCK_SIZE - 2`, which is
            // `MAX_TERM_LENGTH`.
            TermsHashAddError::Other(error) if term.len() > MAX_TERM_LENGTH => {
                Self::immense_term_error(info_stream, field_name, term, true, error)
            }
            TermsHashAddError::DuplicateTerm(error) => LuceneError::illegal_argument_with_cause(
                "Document update skipped due to duplicate termdoc term",
                Arc::new(error),
            ),
            TermsHashAddError::Other(error) => {
                record_aborting_error(aborting_error, error.duplicate());
                error
            }
        }
    }

    /// Opens one field instance on the term-vectors consumer and records
    /// whether its tokens must be forwarded to it.
    ///
    /// Equivalent to the `termsHashPerField.start(field, first)` call, whose
    /// result Lucene keeps in `TermsHashPerField.doNextCall`.
    ///
    /// # Errors
    ///
    /// Propagates the field-type validation errors of
    /// `TermVectorsConsumerPerField.start`, which are document-level failures.
    fn start_vectors(
        term_vectors: Option<&mut TermVectorsConsumer>,
        per_field: &mut PerField,
        field: &dyn IndexableField,
        first: bool,
    ) -> Result<()> {
        per_field.do_vectors = false;
        let Some(consumer) = term_vectors else {
            // Without a bound segment there is nowhere to write vectors, so a
            // field asking for them must not be silently dropped.
            if field.field_type().store_term_vectors() {
                return Err(LuceneError::illegal_state(format!(
                    "the indexing chain is not bound to a segment, so the term vectors of \
                     field \"{}\" cannot be written; call bind_segment first",
                    field.name()
                )));
            }
            return Ok(());
        };
        let Some(index) = per_field.vectors_index else {
            return Ok(());
        };
        per_field.do_vectors = consumer.start_field(index, field, first)?;
        Ok(())
    }

    /// Forwards one token to the term-vectors consumer.
    ///
    /// Equivalent to the `nextPerField.add(postingsArray.textStarts[termID],
    /// docID)` call `TermsHashPerField.add(BytesRef, int)` makes when
    /// `doNextCall` is set.
    ///
    /// # Errors
    ///
    /// Propagates the errors of `TermVectorsConsumerPerField.add`.
    fn add_to_vectors(
        term_vectors: Option<&mut TermVectorsConsumer>,
        per_field: &PerField,
        text_start: i32,
        token: &InvertedToken<'_>,
    ) -> Result<()> {
        if !per_field.do_vectors {
            return Ok(());
        }
        let (Some(consumer), Some(index)) = (term_vectors, per_field.vectors_index) else {
            return Ok(());
        };
        consumer.add(index, &per_field.invert_state, text_start, token)
    }

    /// `invertTokenStream` over an [`OwnedTokenChain`] (rmp #679 owned
    /// chain): the same steps as [`invert_token_stream`](Self::invert_token_stream)
    /// — `field.tokenStream` (the chain takes the text), `stream.reset()`,
    /// `invertState.setAttributeSource(stream)` (the chain's attribute
    /// source, the shared stream's own), `termsHashPerField.start`, the token
    /// loop, `end` and the end position and offset, `close`, then the
    /// analyzer's gaps — with the attributes read in place.
    #[allow(clippy::too_many_arguments)]
    fn invert_owned(
        analyzer: &dyn Analyzer,
        text: &str,
        chain: &mut OwnedTokenChain,
        info_stream: &dyn InfoStream,
        terms_writer: &mut FreqProxTermsWriter,
        term_vectors: Option<&mut TermVectorsConsumer>,
        per_field: &mut PerField,
        doc_id: i32,
        field: &dyn IndexableField,
        first: bool,
        aborting_error: &mut Option<LuceneError>,
    ) -> Result<()> {
        let is_term_doc = per_field.field_info().is_term_doc_field();
        // `field.tokenStream(analyzer, tokenStream)`, logged on failure as the
        // shared path logs it.
        if let Err(error) = chain.set_text(text) {
            if info_stream.is_enabled("DW") {
                info_stream.message(
                    "DW",
                    &format!(
                        "An exception was thrown while processing field {}",
                        per_field.field_name
                    ),
                );
            }
            return Err(error);
        }
        let mut term_vectors = term_vectors;
        let mut term_bytes = std::mem::take(&mut per_field.term_bytes);
        let outcome = (|| -> Result<()> {
            chain.reset()?;
            per_field
                .invert_state
                .set_stream_attribute_source(chain.attribute_source())?;
            Self::start_vectors(term_vectors.as_deref_mut(), per_field, field, first)?;
            let (end_position_increment, end_offset) = chain.for_each_token(|att| {
                att.copy_bytes_ref_to(&mut term_bytes);
                // The chain's source holds no `PayloadAttribute`
                // (`OwnedTokenChain::build`): Java's `getAttribute` is `null`.
                let token = RawToken {
                    has_term: true,
                    position_increment: att.get_position_increment(),
                    start_offset: att.start_offset(),
                    end_offset: att.end_offset(),
                    payload: None,
                    term_freq: att.get_term_frequency(),
                    has_term_freq_attribute: true,
                };
                Self::invert_one_token(
                    info_stream,
                    terms_writer,
                    term_vectors.as_deref_mut(),
                    per_field,
                    doc_id,
                    field,
                    is_term_doc,
                    &token,
                    &term_bytes,
                    aborting_error,
                )
            })?;
            per_field.invert_state.position += end_position_increment;
            per_field.invert_state.offset += end_offset;
            Ok(())
        })();
        per_field.term_bytes = term_bytes;
        let close_outcome = chain.close();
        if outcome.is_err() && info_stream.is_enabled("DW") {
            info_stream.message(
                "DW",
                &format!(
                    "An exception was thrown while processing field {}",
                    per_field.field_name
                ),
            );
        }
        outcome?;
        close_outcome?;
        per_field.invert_state.position +=
            analyzer.get_position_increment_gap(Some(&per_field.field_name));
        per_field.invert_state.offset += analyzer.get_offset_gap(Some(&per_field.field_name));
        Ok(())
    }

    /// One token of `invertTokenStream`'s loop (`IndexingChain.java:1913-2032`),
    /// after the token was read: position, offset and length accounting, then
    /// the postings and term vectors. Shared by the shared-chain loop and the
    /// owned chain ([`OwnedTokenChain`]).
    #[allow(clippy::too_many_arguments)]
    // PERF (rmp #691, F22-4-2): forced into the token loop, as Java runs this
    // body inline in `invertTokenStream` (`IndexingChain.java:1914-2002`); the
    // `#[inline]` hint was not taken, so every token paid a call that saved
    // six registers. The errors are built in cold functions.
    #[inline(always)]
    fn invert_one_token(
        info_stream: &dyn InfoStream,
        terms_writer: &mut FreqProxTermsWriter,
        term_vectors: Option<&mut TermVectorsConsumer>,
        per_field: &mut PerField,
        doc_id: i32,
        field: &dyn IndexableField,
        is_term_doc: bool,
        token: &RawToken,
        term_bytes: &BytesRef,
        aborting_error: &mut Option<LuceneError>,
    ) -> Result<()> {
        let state = &mut per_field.invert_state;

        let position_increment = token.position_increment;
        // Java `int` arithmetic wraps; the overflow is what the
        // "position overflowed" branch reports (`IndexingChain.java:1924-1946`).
        state.position = state.position.wrapping_add(position_increment);
        if state.position < state.last_position {
            return Err(Self::position_increment_error(
                field,
                position_increment,
                state.last_position,
                state.position,
            ));
        }
        if state.position > MAX_POSITION {
            return Err(Self::position_too_large_error(field, state.position));
        }
        state.last_position = state.position;
        if position_increment == 0 {
            state.num_overlap += 1;
        }

        let start_offset = state.offset.wrapping_add(token.start_offset);
        let end_offset = state.offset.wrapping_add(token.end_offset);
        if start_offset < state.last_start_offset || end_offset < start_offset {
            return Err(Self::offsets_error(
                field,
                start_offset,
                end_offset,
                state.last_start_offset,
            ));
        }
        state.last_start_offset = start_offset;

        let counted = if is_term_doc { 1 } else { token.term_freq };
        // `Math.addExact` throws `ArithmeticException("integer
        // overflow")`, rethrown with that cause
        // (`IndexingChain.java:1980-1991`).
        let Some(length) = state.length.checked_add(counted) else {
            return Err(Self::too_many_tokens_error(field));
        };
        state.length = length;

        let inverted = InvertedToken {
            start_offset: token.start_offset,
            end_offset: token.end_offset,
            payload: token.payload.as_ref().map(BytesRef::slice),
            term_freq: token.term_freq,
            has_term_freq_attribute: token.has_term_freq_attribute,
        };
        // `pf.termsHashPerField` is set for every field that inverts
        // (`IndexingChain.java:1155-1168`).
        let writer_index = per_field
            .writer_index
            .expect("INVARIANT: an inverted field has a postings writer");
        let (pool, int_pool, writer) = terms_writer.pool_and_field(writer_index);
        // `termsHashPerField.add(...)` — the postings and, through
        // `nextPerField.add`, the term vectors — inside one `try`
        // (`IndexingChain.java:2001-2027`).
        // `invertState.termAttribute.getBytesRef()` on a `null`
        // attribute throws `NullPointerException` inside the `try`,
        // whose `catch (Throwable th)` aborts.
        let term: &[u8] = if token.has_term {
            term_bytes.slice()
        } else {
            &[]
        };
        let added = if token.has_term {
            writer
                .add_classified(
                    pool,
                    int_pool,
                    &mut per_field.invert_state,
                    term,
                    doc_id,
                    &inverted,
                )
                .and_then(|text_start| {
                    Self::add_to_vectors(term_vectors, per_field, text_start, &inverted)
                        .map_err(TermsHashAddError::Other)
                })
        } else {
            Err(TermsHashAddError::Other(LuceneError::null_pointer()))
        };
        if let Err(error) = added {
            return Err(Self::catch_terms_hash_add_error(
                info_stream,
                aborting_error,
                field.name(),
                term,
                error,
            ));
        }
        Ok(())
    }

    /// The position-increment failures of `invertTokenStream`
    /// (`IndexingChain.java:1924-1946`).
    #[cold]
    #[inline(never)]
    fn position_increment_error(
        field: &dyn IndexableField,
        position_increment: i32,
        last_position: i32,
        position: i32,
    ) -> LuceneError {
        LuceneError::illegal_argument(if position_increment == 0 {
            format!(
                "first position increment must be > 0 (got 0) for field '{}'",
                field.name()
            )
        } else if position_increment < 0 {
            format!(
                "position increment must be >= 0 (got {position_increment}) for field '{}'",
                field.name()
            )
        } else {
            format!(
                "position overflowed Integer.MAX_VALUE (got posIncr={position_increment} lastPosition={last_position} position={position}) for field '{}'",
                field.name()
            )
        })
    }

    /// The `position > IndexWriter.MAX_POSITION` failure of
    /// `invertTokenStream` (`IndexingChain.java:1948-1956`).
    #[cold]
    #[inline(never)]
    fn position_too_large_error(field: &dyn IndexableField, position: i32) -> LuceneError {
        LuceneError::illegal_argument(format!(
            "position {position} is too large for field '{}': max allowed position is {MAX_POSITION}",
            field.name()
        ))
    }

    /// The offsets failure of `invertTokenStream`
    /// (`IndexingChain.java:1964-1977`).
    #[cold]
    #[inline(never)]
    fn offsets_error(
        field: &dyn IndexableField,
        start_offset: i32,
        end_offset: i32,
        last_start_offset: i32,
    ) -> LuceneError {
        LuceneError::illegal_argument(format!(
            "startOffset must be non-negative, and endOffset must be >= startOffset, and offsets must not go backwards startOffset={start_offset},endOffset={end_offset},lastStartOffset={last_start_offset} for field '{}'",
            field.name()
        ))
    }

    /// The `Math.addExact` overflow of `invertTokenStream`
    /// (`IndexingChain.java:1980-1991`).
    #[cold]
    #[inline(never)]
    fn too_many_tokens_error(field: &dyn IndexableField) -> LuceneError {
        LuceneError::illegal_argument_with_cause(
            format!("too many tokens for field \"{}\"", field.name()),
            Arc::new(LuceneError::integer_overflow()),
        )
    }

    /// Inverts a field through its token stream.
    ///
    /// Equivalent to `IndexingChain.PerField.invertTokenStream`.
    #[allow(clippy::too_many_arguments)]
    fn invert_token_stream(
        analyzer: Option<&dyn Analyzer>,
        info_stream: &dyn InfoStream,
        terms_writer: &mut FreqProxTermsWriter,
        term_vectors: Option<&mut TermVectorsConsumer>,
        per_field: &mut PerField,
        doc_id: i32,
        field: &dyn IndexableField,
        first: bool,
        aborting_error: &mut Option<LuceneError>,
    ) -> Result<()> {
        // `field.fieldType().tokenized() && analyzer != null`
        // (`IndexingChain.java:1899`).
        let analyzed = field.field_type().tokenized() && analyzer.is_some();
        let is_term_doc = per_field.field_info().is_term_doc_field();
        // `field.tokenStream(analyzer, tokenStream)` opens the
        // try-with-resources whose `finally` logs the failure
        // (`IndexingChain.java:1907-1908, 2039-2044`), so an exception raised
        // by the call itself is logged as well. A call that fails leaves the
        // previous stream in `per_field.token_stream`, as Java's assignment
        // never happens.
        let mut stream = match field.token_stream(analyzer, &mut per_field.token_stream) {
            Ok(stream) => stream,
            Err(error) => {
                if info_stream.is_enabled("DW") {
                    info_stream.message(
                        "DW",
                        &format!(
                            "An exception was thrown while processing field {}",
                            per_field.field_name
                        ),
                    );
                }
                return Err(error);
            }
        };
        let mut term_vectors = term_vectors;
        // PERF: the buffer of the previous instance, as Java's term attribute
        // keeps its builder (see `PerField::term_bytes`); a new one per
        // field value grew on its first token.
        let mut term_bytes = std::mem::take(&mut per_field.term_bytes);

        let outcome = (|| -> Result<()> {
            stream.reset()?;
            // `invertState.setAttributeSource(stream)` (`IndexingChain.java:1911`);
            // the tokens are then read through the attributes it caches.
            per_field
                .invert_state
                .set_stream_attribute_source(stream.attribute_source())?;
            // Lucene calls `termsHashPerField.start(field, first)` here, right
            // after `stream.reset()` and `invertState.setAttributeSource`
            // (`IndexingChain.java:1908-1912`).
            Self::start_vectors(term_vectors.as_deref_mut(), per_field, field, first)?;

            // PERF: the stream of the reused components is borrowed once for
            // the token loop instead of once per `increment_token` (rmp #679);
            // the attributes are separate cells, read between calls.
            let mut hoisted = None;
            let tokens: &mut dyn TokenStream = if stream
                .as_any()
                .is_some_and(|stream| stream.is::<SharedTokenStream>())
            {
                let shared = stream
                    .as_any_mut()
                    .and_then(|stream| stream.downcast_mut::<SharedTokenStream>())
                    .expect("INVARIANT: the stream was checked to be a SharedTokenStream");
                &mut **hoisted.insert(shared.borrow_inner_mut())
            } else {
                &mut *stream
            };
            while tokens.increment_token()? {
                let token = read_token(per_field.invert_state.attributes()?, &mut term_bytes)?;
                Self::invert_one_token(
                    info_stream,
                    terms_writer,
                    term_vectors.as_deref_mut(),
                    per_field,
                    doc_id,
                    field,
                    is_term_doc,
                    &token,
                    &term_bytes,
                    aborting_error,
                )?;
            }
            drop(hoisted);

            stream.end()?;
            let (end_position_increment, end_offset) =
                read_stream_end(per_field.invert_state.attributes()?);
            per_field.invert_state.position += end_position_increment;
            per_field.invert_state.offset += end_offset;
            Ok(())
        })();
        per_field.term_bytes = term_bytes;

        let close_outcome = stream.close();
        // `tokenStream = field.tokenStream(...)`: the stream is kept, closed,
        // for the next instance of the field (`IndexingChain.java:1908`).
        per_field.token_stream = Some(stream);
        if outcome.is_err() && info_stream.is_enabled("DW") {
            info_stream.message(
                "DW",
                &format!(
                    "An exception was thrown while processing field {}",
                    per_field.field_name
                ),
            );
        }
        outcome?;
        close_outcome?;

        if let (true, Some(analyzer)) = (analyzed, analyzer) {
            per_field.invert_state.position +=
                analyzer.get_position_increment_gap(Some(&per_field.field_name));
            per_field.invert_state.offset += analyzer.get_offset_gap(Some(&per_field.field_name));
        }
        Ok(())
    }
    /// Writes the buffered norms of every field of the segment.
    ///
    /// Equivalent to `IndexingChain.writeNorms(SegmentWriteState,
    /// Sorter.DocMap)` (`IndexingChain.java:503-532`), without the doc map;
    /// see [`crate::index::norms_writer`].
    ///
    /// Nothing at all is written — not even the two empty files — when no field
    /// of the segment has norms, which is what `state.fieldInfos.hasNorms()`
    /// guards. The fields are visited in field-number order, because that is
    /// the order `FieldInfos` iterates in and the `.nvm` entries follow it.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`] when a field that should have
    /// norms has no buffer, which would mean the chain never saw the field.
    fn write_norms(
        &mut self,
        state: &SegmentWriteState<'_>,
        max_doc: i32,
        sort_map: Option<&SorterDocMap>,
    ) -> Result<()> {
        if !state.field_infos.has_norms() {
            return Ok(());
        }
        let mut consumer = self.config.codec().norms_format().norms_consumer(state)?;
        // Java's `finally` closes the consumer whether or not a field threw, so
        // that the two files never leak. The write outcome is held and the
        // close runs either way.
        let outcome = (|| -> Result<()> {
            for info in state.field_infos.iter() {
                debug_assert!(self.get_per_field(&info.name).is_some());
                // Java re-reads `omitsNorms()` and `getIndexOptions()` from the
                // *final* field info rather than trusting the one the writer
                // was created with; `has_norms()` is exactly that conjunction.
                if !info.has_norms() {
                    continue;
                }
                // `getPerField(fi.name)` is `null` (after `assert perField !=
                // null`): `perField.norms` throws `NullPointerException`.
                let index = self
                    .get_per_field(&info.name)
                    .ok_or_else(LuceneError::null_pointer)?;
                debug_assert!(
                    self.per_fields[index].norms.is_some(),
                    "field={}",
                    info.name
                );
                let norms = self.per_fields[index]
                    .norms
                    .as_mut()
                    .ok_or_else(LuceneError::null_pointer)?;
                norms.finish(max_doc);
                norms.flush(consumer.as_mut(), sort_map)?;
            }
            Ok(())
        })();
        // `finally { if (success) IOUtils.close(normsConsumer); else
        // IOUtils.closeWhileHandlingException(normsConsumer); }`
        // (`IndexingChain.java:526-532`).
        let closeable = [Some(|| consumer.close())];
        match outcome {
            Ok(()) => IOUtils::close(closeable),
            Err(error) => {
                IOUtils::close_while_handling_exception(closeable)?;
                Err(error)
            }
        }
    }

    /// Writes the buffered doc values of the segment through the codec's
    /// doc-values format, producing the `.dvd` and `.dvm` files.
    ///
    /// Equivalent to `IndexingChain.writeDocValues`
    /// (`IndexingChain.java:439-497`). Lucene walks its open `PerField[]
    /// fieldHash` bucket by bucket, newest instance first within a bucket, and
    /// that *table order* — not field-number order — decides the order of the
    /// field entries inside the `.dvm`. This port stores its fields in a
    /// [`Vec`], so the layout is reproduced by replaying the table's insert
    /// and rehash rules over the field names in registration order.
    ///
    /// Like Java, the consumer is created lazily at the first field that has
    /// values and closed once after the last one, whether or not a field
    /// threw. The "BUG" guards below are ports of Lucene's `AssertionError`
    /// checks: they detect a per-field state inconsistent with the field
    /// infos the segment will carry.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`] for a per-field state that
    /// disagrees with the segment's field infos, and propagates whatever the
    /// format's consumer raises while writing the fields.
    fn write_doc_values(
        &mut self,
        state: &SegmentWriteState<'_>,
        sort_map: Option<&SorterDocMap>,
    ) -> Result<()> {
        if !state.field_infos.has_doc_values() {
            return Ok(());
        }
        // `fieldHash` starts at two buckets, chains newest-first and doubles
        // once the table is half full, reversing every chain it moves; the
        // flush walks buckets in order and each chain head to tail.
        let mut consumer: Option<Box<dyn DocValuesConsumer + '_>> = None;
        let outcome: Result<()> = (|| {
            for index in field_hash_flush_order(
                &self.per_fields,
                self.parent_field.as_ref().map(|field| field.name()),
            ) {
                let per_field = &mut self.per_fields[index];
                let Some(writer) = per_field.doc_values.as_mut() else {
                    // `perField.fieldInfo != null && ...`
                    // (`IndexingChain.java:463-464`): a field whose `FieldInfo`
                    // was never initialized has no writer and nothing to say.
                    if per_field
                        .field_info
                        .as_ref()
                        .is_some_and(|info| info.doc_values_type != DocValuesType::NONE)
                    {
                        // `throw new AssertionError(...)` (`IndexingChain.java:465-471`).
                        return Err(LuceneError::from(LuceneErrorKind::AssertionError(format!(
                            "segment={}: field=\"{}\" has docValues but did not write them",
                            state.segment_info.to_string_with_del_count(0),
                            per_field.field_name
                        ))));
                    }
                    continue;
                };
                if initialized(&per_field.field_info).doc_values_type == DocValuesType::NONE {
                    // `throw new AssertionError(...)` (`IndexingChain.java:447-454`).
                    return Err(LuceneError::from(LuceneErrorKind::AssertionError(format!(
                        "segment={}: field=\"{}\" has no docValues but wrote them",
                        state.segment_info.to_string_with_del_count(0),
                        per_field.field_name
                    ))));
                }
                if consumer.is_none() {
                    // Lazy init, exactly as `writeDocValues` does.
                    consumer = Some(
                        self.config
                            .codec()
                            .doc_values_format()
                            .fields_consumer(state)?,
                    );
                }
                let consumer = consumer
                    .as_mut()
                    .expect("INVARIANT: the consumer was just created if it was missing");
                writer.flush(state, sort_map, &mut **consumer, &self.doc_values_byte_pool)?;
                // Java nulls `perField.docValuesWriter` here; this port drops
                // the whole per-field table at the end of `flush` instead.
            }
            Ok(())
        })();
        // `finally { if (success) IOUtils.close(dvConsumer); else
        // IOUtils.closeWhileHandlingException(dvConsumer); }`
        // (`IndexingChain.java:482-488`): a failure leaves before the checks
        // below.
        let closeable = [consumer.as_mut().map(|consumer| move || consumer.close())];
        match outcome {
            Ok(()) => IOUtils::close(closeable)?,
            Err(error) => {
                IOUtils::close_while_handling_exception(closeable)?;
                return Err(error);
            }
        }
        // Lucene re-checks the field infos after the `finally` that closes the
        // consumer: writing doc values without the segment declaring them, or
        // declaring them without writing, is a bug in the chain.
        let wrote_values = consumer.is_some();
        if !state.field_infos.has_doc_values() {
            // `throw new AssertionError("segment=" + state.segmentInfo + ...)`,
            // unconditionally (`IndexingChain.java:489-499`), typo included.
            if wrote_values {
                return Err(LuceneError::from(LuceneErrorKind::AssertionError(format!(
                    "segment={}: fieldInfos has no docValues but wrote them",
                    state.segment_info.to_string_with_del_count(0)
                ))));
            }
        } else if !wrote_values {
            return Err(LuceneError::from(LuceneErrorKind::AssertionError(format!(
                "segment={}: fieldInfos has docValues but did not wrote them",
                state.segment_info.to_string_with_del_count(0)
            ))));
        }
        Ok(())
    }

    /// Writes the buffered point values of the segment through the codec's
    /// points format, producing the `.kdd`, `.kdi` and `.kdm` files.
    ///
    /// Equivalent to `IndexingChain.writePoints`
    /// (`IndexingChain.java:396-435`). Like `writeDocValues` it walks Lucene's
    /// open `PerField[] fieldHash` bucket by bucket, newest instance first
    /// within a bucket, and that *table order* — not field-number order —
    /// decides the order of the per-field entries inside the `.kdm`; see
    /// [`field_hash_flush_order`].
    ///
    /// The writer is created lazily at the first field that declares points,
    /// `finish()` is called once after the last field, and the writer is closed
    /// whether or not a field threw — which is what Lucene's `success` flag and
    /// its `IOUtils.close` / `closeWhileHandlingException` pair express.
    ///
    /// Java skips a field whose writer exists but whose field info reports no
    /// dimensions ("We could have initialized pointValuesWriter, but failed to
    /// write even a single doc"), and clears the writer either way. This port
    /// drops the whole per-field table at the end of `flush` instead.
    ///
    /// Java also throws `IllegalStateException` for a field that declares
    /// points when `codec.pointsFormat()` returns `null`
    /// (`IndexingChain.java:409-415`). That state cannot exist here:
    /// `Codec::points_format` returns `&dyn PointsFormat`, not an `Option`,
    /// so every codec this crate can hold has one. The check is therefore not
    /// ported, and no [`LuceneErrorKind::IllegalState`] can come from this method.
    ///
    /// # Errors
    ///
    /// Propagates whatever the points format raises while creating the writer,
    /// flushing a field, finishing or closing.
    fn write_points(
        &mut self,
        state: &SegmentWriteState<'_>,
        sort_map: Option<&SorterDocMap>,
    ) -> Result<()> {
        let mut writer: Option<Box<dyn PointsWriter>> = None;
        let outcome: Result<()> = (|| {
            for index in field_hash_flush_order(
                &self.per_fields,
                self.parent_field.as_ref().map(|field| field.name()),
            ) {
                let per_field = &mut self.per_fields[index];
                let Some(points) = per_field.point_values.as_mut() else {
                    continue;
                };
                // Lucene re-reads the *field info*, not the writer: a field
                // that was registered with points but never got a value can
                // still end the segment with no dimensions.
                if initialized(&per_field.field_info).point_dimension_count == 0 {
                    continue;
                }
                if writer.is_none() {
                    // Lazy init, exactly as `writePoints` does.
                    let codec = self.config.codec();
                    writer = Some(codec.points_format().fields_writer(state)?);
                }
                let writer = writer
                    .as_mut()
                    .expect("INVARIANT: the writer was just created if it was missing");
                points.flush(&mut **writer, sort_map)?;
            }
            if let Some(writer) = writer.as_mut() {
                writer.finish()?;
            }
            Ok(())
        })();
        // `finally { if (success) IOUtils.close(pointsWriter); else
        // IOUtils.closeWhileHandlingException(pointsWriter); }`
        // (`IndexingChain.java:429-435`).
        let closeable = [writer.as_mut().map(|writer| move || writer.close())];
        match outcome {
            Ok(()) => IOUtils::close(closeable),
            Err(error) => {
                IOUtils::close_while_handling_exception(closeable)?;
                Err(error)
            }
        }
    }

    /// Hands one field instance's vector to the codec's per-field writer.
    ///
    /// Equivalent to `IndexingChain.indexVectorValue`
    /// (`IndexingChain.java:1694-1707`).
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when the field carries no
    /// vector of the encoding its type declares — the state Java reaches as a
    /// `ClassCastException` — and propagates whatever the codec's field writer
    /// raises, which is how a document that repeats a vector field, or that
    /// arrives out of doc-id order, is rejected.
    fn index_vector_value(
        doc_id: i32,
        per_field: &mut PerField,
        field: &dyn IndexableField,
    ) -> Result<()> {
        let name = field.name();
        // `pf.knnFieldVectorsWriter.addValue(...)` on a `null` writer.
        let Some(writer) = per_field.knn_field_vectors_writer.as_mut() else {
            return Err(LuceneError::null_pointer());
        };
        match writer {
            FieldVectorWriter::Float(writer) => {
                // `((KnnFloatVectorField) field)`: the cast's
                // `ClassCastException`, whose JVM message names the runtime
                // class of `field`, which a `dyn IndexableField` cannot report.
                let Some(value) = field.float_vector_value() else {
                    let _ = name;
                    return Err(LuceneError::unchecked(
                        "java.lang.ClassCastException",
                        "cannot be cast to class org.apache.lucene.document.KnnFloatVectorField",
                    ));
                };
                let value = value.to_vec();
                writer.add_value(doc_id, value)
            }
            FieldVectorWriter::Byte(writer) => {
                // `((KnnByteVectorField) field)`: see the FLOAT32 arm.
                let Some(value) = field.byte_vector_value() else {
                    return Err(LuceneError::unchecked(
                        "java.lang.ClassCastException",
                        "cannot be cast to class org.apache.lucene.document.KnnByteVectorField",
                    ));
                };
                let value = value.to_vec();
                writer.add_value(doc_id, value)
            }
        }
    }

    /// Buffers the norm of one field of one document.
    ///
    /// Equivalent to the norms half of `IndexingChain.PerField.finish(int)`
    /// (`IndexingChain.java:1853-1869`).
    ///
    /// A field that appeared in the document but produced no tokens gets a norm
    /// of `0` without consulting the similarity — that is how the reader tells
    /// "present but empty" from "absent". For every other field the similarity
    /// decides, and a similarity that answers `0` for a non-empty field is
    /// rejected, because `0` is reserved for the empty case and would make the
    /// two indistinguishable.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`] when the similarity returns `0`
    /// for a non-empty field, and propagates whatever
    /// [`Similarity::compute_norm`] and [`NormValuesWriter::add_value`] raise.
    fn finish_norms(
        similarity: &dyn Similarity,
        per_field: &mut PerField,
        doc_id: i32,
    ) -> Result<()> {
        // `fieldInfo.omitsNorms() == false` in Java; a field with no norms
        // writer is exactly a field that omits them or is not indexed, and
        // `finish` is only reached for indexed fields.
        let Some(norms) = per_field.norms.as_mut() else {
            return Ok(());
        };
        let norm_value = if per_field.invert_state.length() == 0 {
            0
        } else {
            let value = similarity.compute_norm(&per_field.invert_state)?;
            if value == 0 {
                return Err(LuceneError::illegal_state(format!(
                    "Similarity {} return 0 for non-empty field",
                    similarity.to_java_string()
                )));
            }
            value
        };
        norms.add_value(doc_id, norm_value)
    }

    /// Feeds the row-oriented features — stored fields and term inversion — of
    /// every column that has one.
    ///
    /// Equivalent to `IndexingChain.processRowColumns(int, int,
    /// Iterable<Column>)`. The outer loop frames every batch-local document
    /// id, so the stored-fields stream and the terms hash stay aligned with the
    /// reserved document ids even for a document with no row-oriented value;
    /// the column cursors themselves stay sparse.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when a cursor returns a
    /// document id out of order or outside the batch, and propagates whatever
    /// inverting or storing a value raises.
    fn process_row_columns(
        &mut self,
        base_doc_id: i32,
        num_docs: i32,
        columns: &[TypedColumn<'_>],
        doc_fields: &[usize],
        field_infos: &mut FieldInfosBuilder,
    ) -> Result<()> {
        // Collect the row-oriented columns. The per-fields come from the
        // validation pass's cache, indexed by the column's original position,
        // so `row_pf_indices` records that position for each row-mode column.
        let mut adapters: Vec<Box<dyn ColumnFieldAdapter + '_>> = Vec::new();
        let mut heads: Vec<i32> = Vec::new();
        let mut row_pf_indices: Vec<usize> = Vec::new();
        let mut has_inverted = false;
        let mut has_stored = false;

        for (original_idx, column) in columns.iter().enumerate() {
            let field_type = Arc::clone(column.column().field_type());
            if !field_type.stored() && field_type.index_options() == IndexOptions::NONE {
                continue;
            }
            let mut adapter = create_column_field_adapter(match column {
                TypedColumn::Long(c) => TypedColumn::Long(*c),
                TypedColumn::Binary(c) => TypedColumn::Binary(*c),
                TypedColumn::Dictionary(c) => TypedColumn::Dictionary(*c),
                TypedColumn::TokenStream(c) => TypedColumn::TokenStream(*c),
                TypedColumn::VectorFloat(c) => TypedColumn::VectorFloat(*c),
                TypedColumn::VectorByte(c) => TypedColumn::VectorByte(*c),
            })?;
            heads.push(adapter.next_doc()?);
            adapters.push(adapter);
            row_pf_indices.push(original_idx);
            if field_type.index_options() != IndexOptions::NONE {
                has_inverted = true;
            }
            if field_type.stored() {
                has_stored = true;
            }
        }

        let num_row_cols = adapters.len();
        let analyzer = self.config.analyzer_arc();
        let info_stream = self.config.info_stream();
        let similarity = self.config.similarity();

        // Row-dense outer loop: frame every document in `[0, num_docs)`.
        for batch_doc_id in 0..num_docs {
            let seg_doc_id = base_doc_id + batch_doc_id;
            let field_gen = self.next_field_gen;
            self.next_field_gen += 1;
            let mut indexed: Vec<usize> = Vec::new();

            if has_inverted {
                if let Some(consumer) = self.term_vectors_consumer.as_mut() {
                    consumer.start_document();
                }
            }
            if has_stored {
                self.start_stored_fields(seg_doc_id)?;
            }

            let mut outcome: Result<()> = Ok(());
            'columns: for i in 0..num_row_cols {
                let mut head = heads[i];
                if head < batch_doc_id {
                    outcome = Err(LuceneError::illegal_argument(format!(
                        "Row column \"{}\" returned out-of-order batch doc-id {head}",
                        adapters[i].name()
                    )));
                    break 'columns;
                }
                while head == batch_doc_id {
                    let pf = doc_fields[row_pf_indices[i]];
                    if self.per_fields[pf].field_gen != field_gen {
                        self.per_fields[pf].field_gen = field_gen;
                        self.per_fields[pf].first = true;
                    }
                    match self.invert_and_store(
                        seg_doc_id,
                        adapters[i].as_ref(),
                        pf,
                        analyzer.as_deref(),
                        info_stream.as_ref(),
                        field_infos,
                    ) {
                        Ok(true) => indexed.push(pf),
                        Ok(false) => {}
                        Err(e) => {
                            outcome = Err(e);
                            break 'columns;
                        }
                    }
                    head = match adapters[i].next_doc() {
                        Ok(head) => head,
                        Err(e) => {
                            outcome = Err(e);
                            break 'columns;
                        }
                    };
                }
                heads[i] = head;
            }

            // Lucene's `finally` runs the whole tail only when no aborting
            // exception was recorded, because in that case the segment is
            // discarded and none of it matters.
            if self.aborting_error.is_none() {
                let mut finished = Ok(());
                for pf in indexed {
                    if let Err(e) = Self::finish_norms(
                        similarity.as_ref(),
                        &mut self.per_fields[pf],
                        seg_doc_id,
                    ) {
                        finished = Err(e);
                        break;
                    }
                    let per_field = &self.per_fields[pf];
                    if let Some(writer_index) = per_field.writer_index {
                        if self.terms_writer.field(writer_index).saw_payloads() {
                            if let Some(info) = field_infos.field_info_mut(&per_field.field_name) {
                                info.set_store_payloads();
                            }
                        }
                    }
                    if let (Some(consumer), Some(vectors_index)) = (
                        self.term_vectors_consumer.as_deref_mut(),
                        per_field.vectors_index,
                    ) {
                        consumer.finish_field(vectors_index);
                    }
                }
                // `finally { if (hasStored) finishStoredFields(); }`: a failure
                // here replaces the one of a field, and that one replaces what
                // the columns raised; either skips `termsHash.finishDocument`.
                if has_stored {
                    self.finish_stored_fields()?;
                }
                finished?;
                if has_inverted {
                    if let Some(consumer) = self.term_vectors_consumer.as_mut() {
                        if let Err(e) =
                            consumer.finish_document(seg_doc_id, self.terms_writer.pool())
                        {
                            // Java hands the throwable itself to `onAbortingException`.
                            self.on_aborting_exception(e.duplicate());
                            return Err(e);
                        }
                        for per_field in &self.per_fields {
                            let Some(vectors_index) = per_field.vectors_index else {
                                continue;
                            };
                            if consumer.field(vectors_index).wrote_vectors() {
                                if let Some(info) =
                                    field_infos.field_info_mut(&per_field.field_name)
                                {
                                    info.set_store_term_vectors()?;
                                }
                            }
                        }
                    }
                }
            }
            outcome?;
        }

        // Any cursor head left after the outer loop names a document at or past
        // the end of the batch.
        for i in 0..num_row_cols {
            if heads[i] != NO_MORE_DOCS {
                return Err(LuceneError::illegal_argument(format!(
                    "Row column \"{}\" returned batch doc-id {} which is out of range [0, \
                     {num_docs})",
                    adapters[i].name(),
                    heads[i]
                )));
            }
        }
        Ok(())
    }

    /// Inverts one field instance and stores it, returning whether it was
    /// indexed for the first time in this document.
    ///
    /// Equivalent to `IndexingChain.invertAndStore(int, IndexableField,
    /// PerField)`.
    ///
    /// # Errors
    ///
    /// Propagates whatever inverting or storing the value raises.
    fn invert_and_store(
        &mut self,
        doc_id: i32,
        field: &dyn IndexableField,
        pf: usize,
        analyzer: Option<&dyn Analyzer>,
        info_stream: &dyn InfoStream,
        field_infos: &mut FieldInfosBuilder,
    ) -> Result<bool> {
        let _ = field_infos;
        let mut indexed_field = false;
        if field.field_type().index_options() != IndexOptions::NONE {
            let first = self.per_fields[pf].first;
            Self::invert(
                analyzer,
                info_stream,
                &mut self.terms_writer,
                self.term_vectors_consumer.as_deref_mut(),
                &mut self.per_fields[pf],
                doc_id,
                field,
                first,
                &mut self.aborting_error,
                (&mut self.owned_standard, pf),
            )?;
            if first {
                self.per_fields[pf].first = false;
                indexed_field = true;
            }
        }
        if field.field_type().stored() {
            self.store_field(pf, field)?;
        }
        Ok(indexed_field)
    }

    /// Feeds a numeric column's doc values and points.
    ///
    /// Equivalent to `IndexingChain.processLongColumn(int, int, LongColumn,
    /// PerField, IndexableFieldType)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] for a doc-values type a numeric
    /// column cannot fill, and propagates whatever reading the column or
    /// writing a buffer raises.
    fn process_long_column(
        &mut self,
        base_doc_id: i32,
        num_docs: i32,
        column: &dyn LongColumn,
        pf: usize,
        field_type: &dyn IndexableFieldType,
    ) -> Result<()> {
        let dv_type = field_type.doc_values_type();
        let has_points = field_type.point_dimension_count() != 0;

        // Dense fast path: bulk-feed doc values and points from a values cursor.
        if column.column().density() == Density::Dense {
            return self.process_dense_long_column(
                base_doc_id,
                num_docs,
                column,
                pf,
                dv_type,
                has_points,
            );
        }

        let name = column.column().name().to_string();

        // Sparse, doc-values only: per-document tuple-cursor path.
        if !has_points {
            let mut cursor = column.tuples()?;
            loop {
                let batch_doc_id = cursor.next_doc()?;
                if batch_doc_id == NO_MORE_DOCS {
                    break;
                }
                ColumnValidation::check_doc_id(&name, batch_doc_id, num_docs)?;
                let value = cursor.long_value();
                let doc = base_doc_id + batch_doc_id;
                match (dv_type, self.per_fields[pf].doc_values.as_mut()) {
                    (DocValuesType::NUMERIC, Some(DocValuesWriter::Numeric(w))) => {
                        w.add_value(doc, value)?;
                    }
                    (DocValuesType::SORTED_NUMERIC, Some(DocValuesWriter::SortedNumeric(w))) => {
                        w.add_value(doc, value)?;
                    }
                    _ => return Err(Self::incompatible_dv("LongColumn", &name, dv_type)),
                }
            }
            return Ok(());
        }

        // Sparse, with points and optionally numeric doc values.
        let kind = column.numeric_kind();
        let byte_width = match kind {
            NumericKind::Int | NumericKind::Float => 4,
            NumericKind::Long | NumericKind::Double => 8,
        };
        let mut point_scratch = vec![0u8; byte_width];
        let mut cursor = column.tuples()?;
        loop {
            let batch_doc_id = cursor.next_doc()?;
            if batch_doc_id == NO_MORE_DOCS {
                break;
            }
            ColumnValidation::check_doc_id(&name, batch_doc_id, num_docs)?;
            let seg_doc_id = base_doc_id + batch_doc_id;
            let raw = cursor.long_value();
            match dv_type {
                DocValuesType::NONE => {}
                DocValuesType::NUMERIC => match self.per_fields[pf].doc_values.as_mut() {
                    Some(DocValuesWriter::Numeric(w)) => w.add_value(seg_doc_id, raw)?,
                    _ => return Err(Self::incompatible_dv("LongColumn", &name, dv_type)),
                },
                DocValuesType::SORTED_NUMERIC => match self.per_fields[pf].doc_values.as_mut() {
                    Some(DocValuesWriter::SortedNumeric(w)) => w.add_value(seg_doc_id, raw)?,
                    _ => return Err(Self::incompatible_dv("LongColumn", &name, dv_type)),
                },
                _ => return Err(Self::incompatible_dv("LongColumn", &name, dv_type)),
            }
            Self::encode_sortable_point_bytes(raw, kind, &mut point_scratch);
            let value = BytesRef::new(point_scratch.clone());
            let Some(point_writer) = self.per_fields[pf].point_values.as_mut() else {
                return Err(LuceneError::illegal_state(format!(
                    "field=\"{name}\" declares point dimensions but has no points writer"
                )));
            };
            point_writer.add_packed_value(seg_doc_id, &value)?;
        }
        Ok(())
    }

    /// Encodes one numeric value in the sortable-bytes form its point field
    /// uses.
    ///
    /// Equivalent to the private
    /// `IndexingChain.encodeSortablePointBytes(long, LongColumn.NumericKind,
    /// byte[])`.
    fn encode_sortable_point_bytes(raw: i64, kind: NumericKind, scratch: &mut [u8]) {
        match kind {
            NumericKind::Int | NumericKind::Float => {
                NumericUtils::int_to_sortable_bytes(raw as i32, scratch, 0);
            }
            NumericKind::Long | NumericKind::Double => {
                NumericUtils::long_to_sortable_bytes(raw, scratch, 0);
            }
        }
    }

    /// The error Lucene raises for a column whose field declares a doc-values
    /// type that column cannot fill.
    fn incompatible_dv(kind: &str, name: &str, dv_type: DocValuesType) -> LuceneError {
        LuceneError::illegal_argument(format!(
            "{kind} \"{name}\" has incompatible docValuesType: {dv_type:?}"
        ))
    }

    /// Bulk-feeds the doc values and points of a dense numeric column.
    ///
    /// Equivalent to the private `IndexingChain.processDenseLongColumn(int,
    /// int, LongColumn, PerField, DocValuesType, boolean)`. The doc-values pass
    /// runs first: it transforms the backing values least, so the cursor's
    /// source stays warm in cache for the heavier points pass that follows.
    ///
    /// # Errors
    ///
    /// As [`process_long_column`](Self::process_long_column).
    fn process_dense_long_column(
        &mut self,
        base_doc_id: i32,
        num_docs: i32,
        column: &dyn LongColumn,
        pf: usize,
        dv_type: DocValuesType,
        has_points: bool,
    ) -> Result<()> {
        let name = column.column().name().to_string();
        if dv_type != DocValuesType::NONE {
            let mut dv_cursor = column.values()?;
            ColumnValidation::check_dense_count(&name, dv_cursor.size(), num_docs)?;
            match (dv_type, self.per_fields[pf].doc_values.as_mut()) {
                (DocValuesType::NUMERIC, Some(DocValuesWriter::Numeric(w))) => {
                    w.add_dense_values(base_doc_id, dv_cursor.as_mut())?;
                }
                (DocValuesType::SORTED_NUMERIC, Some(DocValuesWriter::SortedNumeric(w))) => {
                    w.add_dense_values(base_doc_id, dv_cursor.as_mut())?;
                }
                _ => return Err(Self::incompatible_dv("LongColumn", &name, dv_type)),
            }
        }
        if has_points {
            let mut points_cursor = column.values()?;
            ColumnValidation::check_dense_count(&name, points_cursor.size(), num_docs)?;
            let kind = column.numeric_kind();
            let Some(point_writer) = self.per_fields[pf].point_values.as_mut() else {
                return Err(LuceneError::illegal_state(format!(
                    "field=\"{name}\" declares point dimensions but has no points writer"
                )));
            };
            match kind {
                NumericKind::Int | NumericKind::Float => {
                    point_writer.add_dense_1d_int_values(
                        base_doc_id,
                        points_cursor.as_mut(),
                        &mut self.scratch,
                    )?;
                }
                NumericKind::Long | NumericKind::Double => {
                    point_writer.add_dense_1d_long_values(
                        base_doc_id,
                        points_cursor.as_mut(),
                        &mut self.scratch,
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Feeds a binary column's doc values and points.
    ///
    /// Equivalent to `IndexingChain.processBinaryColumn(int, int, BinaryColumn,
    /// PerField, IndexableFieldType)`.
    ///
    /// # Errors
    ///
    /// As [`process_long_column`](Self::process_long_column).
    fn process_binary_column(
        &mut self,
        base_doc_id: i32,
        num_docs: i32,
        column: &dyn BinaryColumn,
        pf: usize,
        field_type: &dyn IndexableFieldType,
    ) -> Result<()> {
        let dv_type = field_type.doc_values_type();
        let has_points = field_type.point_dimension_count() != 0;

        if column.column().density() == Density::Dense {
            return self.process_dense_binary_column(
                base_doc_id,
                num_docs,
                column,
                pf,
                dv_type,
                has_points,
            );
        }

        let name = column.column().name().to_string();
        let mut cursor = column.tuples()?;

        if dv_type == DocValuesType::NONE {
            // Points only: the bytes pass through unchanged, and the caller is
            // responsible for producing sort-encoded bytes of the right length.
            loop {
                let batch_doc_id = cursor.next_doc()?;
                if batch_doc_id == NO_MORE_DOCS {
                    break;
                }
                ColumnValidation::check_doc_id(&name, batch_doc_id, num_docs)?;
                let value = cursor.value();
                let Some(point_writer) = self.per_fields[pf].point_values.as_mut() else {
                    return Err(LuceneError::illegal_state(format!(
                        "field=\"{name}\" declares point dimensions but has no points writer"
                    )));
                };
                point_writer.add_packed_value(base_doc_id + batch_doc_id, value)?;
            }
            return Ok(());
        }

        loop {
            let batch_doc_id = cursor.next_doc()?;
            if batch_doc_id == NO_MORE_DOCS {
                break;
            }
            ColumnValidation::check_doc_id(&name, batch_doc_id, num_docs)?;
            let seg_doc_id = base_doc_id + batch_doc_id;
            let value = cursor.value();
            match (dv_type, self.per_fields[pf].doc_values.as_mut()) {
                (DocValuesType::BINARY, Some(DocValuesWriter::Binary(w))) => {
                    w.add_value(seg_doc_id, value.slice())?;
                }
                (DocValuesType::SORTED, Some(DocValuesWriter::Sorted(w))) => {
                    w.add_value(seg_doc_id, value.slice(), &mut self.doc_values_byte_pool)?;
                }
                (DocValuesType::SORTED_SET, Some(DocValuesWriter::SortedSet(w))) => {
                    w.add_value(seg_doc_id, value.slice(), &mut self.doc_values_byte_pool)?;
                }
                _ => return Err(Self::incompatible_dv("BinaryColumn", &name, dv_type)),
            }
            if has_points {
                let Some(point_writer) = self.per_fields[pf].point_values.as_mut() else {
                    return Err(LuceneError::illegal_state(format!(
                        "field=\"{name}\" declares point dimensions but has no points writer"
                    )));
                };
                point_writer.add_packed_value(seg_doc_id, value)?;
            }
        }
        Ok(())
    }

    /// Bulk-feeds the doc values and points of a dense binary column.
    ///
    /// Equivalent to the private `IndexingChain.processDenseBinaryColumn(int,
    /// int, BinaryColumn, PerField, DocValuesType, boolean)`.
    ///
    /// # Errors
    ///
    /// As [`process_long_column`](Self::process_long_column).
    fn process_dense_binary_column(
        &mut self,
        base_doc_id: i32,
        num_docs: i32,
        column: &dyn BinaryColumn,
        pf: usize,
        dv_type: DocValuesType,
        has_points: bool,
    ) -> Result<()> {
        let name = column.column().name().to_string();
        // Doc-values pass first, over a dense values cursor.
        if dv_type != DocValuesType::NONE {
            let mut dv_cursor = column.values()?;
            let size = dv_cursor.size();
            ColumnValidation::check_dense_count(&name, size, num_docs)?;
            for i in 0..size {
                let value = dv_cursor.next_value()?;
                let doc = base_doc_id + i;
                match (dv_type, self.per_fields[pf].doc_values.as_mut()) {
                    (DocValuesType::BINARY, Some(DocValuesWriter::Binary(w))) => {
                        w.add_value(doc, value.slice())?;
                    }
                    (DocValuesType::SORTED, Some(DocValuesWriter::Sorted(w))) => {
                        w.add_value(doc, value.slice(), &mut self.doc_values_byte_pool)?;
                    }
                    (DocValuesType::SORTED_SET, Some(DocValuesWriter::SortedSet(w))) => {
                        w.add_value(doc, value.slice(), &mut self.doc_values_byte_pool)?;
                    }
                    _ => return Err(Self::incompatible_dv("BinaryColumn", &name, dv_type)),
                }
            }
        }
        if has_points {
            // Points pass: a fresh dense values cursor, bulk-added.
            let mut pc = column.values()?;
            ColumnValidation::check_dense_count(&name, pc.size(), num_docs)?;
            let Some(point_writer) = self.per_fields[pf].point_values.as_mut() else {
                return Err(LuceneError::illegal_state(format!(
                    "field=\"{name}\" declares point dimensions but has no points writer"
                )));
            };
            point_writer.add_dense_nd_values(base_doc_id, pc.as_mut(), &mut self.scratch)?;
        }
        Ok(())
    }

    /// Feeds a dictionary-encoded column's doc values.
    ///
    /// Equivalent to `IndexingChain.processDictionaryColumn(int, int,
    /// DictionaryColumn, PerField, IndexableFieldType)`.
    ///
    /// # Errors
    ///
    /// As [`process_long_column`](Self::process_long_column).
    fn process_dictionary_column(
        &mut self,
        base_doc_id: i32,
        num_docs: i32,
        column: &dyn DictionaryColumn,
        pf: usize,
        field_type: &dyn IndexableFieldType,
    ) -> Result<()> {
        let dv_type = field_type.doc_values_type();
        let dict = column.dictionary();
        let name = column.column().name().to_string();

        match dv_type {
            DocValuesType::SORTED => {
                let dense = column.column().density() == Density::Dense;
                if dense {
                    let mut cursor = column.values()?;
                    ColumnValidation::check_dense_count(&name, cursor.size(), num_docs)?;
                    match self.per_fields[pf].doc_values.as_mut() {
                        Some(DocValuesWriter::Sorted(w)) => {
                            w.add_dense_ordinal_values(
                                base_doc_id,
                                dict,
                                cursor.as_mut(),
                                &mut self.doc_values_byte_pool,
                                &mut self.scratch,
                            )?;
                        }
                        _ => return Err(Self::incompatible_dv("DictionaryColumn", &name, dv_type)),
                    }
                } else {
                    let mut cursor = column.tuples()?;
                    match self.per_fields[pf].doc_values.as_mut() {
                        Some(DocValuesWriter::Sorted(w)) => {
                            w.add_ordinal_tuples(
                                base_doc_id,
                                dict,
                                cursor.as_mut(),
                                &mut self.doc_values_byte_pool,
                                &mut self.scratch,
                            )?;
                        }
                        _ => return Err(Self::incompatible_dv("DictionaryColumn", &name, dv_type)),
                    }
                }
            }
            DocValuesType::SORTED_SET => {
                let mut cursor = column.tuples()?;
                match self.per_fields[pf].doc_values.as_mut() {
                    Some(DocValuesWriter::SortedSet(w)) => {
                        w.add_ordinal_tuples(
                            base_doc_id,
                            dict,
                            cursor.as_mut(),
                            &mut self.doc_values_byte_pool,
                            &mut self.scratch,
                        )?;
                    }
                    _ => return Err(Self::incompatible_dv("DictionaryColumn", &name, dv_type)),
                }
            }
            _ => return Err(Self::incompatible_dv("DictionaryColumn", &name, dv_type)),
        }
        Ok(())
    }

    /// Feeds a float-vector column.
    ///
    /// Equivalent to `IndexingChain.processVectorColumn(int, int, VectorColumn,
    /// PerField, IndexableFieldType)` under `VectorEncoding.FLOAT32`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when a document id repeats or
    /// goes backwards, when a vector has the wrong dimension, or when the
    /// column names a document outside the batch.
    fn process_vector_column_float(
        &mut self,
        base_doc_id: i32,
        num_docs: i32,
        column: &dyn VectorColumn<Vec<f32>>,
        pf: usize,
        field_type: &dyn IndexableFieldType,
    ) -> Result<()> {
        let dimension = field_type.vector_dimension();
        let similarity_function = field_type.vector_similarity_function();
        let name = column.column().name().to_string();
        let mut cursor = column.tuples()?;
        let mut prev_batch_doc_id = -1;
        let mut consumed = 0;
        loop {
            let batch_doc_id = cursor.next_doc()?;
            if batch_doc_id == NO_MORE_DOCS {
                break;
            }
            ColumnValidation::check_doc_id(&name, batch_doc_id, num_docs)?;
            ColumnValidation::check_vector_doc_id_strictly_increasing(
                &name,
                batch_doc_id,
                prev_batch_doc_id,
            )?;
            // Java casts the value to the array the field type's encoding
            // writes (`IndexingChain.java:1276,1289`): a column of the other
            // element type fails there, before the dimension check.
            if let Some(FieldVectorWriter::Byte(_)) =
                self.per_fields[pf].knn_field_vectors_writer.as_ref()
            {
                return Err(LuceneError::unchecked(
                    "java.lang.ClassCastException",
                    "class [F cannot be cast to class [B ([F and [B are in module java.base of \
                     loader 'bootstrap')",
                ));
            }
            let vec = cursor.value();
            ColumnValidation::check_vector_dimension(
                &name,
                vec.len() as i32,
                dimension,
                batch_doc_id,
            )?;
            ColumnValidation::check_float_vector_value(
                &name,
                vec,
                similarity_function,
                batch_doc_id,
            )?;
            match self.per_fields[pf].knn_field_vectors_writer.as_mut() {
                Some(FieldVectorWriter::Float(writer)) => {
                    writer.add_value(base_doc_id + batch_doc_id, vec.clone())?;
                }
                // `pf.knnFieldVectorsWriter` is `null`: `NullPointerException`.
                _ => return Err(LuceneError::null_pointer()),
            }
            prev_batch_doc_id = batch_doc_id;
            consumed += 1;
        }
        if column.column().density() == Density::Dense {
            ColumnValidation::check_dense_count(&name, consumed, num_docs)?;
        }
        Ok(())
    }

    /// Feeds a byte-vector column.
    ///
    /// Equivalent to `IndexingChain.processVectorColumn(int, int, VectorColumn,
    /// PerField, IndexableFieldType)` under `VectorEncoding.BYTE`.
    ///
    /// # Errors
    ///
    /// As [`process_vector_column_float`](Self::process_vector_column_float).
    fn process_vector_column_byte(
        &mut self,
        base_doc_id: i32,
        num_docs: i32,
        column: &dyn VectorColumn<Vec<u8>>,
        pf: usize,
        field_type: &dyn IndexableFieldType,
    ) -> Result<()> {
        let dimension = field_type.vector_dimension();
        let similarity_function = field_type.vector_similarity_function();
        let name = column.column().name().to_string();
        let mut cursor = column.tuples()?;
        let mut prev_batch_doc_id = -1;
        let mut consumed = 0;
        loop {
            let batch_doc_id = cursor.next_doc()?;
            if batch_doc_id == NO_MORE_DOCS {
                break;
            }
            ColumnValidation::check_doc_id(&name, batch_doc_id, num_docs)?;
            ColumnValidation::check_vector_doc_id_strictly_increasing(
                &name,
                batch_doc_id,
                prev_batch_doc_id,
            )?;
            // Java casts the value to the array the field type's encoding
            // writes (`IndexingChain.java:1276,1289`): a column of the other
            // element type fails there, before the dimension check.
            if let Some(FieldVectorWriter::Float(_)) =
                self.per_fields[pf].knn_field_vectors_writer.as_ref()
            {
                return Err(LuceneError::unchecked(
                    "java.lang.ClassCastException",
                    "class [B cannot be cast to class [F ([B and [F are in module java.base of \
                     loader 'bootstrap')",
                ));
            }
            let vec = cursor.value();
            ColumnValidation::check_vector_dimension(
                &name,
                vec.len() as i32,
                dimension,
                batch_doc_id,
            )?;
            ColumnValidation::check_byte_vector_value(
                &name,
                vec,
                similarity_function,
                batch_doc_id,
            )?;
            match self.per_fields[pf].knn_field_vectors_writer.as_mut() {
                Some(FieldVectorWriter::Byte(writer)) => {
                    writer.add_value(base_doc_id + batch_doc_id, vec.clone())?;
                }
                // `pf.knnFieldVectorsWriter` is `null`: `NullPointerException`.
                _ => return Err(LuceneError::null_pointer()),
            }
            prev_batch_doc_id = batch_doc_id;
            consumed += 1;
        }
        if column.column().density() == Density::Dense {
            ColumnValidation::check_dense_count(&name, consumed, num_docs)?;
        }
        Ok(())
    }
}

/// Whether `index_sort` sorts the segment: Java's `indexSort != null`.
fn is_index_sorted(index_sort: Option<&crate::search::Sort>) -> bool {
    index_sort.is_some()
}

/// The stored-fields consumer of the chain: Lucene's `StoredFieldsConsumer`,
/// or its `SortingStoredFieldsConsumer` subclass when the segment has an index
/// sort (`IndexingChain.java:136-156`).
///
/// **Divergence from Lucene 10.5.0.** Java holds the subclass through a
/// `StoredFieldsConsumer` reference and dispatches the three methods it
/// overrides virtually. This enum dereferences to the plain consumer for every
/// method the subclass inherits, and dispatches the overridden ones —
/// `write_field`, `flush`, `abort` — itself.
#[derive(Debug)]
enum ChainStoredFields {
    Plain(StoredFieldsConsumer),
    Sorting(SortingStoredFieldsConsumer),
}

impl std::ops::Deref for ChainStoredFields {
    type Target = StoredFieldsConsumer;

    fn deref(&self) -> &StoredFieldsConsumer {
        match self {
            Self::Plain(consumer) => consumer,
            Self::Sorting(consumer) => consumer.get_delegate(),
        }
    }
}

impl std::ops::DerefMut for ChainStoredFields {
    fn deref_mut(&mut self) -> &mut StoredFieldsConsumer {
        match self {
            Self::Plain(consumer) => consumer,
            Self::Sorting(consumer) => consumer.get_delegate_mut(),
        }
    }
}

impl ChainStoredFields {
    /// `StoredFieldsConsumer.writeField(FieldInfo, StoredValue)`, which the
    /// sorting subclass overrides to remember that a field was stored.
    fn write_field(&mut self, info: &FieldInfo, value: &StoredValueRef<'_>) -> Result<()> {
        match self {
            Self::Plain(consumer) => consumer.write_field_ref(info, value),
            Self::Sorting(consumer) => consumer.write_field_ref(info, value),
        }
    }

    /// `StoredFieldsConsumer.flush(SegmentWriteState, Sorter.DocMap)`.
    fn flush_segment(
        &mut self,
        segment_info: &SegmentInfo,
        field_infos: &crate::index::FieldInfos,
        context: &dyn crate::store::IOContext,
        sort_map: Option<&SorterDocMap>,
    ) -> Result<()> {
        match self {
            Self::Plain(consumer) => consumer.flush(segment_info),
            Self::Sorting(consumer) => consumer.flush(segment_info, field_infos, context, sort_map),
        }
    }

    /// `StoredFieldsConsumer.accountable`. `SortingStoredFieldsConsumer.
    /// initStoredFieldsWriter` never assigns it
    /// (`SortingStoredFieldsConsumer.java:95-100`), so the temporary writer of a
    /// sorted segment is not accounted.
    fn accountable(&self) -> Box<dyn Accountable + '_> {
        match self {
            Self::Plain(consumer) => consumer.accountable(),
            Self::Sorting(_) => Box::new(NullAccountable),
        }
    }

    /// `StoredFieldsConsumer.accountable.ramBytesUsed()`.
    fn accountable_ram_bytes_used(&self) -> i64 {
        match self {
            Self::Plain(consumer) => consumer.ram_bytes_used(),
            Self::Sorting(_) => 0,
        }
    }

    /// `StoredFieldsConsumer.abort()`.
    fn abort(&mut self) -> Result<()> {
        match self {
            Self::Plain(consumer) => consumer.abort(),
            Self::Sorting(consumer) => consumer.abort(),
        }
    }
}

/// The term-vectors consumer of the chain: Lucene's `TermVectorsConsumer`, or
/// its `SortingTermVectorsConsumer` subclass when the segment has an index sort
/// (`IndexingChain.java:136-156`). Dispatched as [`ChainStoredFields`] is; the
/// subclass overrides `flush` and `abort`.
#[derive(Debug)]
enum ChainTermVectors {
    Plain(TermVectorsConsumer),
    Sorting(SortingTermVectorsConsumer),
}

impl std::ops::Deref for ChainTermVectors {
    type Target = TermVectorsConsumer;

    fn deref(&self) -> &TermVectorsConsumer {
        match self {
            Self::Plain(consumer) => consumer,
            Self::Sorting(consumer) => consumer.get_delegate(),
        }
    }
}

impl std::ops::DerefMut for ChainTermVectors {
    fn deref_mut(&mut self) -> &mut TermVectorsConsumer {
        match self {
            Self::Plain(consumer) => consumer,
            Self::Sorting(consumer) => consumer.get_delegate_mut(),
        }
    }
}

impl ChainTermVectors {
    /// `TermVectorsConsumer.flush(Map, SegmentWriteState, Sorter.DocMap,
    /// NormsProducer)`.
    fn flush_segment(
        &mut self,
        segment_info: &SegmentInfo,
        field_infos: &crate::index::FieldInfos,
        context: &dyn crate::store::IOContext,
        sort_map: Option<&SorterDocMap>,
    ) -> Result<()> {
        match self {
            Self::Plain(consumer) => consumer.flush(segment_info.max_doc()?),
            Self::Sorting(consumer) => consumer.flush(segment_info, field_infos, context, sort_map),
        }
    }

    /// `TermVectorsConsumer.accountable`. `SortingTermVectorsConsumer.
    /// initTermVectorsWriter` never assigns it
    /// (`SortingTermVectorsConsumer.java:87-94`), so the temporary writer of a
    /// sorted segment is not accounted.
    fn accountable(&self) -> Box<dyn Accountable + '_> {
        match self {
            Self::Plain(consumer) => consumer.accountable(),
            Self::Sorting(_) => Box::new(NullAccountable),
        }
    }

    /// `TermVectorsConsumer.accountable.ramBytesUsed()`.
    fn accountable_ram_bytes_used(&self) -> i64 {
        match self {
            Self::Plain(consumer) => consumer.ram_bytes_used(),
            Self::Sorting(_) => 0,
        }
    }

    /// `TermVectorsConsumer.abort()`.
    fn abort(&mut self) -> Result<()> {
        match self {
            Self::Plain(consumer) => consumer.abort(),
            Self::Sorting(consumer) => consumer.abort(),
        }
    }
}

impl Accountable for DefaultIndexingChain {
    /// Equivalent to `IndexingChain.ramBytesUsed()`.
    fn ram_bytes_used(&self) -> i64 {
        self.bytes_used.load(Ordering::Acquire)
            + self
                .stored_fields_consumer
                .as_ref()
                .map_or(0, ChainStoredFields::accountable_ram_bytes_used)
            + self
                .term_vectors_consumer
                .as_ref()
                .map_or(0, ChainTermVectors::accountable_ram_bytes_used)
            // `IndexingChain.ramBytesUsed` ends with
            // `vectorValuesConsumer.getAccountable().ramBytesUsed()`
            // (`IndexingChain.java:1720-1724`).
            + self
                .vector_values_consumer
                .as_ref()
                .map_or(0, |consumer| consumer.get_accountable().ram_bytes_used())
    }

    /// Returns the three resources whose bytes
    /// [`ram_bytes_used`](Self::ram_bytes_used) adds to `bytes_used`.
    ///
    /// Equivalent to `IndexingChain.getChildResources()`, which returns
    /// `List.of(storedFieldsConsumer.accountable, termVectorsWriter.accountable,
    /// vectorValuesConsumer.getAccountable())`: the codec writer of each
    /// consumer, or `Accountable.NULL_ACCOUNTABLE` while it has none — which
    /// includes a chain not bound to a segment yet, whose consumers do not
    /// exist.
    fn child_resources(&self) -> Vec<Box<dyn Accountable + '_>> {
        vec![
            self.stored_fields_consumer
                .as_ref()
                .map_or_else(null_accountable, ChainStoredFields::accountable),
            self.term_vectors_consumer
                .as_ref()
                .map_or_else(null_accountable, ChainTermVectors::accountable),
            self.vector_values_consumer
                .as_ref()
                .map_or_else(null_accountable, |consumer| consumer.get_accountable()),
        ]
    }
}

/// `Accountable.NULL_ACCOUNTABLE`.
fn null_accountable<'a>() -> Box<dyn Accountable + 'a> {
    Box::new(NullAccountable)
}

impl DefaultIndexingChain {
    /// The body of [`process_document`](IndexingChain::process_document);
    /// `panicked` receives the payload of a panic raised by `invert`.
    /// `fields` and `doc_fields` are the chain's
    /// [`fields`](Self::fields) and [`doc_fields`](Self::doc_fields), empty,
    /// lent for the document.
    #[allow(clippy::too_many_arguments)]
    fn process_document_body(
        &mut self,
        doc_id: i32,
        doc: Option<&dyn IndexableFieldIterable>,
        is_last_doc: bool,
        field_infos: &mut FieldInfosBuilder,
        panicked: &mut Option<Box<dyn std::any::Any + Send>>,
        fields: &mut Vec<usize>,
        doc_fields: &mut Vec<usize>,
        services: &DocServices,
    ) -> Result<()> {
        // PERF: the chain's cached services (see `doc_services`), where every
        // document read three `RwLock`-guarded settings and cloned three
        // shared `Arc`s.
        let analyzer = &services.analyzer;
        let info_stream = &services.info_stream;
        let field_gen = self.next_field_gen;
        self.next_field_gen += 1;
        // `fields` first holds the unique fields of the document whose
        // `FieldInfo` must be initialized or whose schema must be validated
        // (`IndexingChain.java:592-593`), then the fields indexed with
        // postings (`IndexingChain.java:594`), as Java's `fields` array does.

        // Handle the parent field first, before the document's own fields: only
        // the last document of a block carries it. Its schema was set up when
        // its per-field state was created, so only the doc id moves on, and its
        // `FieldInfo` is initialized the first time the segment needs it
        // (`IndexingChain.java:607-614`).
        let parent_pf = if is_last_doc {
            self.get_or_add_parent_per_field()?
        } else {
            None
        };
        if let Some(parent_pf) = parent_pf {
            self.per_fields[parent_pf].schema.reset_just_doc_id(doc_id);
            if self.per_fields[parent_pf].field_info.is_none() {
                fields.push(parent_pf);
            }
        }

        // `termsHash.startDocument()` and `startStoredFields(docID)` run before
        // the `try` block that holds both passes (`IndexingChain.java:604-605`):
        // the stored-fields writer of a segment is created by its first
        // document before any field of that document initializes its own
        // writer, which fixes the order in which a segment's files are created
        // and so the iteration order of the file set its `.si` records. For the
        // term-vectors half it only drops whatever the previous document left
        // pending.
        if let Some(consumer) = self.term_vectors_consumer.as_mut() {
            consumer.start_document();
        }

        // Lucene opens a stored-fields frame for every document, before any
        // field is processed, and closes it in a `finally` block: a document
        // that stores nothing still occupies its own frame, so the stream stays
        // aligned with the doc ids.
        self.start_stored_fields(doc_id)?;

        let mut outcome: Result<()> = Ok(());

        // Two passes, as in Lucene: every instance of a multi-valued field must
        // be inverted together, because the analyzer may reuse one TokenStream
        // across fields.
        //
        // 1st pass over doc fields – verify that doc schema matches the index
        // schema; build schema for each unique doc field
        // (`IndexingChain.java:617-644`). It runs inside Java's `try`, so a
        // failure is recorded as the outcome and the `finally` tail below
        // still closes the stored-fields frame.
        //
        // `for (IndexableField field : document)` dereferences a `null`
        // document, and an exception the iterator throws leaves the pass
        // there.
        'first_pass: for item in doc
            .map(IndexableFieldIterable::fields_iter)
            .unwrap_or_else(|| {
                FieldsIter::Boxed(Box::new(std::iter::once(Err(LuceneError::null_pointer()))))
            })
        {
            let field = match item {
                Ok(field) => field,
                Err(error) => {
                    outcome = Err(error);
                    break 'first_pass;
                }
            };
            let field_name = field.name();
            let field_type = FieldTypeRef::of(field);
            if let Err(error) = self.reject_reserved_parent_field(field_name) {
                outcome = Err(error);
                break 'first_pass;
            }
            let position = doc_fields.len();
            let pf = match self.field_position_hints.get(position) {
                Some(&hint)
                    if self
                        .per_fields
                        .get(hint)
                        .is_some_and(|per_field| per_field.field_name == field_name) =>
                {
                    hint
                }
                _ => {
                    let pf = self.get_or_add_per_field(field_name);
                    if position < self.field_position_hints.len() {
                        self.field_position_hints[position] = pf;
                    } else {
                        self.field_position_hints.push(pf);
                    }
                    pf
                }
            };
            let per_field = &mut self.per_fields[pf];
            if per_field.field_gen != field_gen {
                // first time we see this field in this document
                per_field.field_gen = field_gen;
                per_field.reset(doc_id, field_type);
                if per_field.validated_frozen_field_type.is_none() {
                    fields.push(pf);
                }
            } else if per_field.multi_value_forces_deoptimize(field_type) {
                // Multi-valued field with a different field type than the
                // cached frozen type. Drop the validated frozen field type to
                // force the validation path.
                per_field.validated_frozen_field_type = None;
                fields.push(pf);
            }
            doc_fields.push(pf);
            if per_field.validated_frozen_field_type.is_none() {
                if let Err(error) = Self::update_doc_field_schema(
                    field_name,
                    &mut per_field.schema,
                    field_type.as_dyn(),
                ) {
                    outcome = Err(error);
                    break 'first_pass;
                }
            }
        }

        if outcome.is_ok() && !fields.is_empty() {
            if let Err(error) = self.init_and_validate_fields(fields, field_infos) {
                outcome = Err(error);
            }
        }
        // From here on `fields` holds the fields indexed with postings
        // (`fields[indexedFieldCount] = ...`, `IndexingChain.java:655, 663`).
        fields.clear();

        // 2nd pass — index the parent field first (`IndexingChain.java:650-657`).
        // `parent_field` is currently a `NumericDocValuesField`, so
        // `process_field` always returns `false` here, but the result is checked
        // defensively in case the parent field's representation changes.
        if let Some(parent_pf) = parent_pf.filter(|_| outcome.is_ok()) {
            let parent_field = self
                .parent_field
                .take()
                .expect("INVARIANT: the per-field only exists when the parent field does");
            let result = self.process_field(
                doc_id,
                &parent_field,
                parent_pf,
                analyzer.as_deref(),
                info_stream.as_ref(),
                field_infos,
            );
            self.parent_field = Some(parent_field);
            match result {
                Ok(true) => fields.push(parent_pf),
                Ok(false) => {}
                // Java lets the exception leave the `try` block, so the
                // `finally` tail below still closes the stored-fields frame this
                // document opened; recording it as the outcome does the same.
                Err(error) => outcome = Err(error),
            }
        }

        // 2nd pass – document fields (`IndexingChain.java:659-667`): a new
        // iteration over the document, whose failure leaves the pass too.
        let mut second_pass = match (&outcome, doc) {
            (Ok(()), Some(doc)) => Some(doc.fields_iter()),
            _ => None,
        };
        // PERF: a plain `while let` over the optional iterator, not
        // `Option::into_iter().flatten().enumerate()`: the `Flatten` adapter
        // kept its `next` out of line and returned each item through the
        // stack, a store-forwarding stall per field (rmp #689 round 5). Same
        // items, same order.
        let mut doc_field_idx = 0usize;
        while let Some(item) = second_pass.as_mut().and_then(Iterator::next) {
            let field_position = doc_field_idx;
            doc_field_idx += 1;
            if outcome.is_err() {
                break;
            }
            let field = match item {
                Ok(field) => field,
                Err(error) => {
                    outcome = Err(error);
                    break;
                }
            };
            let index = doc_fields[field_position];
            // `IndexingChain.invertAndStore` inverts first and stores second,
            // for every field instance, in document order, reading
            // `field.fieldType()` once for both (`IndexingChain.java:1408`).
            let field_type = FieldTypeRef::of(field);
            if field_type.index_options() != IndexOptions::NONE {
                let first = self.per_fields[index].first;
                let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    Self::invert(
                        analyzer.as_deref(),
                        info_stream.as_ref(),
                        &mut self.terms_writer,
                        self.term_vectors_consumer.as_deref_mut(),
                        &mut self.per_fields[index],
                        doc_id,
                        field,
                        first,
                        &mut self.aborting_error,
                        (&mut self.owned_standard, index),
                    )
                })) {
                    Ok(result) => result,
                    Err(payload) => {
                        // Stands in for the thrown panic in the control flow
                        // below; the panic itself is rethrown by
                        // `process_document`.
                        *panicked = Some(payload);
                        Err(LuceneError::null_pointer())
                    }
                };
                // `pf.first = false` and `indexedField = true` run *after*
                // `pf.invert(...)` returns normally
                // (`IndexingChain.java:1411-1418`), so a field that threw is
                // never finished: its partial term vector is not queued and its
                // `sawPayloads` flag never reaches the field infos. Marking it
                // first would put bytes on disk for a document both engines
                // then delete.
                if result.is_ok() && first {
                    self.per_fields[index].first = false;
                    fields.push(index);
                }
                if let Err(error) = result {
                    // Lucene distinguishes a document-level problem (the
                    // document is dropped, indexing continues) from a corrupt
                    // terms hash (the whole DWPT must be aborted). The only
                    // aborting failures of `invert` are the ones the `catch
                    // (Throwable th)` around `termsHashPerField.add` hands to
                    // `onAbortingException` (`IndexingChain.java:2025-2027`),
                    // which `invert` has already recorded.
                    outcome = Err(error);
                    break;
                }
            }

            if field_type.stored() {
                if let Err(error) = self.store_field(index, field) {
                    outcome = Err(error);
                    break;
                }
            }

            // `processField` reads `field.fieldType()` once more, after the
            // invert-and-store half, for the doc values, the points and the
            // vectors (`IndexingChain.java:1388`).
            let field_type = FieldTypeRef::of(field);
            // `processField` runs `indexDocValue` for every instance of a
            // field that declares doc values, after the invert-and-store half
            // (`IndexingChain.java:1386-1391`); a validation failure is a
            // document-level problem exactly like the ones `invert` raises.
            if field_type.doc_values_type() != DocValuesType::NONE {
                let result = self.per_fields[index].doc_values.as_mut().expect(
                    "INVARIANT: every field with a doc-values type gets a writer in get_or_add_per_field",
                ).add_value(doc_id, field, &mut self.doc_values_byte_pool);
                // `indexDocValue` runs outside any `catch`
                // (`IndexingChain.java:1386-1391, 1660-1693`): whatever it
                // throws is a document-level failure, never an aborting one.
                if let Err(error) = result {
                    outcome = Err(error);
                    break;
                }
            }

            // `processField` then buffers the packed point value of every
            // instance of a field that declares point dimensions
            // (`IndexingChain.java:1393-1395`). Java reads
            // `field.binaryValue()` and lets `addPackedValue` reject a null
            // with "point value must not be null"; here the absent value is an
            // `Option`, and the same message is raised for it.
            if field_type.point_dimension_count() != 0 {
                let result = match field.binary_value_ref() {
                    Some(value) => self.per_fields[index]
                        .point_values
                        .as_mut()
                        .expect(
                            "INVARIANT: every field with point dimensions gets a writer in get_or_add_per_field",
                        )
                        .add_packed_value(doc_id, &value),
                    None => Err(LuceneError::illegal_argument(format!(
                        "field={}: point value must not be null",
                        field.name()
                    ))),
                };
                // `pf.pointValuesWriter.addPackedValue(...)` runs outside any
                // `catch` (`IndexingChain.java:1393-1395`): a failure is a
                // document-level one, never an aborting one.
                if let Err(error) = result {
                    outcome = Err(error);
                    break;
                }
            }

            // `processField` ends with `indexVectorValue` for every instance of
            // a field that declares vector dimensions
            // (`IndexingChain.java:1396-1398`). Java switches on the encoding
            // and downcasts the field to `KnnByteVectorField` or
            // `KnnFloatVectorField` to read its array
            // (`IndexingChain.java:1695-1707`); this reads the matching sibling
            // accessor, and an absent value is the `ClassCastException` Java
            // would raise for a field whose type promises a vector its class
            // cannot produce.
            if field_type.vector_dimension() != 0 {
                let result = Self::index_vector_value(doc_id, &mut self.per_fields[index], field);
                // `indexVectorValue` runs outside any `catch`
                // (`IndexingChain.java:1396-1398, 1695-1707`): a failure is a
                // document-level one, never an aborting one.
                if let Err(error) = result {
                    outcome = Err(error);
                    break;
                }
            }
        }

        // Lucene's `finally` runs the whole tail — finishing every indexed
        // field, closing the stored-fields frame and finishing the term
        // vectors — only when no aborting exception was recorded, because in
        // that case the whole segment is discarded and none of it matters
        // (`IndexingChain.java:669-686`).
        if self.aborting_error.is_none() {
            // `PerField.finish(docID)`: `FreqProxTermsWriterPerField.finish`
            // records that the field stores payloads, which the field infos
            // must carry into the segment, and
            // `TermVectorsConsumerPerField.finish` queues the field's vector.
            let similarity = &services.similarity;
            let mut finished = Ok(());
            for &index in fields.iter() {
                // `PerField.finish(docID)` computes the norm *before*
                // `termsHashPerField.finish()` (`IndexingChain.java:1853-1870`).
                if let Err(error) =
                    Self::finish_norms(similarity.as_ref(), &mut self.per_fields[index], doc_id)
                {
                    finished = Err(error);
                    break;
                }
                let per_field = &self.per_fields[index];
                if let Some(writer_index) = per_field.writer_index {
                    if self.terms_writer.field(writer_index).saw_payloads() {
                        if let Some(info) = field_infos.field_info_mut(&per_field.field_name) {
                            info.set_store_payloads();
                        }
                    }
                }
                if let (Some(consumer), Some(vectors_index)) = (
                    self.term_vectors_consumer.as_deref_mut(),
                    per_field.vectors_index,
                ) {
                    consumer.finish_field(vectors_index);
                }
            }

            // `finally { finishStoredFields(); }`: the frame is closed even when
            // finishing a field failed, so the stored-fields stream stays aligned
            // with the doc ids; a failure here replaces that one. The first field
            // that failed ends the loop, skips `termsHash.finishDocument`, and
            // its error replaces whatever the passes above raised. The document
            // is dropped, and indexing continues.
            self.finish_stored_fields()?;
            finished?;

            // `termsHash.finishDocument(docID)`: a failure here may have left
            // the on-disk term vectors corrupt, so Lucene routes it straight to
            // the aborting-exception consumer.
            if let Some(consumer) = self.term_vectors_consumer.as_mut() {
                if let Err(error) = consumer.finish_document(doc_id, self.terms_writer.pool()) {
                    // Java hands the throwable itself to `onAbortingException`.
                    self.on_aborting_exception(error.duplicate());
                    return Err(error);
                }
                // `TermVectorsConsumerPerField.finishDocument` ends with
                // `fieldInfo.setStoreTermVectors()`; the field infos this port
                // writes live in the builder, so the flag is set here instead.
                for per_field in &self.per_fields {
                    let Some(vectors_index) = per_field.vectors_index else {
                        continue;
                    };
                    if consumer.field(vectors_index).wrote_vectors() {
                        if let Some(info) = field_infos.field_info_mut(&per_field.field_name) {
                            info.set_store_term_vectors()?;
                        }
                    }
                }
            }
        }
        outcome
    }
}

impl IndexingChain for DefaultIndexingChain {
    /// Returns an iterator over the documents of this segment that have a
    /// doc-values value for `field`, or `None` when the field has no doc values
    /// buffered.
    ///
    /// Equivalent to `IndexingChain.getHasDocValues(String)`, which
    /// `DocumentsWriterPerThread.flush` calls **before** flushing so it can
    /// count how many documents the soft-deletes field marks
    /// (`DocumentsWriterPerThread.java:486-499`).
    ///
    /// # Errors
    ///
    /// Propagates whatever opening the buffered doc-values view raises.
    fn get_has_doc_values(&mut self, field: &str) -> Result<Option<Box<dyn DocIdSetIterator>>> {
        let Some(index) = self.get_per_field(field) else {
            return Ok(None);
        };
        let per_field = &mut self.per_fields[index];
        let Some(writer) = per_field.doc_values.as_mut() else {
            return Ok(None);
        };
        let info = initialized(&per_field.field_info);
        if info.doc_values_type == DocValuesType::NONE {
            return Ok(None);
        }
        // `perField.docValuesWriter.getDocValues()` finishes the writer, as
        // in Java (`IndexingChain.java:2077-2093`).
        let producer = writer.get_doc_values(&self.doc_values_byte_pool)?;
        Ok(Some(match info.doc_values_type {
            DocValuesType::NONE => return Ok(None),
            DocValuesType::NUMERIC => {
                (crate::codecs::doc_values::non_null(producer.get_numeric(info)?, info)?)
                    as Box<dyn DocIdSetIterator>
            }
            DocValuesType::BINARY => {
                (crate::codecs::doc_values::non_null(producer.get_binary(info)?, info)?)
                    as Box<dyn DocIdSetIterator>
            }
            DocValuesType::SORTED => {
                (crate::codecs::doc_values::non_null(producer.get_sorted(info)?, info)?)
                    as Box<dyn DocIdSetIterator>
            }
            DocValuesType::SORTED_NUMERIC => {
                (crate::codecs::doc_values::non_null(producer.get_sorted_numeric(info)?, info)?)
                    as Box<dyn DocIdSetIterator>
            }
            DocValuesType::SORTED_SET => {
                (crate::codecs::doc_values::non_null(producer.get_sorted_set(info)?, info)?)
                    as Box<dyn DocIdSetIterator>
            }
        }))
    }

    /// Indexes a column-oriented batch of documents.
    ///
    /// Equivalent to `IndexingChain.processBatch(int, ColumnBatch)`: the
    /// columns are validated and their fields initialised first, then the
    /// row-oriented features — stored fields and term inversion — are fed
    /// document by document, and finally the column-oriented ones — doc values,
    /// points and vectors — are fed column by column.
    ///
    /// `base_doc_id` is the segment-level document id of the batch's first
    /// document: batch-local document 0 maps to it.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] when a column is invalid, when
    /// two columns of one field claim the same indexing feature, or when a
    /// cursor names a document outside the batch; and propagates whatever
    /// reading a column or writing a buffer raises.
    fn process_batch(
        &mut self,
        base_doc_id: i32,
        column_batch: &dyn ColumnBatch,
        field_infos: &mut FieldInfosBuilder,
    ) -> Result<()> {
        let num_docs = column_batch.num_docs();
        let columns = column_batch.columns();
        let mut has_row_columns = false;
        let batch_gen = self.next_field_gen;
        self.next_field_gen += 1;

        // First pass: validate every column and accumulate each field's
        // schema. A batch may carry more than one column for a field name, to
        // combine distinct features — see `ColumnValidation::feature_mask`.
        let mut doc_fields: Vec<usize> = Vec::with_capacity(columns.len());
        let mut unique_fields: Vec<usize> = Vec::new();
        for column in &columns {
            let field_name = column.column().name();
            let field_type = Arc::clone(column.column().field_type());

            ColumnValidation::validate_column_has_indexing_feature(
                field_name,
                field_type.as_ref(),
            )?;

            match column {
                TypedColumn::Binary(bc) => ColumnValidation::validate_binary_column(
                    field_name,
                    bc.stored_type(),
                    field_type.as_ref(),
                )?,
                TypedColumn::Long(lc) => ColumnValidation::validate_long_column(
                    field_name,
                    lc.numeric_kind(),
                    lc.stored_type(),
                    field_type.as_ref(),
                )?,
                TypedColumn::Dictionary(dc) => ColumnValidation::validate_dictionary_column(
                    field_name,
                    dc.stored_type(),
                    field_type.as_ref(),
                )?,
                TypedColumn::VectorFloat(_) | TypedColumn::VectorByte(_) => {
                    ColumnValidation::validate_vector_column(field_name, field_type.as_ref())?;
                }
                TypedColumn::TokenStream(_) => {
                    ColumnValidation::validate_token_stream_column(
                        field_name,
                        field_type.as_ref(),
                    )?;
                }
            }

            if field_type.stored() || field_type.index_options() != IndexOptions::NONE {
                has_row_columns = true;
            }

            // `pf == parentPf` (`IndexingChain.java:750-754`), after the
            // column's own validation, as Java orders it. The name is checked
            // before the lookup, because this port creates the parent's
            // `PerField` lazily (see `get_or_add_parent_per_field`); in Java
            // the lookup of the parent's name only finds the existing one, so
            // the outcome is the same.
            self.reject_reserved_parent_field(field_name)?;
            let index = self.get_or_add_per_field(field_name);

            let column_features = ColumnValidation::feature_mask(field_type.as_ref());
            if self.per_fields[index].field_gen != batch_gen {
                // First column for this field name in this batch: start a fresh
                // schema and feature set, and collect the field once so its
                // `FieldInfo` is initialized or validated after the loop.
                self.per_fields[index].field_gen = batch_gen;
                self.per_fields[index].column_features = column_features as u8;
                self.per_fields[index].schema.reset(base_doc_id);
                unique_fields.push(index);
            } else {
                // Each indexing feature must come from a single column for a
                // given field name.
                let overlap = i32::from(self.per_fields[index].column_features) & column_features;
                if overlap != 0 {
                    return Err(LuceneError::illegal_argument(format!(
                        "ColumnBatch has multiple columns for field \"{field_name}\" claiming the \
                         same indexing feature {}; each feature may appear in at most one column.",
                        ColumnValidation::feature_names(overlap)
                    )));
                }
                self.per_fields[index].column_features |= column_features as u8;
            }

            doc_fields.push(index);
            Self::update_doc_field_schema(
                field_name,
                &mut self.per_fields[index].schema,
                field_type.as_ref(),
            )?;
        }

        // Initialize field infos / validate schemas once per unique field name
        // in the batch (`IndexingChain.java:785-788`).
        if !unique_fields.is_empty() {
            self.init_and_validate_fields(&unique_fields, field_infos)?;
        }

        // Every document of a batch is an individual document rather than part
        // of a block, so each one is its own parent
        // (`IndexingChain.java:790-792`).
        self.process_parent_field_for_column_batch(base_doc_id, num_docs, field_infos)?;

        // Row-oriented pass: stored fields and term inversion only.
        if has_row_columns {
            self.process_row_columns(base_doc_id, num_docs, &columns, &doc_fields, field_infos)?;
        }

        // Column-oriented pass: doc values, points and vectors. Each column is
        // asked for a fresh cursor.
        for (col_oriented_idx, column) in columns.iter().enumerate() {
            let field_type = Arc::clone(column.column().field_type());
            if field_type.doc_values_type() == DocValuesType::NONE
                && field_type.point_dimension_count() == 0
                && field_type.vector_dimension() == 0
            {
                // No column-oriented feature.
                continue;
            }
            let pf = doc_fields[col_oriented_idx];
            match column {
                TypedColumn::Long(long_col) => {
                    self.process_long_column(
                        base_doc_id,
                        num_docs,
                        *long_col,
                        pf,
                        field_type.as_ref(),
                    )?;
                }
                TypedColumn::Binary(binary_col) => {
                    self.process_binary_column(
                        base_doc_id,
                        num_docs,
                        *binary_col,
                        pf,
                        field_type.as_ref(),
                    )?;
                }
                TypedColumn::Dictionary(dict_col) => {
                    self.process_dictionary_column(
                        base_doc_id,
                        num_docs,
                        *dict_col,
                        pf,
                        field_type.as_ref(),
                    )?;
                }
                TypedColumn::VectorFloat(vector_col) => {
                    self.process_vector_column_float(
                        base_doc_id,
                        num_docs,
                        *vector_col,
                        pf,
                        field_type.as_ref(),
                    )?;
                }
                TypedColumn::VectorByte(vector_col) => {
                    self.process_vector_column_byte(
                        base_doc_id,
                        num_docs,
                        *vector_col,
                        pf,
                        field_type.as_ref(),
                    )?;
                }
                TypedColumn::TokenStream(tsc) => {
                    return Err(LuceneError::illegal_argument(format!(
                        "Unknown column type: token-stream column \"{}\" has no column-oriented \
                         feature",
                        tsc.column().name()
                    )));
                }
            }
        }
        Ok(())
    }

    fn process_document(
        &mut self,
        doc_id: i32,
        doc: Option<&dyn IndexableFieldIterable>,
        is_last_doc: bool,
        field_infos: &mut FieldInfosBuilder,
    ) -> Result<()> {
        // A panic raised while a field is inverted — this port's carrier of
        // Java's unchecked throwables, an `IndexOutOfBoundsException` of a
        // token stream for one — leaves the field as Java's exception leaves
        // `invert`: the `finally` tail still runs (`IndexingChain.java:
        // 669-686`), and the panic is rethrown afterwards.
        let mut panicked: Option<Box<dyn std::any::Any + Send>> = None;
        // PERF: the member arrays `fields` and `docFields` are reused across
        // documents, as Java reuses them (`IndexingChain.java:108-109`), where
        // three new `Vec`s per document were allocated before (task #546).
        let mut fields = std::mem::take(&mut self.fields);
        let mut doc_fields = std::mem::take(&mut self.doc_fields);
        fields.clear();
        doc_fields.clear();
        let services = self
            .doc_services
            .take()
            .unwrap_or_else(|| DocServices::of(&self.config));
        let outcome = self.process_document_body(
            doc_id,
            doc,
            is_last_doc,
            field_infos,
            &mut panicked,
            &mut fields,
            &mut doc_fields,
            &services,
        );
        self.doc_services = Some(services);
        self.fields = fields;
        self.doc_fields = doc_fields;
        if let Some(payload) = panicked {
            std::panic::resume_unwind(payload);
        }
        outcome
    }

    fn bind_segment(
        &mut self,
        directory: Arc<TrackingDirectoryWrapper>,
        segment_info: &SegmentInfo,
    ) -> Result<()> {
        if self.stored_fields_consumer.is_some() {
            return Err(LuceneError::illegal_state(format!(
                "the indexing chain is already bound to segment {}",
                segment_info.name
            )));
        }
        // `IndexingChain.java:136-156`: a segment with an index sort gets the
        // sorting consumers, which buffer in arrival order and write the
        // segment's files in the sorted order at flush.
        let segment_directory = Arc::clone(&directory) as Arc<dyn crate::store::Directory>;
        if is_index_sorted(segment_info.index_sort()) {
            self.stored_fields_consumer = Some(ChainStoredFields::Sorting(
                SortingStoredFieldsConsumer::new(
                    self.config.codec(),
                    Arc::clone(&segment_directory),
                    segment_info.clone(),
                )?,
            ));
            self.term_vectors_consumer =
                Some(ChainTermVectors::Sorting(SortingTermVectorsConsumer::new(
                    self.config.codec(),
                    Arc::clone(&segment_directory),
                    segment_info.clone(),
                    Arc::clone(&self.bytes_used),
                )?));
        } else {
            self.stored_fields_consumer =
                Some(ChainStoredFields::Plain(StoredFieldsConsumer::new(
                    self.config.codec(),
                    Arc::clone(&segment_directory),
                    segment_info.clone(),
                )));
            self.term_vectors_consumer = Some(ChainTermVectors::Plain(TermVectorsConsumer::new(
                self.config.codec(),
                Arc::clone(&segment_directory),
                segment_info.clone(),
                Arc::clone(&self.bytes_used),
            )));
        }
        // `IndexingChain`'s constructor builds the vectors consumer before the
        // stored-fields and term-vectors ones (`IndexingChain.java:134-135`);
        // none of the three writes anything here, so only the objects differ in
        // age.
        self.vector_values_consumer = Some(VectorValuesConsumer::new(
            self.config.codec(),
            directory as Arc<dyn crate::store::Directory>,
            segment_info.clone(),
            self.config.info_stream(),
        ));
        Ok(())
    }

    /// Equivalent to `IndexingChain.abort()` (`IndexingChain.java:536-544`):
    /// `try (Closeable finalizer = termsHash::abort) {
    /// storedFieldsConsumer.abort(); vectorValuesConsumer.abort(); } finally {
    /// Arrays.fill(fieldHash, null); }`. The stored fields abort first and
    /// the vectors after, unless the first fails; the finalizer then aborts
    /// the terms hash — the postings buffers, then the next hash of the
    /// chain, which closes the term-vectors writer — however the body ended;
    /// the per-field state is dropped last. The body's error wins, the
    /// finalizer's then being suppressed.
    fn abort(&mut self) -> Result<()> {
        let body = (|| -> Result<()> {
            if let Some(consumer) = self.stored_fields_consumer.as_mut() {
                consumer.abort()?;
            }
            if let Some(consumer) = self.vector_values_consumer.as_mut() {
                consumer.abort()?;
            }
            Ok(())
        })();
        // The finalizer, `TermsHash.abort()`: `try { reset(); } finally {
        // nextTermsHash.abort(); }`.
        self.terms_writer.abort();
        let finalized = match self.term_vectors_consumer.as_mut() {
            Some(consumer) => consumer.abort(),
            None => Ok(()),
        };
        // The `finally`, `Arrays.fill(fieldHash, null)`.
        self.per_fields.clear();
        self.field_hash.fill(None);
        self.reset_doc_values_byte_pool();
        self.bytes_used.store(0, Ordering::Release);
        body?;
        finalized
    }

    /// Equivalent to `IndexingChain.flush(SegmentWriteState)`
    /// (`IndexingChain.java:298-394`).
    fn flush(&mut self, state: &mut SegmentWriteState<'_>) -> Result<Option<SorterDocMap>> {
        // NOTE: caller (DocumentsWriterPerThread) handles
        // aborting on any exception from this method
        //
        // `maybeSortSegment` runs first, before a single file is written: every
        // consumer below needs the map to write its column in the sorted order
        // (`IndexingChain.java:302`).
        let sort_map = self.maybe_sort_segment(state)?;
        let max_doc = state.segment_info.max_doc()?;

        // Lucene writes the norms first, then the doc values, then the points,
        // then the vectors, then the stored fields, then `termsHash.flush`,
        // whose `super.flush` finishes the term vectors before the postings
        // format runs (`IndexingChain.java:305`, `:319`, `:326`, `:333`,
        // `:340-370`, `FreqProxTermsWriter.java:118`).
        self.write_norms(state, max_doc, sort_map.as_ref())?;
        self.write_doc_values(state, sort_map.as_ref())?;
        self.write_points(state, sort_map.as_ref())?;

        // `vectorValuesConsumer.flush(state, sortMap)` runs between the points
        // and the stored fields (`IndexingChain.java:333`).
        if let Some(consumer) = self.vector_values_consumer.as_mut() {
            consumer.flush(max_doc, sort_map.as_ref())?;
        }

        // `storedFieldsConsumer.finish(maxDoc); storedFieldsConsumer.flush(state,
        // sortMap)` (`IndexingChain.java:340-341`).
        if let Some(consumer) = self.stored_fields_consumer.as_mut() {
            consumer.finish(max_doc)?;
            consumer.flush_segment(
                state.segment_info,
                state.field_infos,
                state.context,
                sort_map.as_ref(),
            )?;
        }

        // `try (NormsProducer norms = ...) { termsHash.flush(fieldsToFlush,
        // state, sortMap, normsMergeInstance); }` (`IndexingChain.java:361-370`):
        // when the segment has norms, a norms producer is opened over the files
        // `write_norms` has just written before anything else is flushed,
        // because the postings writer folds each document's norm into the
        // impact blocks; then `termsHash.flush` finishes the term vectors
        // first, through its `nextTermsHash` (`TermsHash.java:63-69`), and the
        // postings after them, in the sorted order through
        // `FreqProxTermsWriter.SortingTerms`.
        let mut norms = if state.field_infos.has_norms() {
            let read_state = crate::codecs::state::SegmentReadState::new(
                state.directory.clone(),
                state.segment_info,
                state.field_infos,
                &*crate::store::DEFAULT_IO_CONTEXT,
            );
            Some(
                self.config
                    .codec()
                    .norms_format()
                    .norms_producer(&read_state)?,
            )
        } else {
            None
        };
        let flushed = (|| -> Result<()> {
            // Use the merge instance in order to reuse the same IndexInput for
            // all terms.
            let norms_merge_instance = norms
                .as_ref()
                .map(|norms| norms.get_merge_instance())
                .transpose()?;
            if let Some(consumer) = self.term_vectors_consumer.as_mut() {
                consumer.flush_segment(
                    state.segment_info,
                    state.field_infos,
                    state.context,
                    sort_map.as_ref(),
                )?;
            }
            // `FreqProxTermsWriter.applyDeletes(state, fields)` reads the
            // delete terms off `state.segUpdates` (`FreqProxTermsWriter.java:
            // 53-56`).
            self.terms_writer
                .flush(state, sort_map.as_ref(), norms_merge_instance.as_deref())
        })();
        let closed = norms.as_mut().map_or(Ok(()), |norms| norms.close());
        flushed?;
        closed?;

        // Important to save after asking the consumers to flush, so that a
        // consumer can still alter a `FieldInfo` on its way out — Lucene's
        // `FreqProxTermsWriter` does exactly that with `FieldInfo.storePayloads`
        // (`IndexingChain.java:377-387`). Java takes the codec off the
        // `IndexWriterConfig` and passes `IOContext.DEFAULT` rather than the
        // flush context, and both are reproduced here.
        self.config.codec().field_infos_format().write(
            state.directory.as_ref(),
            state.segment_info,
            "",
            state.field_infos,
            &*crate::store::DEFAULT_IO_CONTEXT,
        )?;

        if state.info_stream.is_enabled("DWPT") {
            state.info_stream.message(
                "DWPT",
                &format!(
                    "flushed postings and stored fields for segment {} ({} fields, {} deleted docs)",
                    state.segment_info.name,
                    state.field_infos.size(),
                    state.del_count_on_flush
                ),
            );
        }

        self.per_fields.clear();
        self.field_hash.fill(None);
        self.reset_doc_values_byte_pool();
        self.bytes_used.store(0, Ordering::Release);

        Ok(sort_map)
    }

    fn take_aborting_error(&mut self) -> Option<LuceneError> {
        self.aborting_error.take()
    }
}

/// A [`LeafReader`] over the doc values a chain has buffered but not yet
/// written.
///
/// Equivalent to the anonymous `DocValuesLeafReader` that
/// `IndexingChain.getDocValuesLeafReader()` returns. It exists so the index
/// sorter can compare documents at flush time, before any file is written;
/// everything that is not a doc-values column is unsupported, exactly as in
/// Java.
///
/// Every call asks the field's writer for its doc values again, as Java's
/// reader does.
struct BufferedDocValuesReader {
    max_doc: i32,
    /// The doc-values writer of each field, with its slot in the chain's
    /// per-field list and the field info it answers for.
    writers: std::sync::Mutex<HashMap<String, (usize, FieldInfo, DocValuesWriter)>>,
    /// What `getFieldInfos()` answers: the flush state's field infos, Java's
    /// `fieldInfos.finish()` (`IndexingChain.java:242-244`).
    field_infos: crate::index::FieldInfos,
    /// The chain's `docValuesBytePool`, which the sorted writers read.
    pool: Arc<ByteBlockPool>,
}

impl BufferedDocValuesReader {
    /// `getPerField(field)`, the check that it has a `FieldInfo` (a field whose
    /// only document failed validation has none, and no doc values), the
    /// doc-values type check, and
    /// `pf.docValuesWriter.getDocValues()` — which finishes the writer — for
    /// a field of kind `kind`.
    fn producer(
        &self,
        field: &str,
        kind: DocValuesType,
    ) -> Result<
        Option<(
            FieldInfo,
            Arc<dyn crate::codecs::doc_values::DocValuesProducer>,
        )>,
    > {
        let mut writers = self
            .writers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some((_, info, writer)) = writers.get_mut(field) else {
            return Ok(None);
        };
        if info.doc_values_type != kind {
            return Ok(None);
        }
        Ok(Some((info.clone(), writer.get_doc_values(&self.pool)?)))
    }
}

impl std::fmt::Display for BufferedDocValuesReader {
    /// `DocValuesLeafReader` declares no `toString()`, and neither does the
    /// anonymous subclass `IndexingChain.getDocValuesLeafReader()` returns, so
    /// `java.lang.Object`'s applies.
    ///
    /// **Divergence from Lucene 10.5.0.** Java renders the anonymous class's
    /// own binary name, `org.apache.lucene.index.IndexingChain$N`, where `N` is
    /// the ordinal javac assigns. That ordinal is a compiler artifact, it is
    /// not reachable from outside the package to be measured, and no Lucene
    /// format or `toString()` depends on it; this port renders the named base
    /// class instead. The identity suffix diverges for the reason given on
    /// [`java_object_to_string`](crate::index::index_reader::java_object_to_string).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&crate::index::index_reader::java_object_to_string(
            "org.apache.lucene.index.DocValuesLeafReader",
            self,
        ))
    }
}

impl std::fmt::Debug for BufferedDocValuesReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BufferedDocValuesReader")
            .field("max_doc", &self.max_doc)
            .finish_non_exhaustive()
    }
}

impl crate::index::LeafReader for BufferedDocValuesReader {
    fn core(&self) -> &crate::index::index_reader::IndexReaderCore {
        // A buffered reader is never registered anywhere, so it needs no core
        // state; the one held here is created once and shared.
        static CORE: std::sync::LazyLock<crate::index::index_reader::IndexReaderCore> =
            std::sync::LazyLock::new(crate::index::index_reader::IndexReaderCore::new);
        &CORE
    }

    fn term_vectors(&self) -> Result<Box<dyn crate::index::TermVectors>> {
        // `throw new UnsupportedOperationException()` (`DocValuesLeafReader`).
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn num_docs(&self) -> i32 {
        // `throw new UnsupportedOperationException()` (`DocValuesLeafReader.java`).
        crate::store::java_nio_file::throw_unchecked(
            "java.lang.UnsupportedOperationException",
            None,
        )
    }

    fn max_doc(&self) -> i32 {
        // `throw new UnsupportedOperationException()` (`DocValuesLeafReader.java`).
        crate::store::java_nio_file::throw_unchecked(
            "java.lang.UnsupportedOperationException",
            None,
        )
    }

    fn stored_fields(&self) -> Result<Box<dyn crate::index::StoredFields>> {
        // `throw new UnsupportedOperationException()` (`DocValuesLeafReader`).
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn terms(&self, _field: &str) -> Result<Option<Arc<dyn crate::index::Terms>>> {
        // `throw new UnsupportedOperationException()` (`DocValuesLeafReader`).
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn get_numeric_doc_values(
        &self,
        field: &str,
    ) -> Result<Option<Box<dyn crate::index::doc_values::NumericDocValues>>> {
        let Some((info, producer)) = self.producer(field, DocValuesType::NUMERIC)? else {
            return Ok(None);
        };
        producer.get_numeric(&info)
    }

    fn get_binary_doc_values(
        &self,
        field: &str,
    ) -> Result<Option<Box<dyn crate::index::doc_values::BinaryDocValues>>> {
        let Some((info, producer)) = self.producer(field, DocValuesType::BINARY)? else {
            return Ok(None);
        };
        producer.get_binary(&info)
    }

    fn get_sorted_doc_values(
        &self,
        field: &str,
    ) -> Result<Option<Box<dyn crate::index::doc_values::SortedDocValues>>> {
        let Some((info, producer)) = self.producer(field, DocValuesType::SORTED)? else {
            return Ok(None);
        };
        producer.get_sorted(&info)
    }

    fn get_sorted_numeric_doc_values(
        &self,
        field: &str,
    ) -> Result<Option<Box<dyn crate::index::doc_values::SortedNumericDocValues>>> {
        let Some((info, producer)) = self.producer(field, DocValuesType::SORTED_NUMERIC)? else {
            return Ok(None);
        };
        producer.get_sorted_numeric(&info)
    }

    fn get_sorted_set_doc_values(
        &self,
        field: &str,
    ) -> Result<Option<Box<dyn crate::index::doc_values::SortedSetDocValues>>> {
        let Some((info, producer)) = self.producer(field, DocValuesType::SORTED_SET)? else {
            return Ok(None);
        };
        producer.get_sorted_set(&info)
    }

    fn get_norm_values(
        &self,
        _field: &str,
    ) -> Result<Option<Box<dyn crate::index::doc_values::NumericDocValues>>> {
        // `throw new UnsupportedOperationException()` (`DocValuesLeafReader.java`).
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn get_doc_values_skipper(
        &self,
        _field: &str,
    ) -> Result<Option<Box<dyn crate::index::doc_values::DocValuesSkipper>>> {
        // `throw new UnsupportedOperationException()` (`DocValuesLeafReader.java`).
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn get_float_vector_values(
        &self,
        _field: &str,
    ) -> Result<Option<Box<dyn crate::index::vector_values::FloatVectorValues>>> {
        // `throw new UnsupportedOperationException()` (`DocValuesLeafReader.java`).
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn get_byte_vector_values(
        &self,
        _field: &str,
    ) -> Result<Option<Box<dyn crate::index::vector_values::ByteVectorValues>>> {
        // `throw new UnsupportedOperationException()` (`DocValuesLeafReader.java`).
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn get_field_infos(&self) -> crate::index::FieldInfos {
        self.field_infos.clone()
    }

    fn get_live_docs(&self) -> Option<Box<dyn crate::util::Bits>> {
        // `throw new UnsupportedOperationException()` (`DocValuesLeafReader.java`).
        crate::store::java_nio_file::throw_unchecked(
            "java.lang.UnsupportedOperationException",
            None,
        )
    }

    fn get_point_values(&self, _field: &str) -> Result<Option<Box<dyn crate::index::PointValues>>> {
        // `throw new UnsupportedOperationException()` (`DocValuesLeafReader.java`).
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn check_integrity(&self) -> Result<()> {
        // `throw new UnsupportedOperationException()` (`DocValuesLeafReader.java`).
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn get_meta_data(&self) -> crate::index::leaf_reader::LeafMetaData {
        // `throw new UnsupportedOperationException()` (`DocValuesLeafReader.java`).
        crate::store::java_nio_file::throw_unchecked(
            "java.lang.UnsupportedOperationException",
            None,
        )
    }

    fn do_close(&self) -> Result<()> {
        // `throw new UnsupportedOperationException()` (`DocValuesLeafReader.java`).
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn get_reader_cache_helper(&self) -> Option<Box<dyn crate::index::index_reader::CacheHelper>> {
        // `throw new UnsupportedOperationException()` (`DocValuesLeafReader.java`).
        crate::store::java_nio_file::throw_unchecked(
            "java.lang.UnsupportedOperationException",
            None,
        )
    }

    fn get_core_cache_helper(&self) -> Option<Box<dyn crate::index::index_reader::CacheHelper>> {
        // `throw new UnsupportedOperationException()` (`DocValuesLeafReader.java`).
        crate::store::java_nio_file::throw_unchecked(
            "java.lang.UnsupportedOperationException",
            None,
        )
    }

    fn search_nearest_vectors(
        &self,
        _field: &str,
        _target: &[f32],
        _knn_collector: &mut dyn crate::search::KnnCollector,
        _accept_docs: &mut dyn crate::search::AcceptDocs,
    ) -> Result<()> {
        // `throw new UnsupportedOperationException()` (`DocValuesLeafReader.java`).
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn search_nearest_vectors_byte(
        &self,
        _field: &str,
        _target: &[u8],
        _knn_collector: &mut dyn crate::search::KnnCollector,
        _accept_docs: &mut dyn crate::search::AcceptDocs,
    ) -> Result<()> {
        // `throw new UnsupportedOperationException()` (`DocValuesLeafReader.java`).
        Err(LuceneError::unsupported_operation(String::new()))
    }
}

#[cfg(test)]
mod tests {
    use crate::util::atomic_ref_cell::AtomicRefCell;

    use crate::document::Document;

    use super::*;
    use crate::analysis::tokenattributes::{
        CharTermAttribute, PackedTokenAttributeImpl, PayloadAttributeImpl as PayloadImpl,
    };
    use crate::analysis::{default_token_attribute_factory, StandardAnalyzer, TokenStream};
    use crate::codecs::{register_codec, Codec, Lucene104Codec};
    use crate::document::{
        Field, FieldType, IntField, KnnFloatVectorField, Store, StoredField, StringField, TextField,
    };
    use crate::index::documents_writer::TermDelete;
    use crate::index::field_infos::FieldNumbers;
    use crate::index::{SegmentInfo, Term, VectorEncoding, VectorSimilarityFunction};
    use crate::search::similarities::{CollectionStatistics, SimScorer, TermStatistics};
    use crate::store::{
        flush_io_context, ByteBuffersDirectory, Directory, FlushInfo, TrackingDirectoryWrapper,
    };
    use crate::util::attribute::AttributeSource;
    use crate::util::{NoOutputInfoStream, Version};

    // -- Scripted token stream --------------------------------------------

    /// One scripted token.
    #[derive(Debug, Clone)]
    struct Tok {
        term: String,
        position_increment: i32,
        start_offset: i32,
        end_offset: i32,
        payload: Option<Vec<u8>>,
        term_freq: Option<i32>,
    }

    impl Tok {
        fn new(term: &str, position_increment: i32, start: i32, end: i32) -> Self {
            Self {
                term: term.to_string(),
                position_increment,
                start_offset: start,
                end_offset: end,
                payload: None,
                term_freq: None,
            }
        }

        fn with_payload(mut self, payload: &[u8]) -> Self {
            self.payload = Some(payload.to_vec());
            self
        }

        /// The token carries a `TermFrequencyAttribute` of `term_freq`.
        fn with_term_freq(mut self, term_freq: i32) -> Self {
            self.term_freq = Some(term_freq);
            self
        }
    }

    /// Emits a fixed list of tokens so the tests never depend on an analyzer.
    #[derive(Debug)]
    struct ScriptedTokenStream {
        source: AttributeSource,
        tokens: Vec<Tok>,
        upto: usize,
        final_offset: i32,
        with_payload_attribute: bool,
        with_term_freq_attribute: bool,
    }

    impl ScriptedTokenStream {
        fn new(tokens: Vec<Tok>) -> Self {
            let with_payload_attribute = tokens.iter().any(|token| token.payload.is_some());
            let with_term_freq_attribute = tokens.iter().any(|token| token.term_freq.is_some());
            let mut source = AttributeSource::new_with_factory(default_token_attribute_factory());
            source
                .add_attribute::<PackedTokenAttributeImpl>()
                .expect("packed token attribute");
            if with_payload_attribute {
                source.add_attribute_impl_instance(Box::new(PayloadImpl::new()));
            }
            // A `TermFrequencyAttribute` is served by the packed attribute,
            // as `addAttribute(TermFrequencyAttribute.class)` is under the
            // default factory; a separate implementation added after it would
            // not be registered (`AttributeSource.java:188-202`).
            Self {
                source,
                tokens,
                upto: 0,
                final_offset: 0,
                with_payload_attribute,
                with_term_freq_attribute,
            }
        }
    }

    impl TokenStream for ScriptedTokenStream {
        fn increment_token(&mut self) -> Result<bool> {
            if self.upto == self.tokens.len() {
                return Ok(false);
            }
            self.source.clear_attributes();
            let token = self.tokens[self.upto].clone();
            self.upto += 1;
            {
                let mut packed = self
                    .source
                    .get_attribute_mut::<PackedTokenAttributeImpl>()
                    .expect("packed token attribute");
                packed.append_string(Some(&token.term));
                packed.set_position_increment(token.position_increment);
                packed.set_offset(token.start_offset, token.end_offset);
            }
            if self.with_payload_attribute {
                let mut payload = self
                    .source
                    .get_attribute_mut::<PayloadImpl>()
                    .expect("payload attribute");
                payload.set_payload(token.payload.clone().map(BytesRef::new));
            }
            if self.with_term_freq_attribute {
                self.source
                    .get_attribute_mut::<PackedTokenAttributeImpl>()
                    .expect("packed token attribute")
                    .set_term_frequency(token.term_freq.unwrap_or(1));
            }
            self.final_offset = token.end_offset;
            Ok(true)
        }

        fn reset(&mut self) -> Result<()> {
            self.upto = 0;
            self.final_offset = 0;
            Ok(())
        }

        fn end(&mut self) -> Result<()> {
            self.source.end_attributes();
            let mut packed = self
                .source
                .get_attribute_mut::<PackedTokenAttributeImpl>()
                .expect("packed token attribute");
            packed.set_offset(self.final_offset, self.final_offset);
            Ok(())
        }

        fn attribute_source(&self) -> &AttributeSource {
            &self.source
        }

        fn attribute_source_mut(&mut self) -> &mut AttributeSource {
            &mut self.source
        }
    }

    // -- Fixtures ----------------------------------------------------------

    fn ensure_codec() -> Arc<dyn Codec> {
        let _ = register_codec("Lucene104", Lucene104Codec::new());
        crate::codecs::default_codec().expect("Lucene104 codec is registered")
    }

    fn config() -> Arc<LiveIndexWriterConfig> {
        ensure_codec();
        Arc::new(LiveIndexWriterConfig::new(Some(Arc::new(
            StandardAnalyzer::new(),
        ))))
    }

    fn field_type(options: IndexOptions) -> FieldType {
        let field_type = FieldType::new();
        field_type.set_tokenized(true).expect("tokenized");
        field_type.set_omit_norms(true).expect("omit norms");
        field_type
            .set_index_options(options)
            .expect("index options");
        field_type.freeze();
        field_type
    }

    fn scripted_field(
        name: &str,
        options: IndexOptions,
        tokens: Vec<Tok>,
    ) -> Box<dyn IndexableField> {
        let stream: Arc<AtomicRefCell<dyn TokenStream>> =
            Arc::new(AtomicRefCell::new(ScriptedTokenStream::new(tokens)));
        Box::new(
            Field::new_with_token_stream(name.to_string(), stream, field_type(options))
                .expect("token stream field"),
        )
    }

    fn builder() -> FieldInfosBuilder {
        FieldInfosBuilder::new(Arc::new(
            FieldNumbers::new(None, None).expect("field numbers"),
        ))
    }

    /// Resetting the doc-values pool gives back the same block bytes whether
    /// or not a producer still holds the old pool (`ByteBlockPool.reset`).
    /// The per-position field hint (`field_position_hints`) only short-cuts
    /// `getOrAddPerField`: whatever order the fields of successive documents
    /// come in, each field resolves to the per-field of its own name, and a
    /// name gets exactly one per-field (`IndexingChain.java:592-644`).
    #[test]
    fn field_position_hints_resolve_every_order_to_the_named_per_field() {
        let mut chain = DefaultIndexingChain::new(config());
        let mut field_infos = builder();
        let orders: [&[&str]; 6] = [
            &["a", "b"],
            &["b", "a"],
            &["a", "c", "b"],
            &["c"],
            &["a", "b", "c", "d"],
            &["d", "c", "b", "a"],
        ];
        for (doc_id, names) in orders.iter().enumerate() {
            let mut document = Document::new();
            for name in names.iter() {
                document.add(
                    StringField::new(name, format!("{name}-{doc_id}"), Store::NO)
                        .expect("string field"),
                );
            }
            chain
                .process_document(doc_id as i32, Some(&document), true, &mut field_infos)
                .expect("process document");
            let resolved: Vec<&str> = chain
                .doc_fields
                .iter()
                .map(|&index| chain.per_fields[index].field_name.as_str())
                .collect();
            assert_eq!(&resolved, names, "document {doc_id}");
            for name in names.iter() {
                let index = chain.get_per_field(name).expect("hashed per-field");
                assert_eq!(chain.per_fields[index].field_name, *name);
            }
        }
        let mut names: Vec<&str> = chain
            .per_fields
            .iter()
            .map(|pf| pf.field_name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["a", "b", "c", "d"], "one per-field per name");
    }

    #[test]
    fn resetting_a_shared_doc_values_pool_refunds_its_blocks_exactly() {
        use crate::document::SortedDocValuesField;
        let refund = |hold: bool| {
            let mut chain = DefaultIndexingChain::new(config());
            let mut field_infos = builder();
            let mut document = Document::new();
            document.add(SortedDocValuesField::new(
                "tag",
                crate::util::BytesRef::new(b"a".to_vec()),
            ));
            chain
                .process_document(0, Some(&document), true, &mut field_infos)
                .expect("process document");
            let blocks = chain.doc_values_byte_pool.charged_block_bytes();
            assert!(blocks > 0, "interning the value allocated a block");
            let held = hold.then(|| Arc::clone(&chain.doc_values_byte_pool));
            let before = chain.bytes_used.load(Ordering::Acquire);
            chain.reset_doc_values_byte_pool();
            drop(held);
            (before - chain.bytes_used.load(Ordering::Acquire), blocks)
        };
        let (unshared, blocks) = refund(false);
        let (shared, _) = refund(true);
        assert_eq!(unshared, blocks);
        assert_eq!(shared, unshared, "the swap path refunds what reset refunds");
    }

    /// `IndexingChain.getDocValuesLeafReader()` finishes a writer only when
    /// the sorter asks for its field (`IndexingChain.java:179-246`): reading
    /// the sort field must leave every other field's writer open.
    #[test]
    fn the_buffered_doc_values_reader_finishes_only_the_fields_it_reads() {
        use crate::document::{NumericDocValuesField, SortedDocValuesField};
        use crate::index::doc_values_writer::DocValuesWriter;
        let mut chain = DefaultIndexingChain::new(config());
        let mut field_infos = builder();
        for (doc_id, (n, tag)) in [(3i64, "b"), (1, "a")].into_iter().enumerate() {
            let mut document = Document::new();
            document.add(NumericDocValuesField::new("n", n));
            document.add(SortedDocValuesField::new(
                "tag",
                crate::util::BytesRef::new(tag.as_bytes().to_vec()),
            ));
            chain
                .process_document(doc_id as i32, Some(&document), true, &mut field_infos)
                .expect("process document");
        }

        let finished = field_infos.finish().expect("finish the field infos");
        let reader = chain.get_doc_values_leaf_reader(2, &finished);
        assert!(
            crate::index::LeafReader::get_numeric_doc_values(&reader, "n")
                .expect("read the sort field")
                .is_some()
        );
        chain.restore_doc_values_writers(reader);

        let n = chain.get_per_field("n").expect("n");
        let tag = chain.get_per_field("tag").expect("tag");
        match chain.per_fields[n].doc_values.as_mut() {
            Some(DocValuesWriter::Numeric(writer)) => assert!(
                writer.add_value(2, 5).is_err(),
                "the sort field's writer was finished by getDocValues()"
            ),
            other => panic!("expected the numeric writer, got {other:?}"),
        }
        match chain.per_fields[tag].doc_values.as_mut() {
            Some(DocValuesWriter::Sorted(writer)) => writer
                .add_value(2, b"c", &mut chain.doc_values_byte_pool)
                .expect("a field the sorter did not read is still open"),
            other => panic!("expected the sorted writer, got {other:?}"),
        }
    }

    // -- FieldInvertState --------------------------------------------------

    #[test]
    fn reset_puts_position_before_the_first_token() {
        let mut state = FieldInvertState::new(10, "body".to_string(), IndexOptions::DOCS);
        state.set_length(7);
        state.set_num_overlap(3);
        state.set_max_term_frequency(9);
        state.increment_unique_term_count();
        state.reset();
        assert_eq!(state.position(), -1, "a first increment of one lands on 0");
        assert_eq!(state.length(), 0);
        assert_eq!(state.num_overlap(), 0);
        assert_eq!(state.offset(), 0);
        assert_eq!(state.max_term_frequency(), 0);
        assert_eq!(state.unique_term_count(), 0);
        assert_eq!(state.last_start_offset(), 0);
        assert_eq!(state.last_position(), 0);
    }

    #[test]
    fn invert_state_statistics_match_the_java_definitions() {
        let mut chain = DefaultIndexingChain::new(config());
        let mut field_infos = builder();
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(scripted_field(
            "body",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS_AND_OFFSETS,
            vec![
                Tok::new("the", 1, 0, 3),
                Tok::new("quick", 1, 4, 9),
                // A synonym stacked on "quick": position increment zero.
                Tok::new("fast", 0, 4, 9),
                Tok::new("the", 1, 10, 13),
                Tok::new("fox", 1, 14, 17),
            ],
        )));
        chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect("process document");

        let state = chain.field_invert_state("body").expect("invert state");
        assert_eq!(state.length(), 5, "one per token, including the overlap");
        assert_eq!(state.num_overlap(), 1, "one token had a zero increment");
        assert_eq!(state.unique_term_count(), 4, "the, quick, fast, fox");
        assert_eq!(state.max_term_frequency(), 2, "\"the\" occurs twice");
        assert_eq!(
            state.position(),
            3,
            "the stacked synonym does not advance, and end() adds a zero increment"
        );
        assert_eq!(
            state.offset(),
            18,
            "end() advances the accumulator to 17, then the offset gap adds one"
        );
        assert_eq!(state.name(), "body");
        assert_eq!(
            state.index_options(),
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS_AND_OFFSETS
        );
    }

    #[test]
    fn a_multi_valued_field_accumulates_statistics_across_its_values() {
        let mut chain = DefaultIndexingChain::new(config());
        let mut field_infos = builder();
        let mut document = Document::new();
        for _ in 0..2 {
            document.add_shared(std::sync::Arc::from(scripted_field(
                "body",
                IndexOptions::DOCS_AND_FREQS_AND_POSITIONS_AND_OFFSETS,
                vec![Tok::new("alpha", 1, 0, 5), Tok::new("beta", 1, 6, 10)],
            )));
        }
        chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect("process document");

        let state = chain.field_invert_state("body").expect("invert state");
        assert_eq!(state.length(), 4, "both values are counted");
        assert_eq!(state.unique_term_count(), 2, "alpha and beta");
        assert_eq!(state.max_term_frequency(), 2);
        // The default analyzer gaps are 0 (positions) and 1 (offsets); each
        // value contributes its final offset of 10 plus the gap, so the
        // accumulator ends at 2 * (10 + 1).
        assert_eq!(state.offset(), 22);
    }

    #[test]
    fn a_binary_field_reports_the_length_lucene_reports() {
        let mut chain = DefaultIndexingChain::new(config());
        let mut field_infos = builder();
        let mut document = Document::new();
        document.add(StringField::new("id", "abc".to_string(), Store::NO).expect("string field"));
        chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect("process document");

        let state = chain.field_invert_state("id").expect("invert state");
        // Lucene 10.5.0 increments `length` twice in `IndexingChain.invertTerm`;
        // see the comment in `DefaultIndexingChain::invert_term`. This test
        // pins the upstream behaviour so a future "cleanup" cannot silently
        // change what `Similarity.computeNorm` observes.
        assert_eq!(state.length(), 2);
        assert_eq!(state.position(), 0);
        assert_eq!(state.unique_term_count(), 1);
        assert_eq!(chain.field_term_count("id"), 1);
    }

    // -- Validation --------------------------------------------------------

    #[test]
    fn a_negative_first_position_increment_is_rejected() {
        let mut chain = DefaultIndexingChain::new(config());
        let mut field_infos = builder();
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(scripted_field(
            "body",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
            vec![Tok::new("alpha", 0, 0, 5)],
        )));
        let error = chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect_err("must be rejected");
        assert!(
            format!("{error}").contains("first position increment must be > 0"),
            "{error}"
        );
        assert!(
            chain.take_aborting_error().is_none(),
            "a bad document must not poison the whole DWPT"
        );
    }

    #[test]
    fn offsets_going_backwards_are_rejected() {
        let mut chain = DefaultIndexingChain::new(config());
        let mut field_infos = builder();
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(scripted_field(
            "body",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS_AND_OFFSETS,
            vec![Tok::new("alpha", 1, 10, 15), Tok::new("beta", 1, 4, 9)],
        )));
        let error = chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect_err("must be rejected");
        assert!(
            format!("{error}").contains("offsets must not go backwards"),
            "{error}"
        );
    }

    /// A field length past an `int`: `Math.addExact` throws
    /// `ArithmeticException("integer overflow")`, which `invertTokenStream`
    /// rethrows as `IllegalArgumentException("too many tokens for field \"" +
    /// field.name() + "\"", ae)` (`IndexingChain.java:1980-1991`) — a
    /// document-level failure, which aborts nothing.
    #[test]
    fn a_field_length_past_an_int_keeps_the_overflow_as_its_cause() {
        let mut chain = DefaultIndexingChain::new(config());
        let mut field_infos = builder();
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(scripted_field(
            "body",
            IndexOptions::DOCS_AND_FREQS,
            vec![
                Tok::new("alpha", 1, 0, 5).with_term_freq(i32::MAX),
                Tok::new("beta", 1, 6, 10).with_term_freq(i32::MAX),
            ],
        )));
        let error = chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect_err("must be rejected");
        match &error {
            __lerr
                if let LuceneErrorKind::IllegalArgument {
                    message,
                    cause: Some(cause),
                } = &__lerr.kind =>
            {
                assert_eq!(message, "too many tokens for field \"body\"");
                assert!(
                    matches!(&cause.kind, LuceneErrorKind::Arithmetic(m) if m == "integer overflow"),
                    "{cause:?}"
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(
            chain.take_aborting_error().is_none(),
            "a bad document must not poison the whole DWPT"
        );
    }

    /// An immense term: `invertTokenStream` catches the
    /// `MaxBytesLengthExceededException` and rethrows it as the cause of
    /// `IllegalArgumentException(msg, e)` (`IndexingChain.java:2003-2021`) — a
    /// document-level failure, which aborts nothing.
    #[test]
    fn an_immense_term_keeps_the_length_failure_as_its_cause() {
        let mut chain = DefaultIndexingChain::new(config());
        let mut field_infos = builder();
        let mut document = Document::new();
        let immense = "x".repeat(40_000);
        document.add_shared(std::sync::Arc::from(scripted_field(
            "body",
            IndexOptions::DOCS,
            vec![Tok::new(&immense, 1, 0, 40_000)],
        )));
        let error = chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect_err("must be rejected");
        match &error {
            __lerr
                if let LuceneErrorKind::IllegalArgument {
                    message,
                    cause: Some(cause),
                } = &__lerr.kind =>
            {
                assert!(
                    message.starts_with(
                        "Document contains at least one immense term in field=\"body\""
                    ) && message.ends_with(
                        "original message: bytes can be at most 32766 in length; got 40000"
                    ),
                    "{message}"
                );
                assert!(
                    matches!(&cause.kind, LuceneErrorKind::MaxBytesLengthExceeded(m) if m == "bytes can be at most 32766 in length; got 40000"),
                    "{cause:?}"
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(
            chain.take_aborting_error().is_none(),
            "a bad document must not poison the whole DWPT"
        );
    }

    // -- Field infos -------------------------------------------------------

    #[test]
    fn a_field_that_saw_a_payload_is_marked_in_the_field_infos() {
        let mut chain = DefaultIndexingChain::new(config());
        let mut field_infos = builder();
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(scripted_field(
            "body",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
            vec![Tok::new("alpha", 1, 0, 5).with_payload(&[7, 7])],
        )));
        chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect("process document");
        assert!(
            field_infos
                .field_info("body")
                .expect("field info")
                .has_payloads(),
            "storePayloads must reach the segment's field infos"
        );
    }

    #[test]
    fn a_field_without_payloads_is_not_marked() {
        let mut chain = DefaultIndexingChain::new(config());
        let mut field_infos = builder();
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(scripted_field(
            "body",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
            vec![Tok::new("alpha", 1, 0, 5)],
        )));
        chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect("process document");
        assert!(!field_infos
            .field_info("body")
            .expect("field info")
            .has_payloads());
    }

    #[test]
    fn field_numbers_are_assigned_in_first_seen_order_and_reused() {
        let mut chain = DefaultIndexingChain::new(config());
        let mut field_infos = builder();
        let mut first = Document::new();
        first.add_shared(std::sync::Arc::from(scripted_field(
            "alpha",
            IndexOptions::DOCS,
            vec![Tok::new("a", 1, 0, 1)],
        )));
        first.add_shared(std::sync::Arc::from(scripted_field(
            "beta",
            IndexOptions::DOCS,
            vec![Tok::new("b", 1, 0, 1)],
        )));
        chain
            .process_document(0, Some(&first), true, &mut field_infos)
            .expect("doc 0");

        let mut second = Document::new();
        second.add_shared(std::sync::Arc::from(scripted_field(
            "beta",
            IndexOptions::DOCS,
            vec![Tok::new("c", 1, 0, 1)],
        )));
        chain
            .process_document(1, Some(&second), true, &mut field_infos)
            .expect("doc 1");

        assert_eq!(
            field_infos.field_info("alpha").unwrap().get_field_number(),
            0
        );
        assert_eq!(
            field_infos.field_info("beta").unwrap().get_field_number(),
            1
        );
    }

    #[test]
    fn indexing_chain_child_resources_are_its_three_consumers() {
        let unbound = DefaultIndexingChain::new(config());
        let children = unbound.child_resources();
        assert_eq!(
            children
                .iter()
                .map(|c| c.ram_bytes_used())
                .collect::<Vec<_>>(),
            [0, 0, 0],
            "`List.of(storedFieldsConsumer.accountable, termVectorsWriter.accountable, \
             vectorValuesConsumer.getAccountable())` holds `NULL_ACCOUNTABLE`s at first"
        );

        let (chain, _tracking, _info) = bound_chain(1);
        let children = chain.child_resources();
        assert_eq!(
            children.len(),
            3,
            "stored fields, term vectors and vectors, in Java's order"
        );
        let children_bytes: i64 = children.iter().map(|c| c.ram_bytes_used()).sum();
        // `ramBytesUsed` is `bytesUsed` plus exactly these three.
        assert_eq!(
            chain.ram_bytes_used(),
            chain.bytes_used.load(Ordering::Acquire) + children_bytes
        );
    }

    #[test]
    fn a_document_without_indexed_fields_buffers_nothing() {
        let (mut chain, _tracking, _info) = bound_chain(1);
        let mut field_infos = builder();
        let mut document = Document::new();
        document
            .add(TextField::new("body", "ignored".to_string(), Store::YES).expect("text field"));
        // A stored-only field: index options NONE.
        let stored_type = FieldType::new();
        stored_type.set_stored(true).expect("stored");
        stored_type.freeze();
        let mut only_stored = Document::new();
        only_stored
            .add(Field::new("meta", "value".to_string(), stored_type).expect("stored field"));
        chain
            .process_document(0, Some(&only_stored), true, &mut field_infos)
            .expect("process document");
        assert_eq!(chain.field_term_count("meta"), 0);
        assert_eq!(
            chain
                .field_invert_state("meta")
                .expect("a per-field entry exists for every field")
                .length(),
            0,
            "a field that is not indexed is never inverted"
        );
        drop(document);
    }

    // -- Vectors -----------------------------------------------------------

    /// A field type that promises a vector its field cannot produce.
    ///
    /// Java reaches this state as a `ClassCastException` inside
    /// `IndexingChain.indexVectorValue`, which downcasts to
    /// `KnnFloatVectorField`. Rust has no downcast, so the state is reachable
    /// through the trait's default accessors — and the chain has to reject it
    /// rather than index nothing.
    #[derive(Debug)]
    struct VectorlessVectorField {
        name: String,
        field_type: FieldType,
    }

    impl VectorlessVectorField {
        fn new(name: &str, encoding: VectorEncoding) -> Self {
            let field_type = FieldType::new();
            field_type
                .set_vector_attributes(3, encoding, VectorSimilarityFunction::EUCLIDEAN)
                .expect("vector attributes");
            field_type.freeze();
            Self {
                name: name.to_string(),
                field_type,
            }
        }
    }

    impl std::fmt::Display for VectorlessVectorField {
        /// Test double; it renders under its own name. `Display` is required
        /// because `IndexableField` carries it as a supertrait, standing in for
        /// the `toString()` every Java field inherits.
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("VectorlessVectorField")
        }
    }

    impl IndexableField for VectorlessVectorField {
        fn name(&self) -> &str {
            &self.name
        }
        fn field_type(&self) -> &dyn IndexableFieldType {
            &self.field_type
        }
        fn token_stream(
            &self,
            _analyzer: Option<&dyn Analyzer>,
            _reuse: &mut Option<Box<dyn crate::analysis::TokenStream>>,
        ) -> Result<Box<dyn crate::analysis::TokenStream>> {
            Ok(Box::new(
                crate::analysis::StringTokenStream::new(String::new()).expect("stream"),
            ))
        }
        fn binary_value(&self) -> Option<BytesRef> {
            None
        }
        fn string_value(&self) -> Option<String> {
            None
        }
        fn reader_value(&self) -> Option<crate::document::SharedReader> {
            None
        }
        fn numeric_value(&self) -> Option<crate::document::NumericValue> {
            None
        }
        fn stored_value(&self) -> Result<Option<crate::document::StoredValue>> {
            Ok(None)
        }
        fn invertable_type(&self) -> Option<InvertableType> {
            None
        }
    }

    /// The vector reaches the codec's per-field writer, and the segment gains
    /// the four vector files. This is the whole point of the seam, so it is
    /// asserted before any of the guards around it.
    #[test]
    fn a_vector_field_reaches_the_codec_and_writes_the_segment_files() {
        let (mut chain, tracking, _info) = bound_chain(2);
        let mut field_infos = builder();
        for doc in 0..2 {
            let mut document = Document::new();
            document.add(
                KnnFloatVectorField::with_euclidean("v", [doc as f32 + 1.0, 2.0, 3.0])
                    .expect("float vector field"),
            );
            chain
                .process_document(doc, Some(&document), true, &mut field_infos)
                .expect("process document");
        }
        let created = tracking.get_created_files();
        for extension in ["vec", "vemf", "vex", "vem"] {
            assert!(
                created
                    .iter()
                    .any(|name| name.ends_with(&format!(".{extension}"))),
                "no .{extension} was created; the chain wrote {created:?}"
            );
        }
        assert!(
            chain.ram_bytes_used() > 0,
            "the buffered vectors must be reported to the segment's RAM total"
        );
    }

    /// The vectors consumer is created lazily, so a chain that never sees a
    /// vector field must leave no vector file behind.
    #[test]
    fn a_chain_without_vector_fields_writes_no_vector_file() {
        let (mut chain, tracking, _info) = bound_chain(1);
        let mut field_infos = builder();
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(scripted_field(
            "body",
            IndexOptions::DOCS,
            vec![Tok::new("a", 1, 0, 1)],
        )));
        chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect("process document");
        for name in tracking.get_created_files() {
            for extension in [".vec", ".vemf", ".vex", ".vem"] {
                assert!(
                    !name.ends_with(extension),
                    "a segment with no vector field wrote {name}"
                );
            }
        }
    }

    /// Lucene rejects a document that offers two values for one vector field,
    /// with a message that names the field. The rejection is document-level:
    /// indexing continues afterwards.
    #[test]
    fn a_document_may_not_repeat_a_vector_field() {
        let (mut chain, _tracking, _info) = bound_chain(1);
        let mut field_infos = builder();
        let mut document = Document::new();
        document.add(KnnFloatVectorField::with_euclidean("v", [1.0, 2.0]).expect("first"));
        document.add(KnnFloatVectorField::with_euclidean("v", [3.0, 4.0]).expect("second"));
        let error = chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect_err("a repeated vector field must be rejected");
        assert!(
            matches!(&error.kind, LuceneErrorKind::IllegalArgument { message, .. } if message.contains("appears more than once in this document")
                    && message.contains('v')),
            "unexpected error: {error:?}"
        );
        assert!(
            chain.take_aborting_error().is_none(),
            "a repeated vector field is a document-level problem, not an aborting one"
        );
    }

    /// A dimension count the codec cannot store is rejected before the field
    /// info is built, with Java's message.
    #[test]
    fn a_vector_field_wider_than_the_codec_allows_is_rejected() {
        let (mut chain, _tracking, _info) = bound_chain(1);
        let mut field_infos = builder();
        let mut document = Document::new();
        // 1025 is one past `Lucene99HnswVectorsFormat.getMaxDimensions`.
        document.add(
            KnnFloatVectorField::with_euclidean("v", vec![1.0f32; 1025]).expect("wide vector"),
        );
        let error = chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect_err("an over-wide vector field must be rejected");
        assert!(
            matches!(&error.kind, LuceneErrorKind::IllegalArgument { message, .. } if message == "Field [v] vector's dimensions must be <= [1024]; got 1025"),
            "unexpected error: {error:?}"
        );
        assert!(
            field_infos.field_info("v").is_none(),
            "a rejected field must not reach the field infos"
        );
    }

    /// Exactly 1024 dimensions is the largest the codec accepts, so the guard
    /// above must not reject it. Without this the guard could be off by one in
    /// the strict direction and nothing would notice.
    #[test]
    fn the_maximum_dimension_count_is_accepted() {
        let (mut chain, _tracking, _info) = bound_chain(1);
        let mut field_infos = builder();
        let mut document = Document::new();
        document.add(
            KnnFloatVectorField::with_euclidean("v", vec![1.0f32; 1024]).expect("wide vector"),
        );
        chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect("1024 dimensions must be accepted");
    }

    /// A field whose type promises a vector but whose value is absent is the
    /// state Java reaches as a `ClassCastException`: `processField` casts the
    /// field to `KnnByteVectorField` or `KnnFloatVectorField`
    /// (`IndexingChain.java:1697-1705`).
    #[test]
    fn a_vector_field_without_a_vector_value_is_rejected() {
        for (encoding, class) in [
            (VectorEncoding::FLOAT32, "KnnFloatVectorField"),
            (VectorEncoding::BYTE, "KnnByteVectorField"),
        ] {
            let (mut chain, _tracking, _info) = bound_chain(1);
            let mut field_infos = builder();
            let mut document = Document::new();
            document.add(VectorlessVectorField::new("v", encoding));
            let error = chain
                .process_document(0, Some(&document), true, &mut field_infos)
                .expect_err("a vector field with no value must be rejected");
            let target = format!("cannot be cast to class org.apache.lucene.document.{class}");
            assert!(
                matches!(&error.kind, LuceneErrorKind::Unchecked {
                    class: "java.lang.ClassCastException",
                    message: Some(message),
                    ..
                } if message.contains(&target)),
                "unexpected error for {encoding:?}: {error:?}"
            );
        }
    }

    /// A chain that was never bound to a segment has nowhere to write vectors,
    /// so a vector field must be refused rather than silently dropped.
    #[test]
    fn an_unbound_chain_refuses_a_vector_field() {
        let mut chain = DefaultIndexingChain::new(Arc::new(LiveIndexWriterConfig::new(Some(
            Arc::new(StandardAnalyzer::new()),
        ))));
        let mut field_infos = builder();
        let mut document = Document::new();
        document.add(KnnFloatVectorField::with_euclidean("v", [1.0, 2.0]).expect("vector field"));
        let error = chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect_err("an unbound chain must refuse a vector field");
        assert!(
            matches!(&error.kind, LuceneErrorKind::IllegalState { message, .. } if message.contains("not bound to a segment")),
            "unexpected error: {error:?}"
        );
    }

    /// `IndexingChain.ramBytesUsed()` ends with
    /// `vectorValuesConsumer.getAccountable().ramBytesUsed()`
    /// (`IndexingChain.java:1719-1724`): once a vector field is buffered, the
    /// codec writer's bytes are part of the chain's total.
    #[test]
    fn the_chain_counts_the_vector_writer_through_get_accountable() {
        let (mut chain, _tracking, _info) = bound_chain(1);
        let mut field_infos = builder();
        let mut document = Document::new();
        document
            .add(KnnFloatVectorField::with_euclidean("v", [1.0, 2.0, 3.0]).expect("vector field"));
        chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect("index the vector");
        let consumer = chain.vector_values_consumer.as_ref().expect("bound chain");
        let vector_bytes = consumer.ram_bytes_used();
        assert!(vector_bytes > 0, "the codec writer buffers the vector");
        let others = chain.bytes_used.load(Ordering::Acquire)
            + chain
                .stored_fields_consumer
                .as_deref()
                .map_or(0, StoredFieldsConsumer::ram_bytes_used)
            + chain
                .term_vectors_consumer
                .as_deref()
                .map_or(0, TermVectorsConsumer::ram_bytes_used);
        assert_eq!(Accountable::ram_bytes_used(&chain), others + vector_bytes);
    }

    // -- Flush -------------------------------------------------------------

    /// Builds a chain bound to a fresh single-segment in-memory directory.
    ///
    /// Mirrors what the `DocumentsWriterPerThread` does: the tracking wrapper
    /// the chain writes through is the one whose file list becomes the
    /// segment's, and the `SegmentInfo` handed to `flush` is a *different*
    /// object from the one the chain was bound to.
    fn bound_chain(
        max_doc: i32,
    ) -> (
        DefaultIndexingChain,
        Arc<TrackingDirectoryWrapper>,
        SegmentInfo,
    ) {
        let codec = ensure_codec();
        // Reading the segment back goes through the same tracking wrapper, so
        // there is exactly one underlying directory.
        let tracking = Arc::new(TrackingDirectoryWrapper::new(Box::new(
            ByteBuffersDirectory::new(),
        )));
        let directory: Arc<dyn Directory> = Arc::clone(&tracking) as Arc<dyn Directory>;
        let make_info = |max_doc| {
            SegmentInfo::new(
                Arc::clone(&directory),
                Version::LATEST,
                Some(Version::LATEST),
                "_0".to_string(),
                max_doc,
                false,
                false,
                Arc::clone(&codec),
                HashMap::new(),
                [7u8; 16],
                HashMap::new(),
                Default::default(),
            )
            .expect("segment info")
        };
        // The DWPT binds the chain while `maxDoc` is still unset.
        let indexing_info = make_info(-1);
        let chain =
            DefaultIndexingChain::new_for_segment(config(), Arc::clone(&tracking), &indexing_info)
                .expect("bind segment");
        (chain, tracking, make_info(max_doc))
    }

    /// What `IndexingChain.flush` left in the `SegmentWriteState`.
    #[derive(Debug)]
    struct IndexingChainFlushResult {
        live_docs: Option<crate::util::FixedBitSet>,
        del_count_on_flush: i32,
    }

    /// The segment-private updates of a flush: `delete_terms`, as the DWPT's
    /// `pendingUpdates` buffers them.
    fn segment_updates(
        delete_terms: &[TermDelete],
    ) -> crate::index::documents_writer::BufferedUpdates {
        let mut updates = crate::index::documents_writer::BufferedUpdates::new("_0");
        for delete in delete_terms {
            updates.add_term(&delete.term, delete.doc_id_upto).unwrap();
        }
        updates
    }

    /// Indexes `documents` and flushes them into a fresh in-memory directory.
    fn flush_documents(
        documents: Vec<Document>,
        delete_terms: &[TermDelete],
    ) -> (Vec<String>, IndexingChainFlushResult) {
        let (files, result, _, _) = flush_documents_with_segment(documents, delete_terms);
        (files, result)
    }

    /// Like [`flush_documents`], but also returns the flushed segment and the
    /// directory it lives in, so a test can read the segment back.
    fn flush_documents_with_segment(
        documents: Vec<Document>,
        delete_terms: &[TermDelete],
    ) -> (
        Vec<String>,
        IndexingChainFlushResult,
        SegmentInfo,
        Arc<TrackingDirectoryWrapper>,
    ) {
        let max_doc = documents.len() as i32;
        let (mut chain, tracking, segment_info) = bound_chain(max_doc);
        let mut field_infos = builder();
        for (doc_id, document) in documents.iter().enumerate() {
            chain
                .process_document(doc_id as i32, Some(document), true, &mut field_infos)
                .expect("process document");
        }
        let finished = field_infos.finish().expect("field infos");

        let info_stream = NoOutputInfoStream;
        let context = flush_io_context(FlushInfo::new(max_doc, 0));
        let seg_updates = segment_updates(delete_terms);
        let mut state = SegmentWriteState::new(
            &info_stream,
            Arc::clone(&tracking) as Arc<dyn Directory>,
            &segment_info,
            &finished,
            &seg_updates,
            context.as_ref(),
        );
        let sort_map = chain.flush(&mut state).expect("flush");
        assert!(sort_map.is_none(), "these segments carry no index sort");
        let result = IndexingChainFlushResult {
            live_docs: state.live_docs.take(),
            del_count_on_flush: state.del_count_on_flush,
        };
        let mut files: Vec<String> = tracking.get_created_files().into_iter().collect();
        files.sort();
        (files, result, segment_info, tracking)
    }

    // -- Norms -------------------------------------------------------------

    /// A field type that keeps norms; the shared [`field_type`] omits them.
    fn norm_field_type(options: IndexOptions) -> FieldType {
        let field_type = FieldType::new();
        field_type.set_tokenized(true).expect("tokenized");
        field_type.set_omit_norms(false).expect("keep norms");
        field_type
            .set_index_options(options)
            .expect("index options");
        field_type.freeze();
        field_type
    }

    fn scripted_norm_field(
        name: &str,
        options: IndexOptions,
        tokens: Vec<Tok>,
    ) -> Box<dyn IndexableField> {
        let stream: Arc<AtomicRefCell<dyn TokenStream>> =
            Arc::new(AtomicRefCell::new(ScriptedTokenStream::new(tokens)));
        Box::new(
            Field::new_with_token_stream(name.to_string(), stream, norm_field_type(options))
                .expect("token stream field"),
        )
    }

    fn words(count: i32) -> Vec<Tok> {
        (0..count)
            .map(|i| Tok::new(&format!("t{i}"), 1, i * 4, i * 4 + 2))
            .collect()
    }

    /// A doc-values format whose consumer cannot be created.
    #[derive(Debug)]
    struct RefusingDocValuesFormat;

    impl crate::codecs::DocValuesFormat for RefusingDocValuesFormat {
        fn name(&self) -> &str {
            "RefusingDocValues"
        }

        fn fields_consumer<'a>(
            &self,
            _state: &SegmentWriteState<'a>,
        ) -> Result<Box<dyn crate::codecs::doc_values::DocValuesConsumer + 'a>> {
            Err(LuceneError::from(LuceneErrorKind::Other(
                "consumer refused".to_string(),
            )))
        }

        fn fields_producer<'a>(
            &self,
            _state: &crate::codecs::state::SegmentReadState<'a>,
        ) -> Result<Box<dyn crate::codecs::doc_values::DocValuesProducer>> {
            Err(LuceneError::from(LuceneErrorKind::Other(
                "producer refused".to_string(),
            )))
        }
    }

    /// `IndexingChain.writeDocValues` (`IndexingChain.java:439-497`): a
    /// failure inside the `try` leaves through the `finally`, which only
    /// closes the consumer, so the field-infos checks after it are never
    /// reached and the original failure is the one raised.
    #[test]
    fn a_failed_doc_values_consumer_is_reported_over_the_field_infos_check() {
        let codec = ensure_codec();
        let live = LiveIndexWriterConfig::new(Some(Arc::new(StandardAnalyzer::new())));
        live.set_codec(Arc::new(
            crate::codecs::FilterCodec::new("RefusingCodec", Arc::clone(&codec))
                .with_doc_values_format(RefusingDocValuesFormat),
        ));
        let config = Arc::new(live);
        let tracking = Arc::new(TrackingDirectoryWrapper::new(Box::new(
            ByteBuffersDirectory::new(),
        )));
        let directory: Arc<dyn Directory> = Arc::clone(&tracking) as Arc<dyn Directory>;
        let make_info = |max_doc| {
            SegmentInfo::new(
                Arc::clone(&directory),
                Version::LATEST,
                Some(Version::LATEST),
                "_0".to_string(),
                max_doc,
                false,
                false,
                Arc::clone(&codec),
                HashMap::new(),
                [7u8; 16],
                HashMap::new(),
                Default::default(),
            )
            .expect("segment info")
        };
        let indexing_info = make_info(-1);
        let mut chain =
            DefaultIndexingChain::new_for_segment(config, Arc::clone(&tracking), &indexing_info)
                .expect("bind segment");
        let mut field_infos = builder();
        let mut document = Document::new();
        document.add(NumericDocValuesField::new("dv", 7));
        chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect("process document");
        let finished = field_infos.finish().expect("field infos");
        let segment_info = make_info(1);
        let info_stream = NoOutputInfoStream;
        let context = flush_io_context(FlushInfo::new(1, 0));
        let seg_updates = segment_updates(&[]);
        let mut state = SegmentWriteState::new(
            &info_stream,
            Arc::clone(&tracking) as Arc<dyn Directory>,
            &segment_info,
            &finished,
            &seg_updates,
            context.as_ref(),
        );
        let error = chain
            .flush(&mut state)
            .expect_err("the consumer is refused");
        assert_eq!(error.to_string(), "consumer refused");
    }

    /// Flushes `documents` with `config` and reads every norm back out of the
    /// segment the chain wrote, as `(field, doc, value)` in field-number order.
    fn flush_and_read_norms(
        config: Arc<LiveIndexWriterConfig>,
        documents: Vec<Document>,
    ) -> (Vec<String>, Vec<(String, i32, i64)>) {
        let max_doc = documents.len() as i32;
        let codec = ensure_codec();
        let tracking = Arc::new(TrackingDirectoryWrapper::new(Box::new(
            ByteBuffersDirectory::new(),
        )));
        let directory: Arc<dyn Directory> = Arc::clone(&tracking) as Arc<dyn Directory>;
        let make_info = |max_doc| {
            SegmentInfo::new(
                Arc::clone(&directory),
                Version::LATEST,
                Some(Version::LATEST),
                "_0".to_string(),
                max_doc,
                false,
                false,
                Arc::clone(&codec),
                HashMap::new(),
                [7u8; 16],
                HashMap::new(),
                Default::default(),
            )
            .expect("segment info")
        };
        let indexing_info = make_info(-1);
        let mut chain =
            DefaultIndexingChain::new_for_segment(config, Arc::clone(&tracking), &indexing_info)
                .expect("bind segment");
        let mut field_infos = builder();
        for (doc_id, document) in documents.iter().enumerate() {
            chain
                .process_document(doc_id as i32, Some(document), true, &mut field_infos)
                .expect("process document");
        }
        let finished = field_infos.finish().expect("field infos");
        let segment_info = make_info(max_doc);
        let info_stream = NoOutputInfoStream;
        let context = flush_io_context(FlushInfo::new(max_doc, 0));
        let seg_updates = segment_updates(&[]);
        let mut state = SegmentWriteState::new(
            &info_stream,
            Arc::clone(&tracking) as Arc<dyn Directory>,
            &segment_info,
            &finished,
            &seg_updates,
            context.as_ref(),
        );
        chain.flush(&mut state).expect("flush");

        let mut files: Vec<String> = tracking.get_created_files().into_iter().collect();
        files.sort();

        let mut norms = Vec::new();
        if finished.has_norms() {
            let read_state = crate::codecs::state::SegmentReadState::new(
                tracking.clone(),
                &segment_info,
                &finished,
                &*crate::store::DEFAULT_IO_CONTEXT,
            );
            let producer = codec
                .norms_format()
                .norms_producer(&read_state)
                .expect("norms producer");
            producer.check_integrity().expect("integrity");
            for info in finished.iter().filter(|info| info.has_norms()) {
                let mut values = producer.get_norms(info).expect("norms").unwrap();
                loop {
                    let doc = values.next_doc().expect("next doc");
                    if doc == crate::search::NO_MORE_DOCS {
                        break;
                    }
                    norms.push((
                        info.name.clone(),
                        doc,
                        values.long_value().expect("long value"),
                    ));
                }
            }
        }
        (files, norms)
    }

    #[test]
    fn a_stored_only_field_cannot_become_a_field_with_norms_mid_segment() {
        // The norms buffer is created once, when the field is first seen, so a
        // field that arrives stored-only and later asks to be indexed would
        // have none. It cannot: the field infos refuse the schema change first,
        // the document is dropped, and the segment flushes without norms — so
        // `write_norms`' "has norms but no norms buffer" guard stays
        // unreachable through the ordinary path.
        let stored_type = FieldType::new();
        stored_type.set_stored(true).expect("stored");
        stored_type.freeze();

        let mut first = Document::new();
        first.add(Field::new("body", "value".to_string(), stored_type).expect("stored field"));
        let mut second = Document::new();
        second.add_shared(std::sync::Arc::from(scripted_norm_field(
            "body",
            IndexOptions::DOCS_AND_FREQS,
            words(2),
        )));

        let (mut chain, tracking, segment_info) = bound_chain(2);
        let mut field_infos = builder();
        chain
            .process_document(0, Some(&first), true, &mut field_infos)
            .expect("the stored-only document is fine");
        let error = chain
            .process_document(1, Some(&second), true, &mut field_infos)
            .expect_err("the schema change must be refused");
        assert!(
            matches!(&error.kind, LuceneErrorKind::IllegalArgument { message: ref m, .. } if m.contains("index options")),
            "unexpected error: {error:?}"
        );
        assert!(chain.take_aborting_error().is_none());

        let finished = field_infos.finish().expect("field infos");
        assert!(!finished.has_norms());
        let info_stream = NoOutputInfoStream;
        let context = flush_io_context(FlushInfo::new(2, 0));
        let seg_updates = segment_updates(&[]);
        let mut state = SegmentWriteState::new(
            &info_stream,
            Arc::clone(&tracking) as Arc<dyn Directory>,
            &segment_info,
            &finished,
            &seg_updates,
            context.as_ref(),
        );
        chain.flush(&mut state).expect("the segment still flushes");
    }

    #[test]
    fn a_field_with_norms_writes_the_two_norms_files() {
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(scripted_norm_field(
            "body",
            IndexOptions::DOCS_AND_FREQS,
            words(3),
        )));
        let (files, norms) = flush_and_read_norms(config(), vec![document]);
        for extension in ["nvd", "nvm"] {
            assert!(
                files
                    .iter()
                    .any(|name| name.ends_with(&format!(".{extension}"))),
                "the flush must create a .{extension} file, got {files:?}"
            );
        }
        assert_eq!(norms, vec![("body".to_string(), 0, 3)]);
    }

    #[test]
    fn a_field_that_omits_norms_writes_no_norms_files() {
        // `IndexingChain.writeNorms` is guarded by `fieldInfos.hasNorms()`, so a
        // segment where every field omits them writes neither file.
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(scripted_field(
            "body",
            IndexOptions::DOCS_AND_FREQS,
            words(3),
        )));
        let (files, norms) = flush_and_read_norms(config(), vec![document]);
        for extension in ["nvd", "nvm"] {
            assert!(
                !files
                    .iter()
                    .any(|name| name.ends_with(&format!(".{extension}"))),
                "no .{extension} may be created, got {files:?}"
            );
        }
        assert!(norms.is_empty());
    }

    #[test]
    fn each_document_gets_the_norm_the_similarity_computed() {
        let mut documents = Vec::new();
        for doc in 0..6 {
            let mut document = Document::new();
            document.add_shared(std::sync::Arc::from(scripted_norm_field(
                "body",
                IndexOptions::DOCS_AND_FREQS,
                words(1 + doc * 5),
            )));
            documents.push(document);
        }
        let (_, norms) = flush_and_read_norms(config(), documents);
        let expected: Vec<(String, i32, i64)> = (0..6)
            .map(|doc| {
                let mut state =
                    FieldInvertState::new(10, "body".to_string(), IndexOptions::DOCS_AND_FREQS);
                state.set_length(1 + doc * 5);
                (
                    "body".to_string(),
                    doc,
                    crate::search::compute_default_norm(&state, true).expect("norm"),
                )
            })
            .collect();
        assert_eq!(norms, expected);
    }

    #[test]
    fn a_document_that_does_not_carry_the_field_has_no_norm() {
        // Absent is a value the format can express, and it must not be confused
        // with a norm of zero.
        let mut documents = Vec::new();
        for doc in 0..6 {
            let mut document = Document::new();
            if doc % 2 == 0 {
                document.add_shared(std::sync::Arc::from(scripted_norm_field(
                    "body",
                    IndexOptions::DOCS_AND_FREQS,
                    words(1 + doc),
                )));
            }
            // Something must be indexed in every document so the segment keeps
            // its doc ids.
            document.add_shared(std::sync::Arc::from(scripted_norm_field(
                "title",
                IndexOptions::DOCS_AND_FREQS,
                words(2),
            )));
            documents.push(document);
        }
        let (_, norms) = flush_and_read_norms(config(), documents);
        let body: Vec<i32> = norms
            .iter()
            .filter(|(name, _, _)| name == "body")
            .map(|(_, doc, _)| *doc)
            .collect();
        assert_eq!(body, vec![0, 2, 4]);
        let title: Vec<i32> = norms
            .iter()
            .filter(|(name, _, _)| name == "title")
            .map(|(_, doc, _)| *doc)
            .collect();
        assert_eq!(title, vec![0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn a_field_present_with_no_tokens_gets_a_norm_of_zero() {
        // `PerField.finish` short-circuits to zero when `invertState.length` is
        // zero, without asking the similarity — which is why a similarity that
        // answers zero for a *non-empty* field is a bug.
        let mut documents = Vec::new();
        for doc in 0..3 {
            let mut document = Document::new();
            document.add_shared(std::sync::Arc::from(scripted_norm_field(
                "body",
                IndexOptions::DOCS_AND_FREQS,
                if doc == 1 { Vec::new() } else { words(4) },
            )));
            documents.push(document);
        }
        let (_, norms) = flush_and_read_norms(config(), documents);
        assert_eq!(
            norms,
            vec![
                ("body".to_string(), 0, 4),
                ("body".to_string(), 1, 0),
                ("body".to_string(), 2, 4),
            ]
        );
    }

    /// G-004: `FieldInvertState.setAttributeSource` adds the
    /// term-frequency, position-increment and offset attributes to the source
    /// (`FieldInvertState.java:96-113`), `getAttributeSource` returns it
    /// (`FieldInvertState.java:176-179`), and `Similarity.computeNorm` sees
    /// the source of the stream that was inverted.
    #[test]
    fn field_invert_state_caches_the_attributes_once_per_source() {
        use crate::analysis::tokenattributes::{CharTermAttribute, OffsetAttribute};
        let mut state = FieldInvertState::new(10, "f".to_string(), IndexOptions::DOCS);
        assert!(matches!(
            state.attributes().map_err(|e| e.into_kind()),
            Err(LuceneErrorKind::Unchecked {
                class: "java.lang.NullPointerException",
                ..
            })
        ));

        let mut stream_source = crate::util::attribute::AttributeSource::new();
        stream_source
            .add_attribute_interface::<dyn CharTermAttribute>()
            .unwrap();
        state.set_stream_attribute_source(&stream_source).unwrap();
        let first = state.attributes().unwrap().clone();
        // `getAttribute(TermToBytesRefAttribute)` finds the term; there is
        // no `PayloadAttribute`, so Java's field is `null`.
        assert!(first.term.is_some());
        assert!(first.payload.is_none());
        // `addAttribute` put the offset attribute into the stream's own maps.
        assert!(stream_source.has_attribute_interface::<dyn OffsetAttribute>());

        // The same stream again (a reused stream, the next instance of the
        // field): Java's `this.attributeSource != attributeSource` is false,
        // so the cached instances are kept.
        state.set_stream_attribute_source(&stream_source).unwrap();
        let second = state.attributes().unwrap();
        assert!(second.pos_incr.same_instance(&first.pos_incr));
        assert!(second.offset.same_instance(&first.offset));

        // Another stream: the attributes are resolved again, on its source.
        let other = crate::util::attribute::AttributeSource::new();
        state.set_stream_attribute_source(&other).unwrap();
        let third = state.attributes().unwrap();
        assert!(!third.offset.same_instance(&first.offset));
        assert!(third.term.is_none());

        state.set_attribute_source(None).unwrap();
        assert!(state.attributes().is_err());
    }

    #[test]
    fn gap_g004_field_invert_state_exposes_the_attribute_source() {
        use crate::analysis::tokenattributes::{
            OffsetAttribute, PositionIncrementAttribute, TermFrequencyAttribute,
        };
        let mut state = FieldInvertState::new(10, "f".to_string(), IndexOptions::DOCS);
        assert!(state.get_attribute_source().is_none());
        let source = crate::util::attribute::AttributeSource::new();
        assert!(!source.has_attribute_interface::<dyn OffsetAttribute>());
        state.set_attribute_source(Some(source)).unwrap();
        let held = state.get_attribute_source().expect("the source is kept");
        assert!(held.has_attribute_interface::<dyn TermFrequencyAttribute>());
        assert!(held.has_attribute_interface::<dyn PositionIncrementAttribute>());
        assert!(held.has_attribute_interface::<dyn OffsetAttribute>());
        state.set_attribute_source(None).unwrap();
        assert!(state.get_attribute_source().is_none());

        static SEEN: std::sync::Mutex<Vec<bool>> = std::sync::Mutex::new(Vec::new());
        #[derive(Debug)]
        struct SourceReadingSimilarity;
        impl Similarity for SourceReadingSimilarity {
            fn java_class_name(&self) -> &'static str {
                "org.apache.lucene.search.similarities.Similarity"
            }

            fn compute_norm(&self, state: &FieldInvertState) -> Result<i64> {
                let has_term = state
                    .get_attribute_source()
                    .is_some_and(|s| s.has_attribute_interface::<dyn CharTermAttribute>());
                SEEN.lock().unwrap().push(has_term);
                Ok(1)
            }

            fn scorer<'a>(
                &'a self,
                boost: f32,
                _collection_stats: &CollectionStatistics,
                _term_stats: &[TermStatistics],
            ) -> Box<dyn SimScorer + 'a> {
                struct ConstantScorer(f32);
                impl SimScorer for ConstantScorer {
                    fn score(&self, _freq: f32, _norm: i64) -> f32 {
                        self.0
                    }
                }
                Box::new(ConstantScorer(boost))
            }
        }

        let live = LiveIndexWriterConfig::new(Some(Arc::new(StandardAnalyzer::new())));
        live.set_similarity(Arc::new(SourceReadingSimilarity));
        let config = Arc::new(live);
        let codec = ensure_codec();
        let tracking = Arc::new(TrackingDirectoryWrapper::new(Box::new(
            ByteBuffersDirectory::new(),
        )));
        let directory: Arc<dyn Directory> = Arc::clone(&tracking) as Arc<dyn Directory>;
        let info = SegmentInfo::new(
            Arc::clone(&directory),
            Version::LATEST,
            Some(Version::LATEST),
            "_0".to_string(),
            -1,
            false,
            false,
            codec,
            HashMap::new(),
            [7u8; 16],
            HashMap::new(),
            Default::default(),
        )
        .expect("segment info");
        let mut chain = DefaultIndexingChain::new_for_segment(config, Arc::clone(&tracking), &info)
            .expect("bind segment");
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(scripted_norm_field(
            "body",
            IndexOptions::DOCS_AND_FREQS,
            words(3),
        )));
        let mut field_infos = builder();
        chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .unwrap();
        assert_eq!(*SEEN.lock().unwrap(), vec![true]);
    }

    /// rmp #679 owned chain: a similarity that reads the invert state's
    /// attribute source in `computeNorm` sees the same thing through the
    /// owned chain (StandardAnalyzer) as through the shared stream (the same
    /// analyzer behind a wrapper that describes no owned stages): the same
    /// attribute interfaces, and the end-of-stream term, offsets and position
    /// increment, field after field and value after value.
    #[test]
    fn a_non_bm25_similarity_sees_the_same_attribute_source_on_both_paths() {
        use crate::analysis::tokenattributes::{
            OffsetAttribute, PositionIncrementAttribute, TermFrequencyAttribute,
        };
        use crate::analysis::{Analyzer, AnalyzerState, TokenStreamComponents};
        use crate::document::{Store, TextField};

        type Seen = (String, usize, String, i32, i32, i32, bool, i32, i32, i32);
        static SEEN: std::sync::Mutex<Vec<Seen>> = std::sync::Mutex::new(Vec::new());
        #[derive(Debug)]
        struct SourceReadingSimilarity;
        impl Similarity for SourceReadingSimilarity {
            fn java_class_name(&self) -> &'static str {
                "org.apache.lucene.search.similarities.Similarity"
            }

            fn compute_norm(&self, state: &FieldInvertState) -> Result<i64> {
                let source = state.get_attribute_source().expect("a stream was inverted");
                let term = source
                    .get_attribute_interface::<dyn CharTermAttribute>()
                    .expect("term attribute");
                let text: String = term.term_string();
                drop(term);
                let offset = source
                    .get_attribute_interface::<dyn OffsetAttribute>()
                    .expect("offset attribute");
                let (so, eo) = (offset.start_offset(), offset.end_offset());
                drop(offset);
                let pi = source
                    .get_attribute_interface::<dyn PositionIncrementAttribute>()
                    .expect("position increment attribute")
                    .get_position_increment();
                SEEN.lock().unwrap().push((
                    state.name().to_string(),
                    source.attribute_classes().count(),
                    text,
                    so,
                    eo,
                    pi,
                    source.has_attribute_interface::<dyn TermFrequencyAttribute>(),
                    state.length(),
                    state.position(),
                    state.offset(),
                ));
                Ok(1)
            }

            fn scorer<'a>(
                &'a self,
                boost: f32,
                _collection_stats: &CollectionStatistics,
                _term_stats: &[TermStatistics],
            ) -> Box<dyn SimScorer + 'a> {
                struct ConstantScorer(f32);
                impl SimScorer for ConstantScorer {
                    fn score(&self, _freq: f32, _norm: i64) -> f32 {
                        self.0
                    }
                }
                Box::new(ConstantScorer(boost))
            }
        }

        /// StandardAnalyzer without owned stages: the shared stream.
        #[derive(Debug)]
        struct SharedOnly(StandardAnalyzer, AnalyzerState);
        impl Analyzer for SharedOnly {
            fn analyzer_state(&self) -> &AnalyzerState {
                &self.1
            }
            fn java_class_name(&self) -> &'static str {
                "org.apache.lucene.analysis.standard.StandardAnalyzer"
            }
            fn create_components(&self, field_name: Option<&str>) -> Result<TokenStreamComponents> {
                self.0.create_components(field_name)
            }
        }

        let run = |analyzer: Arc<dyn Analyzer>| -> Vec<Seen> {
            SEEN.lock().unwrap().clear();
            let live = LiveIndexWriterConfig::new(Some(analyzer));
            live.set_similarity(Arc::new(SourceReadingSimilarity));
            let config = Arc::new(live);
            let codec = ensure_codec();
            let tracking = Arc::new(TrackingDirectoryWrapper::new(Box::new(
                ByteBuffersDirectory::new(),
            )));
            let directory: Arc<dyn Directory> = Arc::clone(&tracking) as Arc<dyn Directory>;
            let info = SegmentInfo::new(
                Arc::clone(&directory),
                Version::LATEST,
                Some(Version::LATEST),
                "_0".to_string(),
                -1,
                false,
                false,
                codec,
                HashMap::new(),
                [7u8; 16],
                HashMap::new(),
                Default::default(),
            )
            .expect("segment info");
            let mut chain =
                DefaultIndexingChain::new_for_segment(config, Arc::clone(&tracking), &info)
                    .expect("bind segment");
            let mut field_infos = builder();
            let docs = [
                vec![
                    ("body", "The quick brown fox, jumps!"),
                    ("title", "Hello World"),
                ],
                vec![
                    ("body", "a"),
                    ("body", "second value of body"),
                    ("title", ""),
                ],
                vec![("title", "   trailing spaces   ")],
            ];
            for (doc_id, fields) in docs.iter().enumerate() {
                let mut document = Document::new();
                for (name, text) in fields {
                    document.add(
                        TextField::new(*name, text.to_string(), Store::NO).expect("text field"),
                    );
                }
                chain
                    .process_document(doc_id as i32, Some(&document), true, &mut field_infos)
                    .unwrap();
            }
            std::mem::take(&mut *SEEN.lock().unwrap())
        };
        let owned = run(Arc::new(StandardAnalyzer::new()));
        let shared = run(Arc::new(SharedOnly(
            StandardAnalyzer::new(),
            AnalyzerState::new(Box::new(crate::analysis::GlobalReuseStrategy)),
        )));
        assert!(!owned.is_empty());
        assert_eq!(owned, shared);
    }

    /// rmp #679 owned chain, mixed use: one analyzer inverts string values
    /// through the owned chain and reader values through the shared stream,
    /// in the same document and across documents. Lucene's single components
    /// instance (GlobalReuseStrategy) holds one attribute source, so a
    /// similarity reading it in `computeNorm` (after every field of the
    /// document) sees the last inverted value's state for every field; the
    /// owned chain must work in that same source.
    #[test]
    fn mixed_string_and_reader_fields_share_one_attribute_source_on_both_paths() {
        use crate::analysis::tokenattributes::{
            OffsetAttribute, PositionIncrementAttribute, TermFrequencyAttribute,
        };
        use crate::analysis::{Analyzer, AnalyzerState, TokenStreamComponents};
        use crate::document::{Store, TextField};

        type Seen = (String, usize, String, i32, i32, i32, bool, i32, i32, i32);
        static SEEN: std::sync::Mutex<Vec<Seen>> = std::sync::Mutex::new(Vec::new());
        #[derive(Debug)]
        struct SourceReadingSimilarity;
        impl Similarity for SourceReadingSimilarity {
            fn java_class_name(&self) -> &'static str {
                "org.apache.lucene.search.similarities.Similarity"
            }

            fn compute_norm(&self, state: &FieldInvertState) -> Result<i64> {
                let source = state.get_attribute_source().expect("a stream was inverted");
                let term = source
                    .get_attribute_interface::<dyn CharTermAttribute>()
                    .expect("term attribute");
                let text: String = term.term_string();
                drop(term);
                let offset = source
                    .get_attribute_interface::<dyn OffsetAttribute>()
                    .expect("offset attribute");
                let (so, eo) = (offset.start_offset(), offset.end_offset());
                drop(offset);
                let pi = source
                    .get_attribute_interface::<dyn PositionIncrementAttribute>()
                    .expect("position increment attribute")
                    .get_position_increment();
                SEEN.lock().unwrap().push((
                    state.name().to_string(),
                    source.attribute_classes().count(),
                    text,
                    so,
                    eo,
                    pi,
                    source.has_attribute_interface::<dyn TermFrequencyAttribute>(),
                    state.length(),
                    state.position(),
                    state.offset(),
                ));
                Ok(1)
            }

            fn scorer<'a>(
                &'a self,
                boost: f32,
                _collection_stats: &CollectionStatistics,
                _term_stats: &[TermStatistics],
            ) -> Box<dyn SimScorer + 'a> {
                struct ConstantScorer(f32);
                impl SimScorer for ConstantScorer {
                    fn score(&self, _freq: f32, _norm: i64) -> f32 {
                        self.0
                    }
                }
                Box::new(ConstantScorer(boost))
            }
        }

        /// StandardAnalyzer without owned stages: the shared stream.
        #[derive(Debug)]
        struct SharedOnly(StandardAnalyzer, AnalyzerState);
        impl Analyzer for SharedOnly {
            fn analyzer_state(&self) -> &AnalyzerState {
                &self.1
            }
            fn java_class_name(&self) -> &'static str {
                "org.apache.lucene.analysis.standard.StandardAnalyzer"
            }
            fn create_components(&self, field_name: Option<&str>) -> Result<TokenStreamComponents> {
                self.0.create_components(field_name)
            }
        }

        let run = |analyzer: Arc<dyn Analyzer>| -> Vec<Seen> {
            SEEN.lock().unwrap().clear();
            let live = LiveIndexWriterConfig::new(Some(analyzer));
            live.set_similarity(Arc::new(SourceReadingSimilarity));
            let config = Arc::new(live);
            let codec = ensure_codec();
            let tracking = Arc::new(TrackingDirectoryWrapper::new(Box::new(
                ByteBuffersDirectory::new(),
            )));
            let directory: Arc<dyn Directory> = Arc::clone(&tracking) as Arc<dyn Directory>;
            let info = SegmentInfo::new(
                Arc::clone(&directory),
                Version::LATEST,
                Some(Version::LATEST),
                "_0".to_string(),
                -1,
                false,
                false,
                codec,
                HashMap::new(),
                [7u8; 16],
                HashMap::new(),
                Default::default(),
            )
            .expect("segment info");
            let mut chain =
                DefaultIndexingChain::new_for_segment(config, Arc::clone(&tracking), &info)
                    .expect("bind segment");
            let mut field_infos = builder();
            enum Value {
                Text(&'static str),
                Reader(&'static str),
            }
            let docs = [
                vec![
                    ("body", Value::Text("The quick brown fox, jumps!")),
                    ("rdr", Value::Reader("read from a reader")),
                    ("title", Value::Text("Hello World")),
                ],
                vec![
                    ("rdr", Value::Reader("only the reader")),
                    ("body", Value::Text("a b")),
                ],
                vec![("body", Value::Text("text after"))],
                vec![
                    ("rdr", Value::Reader("first")),
                    ("rdr", Value::Reader("second value, longer")),
                    ("title", Value::Text("t")),
                ],
            ];
            for (doc_id, fields) in docs.iter().enumerate() {
                let mut document = Document::new();
                for (name, value) in fields {
                    match value {
                        Value::Text(text) => document.add(
                            TextField::new(*name, text.to_string(), Store::NO).expect("text field"),
                        ),
                        Value::Reader(text) => document.add(
                            TextField::new_with_reader(
                                *name,
                                Box::new(crate::analysis::StringCharReader::new(*text)),
                            )
                            .expect("reader field"),
                        ),
                    }
                }
                chain
                    .process_document(doc_id as i32, Some(&document), true, &mut field_infos)
                    .unwrap();
            }
            std::mem::take(&mut *SEEN.lock().unwrap())
        };
        let owned = run(Arc::new(StandardAnalyzer::new()));
        let shared = run(Arc::new(SharedOnly(
            StandardAnalyzer::new(),
            AnalyzerState::new(Box::new(crate::analysis::GlobalReuseStrategy)),
        )));
        assert!(!owned.is_empty());
        assert_eq!(owned, shared);
    }

    #[test]
    fn a_similarity_that_answers_zero_for_a_non_empty_field_is_rejected() {
        #[derive(Debug)]
        struct ZeroSimilarity;
        impl Similarity for ZeroSimilarity {
            fn java_class_name(&self) -> &'static str {
                "org.apache.lucene.search.similarities.Similarity"
            }

            fn compute_norm(&self, _state: &FieldInvertState) -> Result<i64> {
                Ok(0)
            }

            fn scorer<'a>(
                &'a self,
                boost: f32,
                _collection_stats: &CollectionStatistics,
                _term_stats: &[TermStatistics],
            ) -> Box<dyn SimScorer + 'a> {
                // Java declares `scorer` abstract, so a `Similarity` double has
                // to answer it too. This fixture only exercises `computeNorm`.
                struct ConstantScorer(f32);
                impl SimScorer for ConstantScorer {
                    fn score(&self, _freq: f32, _norm: i64) -> f32 {
                        self.0
                    }
                }
                Box::new(ConstantScorer(boost))
            }
        }

        let live = LiveIndexWriterConfig::new(Some(Arc::new(StandardAnalyzer::new())));
        live.set_similarity(Arc::new(ZeroSimilarity));
        ensure_codec();
        let config = Arc::new(live);

        let (mut chain, _, _) = {
            let codec = ensure_codec();
            let tracking = Arc::new(TrackingDirectoryWrapper::new(Box::new(
                ByteBuffersDirectory::new(),
            )));
            let directory: Arc<dyn Directory> = Arc::clone(&tracking) as Arc<dyn Directory>;
            let info = SegmentInfo::new(
                Arc::clone(&directory),
                Version::LATEST,
                Some(Version::LATEST),
                "_0".to_string(),
                -1,
                false,
                false,
                codec,
                HashMap::new(),
                [7u8; 16],
                HashMap::new(),
                Default::default(),
            )
            .expect("segment info");
            let chain = DefaultIndexingChain::new_for_segment(config, Arc::clone(&tracking), &info)
                .expect("bind segment");
            (chain, tracking, info)
        };

        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(scripted_norm_field(
            "body",
            IndexOptions::DOCS_AND_FREQS,
            words(3),
        )));
        let mut field_infos = builder();
        let error = chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect_err("a zero norm for a non-empty field must be refused");
        assert!(
            matches!(&error.kind, LuceneErrorKind::IllegalState { message: ref m, .. } if m.contains("return 0 for non-empty field")),
            "unexpected error: {error:?}"
        );
        // The failure is document-level, not a reason to throw the segment away.
        assert!(chain.take_aborting_error().is_none());
    }

    #[test]
    fn overlap_tokens_are_discounted_from_the_norm() {
        // Two tokens per position: the default `discountOverlaps` subtracts the
        // ones whose position increment is zero.
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(scripted_norm_field(
            "body",
            IndexOptions::DOCS_AND_FREQS,
            vec![
                Tok::new("a", 1, 0, 1),
                Tok::new("syn", 0, 0, 1),
                Tok::new("b", 1, 2, 3),
                Tok::new("syn2", 0, 2, 3),
            ],
        )));
        let (_, norms) = flush_and_read_norms(config(), vec![document]);
        assert_eq!(norms, vec![("body".to_string(), 0, 2)]);

        let live = LiveIndexWriterConfig::new(Some(Arc::new(StandardAnalyzer::new())));
        live.set_similarity(Arc::new(
            crate::search::BM25Similarity::with_discount_overlaps(false),
        ));
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(scripted_norm_field(
            "body",
            IndexOptions::DOCS_AND_FREQS,
            vec![
                Tok::new("a", 1, 0, 1),
                Tok::new("syn", 0, 0, 1),
                Tok::new("b", 1, 2, 3),
                Tok::new("syn2", 0, 2, 3),
            ],
        )));
        let (_, norms) = flush_and_read_norms(Arc::new(live), vec![document]);
        assert_eq!(norms, vec![("body".to_string(), 0, 4)]);
    }

    #[test]
    fn a_multi_valued_field_norms_the_sum_of_its_values() {
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(scripted_norm_field(
            "body",
            IndexOptions::DOCS_AND_FREQS,
            words(3),
        )));
        document.add_shared(std::sync::Arc::from(scripted_norm_field(
            "body",
            IndexOptions::DOCS_AND_FREQS,
            words(4),
        )));
        let (_, norms) = flush_and_read_norms(config(), vec![document]);
        // One norm for the document, not one per value, and it counts every
        // token of both values.
        assert_eq!(norms, vec![("body".to_string(), 0, 7)]);
    }

    #[test]
    fn a_docs_only_field_norms_its_unique_term_count() {
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(scripted_norm_field(
            "body",
            IndexOptions::DOCS,
            vec![
                Tok::new("a", 1, 0, 1),
                Tok::new("a", 1, 2, 3),
                Tok::new("b", 1, 4, 5),
                Tok::new("a", 1, 6, 7),
            ],
        )));
        let (_, norms) = flush_and_read_norms(config(), vec![document]);
        // Four tokens, two distinct terms.
        assert_eq!(norms, vec![("body".to_string(), 0, 2)]);
    }

    #[test]
    fn norms_are_written_in_field_number_order() {
        // `IndexingChain.writeNorms` iterates the field infos, which
        // `FieldInfos` orders by field number, and the `.nvm` entries follow
        // that order. The names here are deliberately not in lexical order, so
        // a writer or reader that sorted by name instead would disagree.
        let mut document = Document::new();
        for name in ["zeta", "alpha", "mu"] {
            document.add_shared(std::sync::Arc::from(scripted_norm_field(
                name,
                IndexOptions::DOCS_AND_FREQS,
                words(2),
            )));
        }
        let (_, norms) = flush_and_read_norms(config(), vec![document]);
        let names: Vec<&str> = norms.iter().map(|(name, _, _)| name.as_str()).collect();
        // Field numbers are assigned in first-seen order, so this is 0, 1, 2 —
        // and emphatically not "alpha", "mu", "zeta".
        assert_eq!(names, vec!["zeta", "alpha", "mu"]);
    }

    #[test]
    fn the_norms_buffers_are_reported_to_the_shared_ram_counter() {
        let (mut chain, _, _) = bound_chain(1);
        let empty = chain.ram_bytes_used();
        let mut field_infos = builder();
        for doc in 0..200 {
            let mut document = Document::new();
            document.add_shared(std::sync::Arc::from(scripted_norm_field(
                "body",
                IndexOptions::DOCS_AND_FREQS,
                words(2),
            )));
            chain
                .process_document(doc, Some(&document), true, &mut field_infos)
                .expect("process document");
        }
        assert!(
            chain.ram_bytes_used() > empty,
            "two hundred buffered norms must be reported"
        );
    }

    #[test]
    fn flushing_writes_the_postings_files_of_the_segment() {
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(scripted_field(
            "body",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
            vec![Tok::new("alpha", 1, 0, 5), Tok::new("beta", 1, 6, 10)],
        )));
        let (files, _) = flush_documents(vec![document], &[]);
        for extension in ["doc", "pos", "tim", "tip", "tmd"] {
            assert!(
                files
                    .iter()
                    .any(|name| name.ends_with(&format!(".{extension}"))),
                "the flush must create a .{extension} file, got {files:?}"
            );
        }
    }

    #[test]
    fn flushing_a_segment_without_postings_writes_only_the_stored_fields() {
        let stored_type = FieldType::new();
        stored_type.set_stored(true).expect("stored");
        stored_type.freeze();
        let mut document = Document::new();
        document.add(Field::new("meta", "value".to_string(), stored_type).expect("stored field"));
        let (files, result) = flush_documents(vec![document], &[]);
        let mut extensions: Vec<String> = files
            .iter()
            .filter_map(|name| name.rsplit_once('.').map(|(_, ext)| ext.to_string()))
            .collect();
        extensions.sort();
        // The `.fnm` is unconditional: `IndexingChain.flush` writes the field
        // infos on its way out whatever the fields hold
        // (`IndexingChain.java:377-387`), and without it no reader could open
        // the segment. Everything else here is postings, and there are none.
        assert_eq!(
            extensions,
            vec![
                "fdm".to_string(),
                "fdt".to_string(),
                "fdx".to_string(),
                "fnm".to_string()
            ],
            "a stored-only document produces the stored-fields files, the field infos and no postings: {files:?}"
        );
        assert_eq!(result.del_count_on_flush, 0);
        assert!(result.live_docs.is_none());
    }

    #[test]
    fn flushing_applies_the_segment_private_delete_terms() {
        let mut documents = Vec::new();
        for index in 0..4 {
            let mut document = Document::new();
            document.add_shared(std::sync::Arc::from(scripted_field(
                "body",
                IndexOptions::DOCS,
                vec![Tok::new("alpha", 1, 0, 5)],
            )));
            document.add_shared(std::sync::Arc::from(scripted_field(
                "id",
                IndexOptions::DOCS,
                vec![Tok::new(&format!("id{index}"), 1, 0, 3)],
            )));
            documents.push(document);
        }
        let deletes = vec![TermDelete {
            term: Term::new("body", BytesRef::new(b"alpha".to_vec())),
            doc_id_upto: 2,
        }];
        let (_, result) = flush_documents(documents, &deletes);
        assert_eq!(
            result.del_count_on_flush, 2,
            "docs 0 and 1 are below docIDUpto"
        );
        let live_docs = result.live_docs.expect("live docs");
        assert!(!live_docs.get(0) && !live_docs.get(1));
        assert!(live_docs.get(2) && live_docs.get(3));
    }

    // -- Stored fields ------------------------------------------------------

    /// Builds a stored-and-indexed text field.
    fn stored_text_field(name: &str, value: &str) -> Box<dyn crate::index::IndexableField> {
        Box::new(
            TextField::new(name.to_string(), value.to_string(), Store::YES).expect("text field"),
        )
    }

    /// Reads every document of the flushed segment back as a `Document`.
    fn read_back(
        segment_info: &SegmentInfo,
        directory: &Arc<TrackingDirectoryWrapper>,
        field_infos: &crate::index::FieldInfos,
    ) -> Vec<Vec<(String, String)>> {
        let directory = Arc::clone(directory) as Arc<dyn Directory>;
        let reader = ensure_codec()
            .stored_fields_format()
            .fields_reader(
                &directory,
                segment_info,
                field_infos,
                &*crate::store::DEFAULT_IO_CONTEXT,
            )
            .expect("stored fields reader");
        (0..segment_info.max_doc().expect("max doc"))
            .map(|doc_id| {
                let mut visitor = crate::document::DocumentStoredFieldVisitor::new();
                reader.document(doc_id, &mut visitor).expect("document");
                visitor
                    .into_document()
                    .into_fields()
                    .iter()
                    .map(|field| {
                        (
                            field.name().to_string(),
                            field
                                .string_value()
                                .or_else(|| field.numeric_value().map(|v| v.to_string()))
                                .unwrap_or_else(|| {
                                    format!("{:?}", field.binary_value().expect("a value"))
                                }),
                        )
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn stored_fields_written_by_the_chain_come_back_from_the_segment() {
        let mut documents = Vec::new();
        for index in 0..3 {
            let mut document = Document::new();
            document.add_shared(std::sync::Arc::from(stored_text_field(
                "title",
                &format!("title {index}"),
            )));
            document.add(IntField::new("num", index, Store::YES));
            document.add(
                StoredField::new_bytes("blob", BytesRef::new(vec![index as u8, 0xFF]))
                    .expect("stored bytes"),
            );
            documents.push(document);
        }

        let max_doc = documents.len() as i32;
        let (mut chain, tracking, segment_info) = bound_chain(max_doc);
        let mut field_infos = builder();
        for (doc_id, document) in documents.iter().enumerate() {
            chain
                .process_document(doc_id as i32, Some(document), true, &mut field_infos)
                .expect("process document");
        }
        let finished = field_infos.finish().expect("field infos");
        let info_stream = NoOutputInfoStream;
        let context = flush_io_context(FlushInfo::new(max_doc, 0));
        let seg_updates = segment_updates(&[]);
        let mut state = SegmentWriteState::new(
            &info_stream,
            Arc::clone(&tracking) as Arc<dyn Directory>,
            &segment_info,
            &finished,
            &seg_updates,
            context.as_ref(),
        );
        chain.flush(&mut state).expect("flush");

        let documents = read_back(&segment_info, &tracking, &finished);
        assert_eq!(
            documents,
            vec![
                vec![
                    ("title".to_string(), "title 0".to_string()),
                    ("num".to_string(), "0".to_string()),
                    (
                        "blob".to_string(),
                        format!("{:?}", BytesRef::new(vec![0, 0xFF]))
                    ),
                ],
                vec![
                    ("title".to_string(), "title 1".to_string()),
                    ("num".to_string(), "1".to_string()),
                    (
                        "blob".to_string(),
                        format!("{:?}", BytesRef::new(vec![1, 0xFF]))
                    ),
                ],
                vec![
                    ("title".to_string(), "title 2".to_string()),
                    ("num".to_string(), "2".to_string()),
                    (
                        "blob".to_string(),
                        format!("{:?}", BytesRef::new(vec![2, 0xFF]))
                    ),
                ],
            ],
            "the stored values must come back in the order the document declared them"
        );
    }

    #[test]
    fn a_document_that_stores_nothing_keeps_its_doc_id() {
        let mut documents = Vec::new();
        for index in 0..4 {
            let mut document = Document::new();
            if index % 2 == 0 {
                document.add_shared(std::sync::Arc::from(stored_text_field(
                    "title",
                    &format!("doc {index}"),
                )));
            } else {
                // Indexed but not stored: the frame must still be written.
                document.add_shared(std::sync::Arc::from(scripted_field(
                    "body",
                    IndexOptions::DOCS,
                    vec![Tok::new("alpha", 1, 0, 5)],
                )));
            }
            documents.push(document);
        }
        let max_doc = documents.len() as i32;
        let (mut chain, tracking, segment_info) = bound_chain(max_doc);
        let mut field_infos = builder();
        for (doc_id, document) in documents.iter().enumerate() {
            chain
                .process_document(doc_id as i32, Some(document), true, &mut field_infos)
                .expect("process document");
        }
        let finished = field_infos.finish().expect("field infos");
        let info_stream = NoOutputInfoStream;
        let context = flush_io_context(FlushInfo::new(max_doc, 0));
        let seg_updates = segment_updates(&[]);
        let mut state = SegmentWriteState::new(
            &info_stream,
            Arc::clone(&tracking) as Arc<dyn Directory>,
            &segment_info,
            &finished,
            &seg_updates,
            context.as_ref(),
        );
        chain.flush(&mut state).expect("flush");

        assert_eq!(
            read_back(&segment_info, &tracking, &finished),
            vec![
                vec![("title".to_string(), "doc 0".to_string())],
                Vec::new(),
                vec![("title".to_string(), "doc 2".to_string())],
                Vec::new(),
            ]
        );
    }

    #[test]
    fn a_flush_writes_the_stored_field_files_even_when_nothing_was_stored() {
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(scripted_field(
            "body",
            IndexOptions::DOCS,
            vec![Tok::new("alpha", 1, 0, 5)],
        )));
        let (files, _) = flush_documents(vec![document], &[]);
        for extension in ["fdt", "fdx", "fdm"] {
            assert!(
                files
                    .iter()
                    .any(|name| name.ends_with(&format!(".{extension}"))),
                "Lucene frames every document, so a segment always has a .{extension}: {files:?}"
            );
        }
    }

    #[test]
    fn the_stored_field_files_are_released_on_abort() {
        let (mut chain, _tracking, _info) = bound_chain(1);
        let mut field_infos = builder();
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(stored_text_field("title", "doomed")));
        chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect("process document");
        assert!(
            chain.stored_fields_consumer().expect("bound").has_writer(),
            "indexing a document opens the stored-fields writer"
        );
        chain.abort().unwrap();
        assert!(
            !chain.stored_fields_consumer().expect("bound").has_writer(),
            "abort must release the stored-fields writer"
        );
    }

    #[test]
    fn binding_a_second_segment_is_rejected() {
        let (mut chain, tracking, info) = bound_chain(1);
        let error = IndexingChain::bind_segment(&mut chain, tracking, &info)
            .expect_err("a chain writes exactly one segment");
        assert!(
            matches!(&error.kind, LuceneErrorKind::IllegalState { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn an_unbound_chain_refuses_to_drop_a_stored_field() {
        let mut chain = DefaultIndexingChain::new(config());
        let mut field_infos = builder();
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(stored_text_field("title", "value")));
        let error = chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect_err("silently dropping stored data would corrupt the segment");
        assert!(
            matches!(&error.kind, LuceneErrorKind::IllegalState { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn aborting_releases_every_accounted_byte() {
        let mut chain = DefaultIndexingChain::new(config());
        let mut field_infos = builder();
        for doc_id in 0..20 {
            let mut document = Document::new();
            document.add_shared(std::sync::Arc::from(scripted_field(
                "body",
                IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
                vec![Tok::new(&format!("term{doc_id}"), 1, 0, 5)],
            )));
            chain
                .process_document(doc_id, Some(&document), true, &mut field_infos)
                .expect("process document");
        }
        assert!(chain.ram_bytes_used() > 0);
        chain.abort().unwrap();
        assert_eq!(chain.ram_bytes_used(), 0);
        assert!(chain.field_invert_state("body").is_none());
    }

    // -- Term vectors ------------------------------------------------------

    /// Builds a frozen field type that indexes and, optionally, stores term
    /// vectors with the requested extras.
    fn tv_field_type(
        options: IndexOptions,
        vectors: bool,
        positions: bool,
        offsets: bool,
        payloads: bool,
    ) -> FieldType {
        let field_type = FieldType::new();
        field_type.set_tokenized(true).expect("tokenized");
        field_type.set_omit_norms(true).expect("omit norms");
        field_type
            .set_index_options(options)
            .expect("index options");
        field_type
            .set_store_term_vectors(vectors)
            .expect("store term vectors");
        field_type
            .set_store_term_vector_positions(positions)
            .expect("store term vector positions");
        field_type
            .set_store_term_vector_offsets(offsets)
            .expect("store term vector offsets");
        field_type
            .set_store_term_vector_payloads(payloads)
            .expect("store term vector payloads");
        field_type.freeze();
        field_type
    }

    fn tv_field(
        name: &str,
        options: IndexOptions,
        vectors: bool,
        positions: bool,
        offsets: bool,
        payloads: bool,
        tokens: Vec<Tok>,
    ) -> Box<dyn IndexableField> {
        let stream: Arc<AtomicRefCell<dyn TokenStream>> =
            Arc::new(AtomicRefCell::new(ScriptedTokenStream::new(tokens)));
        Box::new(
            Field::new_with_token_stream(
                name.to_string(),
                stream,
                tv_field_type(options, vectors, positions, offsets, payloads),
            )
            .expect("token stream field"),
        )
    }

    /// One field of one document's term vector, decoded from the segment.
    #[derive(Debug, PartialEq, Eq)]
    struct VectorField {
        name: String,
        has_positions: bool,
        has_offsets: bool,
        has_payloads: bool,
        terms: Vec<VectorTerm>,
    }

    /// One term of one field of one document's term vector.
    #[derive(Debug, PartialEq, Eq)]
    struct VectorTerm {
        term: String,
        freq: i32,
        positions: Vec<i32>,
        offsets: Vec<(i32, i32)>,
        payloads: Vec<Option<Vec<u8>>>,
    }

    /// Decodes every term vector of `doc_id`, or `None` when the document has
    /// none.
    fn read_vectors(
        reader: &dyn crate::codecs::term_vectors::TermVectorsReader,
        doc_id: i32,
    ) -> Option<Vec<VectorField>> {
        let fields = reader.get(doc_id).expect("term vectors")?;
        let mut decoded = Vec::new();
        for name in fields.iterator() {
            let terms = fields
                .terms(&name)
                .expect("terms")
                .expect("the iterator only yields present fields");
            let has_positions = terms.has_positions();
            let has_offsets = terms.has_offsets();
            let has_payloads = terms.has_payloads();
            let mut iterator = terms.iterator().expect("terms enum");
            let mut decoded_terms = Vec::new();
            while let Some(term) = iterator.next().expect("next term") {
                let text = String::from_utf8(term.slice().to_vec()).expect("utf-8 term");
                let mut postings = iterator
                    .postings(None, crate::index::POSTINGS_ENUM_ALL)
                    .expect("postings")
                    .unwrap();
                assert_eq!(postings.next_doc().expect("next doc"), 0);
                let freq = postings.freq().expect("freq");
                let mut positions = Vec::new();
                let mut offsets = Vec::new();
                let mut payloads = Vec::new();
                if has_positions || has_offsets {
                    for _ in 0..freq {
                        let position = postings.next_position().expect("next position");
                        if has_positions {
                            positions.push(position);
                        }
                        if has_offsets {
                            offsets.push((postings.start_offset(), postings.end_offset()));
                        }
                        if has_payloads {
                            payloads
                                .push(postings.get_payload().expect("payload").map(<[u8]>::to_vec));
                        }
                    }
                }
                decoded_terms.push(VectorTerm {
                    term: text,
                    freq,
                    positions,
                    offsets,
                    payloads,
                });
            }
            decoded.push(VectorField {
                name,
                has_positions,
                has_offsets,
                has_payloads,
                terms: decoded_terms,
            });
        }
        Some(decoded)
    }

    /// Regression (rmp #351): `IndexingChain.flush` opens the norms producer
    /// before `termsHash.flush` finishes the term vectors
    /// (`IndexingChain.java:361-370`, `TermsHash.java:63-69`), so the norms
    /// metadata is read back, and its input closed, before the term-vectors
    /// files are closed; the order of the file operations is what
    /// `MockDirectoryWrapper`'s random draws follow.
    #[test]
    fn flush_opens_the_norms_before_it_finishes_the_term_vectors() {
        let codec = ensure_codec();
        let (inner, _closes, log) = crate::codecs::tests::tracking_directory();
        let tracking = Arc::new(TrackingDirectoryWrapper::new(Box::new(
            crate::index::documents_writer::SharedDirectory(inner),
        )));
        let directory: Arc<dyn Directory> = Arc::clone(&tracking) as Arc<dyn Directory>;
        let make_info = |max_doc| {
            SegmentInfo::new(
                Arc::clone(&directory),
                Version::LATEST,
                Some(Version::LATEST),
                "_0".to_string(),
                max_doc,
                false,
                false,
                Arc::clone(&codec),
                HashMap::new(),
                [7u8; 16],
                HashMap::new(),
                Default::default(),
            )
            .expect("segment info")
        };
        let mut chain =
            DefaultIndexingChain::new_for_segment(config(), Arc::clone(&tracking), &make_info(-1))
                .expect("bind segment");
        let field_type = FieldType::new();
        field_type.set_tokenized(true).expect("tokenized");
        field_type.set_omit_norms(false).expect("keep norms");
        field_type
            .set_index_options(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS)
            .expect("index options");
        field_type
            .set_store_term_vectors(true)
            .expect("store term vectors");
        field_type.freeze();
        let mut field_infos = builder();
        for doc_id in 0..2 {
            let stream: Arc<AtomicRefCell<dyn TokenStream>> =
                Arc::new(AtomicRefCell::new(ScriptedTokenStream::new(vec![
                    Tok::new("a", 1, 0, 1),
                    Tok::new("b", 1, 2, 3),
                ])));
            let mut document = Document::new();
            document.add(
                Field::new_with_token_stream("f", stream, field_type.clone())
                    .expect("token stream field"),
            );
            chain
                .process_document(doc_id, Some(&document), true, &mut field_infos)
                .expect("process document");
        }
        let finished = field_infos.finish().expect("field infos");
        let segment_info = make_info(2);
        let info_stream = NoOutputInfoStream;
        let context = flush_io_context(FlushInfo::new(2, 0));
        let seg_updates = segment_updates(&[]);
        let mut state = SegmentWriteState::new(
            &info_stream,
            Arc::clone(&tracking) as Arc<dyn Directory>,
            &segment_info,
            &finished,
            &seg_updates,
            context.as_ref(),
        );
        chain.flush(&mut state).expect("flush");

        let closed = log.closed();
        let norms_meta_read = closed
            .iter()
            .rposition(|name| name == "_0.nvm")
            .expect("norms metadata closed");
        let vectors_closed = closed
            .iter()
            .position(|name| name == "_0.tvd")
            .expect("term vectors closed");
        assert!(norms_meta_read < vectors_closed, "{closed:?}");
    }

    /// Indexes `documents`, flushes them, and returns the decoded term vectors
    /// of every document alongside the files the flush created.
    fn flush_and_read_vectors(
        documents: Vec<Document>,
    ) -> (Vec<String>, Vec<Option<Vec<VectorField>>>) {
        let max_doc = documents.len() as i32;
        let (mut chain, tracking, segment_info) = bound_chain(max_doc);
        let mut field_infos = builder();
        for (doc_id, document) in documents.iter().enumerate() {
            chain
                .process_document(doc_id as i32, Some(document), true, &mut field_infos)
                .expect("process document");
        }
        let finished = field_infos.finish().expect("field infos");

        let info_stream = NoOutputInfoStream;
        let context = flush_io_context(FlushInfo::new(max_doc, 0));
        let seg_updates = segment_updates(&[]);
        let mut state = SegmentWriteState::new(
            &info_stream,
            Arc::clone(&tracking) as Arc<dyn Directory>,
            &segment_info,
            &finished,
            &seg_updates,
            context.as_ref(),
        );
        chain.flush(&mut state).expect("flush");

        let mut files: Vec<String> = tracking.get_created_files().into_iter().collect();
        files.sort();

        let vectors = if files.iter().any(|name| name.ends_with(".tvd")) {
            let codec = ensure_codec();
            let reader = codec
                .term_vectors_format()
                .vectors_reader(
                    tracking.as_ref(),
                    &segment_info,
                    &finished,
                    &*crate::store::DEFAULT_IO_CONTEXT,
                )
                .expect("term vectors reader");
            (0..max_doc)
                .map(|doc_id| read_vectors(reader.as_ref(), doc_id))
                .collect()
        } else {
            (0..max_doc).map(|_| None).collect()
        };
        (files, vectors)
    }

    #[test]
    fn a_segment_without_vector_fields_writes_no_term_vector_file() {
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(scripted_field(
            "body",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
            vec![Tok::new("alpha", 1, 0, 5)],
        )));
        let (files, vectors) = flush_and_read_vectors(vec![document]);
        for extension in ["tvd", "tvx", "tvm"] {
            assert!(
                !files.iter().any(|name| name.ends_with(extension)),
                "no field asked for term vectors, yet {files:?} carries .{extension}"
            );
        }
        assert_eq!(vectors, vec![None]);
    }

    #[test]
    fn only_the_fields_that_asked_for_vectors_are_written() {
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(tv_field(
            "with",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
            true,
            false,
            false,
            false,
            vec![Tok::new("alpha", 1, 0, 5)],
        )));
        document.add_shared(std::sync::Arc::from(scripted_field(
            "without",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
            vec![Tok::new("beta", 1, 0, 4)],
        )));
        let (files, vectors) = flush_and_read_vectors(vec![document]);
        for extension in ["tvd", "tvx", "tvm"] {
            assert!(
                files.iter().any(|name| name.ends_with(extension)),
                "the flush must create a .{extension} file, got {files:?}"
            );
        }
        let doc = vectors[0].as_ref().expect("doc 0 has vectors");
        assert_eq!(
            doc.iter()
                .map(|field| field.name.as_str())
                .collect::<Vec<_>>(),
            vec!["with"]
        );
        assert_eq!(
            doc[0].terms,
            vec![VectorTerm {
                term: "alpha".to_string(),
                freq: 1,
                positions: Vec::new(),
                offsets: Vec::new(),
                payloads: Vec::new(),
            }]
        );
    }

    /// The term buffer is kept across the field's instances, as Java's term
    /// attribute keeps its `BytesRefBuilder` (`CharTermAttributeImpl.java:39,
    /// 92-95`): a shorter term after a longer one, in a later document, is
    /// indexed with its own bytes only.
    #[test]
    fn a_kept_term_buffer_never_leaks_an_earlier_longer_term() {
        let documents: Vec<Document> = [
            vec![Tok::new("longerterm", 1, 0, 10)],
            vec![Tok::new("ab", 1, 0, 2), Tok::new("abc", 1, 3, 6)],
        ]
        .into_iter()
        .map(|tokens| {
            let mut document = Document::new();
            document.add_shared(std::sync::Arc::from(tv_field(
                "body",
                IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
                true,
                false,
                false,
                false,
                tokens,
            )));
            document
        })
        .collect();
        let (_, vectors) = flush_and_read_vectors(documents);
        let terms = |doc: usize| {
            vectors[doc].as_ref().expect("the document has vectors")[0]
                .terms
                .iter()
                .map(|term| term.term.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(terms(0), vec!["longerterm"]);
        assert_eq!(terms(1), vec!["ab", "abc"]);
    }

    #[test]
    fn terms_come_back_sorted_with_their_frequency() {
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(tv_field(
            "body",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
            true,
            false,
            false,
            false,
            vec![
                Tok::new("gamma", 1, 0, 5),
                Tok::new("alpha", 1, 6, 11),
                Tok::new("gamma", 1, 12, 17),
                Tok::new("beta", 1, 18, 22),
                Tok::new("gamma", 1, 23, 28),
            ],
        )));
        let (_, vectors) = flush_and_read_vectors(vec![document]);
        let doc = vectors[0].as_ref().expect("doc 0 has vectors");
        assert_eq!(
            doc[0]
                .terms
                .iter()
                .map(|term| (term.term.as_str(), term.freq))
                .collect::<Vec<_>>(),
            vec![("alpha", 1), ("beta", 1), ("gamma", 3)],
            "terms are sorted by their bytes and carry the in-document frequency"
        );
    }

    #[test]
    fn positions_offsets_and_payloads_round_trip_in_every_combination() {
        // Offsets may be stored without positions, positions without offsets,
        // payloads only alongside positions.
        for (positions, offsets, payloads) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (true, true, false),
            (true, false, true),
            (true, true, true),
        ] {
            let mut document = Document::new();
            document.add_shared(std::sync::Arc::from(tv_field(
                "body",
                IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
                true,
                positions,
                offsets,
                payloads,
                vec![
                    Tok::new("alpha", 1, 0, 5).with_payload(b"one"),
                    Tok::new("beta", 2, 10, 14).with_payload(b"two"),
                    Tok::new("alpha", 1, 20, 25),
                ],
            )));
            let (_, vectors) = flush_and_read_vectors(vec![document]);
            let doc = vectors[0].as_ref().expect("doc 0 has vectors");
            let field = &doc[0];
            assert_eq!(field.has_positions, positions, "positions {positions:?}");
            assert_eq!(field.has_offsets, offsets, "offsets {offsets:?}");
            assert_eq!(
                field.has_payloads, payloads,
                "payloads are only reported once a token actually carried one"
            );

            let alpha = &field.terms[0];
            assert_eq!(alpha.term, "alpha");
            assert_eq!(alpha.freq, 2);
            if positions {
                assert_eq!(alpha.positions, vec![0, 3]);
            }
            if offsets {
                assert_eq!(alpha.offsets, vec![(0, 5), (20, 25)]);
            }
            if payloads {
                assert_eq!(
                    alpha.payloads,
                    vec![Some(b"one".to_vec()), None],
                    "only the first occurrence carried a payload"
                );
            }

            let beta = &field.terms[1];
            assert_eq!(beta.term, "beta");
            if positions {
                assert_eq!(beta.positions, vec![2]);
            }
            if offsets {
                assert_eq!(beta.offsets, vec![(10, 14)]);
            }
        }
    }

    #[test]
    fn a_payload_is_ignored_when_the_field_did_not_ask_for_one() {
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(tv_field(
            "body",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
            true,
            true,
            false,
            false,
            vec![Tok::new("alpha", 1, 0, 5).with_payload(b"dropped")],
        )));
        let (_, vectors) = flush_and_read_vectors(vec![document]);
        let doc = vectors[0].as_ref().expect("doc 0 has vectors");
        assert!(
            !doc[0].has_payloads,
            "storeTermVectorPayloads was false, so the payload must not reach the stream"
        );
    }

    #[test]
    fn fields_are_written_in_name_order_whatever_the_document_order() {
        let mut document = Document::new();
        for name in ["zeta", "alpha", "mu"] {
            document.add_shared(std::sync::Arc::from(tv_field(
                name,
                IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
                true,
                true,
                true,
                false,
                vec![Tok::new("token", 1, 0, 5)],
            )));
        }
        let (_, vectors) = flush_and_read_vectors(vec![document]);
        let doc = vectors[0].as_ref().expect("doc 0 has vectors");
        assert_eq!(
            doc.iter()
                .map(|field| field.name.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "mu", "zeta"]
        );
    }

    #[test]
    fn vector_fields_are_ordered_the_way_java_orders_strings() {
        // `String.compareTo` compares UTF-16 code units, so a supplementary
        // character sorts *before* `U+FFFF`; Rust's `str` ordering puts it
        // after. The order reaches the `.tvd` bytes, so the Java comparator is
        // the one that must be reproduced.
        let mut document = Document::new();
        for name in ["\u{FFFF}", "\u{10000}"] {
            document.add_shared(std::sync::Arc::from(tv_field(
                name,
                IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
                true,
                true,
                false,
                false,
                vec![Tok::new("token", 1, 0, 5)],
            )));
        }
        let (_, vectors) = flush_and_read_vectors(vec![document]);
        let doc = vectors[0].as_ref().expect("doc 0 has vectors");
        assert_eq!(
            doc.iter()
                .map(|field| field.name.as_str())
                .collect::<Vec<_>>(),
            vec!["\u{10000}", "\u{FFFF}"]
        );
    }

    #[test]
    fn documents_without_vectors_keep_their_doc_id() {
        // Only the middle document carries vectors, and it is not the first, so
        // both the back-fill and the tail padding are exercised.
        let mut documents = Vec::new();
        for doc_id in 0..5 {
            let mut document = Document::new();
            if doc_id == 2 {
                document.add_shared(std::sync::Arc::from(tv_field(
                    "body",
                    IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
                    true,
                    true,
                    false,
                    false,
                    vec![Tok::new("alpha", 1, 0, 5)],
                )));
            } else {
                document.add_shared(std::sync::Arc::from(scripted_field(
                    "other",
                    IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
                    vec![Tok::new("beta", 1, 0, 4)],
                )));
            }
            documents.push(document);
        }
        let (_, vectors) = flush_and_read_vectors(documents);
        assert!(vectors[0].is_none());
        assert!(vectors[1].is_none());
        let doc = vectors[2].as_ref().expect("doc 2 has vectors");
        assert_eq!(doc[0].terms[0].term, "alpha");
        assert!(vectors[3].is_none());
        assert!(vectors[4].is_none());
    }

    #[test]
    fn an_empty_document_after_a_vector_document_still_occupies_a_frame() {
        let mut first = Document::new();
        first.add_shared(std::sync::Arc::from(tv_field(
            "body",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
            true,
            true,
            true,
            false,
            vec![Tok::new("alpha", 1, 0, 5)],
        )));
        let (_, vectors) = flush_and_read_vectors(vec![first, Document::new()]);
        assert!(vectors[0].is_some());
        assert!(
            vectors[1].is_none(),
            "the second document stored nothing, but its frame must exist"
        );
    }

    #[test]
    fn a_vector_field_with_no_token_writes_no_field_but_keeps_the_frame() {
        let mut first = Document::new();
        first.add_shared(std::sync::Arc::from(tv_field(
            "body",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
            true,
            true,
            false,
            false,
            vec![Tok::new("alpha", 1, 0, 5)],
        )));
        let mut second = Document::new();
        second.add_shared(std::sync::Arc::from(tv_field(
            "body",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
            true,
            true,
            false,
            false,
            Vec::new(),
        )));
        let (_, vectors) = flush_and_read_vectors(vec![first, second]);
        assert!(vectors[0].is_some());
        assert!(
            vectors[1].is_none(),
            "a field that produced no term is not added to the document's frame"
        );
    }

    #[test]
    fn a_multi_valued_field_accumulates_one_vector() {
        let mut document = Document::new();
        for value in 0..2 {
            document.add_shared(std::sync::Arc::from(tv_field(
                "body",
                IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
                true,
                true,
                true,
                false,
                vec![Tok::new("alpha", 1, value * 10, value * 10 + 5)],
            )));
        }
        let (_, vectors) = flush_and_read_vectors(vec![document]);
        let doc = vectors[0].as_ref().expect("doc 0 has vectors");
        assert_eq!(doc.len(), 1);
        assert_eq!(doc[0].terms.len(), 1);
        assert_eq!(doc[0].terms[0].freq, 2);
        assert_eq!(
            doc[0].terms[0].positions.len(),
            2,
            "both instances contribute to the same vector"
        );
    }

    #[test]
    fn many_documents_span_several_chunks() {
        // The compressing format flushes a chunk every 4 KiB of term bytes or
        // every 128 documents, so 400 documents of long terms cross both.
        let documents: Vec<Document> = (0..400)
            .map(|doc_id| {
                let mut document = Document::new();
                let tokens: Vec<Tok> = (0..8)
                    .map(|token| {
                        Tok::new(
                            &format!("term-{doc_id:04}-{token}-padding-padding"),
                            1,
                            token * 30,
                            token * 30 + 25,
                        )
                    })
                    .collect();
                document.add_shared(std::sync::Arc::from(tv_field(
                    "body",
                    IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
                    true,
                    true,
                    true,
                    false,
                    tokens,
                )));
                document
            })
            .collect();
        let (_, vectors) = flush_and_read_vectors(documents);
        for (doc_id, doc) in vectors.iter().enumerate() {
            let doc = doc.as_ref().unwrap_or_else(|| panic!("doc {doc_id}"));
            assert_eq!(doc[0].terms.len(), 8, "doc {doc_id}");
            assert_eq!(
                doc[0].terms[0].term,
                format!("term-{doc_id:04}-0-padding-padding")
            );
            assert_eq!(doc[0].terms[7].offsets, vec![(210, 235)]);
        }
    }

    #[test]
    fn a_position_delta_past_half_of_i32_round_trips() {
        // `writeProx` encodes the delta as `delta << 1`, which overflows an
        // `int` above `Integer.MAX_VALUE / 2`; Java wraps and `addProx` recovers
        // the value with `>>>`. `MAX_POSITION` still allows such a delta.
        let far = MAX_POSITION - 1;
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(tv_field(
            "body",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
            true,
            true,
            false,
            false,
            vec![Tok::new("alpha", 1, 0, 5), Tok::new("alpha", far, 6, 11)],
        )));
        let (_, vectors) = flush_and_read_vectors(vec![document]);
        let doc = vectors[0].as_ref().expect("doc 0 has vectors");
        assert_eq!(doc[0].terms[0].positions, vec![0, far]);
    }

    #[test]
    fn vector_settings_must_not_change_between_instances_of_one_field() {
        let (mut bound, _tracking, _) = bound_chain(1);
        let mut field_infos = builder();
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(tv_field(
            "body",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
            true,
            true,
            false,
            false,
            vec![Tok::new("alpha", 1, 0, 5)],
        )));
        document.add_shared(std::sync::Arc::from(tv_field(
            "body",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
            true,
            false,
            false,
            false,
            vec![Tok::new("beta", 1, 6, 10)],
        )));
        let error = bound
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect_err("the two instances disagree on storeTermVectorPositions");
        assert!(
            matches!(&error.kind, LuceneErrorKind::IllegalArgument { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn payloads_without_positions_are_rejected() {
        let (mut chain, _tracking, _) = bound_chain(1);
        let mut field_infos = builder();
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(tv_field(
            "body",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
            true,
            false,
            false,
            true,
            vec![Tok::new("alpha", 1, 0, 5)],
        )));
        let error = chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect_err("payloads need positions");
        assert!(
            matches!(&error.kind, LuceneErrorKind::IllegalArgument { message, .. } if message.contains("cannot index term vector payloads without term vector positions")),
            "{error:?}"
        );
    }

    #[test]
    fn vector_extras_without_vectors_are_rejected() {
        for (positions, offsets, payloads, expected) in [
            (true, false, false, "positions"),
            (false, true, false, "offsets"),
            (false, false, true, "payloads"),
        ] {
            let (mut chain, _tracking, _) = bound_chain(1);
            let mut field_infos = builder();
            let mut document = Document::new();
            document.add_shared(std::sync::Arc::from(tv_field(
                "body",
                IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
                false,
                positions,
                offsets,
                payloads,
                vec![Tok::new("alpha", 1, 0, 5)],
            )));
            let error = chain
                .process_document(0, Some(&document), true, &mut field_infos)
                .expect_err("term vectors were not requested");
            assert!(
                matches!(&error.kind, LuceneErrorKind::IllegalArgument { message, .. } if message.contains(&format!("cannot index term vector {expected} when term vectors are not indexed"))),
                "{error:?}"
            );
        }
    }

    #[test]
    fn term_vectors_on_a_field_that_is_not_indexed_are_rejected() {
        let (mut chain, _tracking, _) = bound_chain(1);
        let mut field_infos = builder();
        let mut document = Document::new();
        let field_type = FieldType::new();
        field_type.set_stored(true).expect("stored");
        field_type
            .set_store_term_vectors(true)
            .expect("store term vectors");
        field_type.freeze();
        document.add(Field::new("title", "value".to_string(), field_type).expect("field"));
        let error = chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect_err("a non-indexed field cannot store term vectors");
        assert!(
            matches!(&error.kind, LuceneErrorKind::IllegalArgument { message, .. } if message.contains("cannot store term vectors for a field that is not indexed")),
            "{error:?}"
        );
    }

    #[test]
    fn the_field_infos_record_that_a_field_stores_term_vectors() {
        let (mut chain, _tracking, _) = bound_chain(1);
        let mut field_infos = builder();
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(tv_field(
            "body",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
            true,
            true,
            false,
            false,
            vec![Tok::new("alpha", 1, 0, 5)],
        )));
        document.add_shared(std::sync::Arc::from(scripted_field(
            "plain",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
            vec![Tok::new("beta", 1, 0, 4)],
        )));
        chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect("process document");
        let finished = field_infos.finish().expect("field infos");
        assert!(finished.has_term_vectors());
        assert!(finished
            .field_info("body")
            .expect("body")
            .has_term_vectors());
        assert!(!finished
            .field_info("plain")
            .expect("plain")
            .has_term_vectors());
    }

    #[test]
    fn the_term_vector_files_are_released_on_abort() {
        let (mut chain, tracking, _) = bound_chain(1);
        let mut field_infos = builder();
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(tv_field(
            "body",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
            true,
            true,
            true,
            false,
            vec![Tok::new("alpha", 1, 0, 5)],
        )));
        chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect("process document");
        assert!(chain
            .term_vectors_consumer()
            .expect("bound chain")
            .has_writer());
        chain.abort().unwrap();
        let consumer = chain.term_vectors_consumer().expect("bound chain");
        assert!(!consumer.has_writer());
        assert!(consumer.is_aborted());
        // The files were created and must be dropped by the DWPT, which is why
        // the tracking wrapper still lists them.
        assert!(tracking
            .get_created_files()
            .iter()
            .any(|name| name.ends_with(".tvd")));
    }

    #[test]
    fn an_unbound_chain_refuses_a_field_that_asks_for_vectors() {
        let mut chain = DefaultIndexingChain::new(config());
        let mut field_infos = builder();
        let mut document = Document::new();
        document.add_shared(std::sync::Arc::from(tv_field(
            "body",
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS,
            true,
            true,
            false,
            false,
            vec![Tok::new("alpha", 1, 0, 5)],
        )));
        let error = chain
            .process_document(0, Some(&document), true, &mut field_infos)
            .expect_err("silently dropping term vectors would corrupt the segment");
        assert!(
            matches!(&error.kind, LuceneErrorKind::IllegalState { .. }),
            "{error:?}"
        );
    }

    /// `getOrAddPerField` and `getPerField` walk `fieldHash` chains bucketed by
    /// Java's `String.hashCode()` (`IndexingChain.java:1449-1481, 1709-1716`):
    /// names whose Java hashes collide share a bucket, every name keeps its
    /// own state through the doublings of the table (`rehash`,
    /// `IndexingChain.java:546-566`), and the load factor stays below 50%.
    #[test]
    fn per_field_lookup_follows_the_java_field_hash_through_collisions_and_growth() {
        let mut chain = DefaultIndexingChain::new(config());
        // "Aa" and "BB" hash alike in Java, and so do their concatenations.
        assert_eq!(java_string_hashcode("Aa"), java_string_hashcode("BB"));
        assert_eq!(java_string_hashcode("AaBB"), java_string_hashcode("BBAa"));
        let mut names: Vec<String> = ["Aa", "BB", "AaAa", "BBBB", "AaBB", "BBAa"]
            .into_iter()
            .map(str::to_string)
            .collect();
        names.extend((0..40).map(|i| format!("field_{i}")));
        names.extend(["\u{fc}ber", "\u{10000}", "a\u{1d400}b"].map(str::to_string));
        for name in &names {
            // The ASCII fast path and the UTF-16 path both give Java's value.
            assert_eq!(
                java_string_hashcode(name),
                crate::util::java_collections::java_string_hash_code(name),
                "hashCode({name:?})"
            );
        }

        let indices: Vec<usize> = names
            .iter()
            .map(|name| chain.get_or_add_per_field(name))
            .collect();
        assert_eq!(indices, (0..names.len()).collect::<Vec<_>>());
        assert!(
            chain.per_fields.len() < chain.field_hash.len() / 2,
            "{} fields in {} buckets",
            chain.per_fields.len(),
            chain.field_hash.len()
        );
        for (index, name) in names.iter().enumerate() {
            assert_eq!(chain.get_per_field(name), Some(index), "{name:?}");
            assert_eq!(chain.get_or_add_per_field(name), index, "{name:?}");
            assert_eq!(chain.per_fields[index].field_name, *name);
        }
        assert_eq!(
            chain.per_fields.len(),
            names.len(),
            "a known name adds no state"
        );
        assert_eq!(chain.get_per_field("absent"), None);
        assert_eq!(chain.get_per_field("AaAb"), None);
    }

    #[test]
    fn java_string_hash_codes_match_java() {
        // `String.hashCode` is specified rather than merely implemented, and
        // these values were read back from a JDK 21 `javac`-compiled program
        // rather than derived from the formula a second time.
        for (name, expected) in [
            ("", 0),
            ("a", 97),
            ("mnum", 3_356_665),
            ("mbin", 3_344_762),
            ("msort", 104_200_075),
            ("msnum", 104_199_200),
            ("mss", 108_429),
            ("sparse", -896_177_632),
            ("konst", 102_232_939),
        ] {
            assert_eq!(java_string_hashcode(name), expected, "hashCode({name:?})");
        }
    }

    #[test]
    fn field_hash_flush_order_follows_the_java_field_hash() {
        // Regression: the mask was read once, before the table had grown, so
        // every field inserted after the first rehash landed in the wrong
        // bucket. Nothing below three fields can show it — the table only
        // doubles twice by then — which is why a single mixed-type case is what
        // caught it. The expected orders here are the ones Lucene 10.5.0 itself
        // produced for the same names, read back out of the `.dvm` it wrote
        // (see `tests/portability/doc_values.rs`).
        assert_eq!(field_hash_order(&["sort"]), vec![0]);
        assert_eq!(field_hash_order(&["sparse", "all"]), vec![0, 1]);
        assert_eq!(field_hash_order(&["bin", "sbin"]), vec![1, 0]);
        assert_eq!(field_hash_order(&["num", "gcd", "konst"]), vec![1, 2, 0]);
        assert_eq!(
            field_hash_order(&["mnum", "mbin", "msort", "msnum", "mss"]),
            vec![3, 0, 1, 2, 4],
            "the stale-mask bug produced [3, 4, 0, 1, 2] here"
        );
    }
}

#[cfg(test)]
mod per_field_compare_to_tests {
    use super::*;
    use std::cmp::Ordering;

    /// #594: `PerField.compareTo(PerField)` is
    /// `this.fieldName.compareTo(other.fieldName)`, `String.compareTo`'s
    /// UTF-16 order: a supplementary character (surrogate `0xD83D`) sorts
    /// before U+FFFD, the reverse of the code-point order.
    #[test]
    fn per_field_compare_to_is_string_compare_to_of_field_names() {
        let config = Arc::new(LiveIndexWriterConfig::new(None));
        let mut chain = DefaultIndexingChain::new(config);
        let a = chain.get_or_add_per_field("a");
        let b = chain.get_or_add_per_field("b");
        let emoji = chain.get_or_add_per_field("\u{1F600}");
        let replacement = chain.get_or_add_per_field("\u{FFFD}");
        let a2 = chain.get_or_add_per_field("a");
        let pf = |i: usize| &chain.per_fields[i];
        assert_eq!(a, a2);
        assert_eq!(pf(a).compare_to(pf(b)), Ordering::Less);
        assert_eq!(pf(b).compare_to(pf(a)), Ordering::Greater);
        assert_eq!(pf(a).compare_to(pf(a2)), Ordering::Equal);
        assert_eq!(pf(emoji).compare_to(pf(replacement)), Ordering::Less);
    }
}
