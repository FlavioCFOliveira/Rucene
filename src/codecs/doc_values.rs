//! Doc-values format base traits.
//!
//! Equivalent to `org.apache.lucene.codecs.DocValuesFormat`,
//! `DocValuesConsumer` and `DocValuesProducer`.
//!
//! These traits provide the abstract read/write API for per-document columnar
//! values (numeric, binary, sorted, sorted-set and sorted-numeric). Concrete
//! codecs implement the format-specific encoding underneath this API.
//!
//! The per-document value iterators are re-exported from
//! [`crate::index::doc_values`] so that the codec layer and the index layer
//! share the same iterator contract (position via `next_doc`/`advance`, value
//! retrieval only after the iterator is positioned on a doc that has a value).

#![deny(unsafe_code)]

use std::fmt;
use std::sync::{Arc, LazyLock, RwLock};

use crate::util::spi::{NamedSPI, NamedSPILoader};

use crate::error::{LuceneError, Result};

pub use crate::index::doc_values::{
    BinaryDocValues, DocValues, DocValuesIterator, DocValuesSkipper, EmptyBinaryDocValues,
    EmptyDocValuesProducer, EmptyNumericDocValues, EmptySortedDocValues, NumericDocValues,
    SingletonSortedNumericDocValues, SingletonSortedSetDocValues, SortedDocValues,
    SortedNumericDocValues, SortedSetDocValues,
};

use super::postings::MergeState;
use super::state::{SegmentReadState, SegmentWriteState};
use super::stub::FieldInfo;

// -----------------------------------------------------------------------------
// Producer
// -----------------------------------------------------------------------------

/// Reads doc-values fields from a segment.
///
/// Equivalent to `org.apache.lucene.codecs.DocValuesProducer`.
/// The five value getters and the skipper return **single-threaded** views, as
/// Lucene's do: `DocValuesProducer.getNumeric` and its siblings document that
/// "the returned instance need not be thread-safe: it will only be used by a
/// single thread", and `LeafReader.getNumericDocValues` repeats it. The
/// producer itself is shared by the reader and so stays `Send + Sync`; the
/// views it hands out are not, which is what lets them hold a cursor over the
/// data file instead of a copy of its contents.
pub trait DocValuesProducer: Send + Sync + fmt::Debug {
    /// Returns the numeric values for the given field.
    ///
    /// Java's return value is nullable: a producer with no values of this
    /// kind for the field answers `null` — `PerFieldDocValuesFormat` for a
    /// field it has no producer for (`codecs/perfield/PerFieldDocValuesFormat.java:313-347`),
    /// `SlowCompositeCodecReaderWrapper` when no wrapped reader has the field
    /// (`MultiDocValues.java`). `None` is that `null`.
    fn get_numeric(&self, field: &FieldInfo) -> Result<Option<Box<dyn NumericDocValues>>>;

    /// Returns the binary values for the given field.
    ///
    /// Java's return value is nullable: a producer with no values of this
    /// kind for the field answers `null` — `PerFieldDocValuesFormat` for a
    /// field it has no producer for (`codecs/perfield/PerFieldDocValuesFormat.java:313-347`),
    /// `SlowCompositeCodecReaderWrapper` when no wrapped reader has the field
    /// (`MultiDocValues.java`). `None` is that `null`.
    fn get_binary(&self, field: &FieldInfo) -> Result<Option<Box<dyn BinaryDocValues>>>;

    /// Returns the sorted values for the given field.
    ///
    /// Java's return value is nullable: a producer with no values of this
    /// kind for the field answers `null` — `PerFieldDocValuesFormat` for a
    /// field it has no producer for (`codecs/perfield/PerFieldDocValuesFormat.java:313-347`),
    /// `SlowCompositeCodecReaderWrapper` when no wrapped reader has the field
    /// (`MultiDocValues.java`). `None` is that `null`.
    fn get_sorted(&self, field: &FieldInfo) -> Result<Option<Box<dyn SortedDocValues>>>;

    /// Returns the sorted-numeric values for the given field.
    ///
    /// Java's return value is nullable: a producer with no values of this
    /// kind for the field answers `null` — `PerFieldDocValuesFormat` for a
    /// field it has no producer for (`codecs/perfield/PerFieldDocValuesFormat.java:313-347`),
    /// `SlowCompositeCodecReaderWrapper` when no wrapped reader has the field
    /// (`MultiDocValues.java`). `None` is that `null`.
    fn get_sorted_numeric(
        &self,
        field: &FieldInfo,
    ) -> Result<Option<Box<dyn SortedNumericDocValues>>>;

    /// Returns the sorted-set values for the given field.
    ///
    /// Java's return value is nullable: a producer with no values of this
    /// kind for the field answers `null` — `PerFieldDocValuesFormat` for a
    /// field it has no producer for (`codecs/perfield/PerFieldDocValuesFormat.java:313-347`),
    /// `SlowCompositeCodecReaderWrapper` when no wrapped reader has the field
    /// (`MultiDocValues.java`). `None` is that `null`.
    fn get_sorted_set(&self, field: &FieldInfo) -> Result<Option<Box<dyn SortedSetDocValues>>>;

    /// Returns the skip index for the given field, or `None` when this
    /// producer has none to offer.
    ///
    /// Equivalent to `DocValuesProducer.getSkipper(FieldInfo)`
    /// (`codecs/DocValuesProducer.java:78-83`), whose return value is nullable:
    /// `PerFieldDocValuesFormat` answers `null` for a field with no producer
    /// (`codecs/perfield/PerFieldDocValuesFormat.java:348-351`) and
    /// `SortingCodecReader` always does (`index/SortingCodecReader.java:718-721`).
    /// As in Java, the result is undefined when the field's
    /// `doc_values_skip_index_type` is `NONE`; readers check that first
    /// (`index/CodecReader.java:200-207`).
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::UnsupportedOperation`](crate::error::LuceneErrorKind::UnsupportedOperation) from producers that
    /// mirror Java's `EmptyDocValuesProducer`, whose `getSkipper` throws
    /// `UnsupportedOperationException` (`index/EmptyDocValuesProducer.java:54-57`),
    /// and any I/O error from opening the skip index.
    fn get_skipper(&self, field: &FieldInfo) -> Result<Option<Box<dyn DocValuesSkipper>>>;

    /// Checks consistency of this producer.
    fn check_integrity(&self) -> Result<()>;

    /// Returns an instance optimized for merging.
    fn get_merge_instance(&self) -> Result<Box<dyn DocValuesProducer>>;

    /// Closes this producer, releasing all resources.
    fn close(&self) -> Result<()>;
}

// -----------------------------------------------------------------------------
// Consumer
// -----------------------------------------------------------------------------

/// Dereferences the values a producer returned, as Java's callers dereference
/// them without a check: a `null` there raises `NullPointerException`
/// ([`LuceneError::null_pointer_with_message`]).
///
/// # Errors
///
/// Returns Java's `NullPointerException` when `values` is `None`.
pub(crate) fn non_null<T>(values: Option<T>, field: &FieldInfo) -> Result<T> {
    values.ok_or_else(|| {
        LuceneError::null_pointer_with_message(format!(
            "the producer has no values for field \"{}\"",
            field.name
        ))
    })
}

/// Writes doc-values fields for a segment.
///
/// Equivalent to `org.apache.lucene.codecs.DocValuesConsumer`.
pub trait DocValuesConsumer: Send + Sync + fmt::Debug {
    /// Writes a numeric doc-values field.
    fn add_numeric_field(
        &mut self,
        field: &FieldInfo,
        values: &dyn DocValuesProducer,
    ) -> Result<()>;

    /// Writes a binary doc-values field.
    fn add_binary_field(&mut self, field: &FieldInfo, values: &dyn DocValuesProducer)
        -> Result<()>;

    /// Writes a sorted doc-values field.
    fn add_sorted_field(&mut self, field: &FieldInfo, values: &dyn DocValuesProducer)
        -> Result<()>;

    /// Writes a sorted-numeric doc-values field.
    fn add_sorted_numeric_field(
        &mut self,
        field: &FieldInfo,
        values: &dyn DocValuesProducer,
    ) -> Result<()>;

    /// Writes a sorted-set doc-values field.
    fn add_sorted_set_field(
        &mut self,
        field: &FieldInfo,
        values: &dyn DocValuesProducer,
    ) -> Result<()>;

    /// Merges the doc-values fields from the readers in `merge_state`.
    ///
    /// Equivalent to `DocValuesConsumer.merge(MergeState)`. Every producer is
    /// checked for integrity first, then each field of the merged `FieldInfos`
    /// is dispatched by its doc-values type to
    /// [`merge_numeric_field`](Self::merge_numeric_field) and its four
    /// siblings.
    fn merge(&mut self, merge_state: &MergeState) -> Result<()> {
        for producer in merge_state.doc_values_producers.iter().flatten() {
            // `DocValuesConsumer.java:135`.
            merge_state.check_aborted()?;
            producer.check_integrity()?;
        }
        for merge_field_info in merge_state.merge_field_infos.iter() {
            match merge_field_info.get_doc_values_type() {
                DocValuesType::NONE => {}
                DocValuesType::NUMERIC => {
                    self.merge_numeric_field(merge_field_info, merge_state)?
                }
                DocValuesType::BINARY => self.merge_binary_field(merge_field_info, merge_state)?,
                DocValuesType::SORTED => self.merge_sorted_field(merge_field_info, merge_state)?,
                DocValuesType::SORTED_SET => {
                    self.merge_sorted_set_field(merge_field_info, merge_state)?
                }
                DocValuesType::SORTED_NUMERIC => {
                    self.merge_sorted_numeric_field(merge_field_info, merge_state)?
                }
            }
        }
        Ok(())
    }

    /// Merges one numeric field.
    ///
    /// Equivalent to `DocValuesConsumer.mergeNumericField(FieldInfo, MergeState)`.
    fn merge_numeric_field(&mut self, field: &FieldInfo, merge_state: &MergeState) -> Result<()> {
        let producer = MergedDocValuesProducer::new(field, merge_state, None);
        self.add_numeric_field(field, &producer)
    }

    /// Merges one binary field.
    ///
    /// Equivalent to `DocValuesConsumer.mergeBinaryField(FieldInfo, MergeState)`.
    fn merge_binary_field(&mut self, field: &FieldInfo, merge_state: &MergeState) -> Result<()> {
        let producer = MergedDocValuesProducer::new(field, merge_state, None);
        self.add_binary_field(field, &producer)
    }

    /// Merges one sorted-numeric field.
    ///
    /// Equivalent to `DocValuesConsumer.mergeSortedNumericField(FieldInfo, MergeState)`.
    fn merge_sorted_numeric_field(
        &mut self,
        field: &FieldInfo,
        merge_state: &MergeState,
    ) -> Result<()> {
        let producer = MergedDocValuesProducer::new(field, merge_state, None);
        self.add_sorted_numeric_field(field, &producer)
    }

    /// Merges one sorted field.
    ///
    /// Equivalent to `DocValuesConsumer.mergeSortedField(FieldInfo, MergeState)`,
    /// which runs in three steps: mark the terms still in use, build the
    /// ordinal map that conceptually performs the merge, then add the field.
    fn merge_sorted_field(&mut self, field: &FieldInfo, merge_state: &MergeState) -> Result<()> {
        let map = create_ordinal_map_for_sorted_dv(field, merge_state)?;
        let producer = MergedDocValuesProducer::new(field, merge_state, Some(Arc::new(map)));
        self.add_sorted_field(field, &producer)
    }

    /// Merges one sorted-set field.
    ///
    /// Equivalent to `DocValuesConsumer.mergeSortedSetField(FieldInfo, MergeState)`.
    fn merge_sorted_set_field(
        &mut self,
        field: &FieldInfo,
        merge_state: &MergeState,
    ) -> Result<()> {
        let to_merge = select_leaves_to_merge(field, merge_state)?;
        let map = create_ordinal_map_for_sorted_set_dv(to_merge, merge_state)?;
        let producer = MergedDocValuesProducer::new(field, merge_state, Some(Arc::new(map)));
        self.add_sorted_set_field(field, &producer)
    }

    /// Closes this consumer, releasing all resources.
    fn close(&mut self) -> Result<()>;
}

// -----------------------------------------------------------------------------
// Format
// -----------------------------------------------------------------------------

/// Encodes and decodes doc values (columnar per-document values).
///
/// Equivalent to `org.apache.lucene.codecs.DocValuesFormat`.
pub trait DocValuesFormat: Send + Sync + fmt::Debug {
    /// Returns this format's SPI name.
    fn name(&self) -> &str;

    /// Returns a consumer to write docvalues to the index.
    fn fields_consumer<'a>(
        &self,
        state: &SegmentWriteState<'a>,
    ) -> Result<Box<dyn DocValuesConsumer + 'a>>;

    /// Returns a producer to read docvalues from the index.
    fn fields_producer<'a>(
        &self,
        state: &SegmentReadState<'a>,
    ) -> Result<Box<dyn DocValuesProducer>>;

    /// This format as [`Any`](std::any::Any), for the `instanceof` tests Java
    /// code makes on a `DocValuesFormat` (`TestUtil.getDocValuesFormat(Codec, String)` narrows
    /// to `PerFieldDocValuesFormat`, `TestUtil.java:1409-1416`).
    ///
    /// **This has no counterpart in Lucene 10.6.1.** Java tests the run-time
    /// class of any object; a Rust trait object exposes its concrete type only
    /// through `Any`, which an implementation opts into by returning
    /// `Some(self)`. The default, `None`, answers `false` to every such test.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }
}

impl fmt::Display for dyn DocValuesFormat + '_ {
    /// Port of the concrete `DocValuesFormat.toString()`, which every
    /// implementation inherits: `"DocValuesFormat(name=" + name + ")"`.
    ///
    /// It hangs off the trait object rather than off each implementation
    /// because Rust cannot give [`fmt::Display`] a default body, but Java's
    /// method is concrete on the abstract class, so one implementation for
    /// `dyn DocValuesFormat` reproduces it for all.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DocValuesFormat(name={})", self.name())
    }
}

// -----------------------------------------------------------------------------
// Doc-values format registry
// -----------------------------------------------------------------------------

/// A registry mapping doc-values-format short names to [`DocValuesFormat`]
/// implementations.
///
/// Rust has no run-time service discovery, so formats
/// are registered explicitly with [`DocValuesFormatRegistry::register`] and
/// looked up by name with [`DocValuesFormatRegistry::for_name`].
#[derive(Debug, Clone)]
pub struct DocValuesFormatRegistry {
    /// The providers, kept by a [`NamedSPILoader`] exactly as Java's
    /// `DocValuesFormat.Holder.LOADER` keeps them: first registration for a
    /// name wins, lookups fail with the loader's message, and iteration is in
    /// insertion order.
    formats: Arc<RwLock<NamedSPILoader<dyn DocValuesFormat>>>,
}

impl Default for DocValuesFormatRegistry {
    fn default() -> Self {
        Self {
            formats: Arc::new(RwLock::new(NamedSPILoader::empty(
                "org.apache.lucene.codecs.DocValuesFormat",
            ))),
        }
    }
}

impl NamedSPI for dyn DocValuesFormat {
    /// Equivalent to `NamedSPILoader.NamedSPI.getName()`, which every
    /// `DocValuesFormat` implements by returning the name it was constructed with.
    fn get_name(&self) -> &str {
        self.name()
    }
}

impl DocValuesFormatRegistry {
    /// Registers a doc-values format under the given short name.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) if `name` is empty, contains
    /// characters other than ASCII alphanumerics, or is longer than 127 bytes.
    /// Returns [`LuceneErrorKind::IllegalState`](crate::error::LuceneErrorKind::IllegalState) if the name is already registered.
    pub fn register<F>(&self, name: impl Into<String>, format: F) -> Result<()>
    where
        F: DocValuesFormat + 'static,
    {
        let name = name.into();
        super::validate_service_name(&name)?;

        let mut formats = self
            .formats
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if formats.lookup(&name).is_ok() {
            return Err(LuceneError::illegal_state(format!(
                "doc-values format already registered: {name}"
            )));
        }
        formats.register_as(&name, Arc::new(format))?;
        Ok(())
    }

    /// Looks up a doc-values format by name.
    ///
    /// Returns `None` if no format has been registered under the given name.
    pub fn for_name(&self, name: &str) -> Option<Arc<dyn DocValuesFormat>> {
        self.formats
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lookup(name)
            .ok()
    }

    /// Looks up a doc-values format by name, failing as Lucene does.
    ///
    /// Equivalent to `DocValuesFormat.forName(String)`, which is
    /// `NamedSPILoader.lookup(String)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) with the loader's message,
    /// listing the available names, when no format is registered under
    /// `name`.
    pub fn lookup(&self, name: &str) -> Result<Arc<dyn DocValuesFormat>> {
        self.formats
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lookup(name)
    }

    /// Returns the names of all registered doc-values formats, in registration order.
    ///
    /// Equivalent to `NamedSPILoader.availableServices()`, the key set of
    /// Java's insertion-ordered `LinkedHashMap`.
    pub fn available_doc_values_formats(&self) -> Vec<String> {
        let formats = self
            .formats
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        formats
            .available_services()
            .into_iter()
            .map(str::to_string)
            .collect()
    }
}

/// Reloads the global registry from `classloader`, adding the
/// formats it has not seen.
///
/// Equivalent to `DocValuesFormat.reloadDocValuesFormats(ClassLoader)`, which is
/// `Holder.getLoader().reload(classloader)`: see
/// [`NamedSPILoader::reload`](crate::util::spi::NamedSPILoader::reload). Only
/// new names are added; an existing one is never removed or replaced.
///
/// # Errors
///
/// Returns whatever [`NamedSPILoader::reload`](crate::util::spi::NamedSPILoader::reload)
/// returns.
pub fn reload_doc_values_formats(
    classloader: &Arc<crate::util::resource_loader::ClassLoader>,
) -> Result<()> {
    GLOBAL_DOC_VALUES_REGISTRY
        .formats
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .reload(classloader)
}

/// The global registry.
///
/// Equivalent to `DocValuesFormat.Holder.LOADER`,
/// `new NamedSPILoader<>(DocValuesFormat.class)`: it scans `lucene-core`'s
/// loader ([`lucene_core_class_loader`](crate::util::spi::lucene_core_class_loader)),
/// whose `META-INF/services/org.apache.lucene.codecs.DocValuesFormat` lists
/// `Lucene90DocValuesFormat`, so `Lucene90` resolves by name without anyone
/// registering it.
static GLOBAL_DOC_VALUES_REGISTRY: LazyLock<DocValuesFormatRegistry> =
    LazyLock::new(|| DocValuesFormatRegistry {
        formats: Arc::new(RwLock::new(
            NamedSPILoader::new(
                &crate::util::spi::ServiceClass::new(
                    "org.apache.lucene.codecs.DocValuesFormat",
                    Arc::clone(crate::util::spi::lucene_core_class_loader()),
                ),
                None,
            )
            .expect("INVARIANT: lucene-core's doc-values format names are legal service names"),
        )),
    });

/// Looks up a doc-values format by name from the global registry.
///
/// Returns `None` if no format has been registered under the given name.
pub fn doc_values_for_name(name: &str) -> Option<Arc<dyn DocValuesFormat>> {
    GLOBAL_DOC_VALUES_REGISTRY.for_name(name)
}

/// Looks up a doc-values format by name from the global registry, failing as Lucene
/// does.
///
/// Equivalent to `DocValuesFormat.forName(String)`.
///
/// # Errors
///
/// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) with the loader's message when no
/// format is registered under `name`.
pub fn doc_values_lookup(name: &str) -> Result<Arc<dyn DocValuesFormat>> {
    GLOBAL_DOC_VALUES_REGISTRY.lookup(name)
}

/// Returns the names of all doc-values formats registered in the global
/// registry.
pub fn available_doc_values_formats() -> Vec<String> {
    GLOBAL_DOC_VALUES_REGISTRY.available_doc_values_formats()
}

/// Registers a doc-values format in the global registry.
///
/// This mirrors the service loading behind `DocValuesFormat.forName` in Apache
/// Lucene: the per-field format resolves the format name a segment's
/// field-info attributes record when it opens the segment for reading, so a
/// format that writes fields must be resolvable by name afterwards — including
/// when the same process merges or reopens segments it just wrote.
///
/// # Errors
///
/// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) if the name is invalid, or
/// [`LuceneErrorKind::IllegalState`](crate::error::LuceneErrorKind::IllegalState) if the name is already registered.
pub fn register_doc_values_format(
    name: impl Into<String>,
    format: impl DocValuesFormat + 'static,
) -> Result<()> {
    GLOBAL_DOC_VALUES_REGISTRY.register(name, format)
}

// -----------------------------------------------------------------------------
// No-op implementations
// -----------------------------------------------------------------------------

/// A no-op doc-values consumer.
///
/// Test-only: Lucene has no such class.
#[cfg(test)]
#[derive(Debug, Default, Clone)]
pub(crate) struct EmptyDocValuesConsumer;

#[cfg(test)]
impl DocValuesConsumer for EmptyDocValuesConsumer {
    fn add_numeric_field(
        &mut self,
        _field: &FieldInfo,
        _values: &dyn DocValuesProducer,
    ) -> Result<()> {
        Ok(())
    }

    fn add_binary_field(
        &mut self,
        _field: &FieldInfo,
        _values: &dyn DocValuesProducer,
    ) -> Result<()> {
        Ok(())
    }

    fn add_sorted_field(
        &mut self,
        _field: &FieldInfo,
        _values: &dyn DocValuesProducer,
    ) -> Result<()> {
        Ok(())
    }

    fn add_sorted_numeric_field(
        &mut self,
        _field: &FieldInfo,
        _values: &dyn DocValuesProducer,
    ) -> Result<()> {
        Ok(())
    }

    fn add_sorted_set_field(
        &mut self,
        _field: &FieldInfo,
        _values: &dyn DocValuesProducer,
    ) -> Result<()> {
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        Ok(())
    }
}

/// A no-op doc-values format.
///
/// Test-only: Lucene has no such class.
#[cfg(test)]
#[derive(Debug, Default, Clone)]
pub(crate) struct EmptyDocValuesFormat {
    name: String,
}

#[cfg(test)]
impl EmptyDocValuesFormat {
    /// Creates a new no-op doc-values format with the given SPI name.
    pub(crate) fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }
}

#[cfg(test)]
impl DocValuesFormat for EmptyDocValuesFormat {
    fn name(&self) -> &str {
        &self.name
    }

    fn fields_consumer<'a>(
        &self,
        _state: &SegmentWriteState<'a>,
    ) -> Result<Box<dyn DocValuesConsumer + 'a>> {
        Ok(Box::new(EmptyDocValuesConsumer))
    }

    fn fields_producer<'a>(
        &self,
        _state: &SegmentReadState<'a>,
    ) -> Result<Box<dyn DocValuesProducer>> {
        Ok(Box::new(EmptyDocValuesProducer))
    }
}

// -----------------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::LuceneErrorKind;
    use crate::search::{DocIdSetIterator, NO_MORE_DOCS};
    use std::sync::Arc;

    /// Three segments of sorted, multi-valued sorted-set and single-valued
    /// sorted-set doc values, with deletions in the second, opened as the
    /// codec readers a merge reads.
    fn merge_test_readers() -> (
        Arc<dyn crate::index::directory_reader::DirectoryReader>,
        Vec<Arc<dyn crate::index::codec_reader::CodecReader>>,
    ) {
        use crate::codecs::{register_codec, Lucene104Codec};
        use crate::document::{
            Document, SortedDocValuesField, SortedSetDocValuesField, Store, StringField,
        };
        use crate::index::index_writer::IndexWriter;
        use crate::index::index_writer_config::IndexWriterConfig;
        use crate::index::Term;
        use crate::store::{ByteBuffersDirectory, Directory};
        use crate::util::BytesRef;

        let _ = register_codec("Lucene104", Lucene104Codec::new());
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let config = IndexWriterConfig::new();
        config
            .set_merge_policy(Some(crate::index::merge_policy::NoMergePolicy::instance()))
            .unwrap();
        let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
        let term = |s: String| BytesRef::new(s.into_bytes());
        for segment in 0..3 {
            for i in 0..40 {
                let n = segment * 25 + i * 3 % 37;
                let mut doc = Document::new();
                doc.add(StringField::new("id", format!("{segment}-{i}"), Store::NO).unwrap());
                doc.add(SortedDocValuesField::new("s", term(format!("s{n:03}"))));
                doc.add(SortedSetDocValuesField::new("ss", term(format!("a{n:03}"))));
                doc.add(SortedSetDocValuesField::new(
                    "ss",
                    term(format!("b{:03}", n / 2)),
                ));
                doc.add(SortedSetDocValuesField::new(
                    "ss1",
                    term(format!("c{n:03}")),
                ));
                writer.add_document(&doc).unwrap();
            }
            if segment == 1 {
                let deleted = (0..40)
                    .step_by(3)
                    .map(|i| Term::from_text("id", &format!("1-{i}")))
                    .collect();
                writer.delete_documents_by_terms(deleted).unwrap();
            }
            writer.commit().unwrap();
        }
        writer.close().unwrap();
        let reader = crate::index::directory_reader::open(dir).unwrap();
        let readers = Arc::clone(&reader)
            .leaves()
            .unwrap()
            .iter()
            .map(|leaf| leaf.leaf_reader().as_codec_reader().unwrap())
            .collect();
        (reader, readers)
    }

    /// The terms `terms` yields, with their ordinals.
    fn walk(mut terms: Box<dyn TermsEnum + '_>) -> Vec<(i64, Vec<u8>)> {
        let mut walked = Vec::new();
        while let Some(term) = terms.next().unwrap() {
            let term = term.slice().to_vec();
            walked.push((terms.ord().unwrap(), term));
        }
        walked
    }

    /// Regression for rmp #662: the merged sorted and sorted-set doc values
    /// answer `termsEnum()` with `DocValuesConsumer.MergedTermsEnum`
    /// (`DocValuesConsumer.java:808-815, 1043-1050`), which walks the merged
    /// dictionary in ordinal order: the same terms `lookupOrd` reads, without
    /// a lookup per term.
    #[test]
    fn merged_sorted_doc_values_terms_enum_is_the_merged_terms_enum() {
        use crate::index::merge::MergeState;
        use crate::index::segment_info::SegmentInfo;
        use crate::store::ByteBuffersDirectory;
        use crate::util::extra::Version;
        use crate::util::string_helper::StringHelper;

        let (reader, readers) = merge_test_readers();
        assert_eq!(readers.len(), 3);
        let segment_info = SegmentInfo::new(
            Arc::new(ByteBuffersDirectory::new()),
            Version::LUCENE_10_5_0,
            Some(Version::LUCENE_10_5_0),
            "_m".to_string(),
            -1,
            false,
            false,
            Arc::new(crate::codecs::Lucene104Codec::new()),
            std::collections::HashMap::new(),
            StringHelper::random_id(),
            std::collections::HashMap::new(),
            None,
        )
        .unwrap();
        let merge_state = MergeState::from_readers(
            &readers,
            segment_info,
            Arc::new(crate::util::NoOutputInfoStream),
            None,
            None,
        )
        .unwrap();
        let field = |name: &str| merge_state.field_infos[0].field_info(name).unwrap();
        let is_merged_terms_enum = |terms: &(dyn TermsEnum + '_)| {
            terms
                .to_string()
                .contains("DocValuesConsumer$MergedTermsEnum@")
        };

        // Sorted.
        let map = Arc::new(create_ordinal_map_for_sorted_dv(field("s"), &merge_state).unwrap());
        let mut by_ord =
            get_merged_sorted_doc_values(field("s"), &merge_state, Arc::clone(&map)).unwrap();
        let count = by_ord.get_value_count().unwrap();
        let expected: Vec<(i64, Vec<u8>)> = (0..count)
            .map(|ord| {
                (
                    i64::from(ord),
                    by_ord.lookup_ord(ord).unwrap().slice().to_vec(),
                )
            })
            .collect();
        let mut merged = get_merged_sorted_doc_values(field("s"), &merge_state, map).unwrap();
        let terms = merged.terms_enum().unwrap();
        assert!(is_merged_terms_enum(terms.as_ref()));
        assert_eq!(walk(terms), expected);

        // Sorted set, multi-valued and all-singleton.
        for name in ["ss", "ss1"] {
            let to_merge = select_leaves_to_merge(field(name), &merge_state).unwrap();
            let map =
                Arc::new(create_ordinal_map_for_sorted_set_dv(to_merge, &merge_state).unwrap());
            let mut by_ord =
                get_merged_sorted_set_doc_values(field(name), &merge_state, Arc::clone(&map))
                    .unwrap();
            assert_eq!(by_ord.is_singleton(), name == "ss1");
            let count = by_ord.get_value_count().unwrap();
            let expected: Vec<(i64, Vec<u8>)> = (0..count)
                .map(|ord| (ord, by_ord.lookup_ord(ord).unwrap().slice().to_vec()))
                .collect();
            let mut merged =
                get_merged_sorted_set_doc_values(field(name), &merge_state, map).unwrap();
            let terms = merged.terms_enum().unwrap();
            assert!(is_merged_terms_enum(terms.as_ref()));
            assert_eq!(walk(terms), expected);
        }
        drop(merge_state);
        reader.close().unwrap();
    }

    /// Java's empty doc values `longValue()` body is `assert false`
    /// (`DocValues.java:100-101`): under `-ea` (debug builds) the call fails the
    /// assertion; this port reports an error without assertions.
    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "assertion failed: false"))]
    fn empty_numeric_doc_values_returns_no_docs() {
        let mut values = EmptyNumericDocValues::new();
        assert_eq!(values.doc_id(), -1);
        assert_eq!(values.next_doc().unwrap(), NO_MORE_DOCS);
        assert!(!values.advance_exact(0).unwrap());
        assert!(values.long_value().is_err());
    }

    /// Java's empty doc values `binaryValue()` body is `assert false`
    /// (`DocValues.java:61-62`): under `-ea` (debug builds) the call fails the
    /// assertion; this port reports an error without assertions.
    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "assertion failed: false"))]
    fn empty_binary_doc_values_returns_no_docs() {
        let mut values = EmptyBinaryDocValues::new();
        assert_eq!(values.next_doc().unwrap(), NO_MORE_DOCS);
        assert!(values.binary_value().is_err());
    }

    /// Java's empty doc values `ordValue()` body is `assert false`
    /// (`DocValues.java:141-142`): under `-ea` (debug builds) the call fails the
    /// assertion; this port reports an error without assertions.
    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "assertion failed: false"))]
    fn empty_sorted_doc_values_has_no_values() {
        let mut values = EmptySortedDocValues::new();
        assert_eq!(values.get_value_count().unwrap(), 0);
        assert_eq!(values.lookup_ord(0).unwrap().length, 0);
        assert!(values.ord_value().is_err());
    }

    #[test]
    fn empty_sorted_numeric_doc_values_counts_one_value() {
        let mut values = DocValues::empty_sorted_numeric();
        assert!(!values.advance_exact(0).unwrap());
        // `singleton(emptyNumeric()).docValueCount()` is `1`.
        assert_eq!(values.doc_value_count().unwrap(), 1);
    }

    #[test]
    fn empty_sorted_set_doc_values_has_empty_dictionary() {
        let mut values = DocValues::empty_sorted_set();
        assert!(!values.advance_exact(0).unwrap());
        assert_eq!(values.get_value_count().unwrap(), 0);
        assert_eq!(values.lookup_ord(0).unwrap().length, 0);
    }

    /// `EmptyDocValuesProducer.getSkipper` throws
    /// `UnsupportedOperationException` (`index/EmptyDocValuesProducer.java:54-57`);
    /// it never hands out a skipper whose `advance` cannot reach `NO_MORE_DOCS`.
    #[test]
    fn empty_doc_values_producer_get_skipper_is_unsupported() {
        let producer = EmptyDocValuesProducer;
        let field = FieldInfo::default();
        match producer.get_skipper(&field) {
            Err(ref __lerr)
                if matches!(&__lerr.kind, LuceneErrorKind::UnsupportedOperation { .. }) => {}
            Err(other) => panic!("expected UnsupportedOperation, got {other:?}"),
            Ok(_) => panic!("expected UnsupportedOperation, got a skipper"),
        }
    }

    #[test]
    fn empty_doc_values_consumer_accepts_all_fields() {
        let mut consumer = EmptyDocValuesConsumer;
        let producer = EmptyDocValuesProducer;
        let field = FieldInfo::default();
        consumer.add_numeric_field(&field, &producer).unwrap();
        consumer.add_binary_field(&field, &producer).unwrap();
        consumer.add_sorted_field(&field, &producer).unwrap();
        consumer
            .add_sorted_numeric_field(&field, &producer)
            .unwrap();
        consumer.add_sorted_set_field(&field, &producer).unwrap();
        consumer.close().unwrap();
    }

    #[test]
    fn empty_doc_values_format_name_and_factories() {
        use crate::codecs::stub::BufferedUpdates;
        use crate::index::FieldInfos;

        let format = EmptyDocValuesFormat::new("EmptyDV");
        assert_eq!(format.name(), "EmptyDV");

        let dir: Arc<dyn crate::store::Directory> =
            Arc::new(crate::store::ByteBuffersDirectory::default());
        let context = &*crate::store::DEFAULT_IO_CONTEXT;
        let field_infos = FieldInfos::default();
        let segment_info = crate::codecs::tests::test_segment_info("test", 10);
        let state = SegmentWriteState::new(
            &crate::util::NoOutputInfoStream,
            Arc::clone(&dir),
            &segment_info,
            &field_infos,
            Box::leak(Box::new(BufferedUpdates::default())),
            context,
        );
        let _consumer = format.fields_consumer(&state).unwrap();

        let read_state = SegmentReadState::new(dir.clone(), &segment_info, &field_infos, context);
        let _producer = format.fields_producer(&read_state).unwrap();
    }
}

// -----------------------------------------------------------------------------
// Merging
// -----------------------------------------------------------------------------
//
// Ported from the merge machinery of `org.apache.lucene.codecs.DocValuesConsumer`.
//
// Java builds each merged view as an anonymous `DocValuesProducer` handed to
// `addNumericField` and friends, which pull the merged iterator back out when
// they are ready to write. This port keeps that shape: the merged view is a
// borrowing adapter over the `MergeState`, so the consumer sees exactly the
// producer-shaped API Lucene gives it and the iterator is still built lazily,
// on the consumer's own schedule.

use crate::index::doc_values::OrdinalMap;
use crate::index::merge::{DocIDMerger, DocIDMergerSub, DocMap};
use crate::index::terms::{SeekStatus, TermState, TermsEnum};
use crate::index::DocValuesType;
use crate::search::doc_id_set_iterator::{DocIdSetIterator, NO_MORE_DOCS};
use crate::util::{AttributeSource, BytesRef, LongBitSet};

/// The acceptable overhead ratio Lucene passes when it builds a merge-time
/// ordinal map.
///
/// Equivalent to `PackedInts.COMPACT`, which `DocValuesConsumer` uses for both
/// `OrdinalMap.build` calls: a merge writes the map once and reads it once, so
/// the smallest encoding wins over the fastest.
const COMPACT: f32 = 0.0;

/// One sub-reader's numeric values, as the merger walks them.
///
/// Equivalent to `DocValuesConsumer.NumericDocValuesSub`.
pub(crate) struct NumericDocValuesSub {
    pub(crate) doc_map: DocMap,
    /// The constant `doc_map` adds, when that is all it does.
    pub(crate) doc_base: Option<i32>,
    pub(crate) values: Box<dyn NumericDocValues>,
    pub(crate) mapped_doc_id: i32,
}

impl DocIDMergerSub for NumericDocValuesSub {
    fn next_doc(&mut self) -> Result<i32> {
        self.values.next_doc()
    }
    fn doc_map(&self) -> &DocMap {
        &self.doc_map
    }
    #[inline]
    fn doc_base(&self) -> Option<i32> {
        self.doc_base
    }
    fn mapped_doc_id(&self) -> i32 {
        self.mapped_doc_id
    }
    fn set_mapped_doc_id(&mut self, doc_id: i32) {
        self.mapped_doc_id = doc_id;
    }
}

/// One sub-reader's binary values.
///
/// Equivalent to `DocValuesConsumer.BinaryDocValuesSub`.
struct BinaryDocValuesSub {
    doc_map: DocMap,
    /// The constant `doc_map` adds, when that is all it does.
    doc_base: Option<i32>,
    values: Box<dyn BinaryDocValues>,
    mapped_doc_id: i32,
}

impl DocIDMergerSub for BinaryDocValuesSub {
    fn next_doc(&mut self) -> Result<i32> {
        self.values.next_doc()
    }
    fn doc_map(&self) -> &DocMap {
        &self.doc_map
    }
    #[inline]
    fn doc_base(&self) -> Option<i32> {
        self.doc_base
    }
    fn mapped_doc_id(&self) -> i32 {
        self.mapped_doc_id
    }
    fn set_mapped_doc_id(&mut self, doc_id: i32) {
        self.mapped_doc_id = doc_id;
    }
}

/// One sub-reader's sorted values, with the map from its ordinals to global
/// ones.
///
/// Equivalent to `DocValuesConsumer.SortedDocValuesSub`.
struct SortedDocValuesSub {
    doc_map: DocMap,
    /// The constant `doc_map` adds, when that is all it does.
    doc_base: Option<i32>,
    values: Box<dyn SortedDocValues>,
    map: Arc<OrdinalMap>,
    segment: usize,
    mapped_doc_id: i32,
}

impl DocIDMergerSub for SortedDocValuesSub {
    fn next_doc(&mut self) -> Result<i32> {
        self.values.next_doc()
    }
    fn doc_map(&self) -> &DocMap {
        &self.doc_map
    }
    #[inline]
    fn doc_base(&self) -> Option<i32> {
        self.doc_base
    }
    fn mapped_doc_id(&self) -> i32 {
        self.mapped_doc_id
    }
    fn set_mapped_doc_id(&mut self, doc_id: i32) {
        self.mapped_doc_id = doc_id;
    }
}

/// One sub-reader's sorted-numeric values.
///
/// Equivalent to `DocValuesConsumer.SortedNumericDocValuesSub`.
struct SortedNumericDocValuesSub {
    doc_map: DocMap,
    /// The constant `doc_map` adds, when that is all it does.
    doc_base: Option<i32>,
    values: Box<dyn SortedNumericDocValues>,
    mapped_doc_id: i32,
}

impl DocIDMergerSub for SortedNumericDocValuesSub {
    fn next_doc(&mut self) -> Result<i32> {
        self.values.next_doc()
    }
    fn doc_map(&self) -> &DocMap {
        &self.doc_map
    }
    #[inline]
    fn doc_base(&self) -> Option<i32> {
        self.doc_base
    }
    fn mapped_doc_id(&self) -> i32 {
        self.mapped_doc_id
    }
    fn set_mapped_doc_id(&mut self, doc_id: i32) {
        self.mapped_doc_id = doc_id;
    }
}

/// One sub-reader's sorted-set values, with the map from its ordinals to global
/// ones.
///
/// Equivalent to `DocValuesConsumer.SortedSetDocValuesSub`.
struct SortedSetDocValuesSub {
    doc_map: DocMap,
    /// The constant `doc_map` adds, when that is all it does.
    doc_base: Option<i32>,
    values: Box<dyn SortedSetDocValues>,
    map: Arc<OrdinalMap>,
    segment: usize,
    mapped_doc_id: i32,
}

impl std::fmt::Display for SortedSetDocValuesSub {
    /// Equivalent to `SortedSetDocValuesSub.toString()`:
    /// `"SortedSetDocValuesSub(mappedDocID=" + mappedDocID + " values=" + values + ")"`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "SortedSetDocValuesSub(mappedDocID={} values={})",
            self.mapped_doc_id,
            self.values.java_to_string()
        )
    }
}

impl DocIDMergerSub for SortedSetDocValuesSub {
    fn next_doc(&mut self) -> Result<i32> {
        self.values.next_doc()
    }
    fn doc_map(&self) -> &DocMap {
        &self.doc_map
    }
    #[inline]
    fn doc_base(&self) -> Option<i32> {
        self.doc_base
    }
    fn mapped_doc_id(&self) -> i32 {
        self.mapped_doc_id
    }
    fn set_mapped_doc_id(&mut self, doc_id: i32) {
        self.mapped_doc_id = doc_id;
    }
}

/// Returns each sub-reader's view of `field`, or `None` where the sub does not
/// carry it with the requested doc-values type.
///
/// This is the loop `getMergedNumericDocValues` and its four siblings all open
/// with: look the field up in the sub's own `FieldInfos`, check the type
/// matches, and only then ask the producer for it.
fn sub_field_info<'a>(
    merge_state: &'a MergeState,
    index: usize,
    field: &FieldInfo,
    expected: DocValuesType,
) -> Option<&'a FieldInfo> {
    let reader_field_info = merge_state
        .field_infos
        .get(index)?
        .field_info(&field.name)?;
    if reader_field_info.get_doc_values_type() == expected {
        Some(reader_field_info)
    } else {
        None
    }
}

/// Fails the way Java's merged iterators do when asked to seek.
///
/// The merged views produced here are strictly forward-only: every one of
/// Lucene's anonymous merge iterators throws `UnsupportedOperationException`
/// from `advance` and `advanceExact`, because a merge only ever walks the
/// merged doc-id space once, in order.
fn merge_iterator_is_forward_only() -> LuceneError {
    // `new UnsupportedOperationException()`, no message
    // (`DocValuesConsumer.java:258-263` and the other merged iterators).
    LuceneError::unsupported_operation(String::new())
}

macro_rules! merged_iterator_common {
    () => {
        fn doc_id(&self) -> i32 {
            self.doc_id
        }

        fn advance(&mut self, _target: i32) -> Result<i32> {
            Err(merge_iterator_is_forward_only())
        }

        fn cost(&self) -> i64 {
            self.cost
        }
    };
}

macro_rules! merged_advance_exact {
    () => {
        fn advance_exact(&mut self, _target: i32) -> Result<bool> {
            Err(merge_iterator_is_forward_only())
        }
    };
}

// -- Numeric ------------------------------------------------------------------

/// The merged numeric view over a set of sub-readers.
struct MergedNumericDocValues {
    merger: DocIDMerger<NumericDocValuesSub>,
    doc_id: i32,
    cost: i64,
    exhausted: bool,
}

impl DocIdSetIterator for MergedNumericDocValues {
    /// `DocValuesConsumer$2` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.codecs.DocValuesConsumer$2",
        )
    }
    merged_iterator_common!();

    fn next_doc(&mut self) -> Result<i32> {
        match self.merger.next_sub()? {
            Some(sub) => self.doc_id = sub.mapped_doc_id(),
            None => {
                self.doc_id = NO_MORE_DOCS;
                self.exhausted = true;
            }
        }
        Ok(self.doc_id)
    }
}

impl DocValuesIterator for MergedNumericDocValues {
    merged_advance_exact!();
}

impl NumericDocValues for MergedNumericDocValues {
    fn long_value(&self) -> Result<i64> {
        match self.merger.current_sub() {
            Some(sub) if !self.exhausted => sub.values.long_value(),
            _ => Err(LuceneError::illegal_state(
                "no current document in the merged numeric doc values".to_string(),
            )),
        }
    }
}

/// Merges the numeric values of `subs` into one forward-only iterator.
///
/// Equivalent to `DocValuesConsumer.mergeNumericValues(List, boolean)`.
pub(crate) fn merge_numeric_values(
    subs: Vec<NumericDocValuesSub>,
    index_is_sorted: bool,
) -> Result<Box<dyn NumericDocValues>> {
    let cost = subs.iter().map(|sub| sub.values.cost()).sum();
    Ok(Box::new(MergedNumericDocValues {
        merger: DocIDMerger::new(subs, index_is_sorted)?,
        doc_id: -1,
        cost,
        exhausted: false,
    }))
}

/// Builds the merged numeric view of `field` over every sub-reader.
///
/// Equivalent to `DocValuesConsumer.getMergedNumericDocValues(MergeState, FieldInfo)`.
pub fn get_merged_numeric_doc_values(
    merge_state: &MergeState,
    field: &FieldInfo,
) -> Result<Box<dyn NumericDocValues>> {
    let mut subs = Vec::new();
    debug_assert_eq!(
        merge_state.doc_maps.len(),
        merge_state.doc_values_producers.len()
    );
    for i in 0..merge_state.doc_values_producers.len() {
        let Some(producer) = merge_state.doc_values_producers[i].as_ref() else {
            continue;
        };
        let Some(reader_field_info) = sub_field_info(merge_state, i, field, DocValuesType::NUMERIC)
        else {
            continue;
        };
        // `if (values != null) subs.add(...)` (`DocValuesConsumer.java:218-219`).
        let Some(values) = producer.get_numeric(reader_field_info)? else {
            continue;
        };
        debug_assert!(values.doc_id() == -1);
        subs.push(NumericDocValuesSub {
            doc_map: Arc::clone(&merge_state.doc_maps[i]),
            doc_base: merge_state.doc_base(i),
            values,
            mapped_doc_id: -1,
        });
    }
    merge_numeric_values(subs, merge_state.needs_index_sort)
}

// -- Binary -------------------------------------------------------------------

/// The merged binary view over a set of sub-readers.
struct MergedBinaryDocValues {
    merger: DocIDMerger<BinaryDocValuesSub>,
    doc_id: i32,
    cost: i64,
    exhausted: bool,
}

impl DocIdSetIterator for MergedBinaryDocValues {
    /// `DocValuesConsumer$4` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.codecs.DocValuesConsumer$4",
        )
    }
    merged_iterator_common!();

    fn next_doc(&mut self) -> Result<i32> {
        match self.merger.next_sub()? {
            Some(sub) => self.doc_id = sub.mapped_doc_id(),
            None => {
                self.doc_id = NO_MORE_DOCS;
                self.exhausted = true;
            }
        }
        Ok(self.doc_id)
    }
}

impl DocValuesIterator for MergedBinaryDocValues {
    merged_advance_exact!();
}

impl BinaryDocValues for MergedBinaryDocValues {
    fn binary_value(&self) -> Result<BytesRef> {
        match self.merger.current_sub() {
            Some(sub) if !self.exhausted => sub.values.binary_value(),
            _ => Err(LuceneError::illegal_state(
                "no current document in the merged binary doc values".to_string(),
            )),
        }
    }
}

/// Builds the merged binary view of `field` over every sub-reader.
///
/// Equivalent to `DocValuesConsumer.getMergedBinaryDocValues(FieldInfo, MergeState)`.
pub fn get_merged_binary_doc_values(
    field: &FieldInfo,
    merge_state: &MergeState,
) -> Result<Box<dyn BinaryDocValues>> {
    let mut subs = Vec::new();
    let mut cost = 0i64;
    for i in 0..merge_state.doc_values_producers.len() {
        let Some(producer) = merge_state.doc_values_producers[i].as_ref() else {
            continue;
        };
        let Some(reader_field_info) = sub_field_info(merge_state, i, field, DocValuesType::BINARY)
        else {
            continue;
        };
        // `if (values != null)` (`DocValuesConsumer.java:336-339`).
        let Some(values) = producer.get_binary(reader_field_info)? else {
            continue;
        };
        cost += values.cost();
        debug_assert!(values.doc_id() == -1);
        subs.push(BinaryDocValuesSub {
            doc_map: Arc::clone(&merge_state.doc_maps[i]),
            doc_base: merge_state.doc_base(i),
            values,
            mapped_doc_id: -1,
        });
    }
    Ok(Box::new(MergedBinaryDocValues {
        merger: DocIDMerger::new(subs, merge_state.needs_index_sort)?,
        doc_id: -1,
        cost,
        exhausted: false,
    }))
}

// -- Sorted numeric -----------------------------------------------------------

/// The merged sorted-numeric view over a set of sub-readers.
struct MergedSortedNumericDocValues {
    merger: DocIDMerger<SortedNumericDocValuesSub>,
    doc_id: i32,
    cost: i64,
    exhausted: bool,
}

impl DocIdSetIterator for MergedSortedNumericDocValues {
    /// `DocValuesConsumer$6` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.codecs.DocValuesConsumer$6",
        )
    }
    merged_iterator_common!();

    fn next_doc(&mut self) -> Result<i32> {
        match self.merger.next_sub()? {
            Some(sub) => self.doc_id = sub.mapped_doc_id(),
            None => {
                self.doc_id = NO_MORE_DOCS;
                self.exhausted = true;
            }
        }
        Ok(self.doc_id)
    }
}

impl DocValuesIterator for MergedSortedNumericDocValues {
    merged_advance_exact!();
}

impl SortedNumericDocValues for MergedSortedNumericDocValues {
    fn next_value(&mut self) -> Result<i64> {
        if self.exhausted {
            return Err(LuceneError::illegal_state(
                "no current document in the merged sorted numeric doc values".to_string(),
            ));
        }
        match self.merger.current_sub_mut() {
            Some(sub) => sub.values.next_value(),
            None => Err(LuceneError::illegal_state(
                "no current document in the merged sorted numeric doc values".to_string(),
            )),
        }
    }

    fn doc_value_count(&self) -> Result<i32> {
        match self.merger.current_sub() {
            Some(sub) if !self.exhausted => sub.values.doc_value_count(),
            _ => Err(LuceneError::illegal_state(
                "no current document in the merged sorted numeric doc values".to_string(),
            )),
        }
    }
}

/// Builds the merged sorted-numeric view of `field` over every sub-reader.
///
/// Equivalent to `DocValuesConsumer.getMergedSortedNumericDocValues(FieldInfo, MergeState)`.
/// When every sub is single-valued the result is a singleton view over the
/// merged numeric values, which is the shape codecs can encode most tightly —
/// the specialisation Lucene documents here.
pub fn get_merged_sorted_numeric_doc_values(
    field: &FieldInfo,
    merge_state: &MergeState,
) -> Result<Box<dyn SortedNumericDocValues>> {
    // A fresh iterator, and a fresh DocIDMerger, are needed for each view.
    let mut subs = Vec::new();
    let mut cost = 0i64;
    let mut all_singletons = true;
    for i in 0..merge_state.doc_values_producers.len() {
        let values: Box<dyn SortedNumericDocValues> = match merge_state.doc_values_producers[i]
            .as_ref()
            .zip(sub_field_info(
                merge_state,
                i,
                field,
                DocValuesType::SORTED_NUMERIC,
            )) {
            Some((producer, reader_field_info)) => producer
                .get_sorted_numeric(reader_field_info)?
                .unwrap_or_else(|| Box::new(DocValues::empty_sorted_numeric())),
            None => Box::new(DocValues::empty_sorted_numeric()),
        };
        cost += values.cost();
        if all_singletons && !values.is_singleton() {
            all_singletons = false;
        }
        debug_assert!(values.doc_id() == -1);
        subs.push(SortedNumericDocValuesSub {
            doc_map: Arc::clone(&merge_state.doc_maps[i]),
            doc_base: merge_state.doc_base(i),
            values,
            mapped_doc_id: -1,
        });
    }

    if all_singletons {
        // Every sub is single-valued. Specialising here is what lets a codec
        // encode the merged field as a plain numeric one.
        let mut single_valued_subs = Vec::with_capacity(subs.len());
        for sub in subs {
            let single = sub.values.into_singleton()?;
            debug_assert!(single.is_some());
            // Java dereferences the null `unwrapSingleton` result (an NPE) when
            // assertions are off.
            let single =
                single.expect("sorted numeric doc values reported singleton but did not unwrap");
            debug_assert!(single.doc_id() == -1);
            single_valued_subs.push(NumericDocValuesSub {
                doc_map: sub.doc_map,
                doc_base: sub.doc_base,
                values: single,
                mapped_doc_id: -1,
            });
        }
        let merged = merge_numeric_values(single_valued_subs, merge_state.needs_index_sort)?;
        return Ok(Box::new(DocValues::singleton_numeric(merged)?));
    }

    Ok(Box::new(MergedSortedNumericDocValues {
        merger: DocIDMerger::new(subs, merge_state.needs_index_sort)?,
        doc_id: -1,
        cost,
        exhausted: false,
    }))
}

// -- MergedTermsEnum ----------------------------------------------------------

/// A merged [`TermsEnum`], walking the merged dictionary in order by advancing
/// each sub-reader's own enum, instead of the default terms enum, which calls
/// `lookupOrd` on every call to `next()`.
///
/// Equivalent to the private `DocValuesConsumer.MergedTermsEnum`
/// (`DocValuesConsumer.java:527-610`), which extends `BaseTermsEnum`: it only
/// iterates; every seek and every statistic throws
/// `UnsupportedOperationException`.
struct MergedTermsEnum<'a> {
    subs: Vec<Box<dyn TermsEnum + 'a>>,
    ordinal_map: Arc<OrdinalMap>,
    value_count: i64,
    ord: i64,
    /// The sub whose current term is Java's `term` field; `None` while that
    /// field is `null`. The term is read back from that sub, which lends it,
    /// instead of being held across calls.
    term: Option<usize>,
}

impl<'a> MergedTermsEnum<'a> {
    /// Equivalent to `MergedTermsEnum(OrdinalMap, TermsEnum[])`.
    fn new(ordinal_map: Arc<OrdinalMap>, subs: Vec<Box<dyn TermsEnum + 'a>>) -> Self {
        let value_count = ordinal_map.get_value_count();
        Self {
            subs,
            ordinal_map,
            value_count,
            ord: -1,
            term: None,
        }
    }
}

impl fmt::Display for MergedTermsEnum<'_> {
    /// `MergedTermsEnum` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.codecs.DocValuesConsumer$MergedTermsEnum",
        ))
    }
}

impl TermsEnum for MergedTermsEnum<'_> {
    /// Java's `attributes()` throws `UnsupportedOperationException`
    /// (`DocValuesConsumer.java:571-574`).
    ///
    /// # Panics
    ///
    /// Always: `attributes` returns no `Result`, so the unchecked exception
    /// is raised as a panic payload.
    fn attributes(&mut self) -> &mut AttributeSource {
        std::panic::panic_any(LuceneError::unsupported_operation(String::new()))
    }

    /// Java's `seekCeil(BytesRef)` throws `UnsupportedOperationException`.
    fn seek_ceil(&mut self, _text: &BytesRef) -> Result<SeekStatus> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    /// Java's `seekExact(long)` throws `UnsupportedOperationException`.
    fn seek_ord(&mut self, _ord: i64) -> Result<()> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn term(&self) -> Result<Option<&BytesRef>> {
        match self.term {
            Some(sub) => self.subs[sub].term(),
            None => Ok(None),
        }
    }

    fn ord(&self) -> Result<i64> {
        Ok(self.ord)
    }

    /// Java's `docFreq()` throws `UnsupportedOperationException`.
    fn doc_freq(&mut self) -> Result<i32> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    /// Java's `totalTermFreq()` throws `UnsupportedOperationException`.
    fn total_term_freq(&mut self) -> Result<i64> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    /// Java's `postings(PostingsEnum, int)` throws
    /// `UnsupportedOperationException`.
    fn postings(
        &mut self,
        _reuse: Option<Box<dyn crate::index::postings_enum::PostingsEnum>>,
        _flags: i32,
    ) -> Result<Option<Box<dyn crate::index::postings_enum::PostingsEnum>>> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    /// Java's `impacts(int)` throws `UnsupportedOperationException`.
    fn impacts(
        &mut self,
        _flags: i32,
    ) -> Result<Box<dyn crate::index::postings_enum::ImpactsEnum>> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    /// Java's `termState()` throws `UnsupportedOperationException`.
    fn term_state(&mut self) -> Result<Box<dyn TermState>> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    /// Equivalent to `MergedTermsEnum.next()` (`DocValuesConsumer.java:556-569`):
    /// the merged ordinal's first segment advances its own enum up to the
    /// segment ordinal the ordinal map records.
    fn next(&mut self) -> Result<Option<&BytesRef>> {
        self.ord += 1;
        if self.ord >= self.value_count {
            return Ok(None);
        }
        let sub_num = self.ordinal_map.get_first_segment_number(self.ord);
        let sub_ord = self.ordinal_map.get_first_segment_ord(self.ord);
        let sub = &mut self.subs[sub_num];
        let mut term_is_null;
        loop {
            term_is_null = sub.next()?.is_none();
            if sub.ord()? >= sub_ord {
                break;
            }
        }
        debug_assert_eq!(sub.ord()?, sub_ord);
        self.term = if term_is_null { None } else { Some(sub_num) };
        self.term()
    }
}

// -- Sorted -------------------------------------------------------------------

/// The merged sorted view over a set of sub-readers.
struct MergedSortedDocValues {
    merger: DocIDMerger<SortedDocValuesSub>,
    map: Arc<OrdinalMap>,
    doc_id: i32,
    cost: i64,
    exhausted: bool,
}

impl DocIdSetIterator for MergedSortedDocValues {
    /// `DocValuesConsumer$8` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.codecs.DocValuesConsumer$8",
        )
    }
    merged_iterator_common!();

    fn next_doc(&mut self) -> Result<i32> {
        match self.merger.next_sub()? {
            Some(sub) => self.doc_id = sub.mapped_doc_id(),
            None => {
                self.doc_id = NO_MORE_DOCS;
                self.exhausted = true;
            }
        }
        Ok(self.doc_id)
    }
}

impl DocValuesIterator for MergedSortedDocValues {
    merged_advance_exact!();
}

impl SortedDocValues for MergedSortedDocValues {
    fn ord_value(&self) -> Result<i32> {
        match self.merger.current_sub() {
            Some(sub) if !self.exhausted => {
                let sub_ord = sub.values.ord_value()?;
                debug_assert_ne!(sub_ord, -1);
                Ok(sub.map.get_global_ords(sub.segment).get(i64::from(sub_ord)) as i32)
            }
            _ => Err(LuceneError::illegal_state(
                "no current document in the merged sorted doc values".to_string(),
            )),
        }
    }

    fn get_value_count(&self) -> Result<i32> {
        Ok(self.map.get_value_count() as i32)
    }

    /// `subs.get(segmentNumber).values.lookupOrd(segmentOrd)`
    /// (`DocValuesConsumer.java:801-806`): the sub's value, lent.
    fn lookup_ord(&mut self, ord: i32) -> Result<&BytesRef> {
        let segment_number = self.map.get_first_segment_number(i64::from(ord));
        let segment_ord = self.map.get_first_segment_ord(i64::from(ord)) as i32;
        self.merger.subs_mut()[segment_number]
            .values
            .lookup_ord(segment_ord)
    }
    /// `new MergedTermsEnum(map, termsEnurmSubs)` over each sub's
    /// `values.termsEnum()` (`DocValuesConsumer.java:808-815`).
    ///
    /// The enum reads the subs, which these values own, so it has no
    /// [`independent_terms_enum`](SortedDocValues::independent_terms_enum):
    /// merged values are only ever lent, to the consumer that writes them.
    fn terms_enum(&mut self) -> Result<Box<dyn TermsEnum + '_>> {
        let map = Arc::clone(&self.map);
        let subs = self.merger.subs_mut();
        let mut terms_enum_subs = Vec::with_capacity(subs.len());
        for sub in subs.iter_mut() {
            terms_enum_subs.push(sub.values.terms_enum()?);
        }
        Ok(Box::new(MergedTermsEnum::new(map, terms_enum_subs)))
    }
}

/// Builds the ordinal map that merges the sorted field's dictionaries.
///
/// Equivalent to `DocValuesConsumer.createOrdinalMapForSortedDV(FieldInfo, MergeState)`.
/// A sub with deletions contributes only the ordinals its live documents still
/// use, so terms that no surviving document references are dropped from the
/// merged dictionary.
pub fn create_ordinal_map_for_sorted_dv(
    field: &FieldInfo,
    merge_state: &MergeState,
) -> Result<OrdinalMap> {
    let mut to_merge = select_sorted_leaves_to_merge(field, merge_state)?;
    let mut live_terms: Vec<Box<dyn TermsEnum + '_>> = Vec::with_capacity(to_merge.len());
    let mut weights: Vec<i64> = Vec::with_capacity(to_merge.len());
    for (sub, dv) in to_merge.iter_mut().enumerate() {
        match merge_state.live_docs.get(sub).and_then(Option::as_ref) {
            None => {
                weights.push(i64::from(dv.get_value_count()?));
                // `dv.termsEnum()` (`DocValuesConsumer.java:690`): the
                // producer's own dictionary enum, which lends its terms.
                live_terms.push(dv.terms_enum()?);
            }
            Some(live_docs) => {
                let mut bitset = LongBitSet::new(i64::from(dv.get_value_count()?))?;
                loop {
                    let doc_id = dv.next_doc()?;
                    if doc_id == NO_MORE_DOCS {
                        break;
                    }
                    if live_docs.get(doc_id as usize) {
                        let ord = dv.ord_value()?;
                        if ord >= 0 {
                            bitset.set(i64::from(ord));
                        }
                    }
                }
                weights.push(bitset.cardinality());
                // `new BitsFilteredTermsEnum(dv.termsEnum(), bitset)`
                // (`DocValuesConsumer.java:703`).
                live_terms.push(Box::new(BitsFilteredTermsEnum::new(
                    dv.terms_enum()?,
                    bitset,
                )));
            }
        }
    }
    OrdinalMap::build(None, live_terms, &weights, COMPACT)
}

/// Returns each sub-reader's sorted view of `field`, empty where it has none.
fn select_sorted_leaves_to_merge(
    field: &FieldInfo,
    merge_state: &MergeState,
) -> Result<Vec<Box<dyn SortedDocValues>>> {
    let mut to_merge: Vec<Box<dyn SortedDocValues>> =
        Vec::with_capacity(merge_state.doc_values_producers.len());
    for i in 0..merge_state.doc_values_producers.len() {
        match merge_state.doc_values_producers[i]
            .as_ref()
            .zip(sub_field_info(merge_state, i, field, DocValuesType::SORTED))
        {
            Some((producer, reader_field_info)) => to_merge.push(
                producer
                    .get_sorted(reader_field_info)?
                    .unwrap_or_else(|| Box::new(DocValues::empty_sorted())),
            ),
            None => to_merge.push(Box::new(DocValues::empty_sorted())),
        }
    }
    Ok(to_merge)
}

/// Builds the merged sorted view of `field`, given the ordinal map that maps
/// each sub's ordinals into the merged dictionary.
///
/// Equivalent to `DocValuesConsumer.getMergedSortedSetDocValues(FieldInfo, MergeState, OrdinalMap)`
/// — the three-argument overload, which returns a `SortedDocValues`.
pub fn get_merged_sorted_doc_values(
    field: &FieldInfo,
    merge_state: &MergeState,
    map: Arc<OrdinalMap>,
) -> Result<Box<dyn SortedDocValues>> {
    let mut subs = Vec::new();
    for (i, values) in select_sorted_leaves_to_merge(field, merge_state)?
        .into_iter()
        .enumerate()
    {
        debug_assert!(values.doc_id() == -1);
        subs.push(SortedDocValuesSub {
            doc_map: Arc::clone(&merge_state.doc_maps[i]),
            doc_base: merge_state.doc_base(i),
            values,
            map: Arc::clone(&map),
            segment: i,
            mapped_doc_id: -1,
        });
    }
    merge_sorted_values(subs, merge_state.needs_index_sort, map)
}

/// Merges the sorted values of `subs` through `map`.
///
/// Equivalent to `DocValuesConsumer.mergeSortedValues(List, MergeState, OrdinalMap)`.
fn merge_sorted_values(
    subs: Vec<SortedDocValuesSub>,
    index_is_sorted: bool,
    map: Arc<OrdinalMap>,
) -> Result<Box<dyn SortedDocValues>> {
    let cost = subs.iter().map(|sub| sub.values.cost()).sum();
    Ok(Box::new(MergedSortedDocValues {
        merger: DocIDMerger::new(subs, index_is_sorted)?,
        map,
        doc_id: -1,
        cost,
        exhausted: false,
    }))
}

// -- Sorted set ---------------------------------------------------------------

/// The merged sorted-set view over a set of sub-readers.
struct MergedSortedSetDocValues {
    merger: DocIDMerger<SortedSetDocValuesSub>,
    map: Arc<OrdinalMap>,
    doc_id: i32,
    cost: i64,
    exhausted: bool,
}

impl DocIdSetIterator for MergedSortedSetDocValues {
    /// `DocValuesConsumer$10` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.codecs.DocValuesConsumer$10",
        )
    }
    merged_iterator_common!();

    fn next_doc(&mut self) -> Result<i32> {
        match self.merger.next_sub()? {
            Some(sub) => self.doc_id = sub.mapped_doc_id(),
            None => {
                self.doc_id = NO_MORE_DOCS;
                self.exhausted = true;
            }
        }
        Ok(self.doc_id)
    }
}

impl DocValuesIterator for MergedSortedSetDocValues {
    merged_advance_exact!();
}

impl SortedSetDocValues for MergedSortedSetDocValues {
    fn next_ord(&mut self) -> Result<i64> {
        if self.exhausted {
            return Err(LuceneError::illegal_state(
                "no current document in the merged sorted set doc values".to_string(),
            ));
        }
        let Some(sub) = self.merger.current_sub_mut() else {
            return Err(LuceneError::illegal_state(
                "no current document in the merged sorted set doc values".to_string(),
            ));
        };
        let sub_ord = sub.values.next_ord()?;
        debug_assert_ne!(sub_ord, -1);
        Ok(sub.map.get_global_ords(sub.segment).get(sub_ord))
    }

    fn doc_value_count(&self) -> Result<i32> {
        match self.merger.current_sub() {
            Some(sub) if !self.exhausted => sub.values.doc_value_count(),
            _ => Err(LuceneError::illegal_state(
                "no current document in the merged sorted set doc values".to_string(),
            )),
        }
    }

    /// `toMerge.get(segmentNumber).lookupOrd(segmentOrd)`
    /// (`DocValuesConsumer.java:1031-1036`): the sub's value, lent.
    fn lookup_ord(&mut self, ord: i64) -> Result<&BytesRef> {
        let segment_number = self.map.get_first_segment_number(ord);
        let segment_ord = self.map.get_first_segment_ord(ord);
        self.merger.subs_mut()[segment_number]
            .values
            .lookup_ord(segment_ord)
    }

    fn get_value_count(&self) -> Result<i64> {
        Ok(self.map.get_value_count())
    }

    /// `new MergedTermsEnum(map, subs)` over each `toMerge.get(sub).termsEnum()`
    /// (`DocValuesConsumer.java:1043-1050`). The subs' values stand for Java's
    /// `toMerge` list, as in [`lookup_ord`](SortedSetDocValues::lookup_ord).
    /// As for the merged sorted values, the enum reads the subs these values
    /// own, so these values are only ever lent.
    fn terms_enum(&mut self) -> Result<Box<dyn TermsEnum + '_>> {
        let map = Arc::clone(&self.map);
        let subs = self.merger.subs_mut();
        let mut terms_enum_subs = Vec::with_capacity(subs.len());
        for sub in subs.iter_mut() {
            terms_enum_subs.push(sub.values.terms_enum()?);
        }
        Ok(Box::new(MergedTermsEnum::new(map, terms_enum_subs)))
    }
}

/// Returns each sub-reader's sorted-set view of `field`, empty where it has
/// none.
///
/// Equivalent to `DocValuesConsumer.selectLeavesToMerge(FieldInfo, MergeState)`.
pub fn select_leaves_to_merge(
    field: &FieldInfo,
    merge_state: &MergeState,
) -> Result<Vec<Box<dyn SortedSetDocValues>>> {
    let mut to_merge: Vec<Box<dyn SortedSetDocValues>> =
        Vec::with_capacity(merge_state.doc_values_producers.len());
    for i in 0..merge_state.doc_values_producers.len() {
        match merge_state.doc_values_producers[i]
            .as_ref()
            .zip(sub_field_info(
                merge_state,
                i,
                field,
                DocValuesType::SORTED_SET,
            )) {
            Some((producer, reader_field_info)) => to_merge.push(
                producer
                    .get_sorted_set(reader_field_info)?
                    .unwrap_or_else(|| Box::new(DocValues::empty_sorted_set())),
            ),
            None => to_merge.push(Box::new(DocValues::empty_sorted_set())),
        }
    }
    Ok(to_merge)
}

/// Builds the ordinal map that merges a sorted-set field's dictionaries.
///
/// Equivalent to `DocValuesConsumer.createOrdinalMapForSortedSetDV(List, MergeState)`.
pub fn create_ordinal_map_for_sorted_set_dv(
    to_merge: Vec<Box<dyn SortedSetDocValues>>,
    merge_state: &MergeState,
) -> Result<OrdinalMap> {
    let mut to_merge = to_merge;
    let mut live_terms: Vec<Box<dyn TermsEnum + '_>> = Vec::with_capacity(to_merge.len());
    let mut weights: Vec<i64> = Vec::with_capacity(to_merge.len());
    for (sub, dv) in to_merge.iter_mut().enumerate() {
        match merge_state.live_docs.get(sub).and_then(Option::as_ref) {
            None => {
                weights.push(dv.get_value_count()?);
                // `dv.termsEnum()` (`DocValuesConsumer.java:884`): the
                // producer's own dictionary enum, which lends its terms.
                live_terms.push(dv.terms_enum()?);
            }
            Some(live_docs) => {
                let mut bitset = LongBitSet::new(dv.get_value_count()?)?;
                loop {
                    let doc_id = dv.next_doc()?;
                    if doc_id == NO_MORE_DOCS {
                        break;
                    }
                    if live_docs.get(doc_id as usize) {
                        let count = dv.doc_value_count()?;
                        for _ in 0..count {
                            let ord = dv.next_ord()?;
                            bitset.set(ord);
                        }
                    }
                }
                weights.push(bitset.cardinality());
                // `new BitsFilteredTermsEnum(dv.termsEnum(), bitset)`
                // (`DocValuesConsumer.java:896`).
                live_terms.push(Box::new(BitsFilteredTermsEnum::new(
                    dv.terms_enum()?,
                    bitset,
                )));
            }
        }
    }
    OrdinalMap::build(None, live_terms, &weights, COMPACT)
}

/// Builds the merged sorted-set view of `field`.
///
/// Equivalent to `DocValuesConsumer.getMergedSortedSetDocValues(FieldInfo, MergeState, OrdinalMap, List)`.
/// As with sorted-numeric, a field whose every sub is single-valued is
/// specialised to a singleton view so codecs can encode it as a plain sorted
/// field.
pub fn get_merged_sorted_set_doc_values(
    field: &FieldInfo,
    merge_state: &MergeState,
    map: Arc<OrdinalMap>,
) -> Result<Box<dyn SortedSetDocValues>> {
    let mut subs = Vec::new();
    let mut cost = 0i64;
    let mut all_singletons = true;
    for (i, values) in select_leaves_to_merge(field, merge_state)?
        .into_iter()
        .enumerate()
    {
        cost += values.cost();
        if all_singletons && !values.is_singleton() {
            all_singletons = false;
        }
        debug_assert!(values.doc_id() == -1);
        subs.push(SortedSetDocValuesSub {
            doc_map: Arc::clone(&merge_state.doc_maps[i]),
            doc_base: merge_state.doc_base(i),
            values,
            map: Arc::clone(&map),
            segment: i,
            mapped_doc_id: -1,
        });
    }

    if all_singletons {
        let mut single_valued_subs = Vec::with_capacity(subs.len());
        for sub in subs {
            let single = sub.values.into_singleton()?;
            debug_assert!(single.is_some());
            // Java dereferences the null `unwrapSingleton` result (an NPE) when
            // assertions are off.
            let single =
                single.expect("sorted set doc values reported singleton but did not unwrap");
            debug_assert!(single.doc_id() == -1);
            single_valued_subs.push(SortedDocValuesSub {
                doc_map: sub.doc_map,
                doc_base: sub.doc_base,
                values: single,
                map: sub.map,
                segment: sub.segment,
                mapped_doc_id: -1,
            });
        }
        let merged = merge_sorted_values(single_valued_subs, merge_state.needs_index_sort, map)?;
        return Ok(Box::new(DocValues::singleton_sorted(merged)?));
    }

    Ok(Box::new(MergedSortedSetDocValues {
        merger: DocIDMerger::new(subs, merge_state.needs_index_sort)?,
        map,
        doc_id: -1,
        cost,
        exhausted: false,
    }))
}

/// Returns whether every document holds at most one value.
///
/// Equivalent to `DocValuesConsumer.isSingleValued(Iterable<Number>)`.
pub fn is_single_valued<I: IntoIterator<Item = i64>>(doc_to_value_count: I) -> bool {
    doc_to_value_count.into_iter().all(|count| count <= 1)
}

/// Views a multi-valued sequence that happens to be single-valued as a plain
/// one, substituting `missing_value` where a document has no value.
///
/// Equivalent to `DocValuesConsumer.singletonView(Iterable<Number>, Iterable<Number>, Number)`.
pub fn singleton_view(
    doc_to_value_count: Vec<i64>,
    values: Vec<i64>,
    missing_value: Option<i64>,
) -> Vec<Option<i64>> {
    debug_assert!(is_single_valued(doc_to_value_count.iter().copied()));
    let mut out = Vec::with_capacity(doc_to_value_count.len());
    let mut iter = values.into_iter();
    for count in doc_to_value_count {
        if count == 0 {
            out.push(missing_value);
        } else {
            out.push(iter.next());
        }
    }
    out
}

/// A terms enum that hides the terms no live document still uses.
///
/// Equivalent to `DocValuesConsumer.BitsFilteredTermsEnum`, which Lucene builds
/// as a `FilteredTermsEnum` whose `accept` consults a `LongBitSet` of live
/// ordinals — deliberately constructed with `startWithSeek == false`, so it
/// walks the dictionary linearly.
///
/// **Divergence from Lucene 10.6.1.** This port wraps the delegate directly
/// rather than going through [`FilteredTermsEnum`](crate::index::terms::FilteredTermsEnum),
/// because that type's filter is handed only the term bytes and this decision
/// is made on the delegate's *ordinal*. Wrapping keeps the delegate reachable;
/// the accepted sequence of terms and their ordinals are identical either way.
struct BitsFilteredTermsEnum<'a> {
    inner: Box<dyn TermsEnum + 'a>,
    live_terms: LongBitSet,
}

impl<'a> BitsFilteredTermsEnum<'a> {
    fn new(inner: Box<dyn TermsEnum + 'a>, live_terms: LongBitSet) -> Self {
        Self { inner, live_terms }
    }

    /// Equivalent to `BitsFilteredTermsEnum.accept(BytesRef)`
    /// (`DocValuesConsumer.java:1064-1071`): `YES` when the current ordinal
    /// is live, `NO` otherwise. The term itself is not read, so it is not
    /// passed.
    fn accept(&self) -> Result<crate::index::terms::AcceptStatus> {
        Ok(if self.live_terms.get(self.inner.ord()?) {
            crate::index::terms::AcceptStatus::Yes
        } else {
            crate::index::terms::AcceptStatus::No
        })
    }

    /// The `UnsupportedOperationException` of every seek of a
    /// `FilteredTermsEnum` (`FilteredTermsEnum.java:150-222`).
    fn unsupported_seek<T>() -> Result<T> {
        Err(LuceneError::unsupported_operation(
            "org.apache.lucene.codecs.DocValuesConsumer$BitsFilteredTermsEnum does not support \
             seeking",
        ))
    }
}

impl std::fmt::Display for BitsFilteredTermsEnum<'_> {
    /// `BitsFilteredTermsEnum` declares no `toString()` in Lucene 10.6.1, so
    /// `java.lang.Object`'s applies: the binary class name, `@`, and the
    /// identity hash. See
    /// [`java_object_to_string`](crate::index::index_reader::java_object_to_string)
    /// for why only the hexadecimal suffix diverges.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&crate::index::index_reader::java_object_to_string(
            "org.apache.lucene.codecs.DocValuesConsumer$BitsFilteredTermsEnum",
            self,
        ))
    }
}

impl TermsEnum for BitsFilteredTermsEnum<'_> {
    fn attributes(&mut self) -> &mut AttributeSource {
        self.inner.attributes()
    }

    fn seek_exact(&mut self, _text: &BytesRef) -> Result<bool> {
        Self::unsupported_seek()
    }

    fn prepare_seek_exact<'b>(
        &'b mut self,
        _text: &BytesRef,
    ) -> Result<Option<Box<dyn crate::util::IOBooleanSupplier + 'b>>> {
        Self::unsupported_seek()
    }

    fn seek_ceil(&mut self, _text: &BytesRef) -> Result<SeekStatus> {
        Self::unsupported_seek()
    }

    fn seek_ord(&mut self, _ord: i64) -> Result<()> {
        Self::unsupported_seek()
    }

    fn seek_term_state(&mut self, _text: &BytesRef, _state: &dyn TermState) -> Result<()> {
        Self::unsupported_seek()
    }

    fn term(&self) -> Result<Option<&BytesRef>> {
        self.inner.term()
    }

    fn ord(&self) -> Result<i64> {
        self.inner.ord()
    }

    fn doc_freq(&mut self) -> Result<i32> {
        self.inner.doc_freq()
    }

    fn total_term_freq(&mut self) -> Result<i64> {
        self.inner.total_term_freq()
    }

    fn postings(
        &mut self,
        reuse: Option<Box<dyn crate::index::postings_enum::PostingsEnum>>,
        flags: i32,
    ) -> Result<Option<Box<dyn crate::index::postings_enum::PostingsEnum>>> {
        self.inner.postings(reuse, flags)
    }

    fn impacts(&mut self, flags: i32) -> Result<Box<dyn crate::index::postings_enum::ImpactsEnum>> {
        self.inner.impacts(flags)
    }

    /// The state of the wrapped enum.
    ///
    /// Equivalent to `FilteredTermsEnum.termState()`
    /// (`FilteredTermsEnum.java:214-219`).
    fn term_state(&mut self) -> Result<Box<dyn TermState>> {
        self.inner.term_state()
    }

    /// `FilteredTermsEnum.next()` with `accept` reading `liveTerms.get(ord())`
    /// (`DocValuesConsumer.java:1064-1070`). The accepted term is lent by the
    /// delegate's [`term`](TermsEnum::term), since the borrow `next` returned
    /// cannot outlive the `ord()` call that decides it.
    fn next(&mut self) -> Result<Option<&BytesRef>> {
        loop {
            if self.inner.next()?.is_none() {
                return Ok(None);
            }
            if self.accept()? == crate::index::terms::AcceptStatus::Yes {
                return self.inner.term();
            }
        }
    }
}

/// The merged view of one field, in the shape the consumer expects.
///
/// Equivalent to the anonymous `EmptyDocValuesProducer` subclasses
/// `DocValuesConsumer.merge*Field` hands to `add*Field`: it exists only so the
/// consumer can pull the merged iterator when it is ready to write, and it
/// rejects any field but the one it was built for, exactly as Java's
/// "wrong fieldInfo" guard does.
#[derive(Debug)]
struct MergedDocValuesProducer<'a> {
    field: &'a FieldInfo,
    merge_state: &'a MergeState,
    /// The ordinal map, for the two dictionary-backed kinds.
    map: Option<Arc<OrdinalMap>>,
}

impl<'a> MergedDocValuesProducer<'a> {
    fn new(
        field: &'a FieldInfo,
        merge_state: &'a MergeState,
        map: Option<Arc<OrdinalMap>>,
    ) -> Self {
        Self {
            field,
            merge_state,
            map,
        }
    }

    /// Fails when asked for a field other than the one being merged, with the
    /// message of the Java guard: `"wrong fieldInfo"` in the numeric and
    /// binary producers (`DocValuesConsumer.java:191,309`), `"wrong
    /// FieldInfo"` in the sorted, sorted-numeric and sorted-set ones
    /// (`DocValuesConsumer.java:420,650,863`).
    fn check_field(&self, field: &FieldInfo, message: &str) -> Result<()> {
        if field.name != self.field.name {
            return Err(LuceneError::illegal_argument(message));
        }
        Ok(())
    }

    /// Returns the ordinal map, which the two dictionary kinds always carry.
    fn map(&self) -> Result<Arc<OrdinalMap>> {
        self.map.clone().ok_or_else(|| {
            LuceneError::illegal_state(
                "a sorted or sorted-set merge needs an ordinal map".to_string(),
            )
        })
    }

    /// `new UnsupportedOperationException()` of `EmptyDocValuesProducer`
    /// (`index/EmptyDocValuesProducer.java:54-68`): no message.
    fn unsupported(&self) -> LuceneError {
        LuceneError::unsupported_operation(String::new())
    }
}

impl DocValuesProducer for MergedDocValuesProducer<'_> {
    fn get_numeric(&self, field: &FieldInfo) -> Result<Option<Box<dyn NumericDocValues>>> {
        let values: Result<Box<dyn NumericDocValues>> = {
            self.check_field(field, "wrong fieldInfo")?;
            get_merged_numeric_doc_values(self.merge_state, self.field)
        };
        Ok(Some(values?))
    }

    fn get_binary(&self, field: &FieldInfo) -> Result<Option<Box<dyn BinaryDocValues>>> {
        let values: Result<Box<dyn BinaryDocValues>> = {
            self.check_field(field, "wrong fieldInfo")?;
            get_merged_binary_doc_values(self.field, self.merge_state)
        };
        Ok(Some(values?))
    }

    fn get_sorted(&self, field: &FieldInfo) -> Result<Option<Box<dyn SortedDocValues>>> {
        let values: Result<Box<dyn SortedDocValues>> = {
            self.check_field(field, "wrong FieldInfo")?;
            get_merged_sorted_doc_values(self.field, self.merge_state, self.map()?)
        };
        Ok(Some(values?))
    }

    fn get_sorted_numeric(
        &self,
        field: &FieldInfo,
    ) -> Result<Option<Box<dyn SortedNumericDocValues>>> {
        let values: Result<Box<dyn SortedNumericDocValues>> = {
            self.check_field(field, "wrong FieldInfo")?;
            get_merged_sorted_numeric_doc_values(self.field, self.merge_state)
        };
        Ok(Some(values?))
    }

    fn get_sorted_set(&self, field: &FieldInfo) -> Result<Option<Box<dyn SortedSetDocValues>>> {
        let values: Result<Box<dyn SortedSetDocValues>> = {
            self.check_field(field, "wrong FieldInfo")?;
            get_merged_sorted_set_doc_values(self.field, self.merge_state, self.map()?)
        };
        Ok(Some(values?))
    }

    /// Equivalent to the `getSkipper` the anonymous merge producers of
    /// `DocValuesConsumer` inherit from `EmptyDocValuesProducer`
    /// (`index/EmptyDocValuesProducer.java:54-57`): unsupported.
    fn get_skipper(&self, _field: &FieldInfo) -> Result<Option<Box<dyn DocValuesSkipper>>> {
        Err(self.unsupported())
    }

    fn check_integrity(&self) -> Result<()> {
        Ok(())
    }

    fn get_merge_instance(&self) -> Result<Box<dyn DocValuesProducer>> {
        Err(self.unsupported())
    }

    fn close(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod census_gap_wrong_field_info_tests {
    use super::*;
    use crate::error::LuceneErrorKind;

    /// G-109: the merged producers `DocValuesConsumer.merge*Field` hands to
    /// `add*Field` refuse another field with `"wrong FieldInfo"` in the
    /// sorted, sorted-numeric and sorted-set kinds
    /// (`DocValuesConsumer.java:420, 650, 863`).
    #[test]
    fn gap_g109_merged_producers_wrong_field_info_message() {
        let merged = FieldInfo::new("merged", 0);
        let other = FieldInfo::new("other", 1);
        let field_infos = crate::index::FieldInfos::new(vec![merged.clone()]).unwrap();
        let merge_state = MergeState::new(
            Vec::new(),
            crate::codecs::tests::test_segment_info("_m", 0),
            field_infos,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            false,
            None,
        );
        let producer = MergedDocValuesProducer::new(&merged, &merge_state, None);
        let message = |e: LuceneError| match e.into_kind() {
            LuceneErrorKind::IllegalArgument { message, .. } => message,
            other => panic!("expected IllegalArgumentException, got {other:?}"),
        };
        assert_eq!(
            message(producer.get_sorted(&other).err().expect("another field")),
            "wrong FieldInfo"
        );
        assert_eq!(
            message(
                producer
                    .get_sorted_numeric(&other)
                    .err()
                    .expect("another field")
            ),
            "wrong FieldInfo"
        );
        assert_eq!(
            message(
                producer
                    .get_sorted_set(&other)
                    .err()
                    .expect("another field")
            ),
            "wrong FieldInfo"
        );
    }
}

#[cfg(test)]
mod merge_helper_member_tests {
    use super::*;
    use crate::index::postings_enum::{EmptyPostingsEnum, ImpactsEnum, PostingsEnum};
    use crate::index::terms::{AcceptStatus, OrdTermState};
    use crate::index::DocValues;

    /// A terms enum positioned at a settable ordinal, from which it derives
    /// its statistics and its state. It records the postings and the impacts
    /// asked of it, with their flags.
    struct OrdTermsEnum {
        ord: i64,
        term: BytesRef,
        atts: AttributeSource,
        pulled: Arc<std::sync::Mutex<Vec<(&'static str, i32)>>>,
    }

    impl OrdTermsEnum {
        fn new(term: BytesRef) -> Self {
            Self {
                ord: 0,
                term,
                atts: AttributeSource::new(),
                pulled: Arc::default(),
            }
        }
    }

    impl fmt::Display for OrdTermsEnum {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("OrdTermsEnum")
        }
    }

    impl TermsEnum for OrdTermsEnum {
        fn attributes(&mut self) -> &mut AttributeSource {
            &mut self.atts
        }
        fn seek_ceil(&mut self, _text: &BytesRef) -> Result<SeekStatus> {
            Ok(SeekStatus::END)
        }
        fn seek_ord(&mut self, ord: i64) -> Result<()> {
            self.ord = ord;
            Ok(())
        }
        fn term(&self) -> Result<Option<&BytesRef>> {
            Ok(Some(&self.term))
        }
        fn ord(&self) -> Result<i64> {
            Ok(self.ord)
        }
        fn doc_freq(&mut self) -> Result<i32> {
            Ok(self.ord as i32 + 10)
        }
        fn total_term_freq(&mut self) -> Result<i64> {
            Ok(self.ord + 20)
        }
        fn term_state(&mut self) -> Result<Box<dyn TermState>> {
            Ok(Box::new(OrdTermState { ord: self.ord }))
        }
        fn postings(
            &mut self,
            _reuse: Option<Box<dyn PostingsEnum>>,
            flags: i32,
        ) -> Result<Option<Box<dyn PostingsEnum>>> {
            self.pulled.lock().unwrap().push(("postings", flags));
            Ok(Some(Box::new(EmptyPostingsEnum::new())))
        }
        fn impacts(&mut self, flags: i32) -> Result<Box<dyn ImpactsEnum>> {
            self.pulled.lock().unwrap().push(("impacts", flags));
            Err(LuceneError::illegal_state("no impacts".to_string()))
        }
        fn next(&mut self) -> Result<Option<&BytesRef>> {
            Ok(None)
        }
    }

    /// #594: `BitsFilteredTermsEnum.accept(BytesRef)` answers `YES` iff
    /// `liveTerms.get(ord())` (`DocValuesConsumer.java:1064-1071`).
    #[test]
    fn bits_filtered_terms_enum_accepts_exactly_the_live_ordinals() {
        let mut live_terms = LongBitSet::new(4).unwrap();
        live_terms.set(1);
        live_terms.set(3);
        let mut filtered = BitsFilteredTermsEnum::new(
            Box::new(OrdTermsEnum::new(BytesRef::default())),
            live_terms,
        );
        let mut accepted = Vec::new();
        for ord in 0..4 {
            filtered.inner.seek_ord(ord).unwrap();
            accepted.push(filtered.accept().unwrap());
        }
        assert_eq!(
            accepted,
            vec![
                AcceptStatus::No,
                AcceptStatus::Yes,
                AcceptStatus::No,
                AcceptStatus::Yes
            ]
        );
    }

    /// `FilteredTermsEnum` forwards everything but the seeks and `next()` to
    /// the enum it wraps (`FilteredTermsEnum.java:125-148, 190-219`), its
    /// `termState()` included.
    #[test]
    fn bits_filtered_terms_enum_forwards_to_the_wrapped_enum() {
        let mut inner = OrdTermsEnum::new(BytesRef::new(b"term".to_vec()));
        inner.ord = 3;
        inner
            .atts
            .add_attribute_impl_instance(Box::new(crate::search::BoostAttributeImpl::new()));
        let pulled = Arc::clone(&inner.pulled);
        let mut filtered = BitsFilteredTermsEnum::new(Box::new(inner), LongBitSet::new(4).unwrap());
        let state = filtered.term_state().unwrap();
        let state = state
            .as_any()
            .downcast_ref::<OrdTermState>()
            .expect("the state of the wrapped enum");
        assert_eq!(state.ord, 3);
        assert_eq!(filtered.ord().unwrap(), 3);
        assert_eq!(filtered.term().unwrap().unwrap().slice(), b"term");
        assert_eq!(filtered.doc_freq().unwrap(), 13);
        assert_eq!(filtered.total_term_freq().unwrap(), 23);
        assert!(filtered
            .attributes()
            .has_attribute::<crate::search::BoostAttributeImpl>());
        assert!(filtered.postings(None, 7).unwrap().is_some());
        assert!(filtered.impacts(9).is_err());
        assert_eq!(*pulled.lock().unwrap(), [("postings", 7), ("impacts", 9)]);
    }

    /// `FilteredTermsEnum` supports no seek (`FilteredTermsEnum.java:150-222`),
    /// and `BitsFilteredTermsEnum` overrides none of them.
    #[test]
    fn bits_filtered_terms_enum_supports_no_seek() {
        fn assert_unsupported<T>(result: Result<T>) {
            match result.err().expect("an exception").into_kind() {
                crate::error::LuceneErrorKind::UnsupportedOperation { message, .. } => assert_eq!(
                    message,
                    "org.apache.lucene.codecs.DocValuesConsumer$BitsFilteredTermsEnum does not \
                     support seeking"
                ),
                other => panic!("expected UnsupportedOperationException, got {other:?}"),
            }
        }
        let mut filtered = BitsFilteredTermsEnum::new(
            Box::new(OrdTermsEnum::new(BytesRef::default())),
            LongBitSet::new(1).unwrap(),
        );
        let term = BytesRef::default();
        assert_unsupported(filtered.seek_exact(&term));
        assert_unsupported(filtered.prepare_seek_exact(&term));
        assert_unsupported(filtered.seek_ceil(&term));
        assert_unsupported(filtered.seek_ord(0));
        let state = filtered.term_state().unwrap();
        assert_unsupported(filtered.seek_term_state(&term, &*state));
    }

    /// #594: `SortedSetDocValuesSub.toString()` is
    /// `"SortedSetDocValuesSub(mappedDocID=" + mappedDocID + " values=" +
    /// values + ")"`, `mappedDocID` starting at `-1`.
    #[test]
    fn sorted_set_doc_values_sub_to_string_matches_java() {
        let values: Box<dyn SortedSetDocValues> = Box::new(DocValues::empty_sorted_set());
        let expected_values = values.java_to_string();
        let sub = SortedSetDocValuesSub {
            doc_map: crate::index::merge::identity_doc_map(0, 0),
            doc_base: None,
            values,
            map: Arc::new(OrdinalMap::build(None, Vec::new(), &[], COMPACT).unwrap()),
            segment: 0,
            mapped_doc_id: -1,
        };
        assert_eq!(
            sub.to_string(),
            format!("SortedSetDocValuesSub(mappedDocID=-1 values={expected_values})")
        );
    }
}
