//! Sorting flush consumers ported from `org.apache.lucene.index`.
//!
//! Covers `SortingStoredFieldsConsumer` and `SortingTermVectorsConsumer`: the
//! flush-time consumers that write a segment's stored fields and term vectors in
//! the index sort order rather than the order the documents arrived in.
//!
//! Both follow Lucene's design. While documents are indexed, the wrapped
//! consumer writes them, in arrival order, through a temporary format with no
//! compression (`TempStoredFields`, `TempTermVectors`), into temporary files of
//! the segment's directory created through a
//! `TrackingTmpOutputDirectoryWrapper`. At flush, the temporary files are
//! read back document by document in the sorted order —
//! `sortMap.newToOld(docID)` — and copied into the segment's real writer; then
//! they are deleted, as they are on abort.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crate::codecs::lucene90::stored_fields::Lucene90CompressingStoredFieldsFormat;
use crate::codecs::lucene90::term_vectors::Lucene90CompressingTermVectorsFormat;
use crate::codecs::stored_fields::{MergeVisitor, StoredFieldsFormat};
use crate::codecs::term_vectors::{TermVectorsFormat, TermVectorsWriter};
use crate::codecs::{Codec, CompressionMode};
use crate::document::StoredValue;
use crate::error::{LuceneError, Result};
use crate::index::index_sorter::SorterDocMap;
use crate::index::postings_enum::{POSTINGS_ENUM_OFFSETS, POSTINGS_ENUM_PAYLOADS};
use crate::index::segment_info::SegmentInfo;
use crate::index::stored_fields_consumer::StoredFieldsConsumer;
use crate::index::term_vectors_consumer::TermVectorsConsumer;
use crate::index::{FieldInfo, FieldInfos, Fields};
use crate::search::{DocIdSetIterator, NO_MORE_DOCS};
use crate::store::{
    Directory, IOContext, IndexInput, IndexOutput, Lock, DEFAULT_IO_CONTEXT, READONCE_IO_CONTEXT,
};
use crate::util::{BytesRef, IOUtils, Thrown};

/// A directory that turns every output it is asked to create into a temporary
/// output of the wrapped directory, and remembers the temporary name each
/// requested name was given.
///
/// Equivalent to `org.apache.lucene.index.TrackingTmpOutputDirectoryWrapper`
/// (`TrackingTmpOutputDirectoryWrapper.java`), a `FilterDirectory`:
/// `createOutput(name)` is `createTempOutput(name, "", context)`,
/// `openInput(name)` opens the temporary file `name` was mapped to, or `name`
/// itself when it was not, and a failed `copyFrom` removes the temporary file
/// and its mapping. Every other call is passed through. Java wraps the
/// `Directory` the consumer holds; this port's consumers share theirs through
/// an `Arc`, so the wrapper delegates to it directly rather than through
/// [`FilterDirectory`](crate::store::FilterDirectory), which owns a `Box`.
pub(crate) struct TrackingTmpOutputDirectoryWrapper {
    inner: Arc<dyn Directory>,
    /// `fileNames`: requested name to temporary name.
    file_names: Mutex<HashMap<String, String>>,
}

impl TrackingTmpOutputDirectoryWrapper {
    /// Equivalent to `TrackingTmpOutputDirectoryWrapper(Directory)`.
    pub(crate) fn new(inner: Arc<dyn Directory>) -> Self {
        Self {
            inner,
            file_names: Mutex::new(HashMap::new()),
        }
    }

    /// The temporary files created so far.
    ///
    /// Equivalent to `getTemporaryFiles().values()`.
    pub(crate) fn temporary_files(&self) -> Vec<String> {
        self.file_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    /// Deletes every temporary file, then throws the first failure.
    ///
    /// Equivalent to `IOUtils.deleteFiles(tmpDirectory,
    /// tmpDirectory.getTemporaryFiles().values())`.
    fn delete_temporary_files(&self) -> Result<()> {
        IOUtils::delete_files_in(self, self.temporary_files().into_iter().map(Some))
    }

    /// Deletes every temporary file, ignoring failures.
    ///
    /// Equivalent to `IOUtils.deleteFilesIgnoringExceptions(tmpDirectory,
    /// tmpDirectory.getTemporaryFiles().values())`.
    fn delete_temporary_files_ignoring_errors(&self) {
        IOUtils::delete_files_ignoring_exceptions_in(self, self.temporary_files());
    }
}

impl std::fmt::Debug for TrackingTmpOutputDirectoryWrapper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrackingTmpOutputDirectoryWrapper")
            .field("file_names", &self.file_names)
            .finish_non_exhaustive()
    }
}

impl Directory for TrackingTmpOutputDirectoryWrapper {
    fn list_all(&self) -> Result<Vec<String>> {
        self.inner.list_all()
    }

    fn delete_file(&self, name: &str) -> Result<()> {
        self.inner.delete_file(name)
    }

    fn file_length(&self, name: &str) -> Result<i64> {
        self.inner.file_length(name)
    }

    /// `super.createTempOutput(name, "", context)`, recording the temporary
    /// file's name under `name`.
    fn create_output(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        let output = self.inner.create_temp_output(name, "", context)?;
        self.file_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name.to_string(), output.name().to_string());
        Ok(output)
    }

    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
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

    /// Opens the temporary file `name` was mapped to, keeping `name` when there
    /// is no mapping, since it might be a temporary file already.
    fn open_input(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
        let temporary = self
            .file_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .cloned();
        self.inner
            .open_input(temporary.as_deref().unwrap_or(name), context)
    }

    /// Equivalent to `TrackingTmpOutputDirectoryWrapper.copyFrom(Directory,
    /// String, String, IOContext)`: the inherited failure clean-up would
    /// delete `dest`, but [`create_output`](Self::create_output) redirects
    /// `dest` to a temporary file. On any failure, closing the two streams
    /// included, the mapping is removed and the temporary file deleted
    /// instead, ignoring further failures; the first error is returned.
    fn copy_from(
        &self,
        from: &dyn Directory,
        src: &str,
        dest: &str,
        context: &dyn IOContext,
    ) -> Result<()> {
        IOUtils::try_catch(
            &mut (),
            |()| {
                let mut is = from.open_input(src, &*READONCE_IO_CONTEXT)?;
                IOUtils::try_with_resource(
                    &mut is,
                    |is| {
                        let mut os = self.create_output(dest, context)?;
                        IOUtils::try_with_resource(
                            &mut os,
                            |os| {
                                let len = is.length();
                                os.copy_bytes(is.as_mut(), len)
                            },
                            |os| os.close(),
                        )
                    },
                    |is| is.close(),
                )
            },
            |()| {
                let temporary = self
                    .file_names
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(dest);
                if let Some(temporary) = temporary {
                    IOUtils::delete_files_ignoring_exceptions_in(self.inner.as_ref(), [temporary]);
                }
                Ok(())
            },
        )
    }

    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
        self.inner.obtain_lock(name)
    }

    /// The wrapped directory belongs to the segment, which closes it; the
    /// wrapper holds it through a shared handle and has nothing of its own to
    /// close.
    fn close(&self) -> Result<()> {
        Ok(())
    }

    fn get_pending_deletions(&self) -> Result<HashSet<String>> {
        self.inner.get_pending_deletions()
    }

    fn ensure_open(&self) -> Result<()> {
        self.inner.ensure_open()
    }

    /// The `FilterDirectory.toString()` it inherits
    /// (`FilterDirectory.java:114-117`): its simple class name around the
    /// delegate's `toString()`.
    fn directory_to_string(&self) -> String {
        format!(
            "TrackingTmpOutputDirectoryWrapper({})",
            self.inner.directory_to_string()
        )
    }

    /// A `FilterDirectory` subclass (`TrackingTmpOutputDirectoryWrapper.java:30`),
    /// over its `in`.
    fn as_filter_directory(&self) -> Option<&dyn Directory> {
        Some(self.inner.as_ref())
    }
}

/// A compression mode that does no compression at all.
///
/// Equivalent to `SortingStoredFieldsConsumer.NO_COMPRESSION`
/// (`SortingStoredFieldsConsumer.java:42-79`), which
/// `SortingTermVectorsConsumer` uses too.
static NO_COMPRESSION: std::sync::LazyLock<Arc<dyn CompressionMode>> =
    std::sync::LazyLock::new(|| Arc::new(crate::codecs::compressing::NoCompressionMode));

/// The format the stored fields of an index-sorted segment are buffered in.
///
/// Equivalent to `SortingStoredFieldsConsumer.TEMP_STORED_FIELDS_FORMAT`
/// (`SortingStoredFieldsConsumer.java:79-81`): a compressing format named
/// `TempStoredFields`, with no compression, 128 KB chunks, one document per
/// chunk and a block shift of 10.
fn temp_stored_fields_format() -> Result<Lucene90CompressingStoredFieldsFormat> {
    Lucene90CompressingStoredFieldsFormat::new(
        "TempStoredFields",
        Arc::clone(&NO_COMPRESSION),
        128 * 1024,
        1,
        10,
    )
}

/// The format the term vectors of an index-sorted segment are buffered in.
///
/// Equivalent to `SortingTermVectorsConsumer.TEMP_TERM_VECTORS_FORMAT`
/// (`SortingTermVectorsConsumer.java:39-41`).
fn temp_term_vectors_format() -> Result<Lucene90CompressingTermVectorsFormat> {
    Lucene90CompressingTermVectorsFormat::new(
        "TempTermVectors",
        "",
        Arc::clone(&NO_COMPRESSION),
        8 * 1024,
        128,
        10,
    )
}

/// Writes stored fields in the index sort order.
///
/// Equivalent to `org.apache.lucene.index.SortingStoredFieldsConsumer`
/// (`SortingStoredFieldsConsumer.java:40-203`), which
/// `IndexingChain` picks over `StoredFieldsConsumer` when the segment has an
/// index sort (`IndexingChain.java:137-156`). Java's subclass overrides
/// `initStoredFieldsWriter` to write through the temporary format into a
/// `TrackingTmpOutputDirectoryWrapper` over the segment's directory
/// (`SortingStoredFieldsConsumer.java:95-100`); this port gives the wrapped
/// [`StoredFieldsConsumer`] that format and that directory, and every
/// per-document call goes to it unchanged.
pub struct SortingStoredFieldsConsumer {
    inner: StoredFieldsConsumer,
    codec: Arc<dyn Codec>,
    /// The segment's directory, which the sorted copy is written to.
    directory: Arc<dyn Directory>,
    /// Java's `tmpDirectory`. Java creates it with the temporary writer; it
    /// creates no file until then, so the port creates it with the consumer.
    tmp_directory: Arc<TrackingTmpOutputDirectoryWrapper>,
    /// Whether any stored field value was written; when none was, the flush
    /// skips reading the temporary files back.
    has_stored_fields: bool,
}

impl std::fmt::Debug for SortingStoredFieldsConsumer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SortingStoredFieldsConsumer")
            .field("inner", &self.inner)
            .field("has_stored_fields", &self.has_stored_fields)
            .finish_non_exhaustive()
    }
}

impl SortingStoredFieldsConsumer {
    /// Creates the consumer of the segment `info`, written into `directory`.
    ///
    /// Equivalent to `SortingStoredFieldsConsumer(Codec, Directory,
    /// SegmentInfo)`.
    ///
    /// # Errors
    ///
    /// Propagates the construction error of the temporary format, which its
    /// constant parameters never trigger.
    pub fn new(
        codec: Arc<dyn Codec>,
        directory: Arc<dyn Directory>,
        info: SegmentInfo,
    ) -> Result<Self> {
        let tmp_directory = Arc::new(TrackingTmpOutputDirectoryWrapper::new(Arc::clone(
            &directory,
        )));
        let inner = StoredFieldsConsumer::with_format(
            Arc::clone(&codec),
            Arc::new(temp_stored_fields_format()?),
            Arc::clone(&tmp_directory) as Arc<dyn Directory>,
            info,
        );
        Ok(Self {
            inner,
            codec,
            directory,
            tmp_directory,
            has_stored_fields: false,
        })
    }

    /// Returns the wrapped consumer.
    pub fn get_delegate(&self) -> &StoredFieldsConsumer {
        &self.inner
    }

    /// Returns the wrapped consumer, mutably.
    pub fn get_delegate_mut(&mut self) -> &mut StoredFieldsConsumer {
        &mut self.inner
    }

    /// Writes one stored field of the current document, and records that the
    /// segment has stored fields.
    ///
    /// Equivalent to `SortingStoredFieldsConsumer.writeField(FieldInfo,
    /// StoredValue)`.
    ///
    /// # Errors
    ///
    /// Propagates whatever the wrapped consumer raises.
    pub fn write_field(&mut self, info: &FieldInfo, value: StoredValue) -> Result<()> {
        self.inner.write_field(info, value)?;
        self.has_stored_fields = true;
        Ok(())
    }

    /// [`write_field`](Self::write_field) with a value the field lends.
    ///
    /// # Errors
    ///
    /// Propagates whatever the wrapped consumer raises.
    pub fn write_field_ref(
        &mut self,
        info: &FieldInfo,
        value: &crate::index::StoredValueRef<'_>,
    ) -> Result<()> {
        self.inner.write_field_ref(info, value)?;
        self.has_stored_fields = true;
        Ok(())
    }

    /// Writes the buffered stored fields into the segment in the sorted order.
    ///
    /// Equivalent to `SortingStoredFieldsConsumer.flush(SegmentWriteState,
    /// Sorter.DocMap)` (`SortingStoredFieldsConsumer.java:109-139`): the
    /// temporary writer is finished and closed, the temporary files are read
    /// back, and every document — `sortMap.newToOld(docID)`, or `docID` when
    /// the segment needed no reordering — is copied into the codec's writer,
    /// opened with the flush `context`. An empty document is still started
    /// and finished, so the numbering is kept. Once both are open, the reader
    /// and the writer are closed and the temporary files deleted whatever
    /// happens; when one fails to open, the temporary files stay until
    /// [`abort`](Self::abort).
    ///
    /// # Errors
    ///
    /// Propagates whatever finishing the temporary writer, reading it back or
    /// writing the sorted copy raises.
    pub fn flush(
        &mut self,
        segment_info: &SegmentInfo,
        field_infos: &FieldInfos,
        context: &dyn IOContext,
        sort_map: Option<&SorterDocMap>,
    ) -> Result<()> {
        self.inner.flush(segment_info)?;
        let max_doc = segment_info.max_doc()?;
        // Outside the `try`, as in Java (`SortingStoredFieldsConsumer.java:111-118`):
        // when either fails to open, the temporary files stay until `abort`.
        let tmp_directory: Arc<dyn Directory> = self.tmp_directory.clone();
        let mut reader = temp_stored_fields_format()?.fields_reader(
            &tmp_directory,
            segment_info,
            field_infos,
            &*DEFAULT_IO_CONTEXT,
        )?;
        // Don't pull a merge instance, since merge instances optimize for
        // sequential access while stored fields are consumed in random
        // order here.
        let mut sort_writer = self.codec.stored_fields_format().fields_writer(
            &self.directory,
            segment_info,
            context,
        )?;
        // Java does not run `reader.checkIntegrity()` here, so as not to read
        // the temporary files twice.
        let copied = IOUtils::try_block(|| {
            for doc_id in 0..max_doc {
                sort_writer.start_document()?;
                // Skip per-document stored-field reads when no stored field
                // was written.
                if self.has_stored_fields {
                    let old_doc_id = sort_map.map_or(doc_id, |map| map.new_to_old(doc_id));
                    let mut visitor = MergeVisitor {
                        writer: sort_writer.as_mut(),
                        remapper: None,
                    };
                    reader.document(old_doc_id, &mut visitor)?;
                }
                sort_writer.finish_document()?;
            }
            sort_writer.finish(max_doc)
        });
        // `finally { IOUtils.close(reader, sortWriter);
        // IOUtils.deleteFiles(tmpDirectory, ...); }`
        // (`SortingStoredFieldsConsumer.java:135-138`): a failure of either
        // replaces the copy's, as an exception thrown from `finally` does, and
        // a failure to close skips the deletion.
        crate::util::IOUtils::close([
            crate::util::IOUtils::closeable(|| reader.close()),
            crate::util::IOUtils::closeable(|| sort_writer.close()),
        ])?;
        self.tmp_directory.delete_temporary_files()?;
        copied.map_err(Thrown::rethrow)
    }

    /// Discards everything buffered.
    ///
    /// Equivalent to `SortingStoredFieldsConsumer.abort()`
    /// (`SortingStoredFieldsConsumer.java:142-151`): the plain consumer
    /// aborts, then — in the `finally` — the temporary files are deleted,
    /// ignoring failures.
    ///
    /// # Errors
    ///
    /// Returns the error the plain consumer's abort raised, after the
    /// temporary files are deleted.
    pub fn abort(&mut self) -> Result<()> {
        let tmp_directory = &self.tmp_directory;
        IOUtils::try_finally(
            &mut self.inner,
            |inner| inner.abort(),
            |_| {
                tmp_directory.delete_temporary_files_ignoring_errors();
                Ok(())
            },
        )
    }
}

/// Writes term vectors in the index sort order.
///
/// Equivalent to `org.apache.lucene.index.SortingTermVectorsConsumer`
/// (`SortingTermVectorsConsumer.java:37-207`), which `IndexingChain` picks over
/// `TermVectorsConsumer` when the segment has an index sort. Java's subclass
/// overrides `initTermVectorsWriter` to write through the temporary format
/// into a `TrackingTmpOutputDirectoryWrapper` over the segment's directory
/// (`SortingTermVectorsConsumer.java:87-94`); this port gives the wrapped
/// [`TermVectorsConsumer`] that format and that directory, and every
/// per-document call goes to it unchanged.
pub struct SortingTermVectorsConsumer {
    inner: TermVectorsConsumer,
    codec: Arc<dyn Codec>,
    /// The segment's directory, which the sorted copy is written to.
    directory: Arc<dyn Directory>,
    /// Java's `tmpDirectory`, created here rather than with the temporary
    /// writer; whether that writer exists is what Java's
    /// `tmpDirectory != null` tests.
    tmp_directory: Arc<TrackingTmpOutputDirectoryWrapper>,
}

impl std::fmt::Debug for SortingTermVectorsConsumer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SortingTermVectorsConsumer")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl SortingTermVectorsConsumer {
    /// Creates the consumer of the segment `info`, written into `directory`.
    ///
    /// Equivalent to `SortingTermVectorsConsumer(IntBlockPool.Allocator,
    /// ByteBlockPool.Allocator, Directory, SegmentInfo, Codec)`.
    ///
    /// # Errors
    ///
    /// Propagates the construction error of the temporary format, which its
    /// constant parameters never trigger.
    pub fn new(
        codec: Arc<dyn Codec>,
        directory: Arc<dyn Directory>,
        info: SegmentInfo,
        bytes_used: Arc<std::sync::atomic::AtomicI64>,
    ) -> Result<Self> {
        let tmp_directory = Arc::new(TrackingTmpOutputDirectoryWrapper::new(Arc::clone(
            &directory,
        )));
        let inner = TermVectorsConsumer::with_format(
            Arc::clone(&codec),
            Arc::new(temp_term_vectors_format()?),
            Arc::clone(&tmp_directory) as Arc<dyn Directory>,
            info,
            bytes_used,
        );
        Ok(Self {
            inner,
            codec,
            directory,
            tmp_directory,
        })
    }

    /// Returns the wrapped consumer.
    pub fn get_delegate(&self) -> &TermVectorsConsumer {
        &self.inner
    }

    /// Returns the wrapped consumer, mutably.
    pub fn get_delegate_mut(&mut self) -> &mut TermVectorsConsumer {
        &mut self.inner
    }

    /// Writes the buffered term vectors into the segment in the sorted order.
    ///
    /// Equivalent to `SortingTermVectorsConsumer.flush(Map, SegmentWriteState,
    /// Sorter.DocMap, NormsProducer)` (`SortingTermVectorsConsumer.java:54-84`):
    /// the temporary writer is filled, finished and closed; when any document
    /// had vectors — Java's `tmpDirectory != null` — the temporary files are
    /// read back, checked, and every document's vectors —
    /// `sortMap.newToOld(docID)` — are copied into the codec's writer, opened
    /// with the flush `context`, through
    /// [`write_term_vectors`](Self::write_term_vectors). Once both are open, the
    /// reader and the writer are closed and the temporary files deleted
    /// whatever happens; when one fails to open, the temporary files stay
    /// until [`abort`](Self::abort).
    ///
    /// # Errors
    ///
    /// Propagates whatever finishing the temporary writer, reading it back or
    /// writing the sorted copy raises.
    pub fn flush(
        &mut self,
        segment_info: &SegmentInfo,
        field_infos: &FieldInfos,
        context: &dyn IOContext,
        sort_map: Option<&SorterDocMap>,
    ) -> Result<()> {
        let max_doc = segment_info.max_doc()?;
        let had_vectors = self.inner.has_writer();
        self.inner.flush(max_doc)?;
        if !had_vectors {
            return Ok(());
        }
        // Outside the `try`, as in Java (`SortingTermVectorsConsumer.java:61-71`):
        // when either fails to open, the temporary files stay until `abort`.
        let mut reader = temp_term_vectors_format()?.vectors_reader(
            self.tmp_directory.as_ref(),
            segment_info,
            field_infos,
            &*DEFAULT_IO_CONTEXT,
        )?;
        // Don't pull a merge instance, since merge instances optimize for
        // sequential access while term vectors will likely be accessed in
        // random order here.
        let mut writer = self.codec.term_vectors_format().vectors_writer(
            &self.directory,
            segment_info,
            context,
        )?;
        let copied = IOUtils::try_block(|| {
            reader.check_integrity()?;
            for doc_id in 0..max_doc {
                let old_doc_id = sort_map.map_or(doc_id, |map| map.new_to_old(doc_id));
                let vectors = reader.get(old_doc_id)?;
                Self::write_term_vectors(writer.as_mut(), vectors.as_deref(), field_infos)?;
            }
            writer.finish(max_doc)
        });
        // `finally { IOUtils.close(reader, writer);
        // IOUtils.deleteFiles(tmpDirectory, ...); }`
        // (`SortingTermVectorsConsumer.java:79-82`): a failure of either
        // replaces the copy's, as an exception thrown from `finally` does, and
        // a failure to close skips the deletion.
        crate::util::IOUtils::close([
            crate::util::IOUtils::closeable(|| reader.close()),
            crate::util::IOUtils::closeable(|| writer.close()),
        ])?;
        self.tmp_directory.delete_temporary_files()?;
        copied.map_err(Thrown::rethrow)
    }

    /// Discards everything buffered.
    ///
    /// Equivalent to `SortingTermVectorsConsumer.abort()`
    /// (`SortingTermVectorsConsumer.java:97-106`): the plain consumer aborts,
    /// then — in the `finally` — the temporary files are deleted, ignoring
    /// failures.
    ///
    /// # Errors
    ///
    /// Returns the error the plain consumer's abort raised, after the
    /// temporary files are deleted.
    pub fn abort(&mut self) -> Result<()> {
        let tmp_directory = &self.tmp_directory;
        IOUtils::try_finally(
            &mut self.inner,
            |inner| inner.abort(),
            |_| {
                tmp_directory.delete_temporary_files_ignoring_errors();
                Ok(())
            },
        )
    }

    /// Copies every vector field of one document from `vectors` into `writer`.
    ///
    /// This is the safe — but slow — default way to move a document's term
    /// vectors from one writer to another: the fields are walked in order, and
    /// for each one every term, its frequency, and, when the field has them, its
    /// positions, offsets and payloads are handed to the writer one at a time.
    /// A `None` `vectors` writes an empty document, which is how a document that
    /// carried no term vectors keeps its place in the numbering.
    ///
    /// Equivalent to the private static
    /// `SortingTermVectorsConsumer.writeTermVectors(TermVectorsWriter, Fields, FieldInfos)`.
    ///
    /// **Divergence from Lucene 10.6.1.** Java asserts that the field names
    /// arrive in increasing order, that a field with payloads also has
    /// positions, that the postings enum is positioned on a document whose
    /// frequency matches, that a position is non-negative, and that the term and
    /// field counts match what was announced. Those are `assert`s, so they are
    /// `debug_assert!`s here. Java hands `startField` the `null` `FieldInfo`
    /// of a field the field infos do not know, and the writer dereferences
    /// it; the port's `start_field` takes a `&FieldInfo`, so that call is
    /// Java's `NullPointerException` here, without the JDK's helpful message,
    /// which names the writer's own parameter. A field without terms is
    /// skipped first, as in Java.
    ///
    /// # Errors
    ///
    /// Returns Java's `NullPointerException` when `vectors` names a field with
    /// terms that `field_infos` does not know, and propagates any error raised
    /// while reading the vectors or writing them.
    pub fn write_term_vectors(
        writer: &mut dyn TermVectorsWriter,
        vectors: Option<&dyn Fields>,
        field_infos: &FieldInfos,
    ) -> Result<()> {
        let Some(vectors) = vectors else {
            writer.start_document(0)?;
            writer.finish_document()?;
            return Ok(());
        };

        let mut num_fields = vectors.size();
        if num_fields == -1 {
            // Count manually: `Fields.size()` is not a mandatory statistic.
            num_fields = 0;
            for _ in vectors.iterator() {
                num_fields += 1;
            }
        }
        writer.start_document(num_fields)?;

        let mut last_field_name: Option<String> = None;
        let mut field_count = 0i32;

        for field_name in vectors.iterator() {
            field_count += 1;
            let field_info = field_infos.field_info(&field_name);

            debug_assert!(
                last_field_name
                    .as_ref()
                    .is_none_or(|last| field_name.as_str() > last.as_str()),
                "lastFieldName={last_field_name:?} fieldName={field_name}"
            );
            last_field_name = Some(field_name.clone());

            let Some(terms) = vectors.terms(&field_name)? else {
                // FieldsEnum shouldn't lie...
                continue;
            };

            let has_positions = terms.has_positions();
            let has_offsets = terms.has_offsets();
            let has_payloads = terms.has_payloads();
            debug_assert!(!has_payloads || has_positions);

            let mut num_terms = terms.size()? as i32;
            if num_terms == -1 {
                // Count manually. It is stupid, but needed, as `Terms.size()` is
                // not a mandatory statistics function.
                num_terms = 0;
                let mut terms_enum = terms.iterator()?;
                while terms_enum.next()?.is_some() {
                    num_terms += 1;
                }
            }

            // `writer.startField(fieldInfo, …)` with a `null` `fieldInfo`.
            let field_info = field_info.ok_or_else(LuceneError::null_pointer)?;
            writer.start_field(
                field_info,
                num_terms,
                has_positions,
                has_offsets,
                has_payloads,
            )?;
            let mut terms_enum = terms.iterator()?;

            let mut term_count = 0i32;
            while terms_enum.next()?.is_some() {
                term_count += 1;

                let freq = terms_enum.total_term_freq()? as i32;
                // `startTerm(termsEnum.term(), freq)` (`TermVectorsWriter.java:293-298`).
                let term = terms_enum.term()?.ok_or_else(LuceneError::null_pointer)?;
                writer.start_term(term, freq)?;

                if has_positions || has_offsets {
                    let docs_and_positions_enum = terms_enum
                        .postings(None, POSTINGS_ENUM_OFFSETS | POSTINGS_ENUM_PAYLOADS)?;
                    debug_assert!(docs_and_positions_enum.is_some());
                    let mut docs_and_positions_enum =
                        docs_and_positions_enum.ok_or_else(LuceneError::null_pointer)?;

                    let doc_id = docs_and_positions_enum.next_doc()?;
                    debug_assert_ne!(doc_id, NO_MORE_DOCS);
                    debug_assert_eq!(docs_and_positions_enum.freq()?, freq);

                    for _ in 0..freq {
                        let pos = docs_and_positions_enum.next_position()?;
                        let start_offset = docs_and_positions_enum.start_offset();
                        let end_offset = docs_and_positions_enum.end_offset();
                        let payload = docs_and_positions_enum
                            .get_payload()?
                            .map(|bytes| BytesRef::new(bytes.to_vec()));

                        debug_assert!(!has_positions || pos >= 0);
                        writer.add_position(pos, start_offset, end_offset, payload.as_ref())?;
                    }
                }
                writer.finish_term()?;
            }
            debug_assert_eq!(term_count, num_terms);
            writer.finish_field()?;
        }
        debug_assert_eq!(field_count, num_fields);
        writer.finish_document()
    }
}

#[cfg(test)]
mod sorted_flush_close_tests {
    //! `SortingStoredFieldsConsumer.flush` and `SortingTermVectorsConsumer.flush`
    //! close the reader over the temporary files in their `finally`:
    //! `IOUtils.close(reader, sortWriter)` (`SortingStoredFieldsConsumer.java:135-138`)
    //! and `IOUtils.close(reader, writer)` (`SortingTermVectorsConsumer.java:79-82`).
    use std::sync::Arc;

    use crate::codecs::tests::CloseTrackingDirectory;
    use crate::document::{Document, Field, FieldType, NumericDocValuesField, StoredField};
    use crate::index::index_writer::IndexWriter;
    use crate::index::index_writer_config::IndexWriterConfig;
    use crate::index::IndexOptions;
    use crate::search::{Sort, SortField, SortFieldType};
    use crate::store::Directory;

    #[test]
    fn a_sorted_flush_closes_the_readers_over_its_temporary_files() {
        let _ = crate::codecs::register_codec("Lucene104", crate::codecs::Lucene104Codec::new());
        let tracking = Arc::new(CloseTrackingDirectory::default());
        let log = Arc::clone(&tracking.log);
        let dir: Arc<dyn Directory> = tracking;
        let config = IndexWriterConfig::new();
        config
            .set_index_sort(
                Sort::new_fields(vec![SortField::new(
                    Some("sort".to_string()),
                    SortFieldType::Long,
                )
                .unwrap()])
                .unwrap(),
            )
            .unwrap();
        let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
        let vectors = FieldType::new();
        vectors
            .set_index_options(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS)
            .unwrap();
        vectors.set_tokenized(true).unwrap();
        vectors.set_store_term_vectors(true).unwrap();
        vectors.freeze();
        for i in 0..3i64 {
            let mut doc = Document::new();
            doc.add(NumericDocValuesField::new("sort", 3 - i));
            doc.add(StoredField::new_string("stored", format!("value {i}")).unwrap());
            doc.add(Field::new("body", format!("words {i}"), vectors.clone()).unwrap());
            writer.add_document(&doc).unwrap();
        }
        writer.commit().unwrap();
        writer.close().unwrap();
        let closed = log.closed();
        for extension in ["fdt", "tvd"] {
            assert!(
                closed
                    .iter()
                    .any(|name| name.starts_with(&format!("_0.{extension}"))
                        && name.ends_with(".tmp")),
                "the temporary .{extension} input is closed: {closed:?}"
            );
        }
    }
}

/// Port of `org.apache.lucene.index.TestTrackingTmpOutputDirectoryWrapper` of
/// Lucene 10.6.1, whose class under test is package-private.
#[cfg(test)]
mod tracking_directory_tests {
    use super::*;
    use crate::error::LuceneErrorKind;
    use crate::store::{ByteBuffersDirectory, DataInput, DEFAULT_IO_CONTEXT};

    fn source() -> ByteBuffersDirectory {
        let source = ByteBuffersDirectory::new();
        let mut out = source.create_output("src", &*DEFAULT_IO_CONTEXT).unwrap();
        out.write_bytes(&[1, 2, 3], 0, 3).unwrap();
        out.close().unwrap();
        source
    }

    /// `testCopyFromTracksLogicalNameInTemporaryFiles`.
    #[test]
    fn copy_from_tracks_logical_name_in_temporary_files() {
        let source = source();
        let backing: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let wrapper = TrackingTmpOutputDirectoryWrapper::new(backing);
        wrapper
            .copy_from(&source, "src", "dest", &*DEFAULT_IO_CONTEXT)
            .unwrap();
        let tmp_name = wrapper
            .file_names
            .lock()
            .unwrap()
            .get("dest")
            .cloned()
            .expect("copyFrom must register dest in getTemporaryFiles() via createOutput()");
        assert_ne!(tmp_name, "dest", "temp file name must differ");
        let mut input = wrapper.open_input("dest", &*DEFAULT_IO_CONTEXT).unwrap();
        assert_eq!(input.length(), 3);
        input.close().unwrap();
    }

    /// An input whose reads always throw, so `copyBytes` fails after
    /// `createOutput` succeeded.
    struct Failing(Box<dyn IndexInput>);

    impl DataInput for Failing {
        fn read_byte(&mut self) -> Result<u8> {
            self.0.read_byte()
        }
        fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
            std::borrow::Cow::Borrowed("failing:src")
        }
        fn read_bytes(&mut self, _b: Option<&mut [u8]>, _offset: usize, _len: usize) -> Result<()> {
            Err(LuceneError::from(LuceneErrorKind::Io(
                std::io::Error::other("simulated read failure"),
            )))
        }
        fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
            self.0.skip_bytes(num_bytes)
        }
    }

    impl IndexInput for Failing {
        fn close(&mut self) -> Result<()> {
            self.0.close()
        }
        fn file_pointer(&self) -> Result<i64> {
            self.0.file_pointer()
        }
        fn length(&self) -> i64 {
            self.0.length()
        }
        fn seek(&mut self, pos: i64) -> Result<()> {
            self.0.seek(pos)
        }
        fn slice(&self, d: &str, offset: i64, length: i64) -> Result<Box<dyn IndexInput>> {
            self.0.slice(d, offset, length)
        }
        fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
            self.0.clone_input()
        }
        fn resource_description(&self) -> &str {
            "failing:src"
        }
    }

    #[derive(Debug)]
    struct FailingSource(ByteBuffersDirectory);

    impl Directory for FailingSource {
        fn list_all(&self) -> Result<Vec<String>> {
            self.0.list_all()
        }
        fn delete_file(&self, name: &str) -> Result<()> {
            self.0.delete_file(name)
        }
        fn file_length(&self, name: &str) -> Result<i64> {
            self.0.file_length(name)
        }
        fn create_output(
            &self,
            name: &str,
            context: &dyn IOContext,
        ) -> Result<Box<dyn IndexOutput>> {
            self.0.create_output(name, context)
        }
        fn create_temp_output(
            &self,
            prefix: &str,
            suffix: &str,
            context: &dyn IOContext,
        ) -> Result<Box<dyn IndexOutput>> {
            self.0.create_temp_output(prefix, suffix, context)
        }
        fn sync(&self, names: &[&str]) -> Result<()> {
            self.0.sync(names)
        }
        fn sync_metadata(&self) -> Result<()> {
            self.0.sync_metadata()
        }
        fn rename(&self, source: &str, dest: &str) -> Result<()> {
            self.0.rename(source, dest)
        }
        fn open_input(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
            Ok(Box::new(Failing(self.0.open_input(name, context)?)))
        }
        fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
            self.0.obtain_lock(name)
        }
        fn close(&self) -> Result<()> {
            self.0.close()
        }
        fn get_pending_deletions(&self) -> Result<HashSet<String>> {
            self.0.get_pending_deletions()
        }
    }

    /// `testCopyFromCleansUpOnFailure`.
    #[test]
    fn copy_from_cleans_up_on_failure() {
        let backing: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let wrapper = TrackingTmpOutputDirectoryWrapper::new(Arc::clone(&backing));
        let error = wrapper
            .copy_from(
                &FailingSource(source()),
                "src",
                "dest",
                &*DEFAULT_IO_CONTEXT,
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("simulated read failure"),
            "{error}"
        );
        assert!(
            wrapper.temporary_files().is_empty(),
            "dest must not remain in getTemporaryFiles() after failed copyFrom"
        );
        assert_eq!(
            backing.list_all().unwrap(),
            Vec::<String>::new(),
            "temp file must be deleted from backing dir after failed copyFrom"
        );
    }
}
