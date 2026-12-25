//! Indexing engine ported from `org.apache.lucene.index`.
//!
//! This module exposes the core value-accessor abstractions used by codec
//! producers and index consumers: field metadata, segment information,
//! doc-values, vector values, point values, and the reader hierarchy
//! (`IndexReader`, `LeafReader`, and their contexts).
//!
//! It also holds the write path: [`documents_writer`] buffers documents and
//! orchestrates flushes, [`indexing_chain`] inverts each document,
//! [`freq_prox_terms_writer`] buffers the resulting postings in RAM and streams
//! them through the codec's postings format at flush time, and
//! [`stored_fields_consumer`] streams the stored field values of every document
//! through the codec's stored-fields format.

#![deny(unsafe_code)]

pub mod automaton_terms_enum;
pub mod base_composite_reader;
pub mod buffered_updates_stream;
pub mod check_index;
pub mod codec_reader;
pub mod directory_reader;
pub mod doc_values;
pub mod doc_values_field_updates;
pub mod doc_values_overlay_merger;
pub mod doc_values_update;
pub mod doc_values_writer;
pub mod documents_writer;
pub mod field_infos;
pub mod field_updates_buffer;
pub mod filter_directory_reader;
pub mod filter_reader;
pub mod freq_prox_terms_writer;
pub mod index_commit;
pub mod index_deletion_policy;
pub mod index_file_deleter;
pub mod index_file_names;
pub mod index_reader;
pub mod index_sorter;
pub mod index_utilities;
pub mod index_writer;
pub mod index_writer_config;
pub mod indexing_chain;
pub mod leaf_reader;
pub mod mapped_multi_fields;
pub mod mapping_multi_postings_enum;
pub mod merge;
pub mod merge_policy;
pub mod merge_scheduler;
pub mod multi_bits;
pub mod multi_doc_values;
pub mod multi_fields;
pub mod multi_leaf_reader;
pub mod multi_reader;
pub mod norms_writer;
pub mod overlay_binary_doc_values;
pub mod overlay_numeric_doc_values;
pub mod overlay_sorted_numeric_doc_values;
pub mod parallel_reader;
pub mod point_values;
pub mod point_values_writer;
pub mod postings_enum;
pub mod reader_context;
pub mod reader_manager;
pub mod readers_and_updates;
pub mod segment_info;
pub mod segment_infos;
pub mod segment_merger;
pub mod segment_reader;
pub mod sorting_codec_reader;
pub mod sorting_consumers;
pub mod stored_field_visitor;
pub mod stored_fields_consumer;
pub mod term_vectors_consumer;
pub mod terms;
pub mod terms_enum_index;
pub mod vector_values;
pub mod vector_values_consumer;

pub use automaton_terms_enum::AutomatonTermsEnum;
pub use codec_reader::CodecReader;
pub use doc_values::{
    BinaryDocValues, DocValues, DocValuesIterator, DocValuesRef, DocValuesSkipper,
    EmptyBinaryDocValues, EmptyDocValuesProducer, EmptyNumericDocValues, EmptySortedDocValues,
    FilterBinaryDocValues, FilterNumericDocValues, FilterSortedDocValues,
    FilterSortedNumericDocValues, FilterSortedSetDocValues, NumericDocValues, OrdinalMap,
    SingletonSortedNumericDocValues, SingletonSortedSetDocValues, SortedDocValues,
    SortedDocValuesTermsEnum, SortedNumericDocValues, SortedSetDocValues,
    SortedSetDocValuesTermsEnum,
};
pub use field_infos::{FieldInfo, FieldInfos, FieldInfosBuilder, FieldNumbers};
pub use index_file_names::{
    file_name_from_generation, get_extension, is_codec_file, matches_extension, parse_generation,
    parse_segment_name, segment_file_name, strip_extension, strip_segment_name, IndexFileName,
    COMPOUND_FILE_ENTRIES_EXTENSION, COMPOUND_FILE_EXTENSION, DOC_VALUES_EXTENSION,
    DOC_VALUES_META_EXTENSION, FIELD_INFO_EXTENSION, KNN_VECTORS_EXTENSION,
    KNN_VECTORS_FORMAT_META_EXTENSION, KNN_VECTORS_INDEX_EXTENSION, KNN_VECTORS_META_EXTENSION,
    LIVE_DOCS_EXTENSION, NORMS_EXTENSION, NORMS_META_EXTENSION, OLD_LIVE_DOCS_EXTENSION,
    PAYLOADS_EXTENSION, PENDING_SEGMENTS, POINTS_EXTENSION, POINTS_INDEX_EXTENSION,
    POINTS_META_EXTENSION, POSITIONS_EXTENSION, POSTINGS_EXTENSION, SEGMENTS,
    SEGMENT_INFO_EXTENSION, STORED_FIELDS_EXTENSION, STORED_FIELDS_INDEX_EXTENSION,
    STORED_FIELDS_META_EXTENSION, TERMS_EXTENSION, TERMS_INDEX_EXTENSION, TERMS_META_EXTENSION,
    TERMS_POSTINGS_EXTENSION, VECTORS_FIELDS_EXTENSION, VECTORS_INDEX_EXTENSION,
    VECTORS_META_EXTENSION,
};
pub use index_reader::{
    CacheHelper, CacheKey, ClosedListener, CompositeReader, IndexReader, IndexReaderCore,
    StoredFields,
};
pub use index_utilities::{
    ApproximatePriorityQueue, ConcurrentApproximatePriorityQueue,
    LockableConcurrentApproximatePriorityQueue, QueryTimeout, QueryTimeoutImpl, TryLockable,
};
pub use leaf_reader::{AsIndexReader, EmptyTermVectors, LeafMetaData, LeafReader, TermVectors};
pub use merge::{
    deletion_doc_map, identity_doc_map, DocIDMerger, DocIDMergerSub, DocMap, MergeState,
};
pub use term_vectors_consumer::{TermVectorsConsumer, TermVectorsConsumerPerField};
// The per-reader aggregation helpers (`size`, `doc_count`, `min_packed_value`,
// `max_packed_value`) and the traversal free functions (`intersect`,
// `estimate_point_count`, ...) are deliberately not re-exported here: their
// names are far too generic at the `index` root. They are reached through
// `crate::index::point_values::`, which is the exact analogue of Java's
// `PointValues.size(reader, field)` static call.
pub use point_values::{
    InMemoryPointTree, InMemoryPointValues, IntersectVisitor, MutablePointTree, PointTree,
    PointValues, Relation, MAX_DIMENSIONS, MAX_INDEX_DIMENSIONS, MAX_NUM_BYTES,
};
pub use postings_enum::{
    feature_requested, DocAndFloatFeatureBuffer, FreqAndNormBuffer, Impacts, ImpactsEnum,
    ImpactsRef, ImpactsSource, PostingsEnum, POSTINGS_ENUM_ALL, POSTINGS_ENUM_FREQS,
    POSTINGS_ENUM_NONE, POSTINGS_ENUM_OFFSETS, POSTINGS_ENUM_PAYLOADS, POSTINGS_ENUM_POSITIONS,
};
pub use reader_context::{CompositeReaderContext, IndexReaderContext, LeafReaderContext};
pub use segment_info::{
    SegmentCommitInfo, SegmentInfo, SegmentOrder, SegmentReadState, SegmentWriteState,
    UNSET_MAX_DOC,
};
pub use segment_infos::{SegmentInfos, SharedSegmentInfos};

pub use freq_prox_terms_writer::{
    ByteSlicePool, ByteSliceReader, FreqProxFields, FreqProxPosting, FreqProxTermsWriter,
    FreqProxTermsWriterPerField, InvertedToken, TermSlot, TermsHash, TermsHashPerField,
    FIRST_LEVEL_SIZE, LEVEL_SIZE_ARRAY, NEXT_LEVEL_ARRAY,
};
pub use indexing_chain::{DefaultIndexingChain, FieldInvertState, MAX_POSITION};

pub use index_writer_config::{
    BM25Similarity, ConcurrentMergeScheduler, IndexWriterConfig, IndexWriterEventListener,
    LeafComparator, LiveIndexWriterConfig, MergePolicy, MergeScheduler, MergeSpecification,
    MergedSegmentWarmer, NoOpIndexWriterEventListener, OpenMode, Similarity, TieredMergePolicy,
};

// Commit points, two-phase commit and deletion policies.
pub use index_commit::{
    execute as execute_two_phase_commit, IndexCommit, TwoPhaseCommit, TwoPhaseCommitError,
};
pub use index_deletion_policy::{
    IndexDeletionPolicy, KeepLastNCommitsDeletionPolicy, KeepOnlyLastCommitDeletionPolicy,
    NoDeletionPolicy, PersistentSnapshotDeletionPolicy, SnapshotDeletionPolicy, SNAPSHOTS_PREFIX,
};
pub use index_file_deleter::{inflate_gens, CommitPoint, IndexFileDeleter, WRITE_LOCK_NAME};

// In-memory indexing pipeline exports.
pub use documents_writer::{
    BufferedUpdates, DeleteNode, DeleteSlice, DocumentsWriter, DocumentsWriterDeleteQueue,
    DocumentsWriterFlushControl, DocumentsWriterFlushQueue, DocumentsWriterPerThread,
    DocumentsWriterPerThreadPool, DocumentsWriterShared, DocumentsWriterStallControl, DwptGuard,
    FlushByRamOrCountsPolicy, FlushControlHandle, FlushNotifications, FlushPolicy, FlushTicket,
    FlushedSegment, FrozenBufferedUpdates, IndexingChain, IndexingChainFactory, LockAllGuard,
    NoOpFlushNotifications, SegmentNameSupplier, SharedIndexingScratch, TermDelete,
    BYTES_PER_DEL_QUERY, BYTES_SCRATCH_SIZE, INTS_SCRATCH_SIZE, MAX_DOCS, SOURCE_FLUSH,
};

// Directory/segment reader exports.
pub use directory_reader::{
    index_exists, list_commits, open as open_directory_reader, open_if_changed,
    open_if_changed_with_commit, open_if_changed_with_writer, open_with_commit, open_with_writer,
    open_with_writer_flags, DirectoryReader, IndexWriter as DirectoryReaderIndexWriter,
    StandardDirectoryReader,
};
pub use doc_values_writer::{
    BinaryDocValuesWriter, DocValuesWriter, NumericDocValuesWriter, SortedDocValuesWriter,
    SortedNumericDocValuesWriter, SortedSetDocValuesWriter,
};
pub use mapped_multi_fields::MappedMultiFields;
pub use mapping_multi_postings_enum::MappingMultiPostingsEnum;
pub use multi_bits::{BitsSlice, MultiBits};
pub use multi_doc_values::{MultiDocValues, MultiSortedDocValues, MultiSortedSetDocValues};
pub use multi_fields::{
    EnumWithSlice, MultiFields, MultiPostingsEnum, MultiTerms, MultiTermsEnum, SlowImpactsEnum,
};
pub use multi_reader::{
    get_top_level_context, index_of, sub_index, sub_index_from_leaves, MultiReader, ReaderSlice,
};
pub use norms_writer::NormValuesWriter;
pub use parallel_reader::{ParallelCompositeReader, ParallelLeafReader};
pub use reader_manager::ReaderManager;
pub use segment_reader::SegmentReader;
pub use stored_field_visitor::{StoredFieldVisitor, StoredFieldVisitorStatus};
pub use stored_fields_consumer::{StoredFieldsConsumer, StoredFieldsConsumerOverrides};

pub use terms::{
    AcceptStatus, EmptyTerms, EmptyTermsEnum, Fields, FilteredTermsEnum, FilteredTermsEnumFilter,
    OrdTermState, PrefixCodedTerms, PrefixCodedTermsBuilder, PrefixCodedTermsIterator, SeekStatus,
    SingleTermsEnum, Term, TermState, TermStates, Terms, TermsEnum,
};
pub use terms_enum_index::{
    prefix8_to_comparable_unsigned_long, TermsEnumIndex, TermsEnumIndexState,
};
pub use vector_values::{
    accept_ords, accept_ords_with, check_byte_field, check_float_field, from_byte_list, from_bytes,
    from_float_list, from_floats, AcceptOrds, ByteVectorValues, DenseDocIndexIterator,
    DocIndexIterator, FloatVectorValues, FromDisiDocIndexIterator, KnnVectorValues,
    ListByteVectorValues, ListFloatVectorValues, SparseDocIndexIterator, VectorList,
};

pub use doc_values_field_updates::DocValuesFieldUpdates;
pub use readers_and_updates::{PendingDeletes, PendingSoftDeletes, ReaderPool, ReadersAndUpdates};

use crate::{
    analysis::{Analyzer, TokenStream},
    document::{InvertableType, NumericValue, StoredValue},
    error::{LuceneError, LuceneErrorKind, Result},
    store::{ByteArrayDataInput, DataInput},
    util::{vector_util, BytesRef},
};

/// Controls how much information is stored in the postings lists.
///
/// Equivalent to `org.apache.lucene.index.IndexOptions`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[allow(non_camel_case_types)]
pub enum IndexOptions {
    /// Not indexed.
    #[default]
    NONE,
    /// Only documents are indexed.
    DOCS,
    /// Documents and term frequencies are indexed.
    DOCS_AND_FREQS,
    /// Documents, frequencies and positions are indexed.
    DOCS_AND_FREQS_AND_POSITIONS,
    /// Documents, frequencies, positions and offsets are indexed.
    DOCS_AND_FREQS_AND_POSITIONS_AND_OFFSETS,
    /// Like `DOCS_AND_FREQS` but the custom frequencies are treated as scores.
    DOCS_AND_CUSTOM_FREQS,
}

impl IndexOptions {
    /// Returns `true` if this option records at least as much information as
    /// `other`.
    ///
    /// Equivalent to `org.apache.lucene.index.IndexOptions.subsumes(IndexOptions)`.
    /// `DOCS_AND_CUSTOM_FREQS` is encoded with the same bits as
    /// `DOCS_AND_FREQS`, so for ordering purposes it is treated as the latter.
    pub fn subsumes(&self, other: IndexOptions) -> bool {
        if *self == IndexOptions::DOCS_AND_CUSTOM_FREQS {
            return IndexOptions::DOCS_AND_FREQS.subsumes(other);
        }
        if other == IndexOptions::DOCS_AND_CUSTOM_FREQS {
            return self.subsumes(IndexOptions::DOCS_AND_FREQS);
        }
        (*self as i32) >= (other as i32)
    }
}

/// DocValues types.
///
/// Equivalent to `org.apache.lucene.index.DocValuesType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(non_camel_case_types)]
pub enum DocValuesType {
    /// No doc values for this field.
    NONE,
    /// A per-document Number.
    NUMERIC,
    /// A per-document byte array.
    BINARY,
    /// A pre-sorted byte array.
    SORTED,
    /// A pre-sorted Number array.
    SORTED_NUMERIC,
    /// A pre-sorted Set of byte arrays.
    SORTED_SET,
}

/// Options for skip indexes on doc values.
///
/// Equivalent to `org.apache.lucene.index.DocValuesSkipIndexType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(non_camel_case_types)]
pub enum DocValuesSkipIndexType {
    /// No skip index should be created.
    NONE,
    /// Record range of values per range of doc IDs.
    RANGE,
}

impl DocValuesSkipIndexType {
    /// Returns `true` if this skip-index type is compatible with the given
    /// DocValues type.
    ///
    /// Equivalent to `DocValuesSkipIndexType.isCompatibleWith(DocValuesType)`.
    pub fn is_compatible_with(self, doc_values_type: DocValuesType) -> bool {
        match self {
            Self::NONE => true,
            Self::RANGE => matches!(
                doc_values_type,
                DocValuesType::NUMERIC
                    | DocValuesType::SORTED_NUMERIC
                    | DocValuesType::SORTED
                    | DocValuesType::SORTED_SET
            ),
        }
    }
}

/// The numeric datatype of the vector values.
///
/// Equivalent to `org.apache.lucene.index.VectorEncoding`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(non_camel_case_types)]
pub enum VectorEncoding {
    /// Encodes a vector using 8 bits of precision per sample.
    BYTE,
    /// Encodes a vector using 32 bits of precision per sample in IEEE format.
    FLOAT32,
}

impl VectorEncoding {
    /// The number of bytes required to encode a scalar in this format.
    pub const fn byte_size(&self) -> i32 {
        match self {
            Self::BYTE => 1,
            Self::FLOAT32 => 4,
        }
    }
}

/// Vector similarity function used to return the top-K most similar vectors.
///
/// Equivalent to `org.apache.lucene.index.VectorSimilarityFunction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(non_camel_case_types)]
pub enum VectorSimilarityFunction {
    /// Euclidean distance.
    EUCLIDEAN,
    /// Dot product.
    DOT_PRODUCT,
    /// Cosine similarity.
    COSINE,
    /// Maximum inner product.
    MAXIMUM_INNER_PRODUCT,
}

impl VectorSimilarityFunction {
    /// Returns the constants of this enum, in declaration order.
    ///
    /// Equivalent to the implicit `VectorSimilarityFunction.values()` every
    /// Java enum declares.
    pub const fn values() -> [VectorSimilarityFunction; 4] {
        [
            VectorSimilarityFunction::EUCLIDEAN,
            VectorSimilarityFunction::DOT_PRODUCT,
            VectorSimilarityFunction::COSINE,
            VectorSimilarityFunction::MAXIMUM_INNER_PRODUCT,
        ]
    }

    /// Returns the similarity score between two float vectors.
    ///
    /// Higher scores correspond to closer vectors. Equivalent to
    /// `VectorSimilarityFunction.compare(float[], float[])`, which delegates
    /// every arithmetic step to `VectorUtil`; this port does the same through
    /// [`crate::util::vector_util`], so the scores are bit-identical to
    /// Lucene's scalar, non-FMA path.
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::LuceneErrorKind::IllegalArgument`] when the two
    /// vectors have different dimensions, matching the
    /// `IllegalArgumentException` that `VectorUtil` throws.
    pub fn compare_f32(&self, a: &[f32], b: &[f32]) -> Result<f32> {
        match self {
            Self::EUCLIDEAN => Ok(vector_util::normalize_distance_to_unit_interval(
                vector_util::square_distance_f32(a, b)?,
            )),
            Self::DOT_PRODUCT => Ok(vector_util::normalize_to_unit_interval(
                vector_util::dot_product_f32(a, b)?,
            )),
            Self::COSINE => Ok(vector_util::normalize_to_unit_interval(
                vector_util::cosine_f32(a, b)?,
            )),
            Self::MAXIMUM_INNER_PRODUCT => Ok(vector_util::scale_max_inner_product_score(
                vector_util::dot_product_f32(a, b)?,
            )),
        }
    }

    /// Returns the similarity score between two byte vectors.
    ///
    /// The bytes are interpreted as **signed** values in `[-128, 127]`, as
    /// Lucene does. Equivalent to
    /// `VectorSimilarityFunction.compare(byte[], byte[])`.
    ///
    /// Note the deliberate asymmetry with [`compare_f32`](Self::compare_f32):
    /// the float `DOT_PRODUCT` and `COSINE` paths clamp negative scores to
    /// zero, the byte paths do not. That is Lucene's behaviour, not an
    /// oversight.
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::LuceneErrorKind::IllegalArgument`] when the two
    /// vectors have different dimensions.
    pub fn compare_bytes(&self, a: &[u8], b: &[u8]) -> Result<f32> {
        match self {
            Self::EUCLIDEAN => {
                let dist = vector_util::square_distance_bytes(a, b)?;
                Ok(1.0 / (1.0 + dist as f32))
            }
            Self::DOT_PRODUCT => vector_util::dot_product_score(a, b),
            Self::COSINE => {
                let score = vector_util::cosine_bytes(a, b)?;
                Ok((1.0 + score) / 2.0)
            }
            Self::MAXIMUM_INNER_PRODUCT => Ok(vector_util::scale_max_inner_product_score(
                vector_util::dot_product_bytes(a, b)? as f32,
            )),
        }
    }
}

/// Describes the properties of a field.
///
/// Equivalent to `org.apache.lucene.index.IndexableFieldType`.
/// [`Display`](std::fmt::Display) is a supertrait because `Field.toString()`
/// renders `type.toString()` on whatever `IndexableFieldType` the field holds.
pub trait IndexableFieldType: std::fmt::Display + Send + Sync {
    /// True if the field's value should be stored.
    fn stored(&self) -> bool;

    /// True if this field's value should be analyzed by the `Analyzer`.
    fn tokenized(&self) -> bool;

    /// True if this field's indexed form should also be stored into term vectors.
    fn store_term_vectors(&self) -> bool;

    /// True if this field's token character offsets should also be stored into term vectors.
    fn store_term_vector_offsets(&self) -> bool;

    /// True if this field's token positions should also be stored into term vectors.
    fn store_term_vector_positions(&self) -> bool;

    /// True if this field's token payloads should also be stored into term vectors.
    fn store_term_vector_payloads(&self) -> bool;

    /// True if normalization values should be omitted for the field.
    fn omit_norms(&self) -> bool;

    /// Describes what should be recorded into the inverted index.
    fn index_options(&self) -> IndexOptions;

    /// How the field's value will be indexed into docValues.
    fn doc_values_type(&self) -> DocValuesType;

    /// Whether a skip index for doc values should be created on this field.
    fn doc_values_skip_index_type(&self) -> DocValuesSkipIndexType;

    /// Number of point dimensions if positive, meaning the field is indexed as a point.
    fn point_dimension_count(&self) -> i32;

    /// Number of dimensions used for the index key.
    fn point_index_dimension_count(&self) -> i32;

    /// Number of bytes in each dimension's values.
    fn point_num_bytes(&self) -> i32;

    /// Number of dimensions of the field's vector value.
    fn vector_dimension(&self) -> i32;

    /// The encoding of the field's vector value.
    fn vector_encoding(&self) -> VectorEncoding;

    /// The similarity function of the field's vector value.
    fn vector_similarity_function(&self) -> VectorSimilarityFunction;

    /// Attributes for the field type.
    ///
    /// Java returns the type's own map (`FieldType.getAttributes()`); a
    /// [`FieldType`](crate::document::FieldType) keeps its map behind a lock
    /// so that a shared type can change through `&self`, so this returns a
    /// snapshot of it, which every caller only reads.
    fn attributes(&self) -> crate::util::java_collections::JavaHashMap<String>;

    /// The identity of this type when it is a frozen
    /// [`FieldType`](crate::document::FieldType), or `None` for any other type.
    ///
    /// **This has no counterpart in Lucene 10.6.1.** `IndexingChain` skips
    /// re-validating a field whose type is the very frozen `FieldType` it
    /// validated last: it tests `candidateFieldType instanceof FieldType ft &&
    /// ft.isFrozen()` and compares types by reference
    /// (`IndexingChain.java:1812-1834`). The predefined Rust fields own a clone
    /// of their frozen type, so neither the downcast nor the reference is
    /// available; two types are
    /// the same Java object exactly when this returns the same `Some` for both.
    /// Only `FieldType` overrides it.
    fn frozen_field_type_identity(&self) -> Option<u64> {
        None
    }
}

/// A field's binary value as [`IndexableField::binary_value_ref`] gives it:
/// borrowed from the field, or an owned copy.
#[derive(Debug)]
pub enum BinaryValueRef<'a> {
    /// The value the field holds, borrowed for as long as this lives.
    Borrowed(crate::util::atomic_ref_cell::AtomicRef<'a, BytesRef>),
    /// A copy of the value.
    Owned(BytesRef),
}

impl std::ops::Deref for BinaryValueRef<'_> {
    type Target = BytesRef;

    fn deref(&self) -> &BytesRef {
        match self {
            Self::Borrowed(value) => value,
            Self::Owned(value) => value,
        }
    }
}

/// A field's string value as [`IndexableField::string_value_ref`] gives it:
/// borrowed from the field, or an owned copy.
#[derive(Debug)]
pub enum StringValueRef<'a> {
    /// The string the field holds, borrowed for as long as this lives.
    Borrowed(crate::util::atomic_ref_cell::AtomicRef<'a, str>),
    /// A copy of the value, or a string made from it.
    Owned(String),
}

impl std::ops::Deref for StringValueRef<'_> {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            Self::Borrowed(value) => value,
            Self::Owned(value) => value,
        }
    }
}

/// A field's stored value as [`IndexableField::stored_value_ref`] gives it:
/// the string or bytes the field holds, borrowed, or an owned
/// [`StoredValue`].
#[derive(Debug)]
pub enum StoredValueRef<'a> {
    /// `StoredValue.Type.STRING`, borrowed from the field.
    String(crate::util::atomic_ref_cell::AtomicRef<'a, str>),
    /// `StoredValue.Type.BINARY`, borrowed from the field.
    Binary(crate::util::atomic_ref_cell::AtomicRef<'a, BytesRef>),
    /// Any value, owned.
    Owned(StoredValue),
}

impl StoredValueRef<'_> {
    /// The type of the value, as [`StoredValue::value_type`] gives it.
    pub fn value_type(&self) -> crate::document::StoredValueType {
        match self {
            Self::String(_) => crate::document::StoredValueType::STRING,
            Self::Binary(_) => crate::document::StoredValueType::BINARY,
            Self::Owned(value) => value.value_type(),
        }
    }

    /// The string value, when the value is a string.
    pub fn string_value(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            Self::Binary(_) => None,
            Self::Owned(value) => value.string_value().ok(),
        }
    }
}

/// Represents a single field for indexing.
///
/// Equivalent to `org.apache.lucene.index.IndexableField`.
///
/// [`Display`](std::fmt::Display) is a supertrait because
/// `Document.toString()` is polymorphic over it: Java renders each field by
/// calling `field.toString()`, which every implementation inherits from
/// `Object` and almost all of them get from `Field.toString()`. Without it a
/// `Document` could not be rendered at all.
pub trait IndexableField: std::fmt::Display + Send + Sync {
    /// Field name.
    fn name(&self) -> &str;

    /// Type describing the properties of this field.
    fn field_type(&self) -> &dyn IndexableFieldType;

    /// Internal hook: [`field_type`](Self::field_type) as the concrete
    /// [`FieldType`](crate::document::FieldType) when it is one, `None`
    /// otherwise (the default). Not part of Lucene's API.
    ///
    /// **Internal deviation from Lucene 10.6.1 (user decision P2, sprint 21).**
    /// `IndexingChain.processDocument` reads the field type's properties for
    /// every field of every document; in Java `fieldType()` returns a
    /// `FieldType` in practice, so those getter calls are monomorphic and the
    /// JIT inlines them. In Rust each getter of a `&dyn IndexableFieldType`
    /// is a dynamic call. A field that holds a `FieldType` returns it here,
    /// and the indexing chain reads its properties with static calls. An
    /// override must return the same object [`field_type`](Self::field_type)
    /// returns; behaviour is unchanged.
    #[doc(hidden)]
    fn concrete_field_type(&self) -> Option<&crate::document::FieldType> {
        None
    }

    /// Creates the `TokenStream` used for indexing this field.
    ///
    /// Equivalent to `IndexableField.tokenStream(Analyzer, TokenStream)`.
    /// `analyzer` is `None` for Java's `null`, which an `IndexWriterConfig`
    /// built without an analyzer passes (`IndexingChain.java:1908`).
    ///
    /// `reuse` is Java's `reuse` argument, the stream the caller holds from
    /// the previous call: an implementation that reuses it takes it out of
    /// the slot and returns it; one that does not leaves it in place. A call
    /// that fails leaves `reuse` holding the stream it held on entry, so the
    /// caller keeps it, as `IndexingChain`'s `tokenStream = field.tokenStream(
    /// analyzer, tokenStream)` keeps its previous value when the call throws
    /// (`IndexingChain.java:1908`).
    ///
    /// # Errors
    ///
    /// The unchecked exceptions Java's implementations throw:
    /// `NullPointerException` when the field needs the absent analyzer
    /// (`Field.java:496-498`), `IllegalArgumentException` for a value the
    /// field cannot tokenize (`Field.java:489, 501`), and whatever the analyzer
    /// raises.
    fn token_stream(
        &self,
        analyzer: Option<&dyn Analyzer>,
        reuse: &mut Option<Box<dyn TokenStream>>,
    ) -> Result<Box<dyn TokenStream>>;

    /// [`token_stream`](Self::token_stream) with Java's `null` result: `None`
    /// where `IndexableField.tokenStream(Analyzer, TokenStream)` returns
    /// `null`.
    ///
    /// Every core `Field` returns `null` exactly when it is not indexed
    /// (`Field.java:465-469`), which the default reproduces; a custom field
    /// whose Java `tokenStream` returns `null` while it is indexed (as the
    /// `MockIndexableField` of `TestMemoryIndex` does) overrides this.
    /// `token_stream` cannot answer `null`, so the callers that test Java's
    /// result for `null` (`MemoryIndex.addField`, `MemoryIndex.java:597-604`)
    /// call this instead.
    ///
    /// # Errors
    ///
    /// As [`token_stream`](Self::token_stream).
    fn token_stream_or_null(
        &self,
        analyzer: Option<&dyn Analyzer>,
        reuse: &mut Option<Box<dyn TokenStream>>,
    ) -> Result<Option<Box<dyn TokenStream>>> {
        if self.field_type().index_options() == IndexOptions::NONE {
            return Ok(None);
        }
        self.token_stream(analyzer, reuse).map(Some)
    }

    /// Non-null if this field has a binary value.
    fn binary_value(&self) -> Option<BytesRef>;

    /// The value [`binary_value`](Self::binary_value) returns, borrowed from
    /// the field when the field can lend it.
    ///
    /// **This has no counterpart in Lucene 10.6.1**, whose `binaryValue()`
    /// returns the field's own `BytesRef` by reference: `KeywordField` and
    /// `StringField` hand the indexing chain the object they hold
    /// (`KeywordField.java:107-109`, `StringField.java:95-97`). The port's
    /// `binary_value` returns an owned copy; the indexing chain reads the
    /// value through this method instead, so a field that holds its value
    /// lends it without that copy. The default is `binary_value()` itself.
    fn binary_value_ref(&self) -> Option<BinaryValueRef<'_>> {
        self.binary_value().map(BinaryValueRef::Owned)
    }

    /// Non-null if this field has a string value.
    fn string_value(&self) -> Option<String>;

    /// The value [`string_value`](Self::string_value) returns, borrowed from
    /// the field when the field can lend it.
    ///
    /// **This has no counterpart in Lucene 10.6.1**, whose `stringValue()`
    /// returns the field's own `String` by reference. The port's
    /// `string_value` returns an owned copy; the indexing chain reads the
    /// value through this method instead, so a field that holds its string
    /// lends it without that copy. The default is `string_value()` itself.
    fn string_value_ref(&self) -> Option<StringValueRef<'_>> {
        self.string_value().map(StringValueRef::Owned)
    }

    /// Non-null if this field has a string value.
    fn char_sequence_value(&self) -> Option<String> {
        self.string_value()
    }

    /// Non-null if this field has a Reader value.
    fn reader_value(&self) -> Option<crate::document::SharedReader>;

    /// Non-null if this field has a numeric value.
    fn numeric_value(&self) -> Option<NumericValue>;

    /// The float vector this field carries, or `None` when it carries none.
    ///
    /// Java has no such method on `IndexableField`:
    /// `IndexingChain.indexVectorValue` downcasts the field to
    /// `KnnFloatVectorField` and calls `vectorValue()`
    /// (`IndexingChain.java:1695-1707`). Rust has no downcast, so the two
    /// accessors Java reaches by casting are sibling methods here, defaulting
    /// to `None` for every field that carries no vector — which is exactly the
    /// set of fields Java never casts, because it only casts when
    /// `fieldType.vectorDimension() != 0`.
    ///
    /// The value is a borrow of the field's interior-mutable vector, as Java
    /// returns the field's own array, which `setVectorValue` replaces.
    fn float_vector_value(&self) -> Option<crate::util::atomic_ref_cell::AtomicRef<'_, [f32]>> {
        None
    }

    /// The byte vector this field carries, or `None` when it carries none.
    ///
    /// The `VectorEncoding::BYTE` sibling of [`Self::float_vector_value`];
    /// Java's `KnnByteVectorField.vectorValue()`.
    ///
    /// Note that Java's `Field.binaryValue()` answers `null` for a
    /// `KnnByteVectorField` (`Field.java:428-434`): its `fieldsData` is a bare
    /// `byte[]`, not a `BytesRef`. A byte vector is therefore reachable only
    /// through this accessor, in both implementations.
    fn byte_vector_value(&self) -> Option<crate::util::atomic_ref_cell::AtomicRef<'_, [u8]>> {
        None
    }

    /// The value this field contributes to the stored-fields stream, or `None`
    /// when the field is not stored.
    ///
    /// Equivalent to `IndexableField.storedValue()`, which declares
    /// `IOException` because a field whose value is a
    /// [`StoredFieldDataInput`] has to be read to produce it.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while materialising the value.
    fn stored_value(&self) -> Result<Option<StoredValue>>;

    /// The value [`stored_value`](Self::stored_value) returns, with a string
    /// or binary value borrowed from the field when the field can lend it.
    ///
    /// **This has no counterpart in Lucene 10.6.1**, whose `storedValue()`
    /// returns a `StoredValue` that refers to the field's own `String` or
    /// `BytesRef`. The port's `stored_value` copies them; the indexing chain
    /// reads the value through this method instead. The default is
    /// `stored_value()` itself.
    ///
    /// # Errors
    ///
    /// As [`stored_value`](Self::stored_value).
    fn stored_value_ref(&self) -> Result<Option<StoredValueRef<'_>>> {
        Ok(self.stored_value()?.map(StoredValueRef::Owned))
    }

    /// Describes how this field should be inverted.
    fn invertable_type(&self) -> Option<InvertableType>;

    /// This field as [`Any`](std::any::Any), for the `instanceof` tests Java
    /// code makes on an `IndexableField` (`TestUtil.cloneDocument` narrows to
    /// `KeywordField` and `IntField`, `TestUtil.java:1533-1546`).
    ///
    /// **This has no counterpart in Lucene 10.6.1.** Java tests the run-time
    /// class of any object; a Rust trait object exposes its concrete type only
    /// through `Any`, which an implementation opts into by returning
    /// `Some(self)`. The default, `None`, answers `false` to every such test.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }
}

/// A document as Lucene's indexing API takes it: an
/// `Iterable<? extends IndexableField>`.
///
/// `IndexWriter.addDocument`, `updateDocument` and `softUpdateDocument` take
/// any iterable of fields, and `IndexingChain.processDocument` walks it twice,
/// once per pass, each time with a fresh `iterator()`
/// (`IndexingChain.java:619, 661`). An iteration may fail mid-way: an
/// exception thrown by the iterator's `hasNext()` or `next()` leaves the
/// indexing chain, and the document id already reserved for the document is
/// marked deleted (`DocumentsWriterPerThread.java:283-307`). A
/// [`Document`](crate::document::Document) never fails.
pub trait IndexableFieldIterable {
    /// `iterator()`: a new iteration over the fields, in order. An `Err` item
    /// is the unchecked exception the Java iterator throws; the iteration
    /// ends there.
    fn iterator(&self) -> Box<dyn Iterator<Item = Result<&dyn IndexableField>> + '_>;

    /// The iteration [`iterator`](Self::iterator) gives, without boxing it
    /// when the fields are a slice.
    ///
    /// **This has no counterpart in Lucene 10.6.1**, whose `iterator()` the
    /// JIT keeps off the heap. The indexing chain iterates a document through
    /// this method; the default is `iterator()` itself, so the items and
    /// where an iteration fails are the same.
    fn fields_iter(&self) -> FieldsIter<'_> {
        FieldsIter::Boxed(self.iterator())
    }
}

/// The iteration [`IndexableFieldIterable::fields_iter`] gives: over a slice
/// of fields, or over any boxed iterator.
pub enum FieldsIter<'a> {
    /// The fields of a [`Document`](crate::document::Document).
    Shared(std::slice::Iter<'a, std::sync::Arc<dyn IndexableField>>),
    /// A slice of owned fields.
    Owned(std::slice::Iter<'a, Box<dyn IndexableField>>),
    /// Any other iteration.
    Boxed(Box<dyn Iterator<Item = Result<&'a dyn IndexableField>> + 'a>),
}

impl<'a> Iterator for FieldsIter<'a> {
    type Item = Result<&'a dyn IndexableField>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Shared(fields) => fields.next().map(|field| Ok(field.as_ref())),
            Self::Owned(fields) => fields.next().map(|field| Ok(field.as_ref())),
            Self::Boxed(fields) => fields.next(),
        }
    }
}

impl IndexableFieldIterable for crate::document::Document {
    fn iterator(&self) -> Box<dyn Iterator<Item = Result<&dyn IndexableField>> + '_> {
        Box::new(self.get_fields().iter().map(|field| Ok(field.as_ref())))
    }

    fn fields_iter(&self) -> FieldsIter<'_> {
        FieldsIter::Shared(self.get_fields().iter())
    }
}

impl IndexableFieldIterable for [Box<dyn IndexableField>] {
    /// A `List<IndexableField>` (for example `Collections.singletonList(field)`).
    fn iterator(&self) -> Box<dyn Iterator<Item = Result<&dyn IndexableField>> + '_> {
        Box::new(self.iter().map(|field| Ok(field.as_ref())))
    }

    fn fields_iter(&self) -> FieldsIter<'_> {
        FieldsIter::Owned(self.iter())
    }
}

impl IndexableFieldIterable for Vec<Box<dyn IndexableField>> {
    fn iterator(&self) -> Box<dyn Iterator<Item = Result<&dyn IndexableField>> + '_> {
        self.as_slice().iterator()
    }

    fn fields_iter(&self) -> FieldsIter<'_> {
        self.as_slice().fields_iter()
    }
}

/// A reference to a document, as a Java `List<Document>` holds references:
/// the same document may appear several times in one block
/// (`Arrays.asList(doc, doc, doc)`).
impl<D: IndexableFieldIterable + ?Sized> IndexableFieldIterable for &D {
    fn iterator(&self) -> Box<dyn Iterator<Item = Result<&dyn IndexableField>> + '_> {
        (**self).iterator()
    }

    fn fields_iter(&self) -> FieldsIter<'_> {
        (**self).fields_iter()
    }
}

/// A borrowed [`IndexableFieldIterable`] of any type, sized so that it can be
/// handed on as `&dyn IndexableFieldIterable`.
struct FieldIterableRef<'a, D: IndexableFieldIterable + ?Sized>(&'a D);

impl<D: IndexableFieldIterable + ?Sized> IndexableFieldIterable for FieldIterableRef<'_, D> {
    fn iterator(&self) -> Box<dyn Iterator<Item = Result<&dyn IndexableField>> + '_> {
        self.0.iterator()
    }

    fn fields_iter(&self) -> FieldsIter<'_> {
        self.0.fields_iter()
    }
}

/// The iterator of a block of documents: an
/// `Iterator<? extends Iterable<? extends IndexableField>>`.
///
/// Unlike a Rust [`Iterator`], Java's `hasNext()` and `next()` are separate
/// calls, either of which may throw, and `DocumentsWriterPerThread.updateDocuments`
/// calls `hasNext()` again after each `next()` to learn whether the document
/// is the last of the block (`DocumentsWriterPerThread.java:268-271`), before
/// indexing it. Keeping the two calls apart keeps the point at which an
/// iterator failure interrupts the block exactly Java's.
pub trait DocumentsIterator<'a> {
    /// `hasNext()`.
    ///
    /// # Errors
    ///
    /// The unchecked exception the Java iterator throws.
    fn has_next(&mut self) -> Result<bool>;

    /// `next()`; `None` is a `null` element, which the indexing chain
    /// dereferences (`NullPointerException`).
    ///
    /// # Errors
    ///
    /// The unchecked exception the Java iterator throws; past the last
    /// element, `NoSuchElementException`.
    fn next(&mut self) -> Result<Option<&'a dyn IndexableFieldIterable>>;
}

/// A block of documents as Lucene's indexing API takes it: an
/// `Iterable<? extends Iterable<? extends IndexableField>>`
/// (`IndexWriter.addDocuments`, `updateDocuments`, `softUpdateDocuments`).
pub trait DocumentsIterable {
    /// `iterator()`: a new iteration over the documents of the block.
    fn iterator(&self) -> Box<dyn DocumentsIterator<'_> + '_>;

    /// The iteration [`iterator`](Self::iterator) gives, without boxing it
    /// for a one-document block.
    ///
    /// **This has no counterpart in Lucene 10.6.1**, whose `iterator()` the
    /// JIT keeps off the heap. `DocumentsWriterPerThread.updateDocuments`
    /// iterates a block through this method; the default is `iterator()`
    /// itself, so the documents and where an iteration fails are the same.
    fn docs_iter(&self) -> DocsIter<'_> {
        DocsIter::Boxed(self.iterator())
    }
}

/// The iteration [`DocumentsIterable::docs_iter`] gives: over the one
/// document of a block, or over any boxed iterator.
pub enum DocsIter<'a> {
    /// The document of a one-document block, until `next()` hands it out.
    Single(Option<&'a dyn IndexableFieldIterable>),
    /// Any other iteration.
    Boxed(Box<dyn DocumentsIterator<'a> + 'a>),
}

impl<'a> DocumentsIterator<'a> for DocsIter<'a> {
    #[inline]
    fn has_next(&mut self) -> Result<bool> {
        match self {
            Self::Single(doc) => Ok(doc.is_some()),
            Self::Boxed(docs) => docs.has_next(),
        }
    }

    #[inline]
    fn next(&mut self) -> Result<Option<&'a dyn IndexableFieldIterable>> {
        match self {
            // `List.of(doc).iterator().next()`: the one document, then
            // `NoSuchElementException`, as the slice iterator raises it.
            Self::Single(doc) => match doc.take() {
                Some(doc) => Ok(Some(doc)),
                None => Err(LuceneError::from(LuceneErrorKind::Unchecked {
                    class: "java.util.NoSuchElementException",
                    message: None,
                    cause: None,
                })),
            },
            Self::Boxed(docs) => docs.next(),
        }
    }
}

/// The iterator of a slice of documents, which never fails.
struct SliceDocumentsIterator<'a, T>(std::slice::Iter<'a, T>);

impl<'a, T: IndexableFieldIterable> DocumentsIterator<'a> for SliceDocumentsIterator<'a, T> {
    fn has_next(&mut self) -> Result<bool> {
        Ok(self.0.len() > 0)
    }

    fn next(&mut self) -> Result<Option<&'a dyn IndexableFieldIterable>> {
        match self.0.next() {
            Some(doc) => Ok(Some(doc)),
            None => Err(LuceneError::from(LuceneErrorKind::Unchecked {
                class: "java.util.NoSuchElementException",
                message: None,
                cause: None,
            })),
        }
    }
}

impl<T: IndexableFieldIterable> DocumentsIterable for [T] {
    fn iterator(&self) -> Box<dyn DocumentsIterator<'_> + '_> {
        Box::new(SliceDocumentsIterator(self.iter()))
    }
}

impl<T: IndexableFieldIterable> DocumentsIterable for Vec<T> {
    fn iterator(&self) -> Box<dyn DocumentsIterator<'_> + '_> {
        self.as_slice().iterator()
    }
}

impl<T: IndexableFieldIterable, const N: usize> DocumentsIterable for [T; N] {
    fn iterator(&self) -> Box<dyn DocumentsIterator<'_> + '_> {
        self.as_slice().iterator()
    }
}

/// A borrowed [`DocumentsIterable`] of any type, sized so that it can be
/// handed on as `&dyn DocumentsIterable`.
pub(crate) struct DocumentsIterableRef<'a, D: DocumentsIterable + ?Sized>(pub(crate) &'a D);

impl<D: DocumentsIterable + ?Sized> DocumentsIterable for DocumentsIterableRef<'_, D> {
    fn iterator(&self) -> Box<dyn DocumentsIterator<'_> + '_> {
        self.0.iterator()
    }

    fn docs_iter(&self) -> DocsIter<'_> {
        self.0.docs_iter()
    }
}

/// `List.of(doc)`: the one-document block `IndexWriter.updateDocument` and
/// `softUpdateDocument` hand to `updateDocuments` (`IndexWriter.java:1925-1926,
/// 1957-1958`).
pub(crate) struct SingleDocument<'a, D: IndexableFieldIterable + ?Sized>(FieldIterableRef<'a, D>);

impl<'a, D: IndexableFieldIterable + ?Sized> SingleDocument<'a, D> {
    /// `List.of(doc)`; the `NullPointerException` `List.of` throws for a
    /// `null` element is the caller's to raise.
    pub(crate) fn new(doc: &'a D) -> Self {
        Self(FieldIterableRef(doc))
    }
}

impl<D: IndexableFieldIterable + ?Sized> DocumentsIterable for SingleDocument<'_, D> {
    fn iterator(&self) -> Box<dyn DocumentsIterator<'_> + '_> {
        Box::new(SliceDocumentsIterator(std::slice::from_ref(&self.0).iter()))
    }

    fn docs_iter(&self) -> DocsIter<'_> {
        DocsIter::Single(Some(&self.0))
    }
}

/// A fixed size `DataInput` which includes the length of the input.
///
/// Equivalent to `org.apache.lucene.index.StoredFieldDataInput`.
pub struct StoredFieldDataInput<'a> {
    /// The underlying data input.
    input: &'a mut dyn DataInput,
    /// The length of the data input.
    length: i32,
}

impl<'a> StoredFieldDataInput<'a> {
    /// Creates a `StoredFieldDataInput` from a `DataInput` and a length.
    pub fn new(input: &'a mut dyn DataInput, length: i32) -> Self {
        Self { input, length }
    }

    /// Creates a `StoredFieldDataInput` from a `ByteArrayDataInput`.
    pub fn from_byte_array_input(input: &'a mut ByteArrayDataInput) -> Self {
        let length = input.length() as i32;
        Self::new(input, length)
    }

    /// Returns the data input.
    pub fn data_input(&mut self) -> &mut dyn DataInput {
        self.input
    }

    /// Returns the length of the data input.
    pub fn length(&self) -> i32 {
        self.length
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ByteArrayDataInput;

    /// The one-document block's non-boxed iteration answers `hasNext()` and
    /// `next()` as the boxed slice iterator does: the document, then
    /// `hasNext() == false`, then `NoSuchElementException`.
    #[test]
    fn single_document_docs_iter_matches_the_boxed_iterator() {
        let doc = crate::document::Document::new();
        let block = SingleDocument::new(&doc);
        let mut boxed = block.iterator();
        let mut single = block.docs_iter();
        assert!(matches!(single, DocsIter::Single(Some(_))));
        for _ in 0..2 {
            assert_eq!(single.has_next().unwrap(), boxed.has_next().unwrap());
        }
        assert!(single.next().unwrap().is_some());
        assert!(boxed.next().unwrap().is_some());
        assert_eq!(single.has_next().unwrap(), boxed.has_next().unwrap());
        assert!(!single.has_next().unwrap());
        let (Err(a), Err(b)) = (single.next(), boxed.next()) else {
            panic!("next() past the one document must fail");
        };
        assert_eq!(format!("{a}"), format!("{b}"));
    }

    /// A document's non-boxed field iteration yields the fields
    /// `iterator()` yields, in order.
    #[test]
    fn document_fields_iter_matches_the_boxed_iterator() {
        let mut doc = crate::document::Document::new();
        doc.add(
            crate::document::StringField::new("a", "x".to_string(), crate::document::Store::YES)
                .unwrap(),
        );
        doc.add(
            crate::document::StringField::new("b", "y".to_string(), crate::document::Store::NO)
                .unwrap(),
        );
        let boxed: Vec<String> = doc
            .iterator()
            .map(|f| f.unwrap().name().to_string())
            .collect();
        let fast: Vec<String> = doc
            .fields_iter()
            .map(|f| f.unwrap().name().to_string())
            .collect();
        assert!(matches!(doc.fields_iter(), FieldsIter::Shared(_)));
        assert_eq!(boxed, fast);
        assert_eq!(fast, ["a", "b"]);
    }

    #[test]
    fn index_options_ordinals_match_java() {
        assert_eq!(IndexOptions::NONE as usize, 0);
        assert_eq!(IndexOptions::DOCS as usize, 1);
        assert_eq!(IndexOptions::DOCS_AND_FREQS as usize, 2);
        assert_eq!(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS as usize, 3);
        assert_eq!(
            IndexOptions::DOCS_AND_FREQS_AND_POSITIONS_AND_OFFSETS as usize,
            4
        );
        assert_eq!(IndexOptions::DOCS_AND_CUSTOM_FREQS as usize, 5);
    }

    #[test]
    fn index_options_subsumes_matches_java() {
        // DOCS_AND_CUSTOM_FREQS is encoded like DOCS_AND_FREQS, so it is treated
        // as that option for subsumes comparisons.
        assert!(!IndexOptions::DOCS_AND_FREQS.subsumes(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS));
        assert!(!IndexOptions::DOCS_AND_CUSTOM_FREQS
            .subsumes(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS));
        assert!(IndexOptions::DOCS_AND_CUSTOM_FREQS.subsumes(IndexOptions::DOCS));
        assert!(IndexOptions::DOCS_AND_CUSTOM_FREQS.subsumes(IndexOptions::DOCS_AND_FREQS));
        assert!(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS
            .subsumes(IndexOptions::DOCS_AND_CUSTOM_FREQS));
    }

    #[test]
    fn doc_values_type_ordinals_match_java() {
        assert_eq!(DocValuesType::NONE as usize, 0);
        assert_eq!(DocValuesType::NUMERIC as usize, 1);
        assert_eq!(DocValuesType::BINARY as usize, 2);
        assert_eq!(DocValuesType::SORTED as usize, 3);
        assert_eq!(DocValuesType::SORTED_NUMERIC as usize, 4);
        assert_eq!(DocValuesType::SORTED_SET as usize, 5);
    }

    #[test]
    fn doc_values_skip_index_type_ordinals_match_java() {
        assert_eq!(DocValuesSkipIndexType::NONE as usize, 0);
        assert_eq!(DocValuesSkipIndexType::RANGE as usize, 1);
    }

    #[test]
    fn vector_encoding_byte_size_match_java() {
        assert_eq!(VectorEncoding::BYTE.byte_size(), 1);
        assert_eq!(VectorEncoding::FLOAT32.byte_size(), 4);
    }

    #[test]
    fn vector_encoding_ordinals_match_java() {
        assert_eq!(VectorEncoding::BYTE as usize, 0);
        assert_eq!(VectorEncoding::FLOAT32 as usize, 1);
    }

    #[test]
    fn vector_similarity_function_ordinals_match_java() {
        assert_eq!(VectorSimilarityFunction::EUCLIDEAN as usize, 0);
        assert_eq!(VectorSimilarityFunction::DOT_PRODUCT as usize, 1);
        assert_eq!(VectorSimilarityFunction::COSINE as usize, 2);
        assert_eq!(VectorSimilarityFunction::MAXIMUM_INNER_PRODUCT as usize, 3);
    }

    #[test]
    fn vector_similarity_byte_comparisons_use_signed_arithmetic() {
        // Java VectorUtil treats byte vectors as signed for every similarity function.
        let a = [0xFFu8, 0x00]; // -1, 0 as signed bytes
        let b = [0x01u8, 0x00]; //  1, 0 as signed bytes

        // Dot product of [-1, 0] and [1, 0] is -1, scaled by 2^15 * 2.
        let dot = VectorSimilarityFunction::DOT_PRODUCT
            .compare_bytes(&a, &b)
            .unwrap();
        let expected_dot = 0.5f32 - 1.0 / ((a.len() * (1 << 15)) as f32);
        assert!(
            (dot - expected_dot).abs() < 1e-6,
            "dot product score should be ~{expected_dot}"
        );

        // Maximum inner product of [-1, 0] and [1, 0] is -1 -> scaled to 1/2.
        let mip = VectorSimilarityFunction::MAXIMUM_INNER_PRODUCT
            .compare_bytes(&a, &b)
            .unwrap();
        assert!(
            (mip - 0.5f32).abs() < f32::EPSILON,
            "MIP score should be 0.5"
        );

        // Euclidean distance squared of [-1, 0] and [1, 0] is 4.
        let euclid = VectorSimilarityFunction::EUCLIDEAN
            .compare_bytes(&a, &b)
            .unwrap();
        assert!(
            (euclid - 1.0 / 5.0).abs() < 1e-6,
            "euclidean score should be 1/5"
        );
    }

    #[test]
    fn point_values_constants_match_java() {
        assert_eq!(MAX_NUM_BYTES, 16);
        assert_eq!(MAX_DIMENSIONS, 16);
        assert_eq!(MAX_INDEX_DIMENSIONS, 8);
    }

    #[test]
    fn stored_field_data_input_wraps_byte_array_input() {
        let input_src = vec![0x01, 0x02, 0x03];
        let mut input = ByteArrayDataInput::new(&input_src);
        let mut stored = StoredFieldDataInput::from_byte_array_input(&mut input);
        assert_eq!(stored.length(), 3);
        assert_eq!(stored.data_input().read_byte().unwrap(), 0x01);
    }
}
