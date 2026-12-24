//! Merges that read through their own readers (rmp #708, #735, #739, #743):
//! every reader a merge took an instance from is finished once, whatever the
//! merge did; the second input a merge opens is shared, survives the file's
//! deletion and is closed with the reader; and a merge that fails or is
//! aborted at any file operation leaves nothing open and no temporary file.
//!
//! The directories are the test framework's `MockDirectoryWrapper`s, whose
//! `close` fails when an input or an output is still open.

mod core_support;
mod hook_directory;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::jdk::thread::Thread;
use rucene::codecs::knn_vectors::{
    ByteVectorValues, FloatVectorValues, KnnCollector, KnnVectorsReader, KnnVectorsWriter,
};
use rucene::codecs::lucene104::scalar_quantized_vectors::Lucene104HnswScalarQuantizedVectorsFormat;
use rucene::codecs::lucene99::hnsw_vectors_format::{DEFAULT_BEAM_WIDTH, DEFAULT_MAX_CONN};
use rucene::codecs::state::{OwnedSegmentWriteState, SegmentReadState};
use rucene::codecs::stored_fields::{StoredFieldsFormat, StoredFieldsReader, StoredFieldsWriter};
use rucene::codecs::{codec_util, Codec, FilterCodec, KnnVectorsFormat, Lucene104Codec};
use rucene::document::{
    Document, DocumentStoredFieldVisitor, Field, FieldType, IntPoint, KnnFloatVectorField,
    NumericDocValuesField, Store, StoredField, StringField,
};
use rucene::error::{LuceneError, LuceneErrorKind, Result};
use rucene::index::codec_reader::CodecReader;
use rucene::index::directory_reader::{self, DirectoryReader};
use rucene::index::field_infos::{FieldInfo, FieldInfos};
use rucene::index::filter_reader::FilterCodecReader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::{LogMergePolicy, MergePolicy, MergeTrigger, OneMerge};
use rucene::index::merge_scheduler::{
    ConcurrentMergeScheduler, MergeScheduler, MergeSource, SerialMergeScheduler,
};
use rucene::index::segment_info::SegmentInfo;
use rucene::index::{
    IndexOptions, IndexReader, SegmentInfos, StoredFieldVisitor, Term, VectorSimilarityFunction,
};
use rucene::search::AcceptDocs;
use rucene::store::mmap::MMapDirectory;
use rucene::store::{
    Context, DataAccessHint, Directory, IOContext, IndexInput, IndexOutput, DEFAULT_IO_CONTEXT,
    READONCE_IO_CONTEXT,
};
use rucene::util::concurrent::SameThreadExecutorService;
use rucene::util::quantization::ScalarEncoding;
use rucene::util::{Bits, FixedBitSet};
use rucene_test_framework::util::LuceneTestCase;

use core_support::{class, random, run, test};
use hook_directory::{has, DirectoryHooks, HookDirectory, Recorder};

// ---------------------------------------------------------------------------
// Counting readers
// ---------------------------------------------------------------------------

/// What happened to the readers a counting codec handed out, by the name of
/// the segment and of the format: the merge instances taken and finished.
#[derive(Default)]
struct Counts {
    by_reader: Mutex<BTreeMap<String, (usize, usize)>>,
    /// `finish_merge` of a stored-fields reader fails.
    fail_finish: AtomicBool,
    /// Runs when a merge opens its stored-fields writer.
    on_merge: Mutex<Option<OnMerge>>,
}

type OnMerge = Box<dyn FnMut() -> Result<()> + Send>;

impl std::fmt::Debug for Counts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Counts")
    }
}

impl Counts {
    fn instance(&self, reader: &str) {
        self.by_reader
            .lock()
            .unwrap()
            .entry(reader.to_string())
            .or_default()
            .0 += 1;
    }
    fn finish(&self, reader: &str) {
        self.by_reader
            .lock()
            .unwrap()
            .entry(reader.to_string())
            .or_default()
            .1 += 1;
    }
    /// Takes the counts, asserting that every merge instance was finished
    /// once, and returns the readers they came from.
    #[track_caller]
    fn take_balanced(&self) -> Vec<String> {
        let counts = std::mem::take(&mut *self.by_reader.lock().unwrap());
        for (reader, (instances, finishes)) in &counts {
            assert_eq!(
                (*instances, *finishes),
                (1, 1),
                "merge instances and finish_merge calls of {reader}: {counts:?}"
            );
        }
        counts.into_keys().collect()
    }
}

#[derive(Debug)]
struct CountingStoredFields(Arc<Counts>);

impl StoredFieldsFormat for CountingStoredFields {
    fn name(&self) -> &str {
        "Lucene90StoredFieldsFormat"
    }
    fn fields_reader(
        &self,
        directory: &Arc<dyn Directory>,
        segment_info: &SegmentInfo,
        field_infos: &FieldInfos,
        context: &dyn IOContext,
    ) -> Result<Box<dyn StoredFieldsReader>> {
        let inner = Lucene104Codec::new().stored_fields_format().fields_reader(
            directory,
            segment_info,
            field_infos,
            context,
        )?;
        Ok(Box::new(CountingStoredFieldsReader {
            inner,
            counts: Arc::clone(&self.0),
            name: format!("{} stored", segment_info.name),
        }))
    }
    fn fields_writer(
        &self,
        directory: &Arc<dyn Directory>,
        segment_info: &SegmentInfo,
        context: &dyn IOContext,
    ) -> Result<Box<dyn StoredFieldsWriter>> {
        if context.context() == Context::Merge {
            if let Some(on_merge) = &mut *self.0.on_merge.lock().unwrap() {
                on_merge()?;
            }
        }
        Lucene104Codec::new()
            .stored_fields_format()
            .fields_writer(directory, segment_info, context)
    }
}

#[derive(Debug)]
struct CountingStoredFieldsReader {
    inner: Box<dyn StoredFieldsReader>,
    counts: Arc<Counts>,
    name: String,
}

impl CountingStoredFieldsReader {
    fn over(&self, inner: Box<dyn StoredFieldsReader>) -> Box<dyn StoredFieldsReader> {
        Box::new(Self {
            inner,
            counts: Arc::clone(&self.counts),
            name: self.name.clone(),
        })
    }
}

impl StoredFieldsReader for CountingStoredFieldsReader {
    fn document(&self, doc_id: i32, visitor: &mut dyn StoredFieldVisitor) -> Result<()> {
        self.inner.document(doc_id, visitor)
    }
    fn check_integrity(&self) -> Result<()> {
        self.inner.check_integrity()
    }
    fn clone_reader(&self) -> Result<Box<dyn StoredFieldsReader>> {
        Ok(self.over(self.inner.clone_reader()?))
    }
    fn get_merge_instance(&self) -> Result<Box<dyn StoredFieldsReader>> {
        let instance = self.over(self.inner.get_merge_instance()?);
        self.counts.instance(&self.name);
        Ok(instance)
    }
    fn finish_merge(&self) -> Result<()> {
        self.counts.finish(&self.name);
        self.inner.finish_merge()?;
        if self.counts.fail_finish.load(Ordering::SeqCst) {
            return Err(io_error("finish_merge failed"));
        }
        Ok(())
    }
    fn prefetch(&self, doc_id: i32) -> Result<()> {
        self.inner.prefetch(doc_id)
    }
    // The bulk merge still recognises the reader.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        self.inner.as_any()
    }
    fn close(&mut self) -> Result<()> {
        self.inner.close()
    }
}

#[derive(Debug)]
struct CountingVectors(Arc<Counts>);

impl KnnVectorsFormat for CountingVectors {
    fn name(&self) -> &str {
        "PerFieldVectors90"
    }
    fn fields_writer(&self, state: &OwnedSegmentWriteState) -> Result<Box<dyn KnnVectorsWriter>> {
        Lucene104Codec::new()
            .knn_vectors_format()
            .fields_writer(state)
    }
    fn fields_reader(&self, state: &SegmentReadState<'_>) -> Result<Box<dyn KnnVectorsReader>> {
        Ok(Box::new(CountingVectorsReader {
            inner: Lucene104Codec::new()
                .knn_vectors_format()
                .fields_reader(state)?,
            counts: Arc::clone(&self.0),
            name: format!("{} vectors", state.segment_info.name),
        }))
    }
    fn get_max_dimensions(&self, field_name: &str) -> i32 {
        Lucene104Codec::new()
            .knn_vectors_format()
            .get_max_dimensions(field_name)
    }
}

#[derive(Debug)]
struct CountingVectorsReader {
    inner: Box<dyn KnnVectorsReader>,
    counts: Arc<Counts>,
    name: String,
}

impl KnnVectorsReader for CountingVectorsReader {
    fn check_integrity(&self) -> Result<()> {
        self.inner.check_integrity()
    }
    fn get_float_vector_values(&self, field: &str) -> Result<Option<Box<dyn FloatVectorValues>>> {
        self.inner.get_float_vector_values(field)
    }
    fn get_byte_vector_values(&self, field: &str) -> Result<Option<Box<dyn ByteVectorValues>>> {
        self.inner.get_byte_vector_values(field)
    }
    fn search(
        &self,
        field: &str,
        target: &[f32],
        knn_collector: &mut dyn KnnCollector,
        accept_docs: &mut dyn AcceptDocs,
    ) -> Result<()> {
        self.inner.search(field, target, knn_collector, accept_docs)
    }
    fn search_byte(
        &self,
        field: &str,
        target: &[u8],
        knn_collector: &mut dyn KnnCollector,
        accept_docs: &mut dyn AcceptDocs,
    ) -> Result<()> {
        self.inner
            .search_byte(field, target, knn_collector, accept_docs)
    }
    fn get_field_reader(&self, field: &str) -> Option<&dyn KnnVectorsReader> {
        self.inner.get_field_reader(field)
    }
    fn get_merge_instance(&self) -> Result<Box<dyn KnnVectorsReader>> {
        let inner = self.inner.get_merge_instance()?;
        self.counts.instance(&self.name);
        Ok(Box::new(Self {
            inner,
            counts: Arc::clone(&self.counts),
            name: self.name.clone(),
        }))
    }
    fn finish_merge(&self) -> Result<()> {
        self.counts.finish(&self.name);
        self.inner.finish_merge()
    }
    fn get_off_heap_byte_size(
        &self,
        field_info: &FieldInfo,
    ) -> Result<std::collections::HashMap<String, i64>> {
        self.inner.get_off_heap_byte_size(field_info)
    }
    fn close(&self) -> Result<()> {
        self.inner.close()
    }
}

/// The default codec with counting stored-fields and vectors readers.
fn counting_codec(counts: &Arc<Counts>) -> Arc<dyn Codec> {
    Arc::new(
        FilterCodec::new("Lucene104", Arc::new(Lucene104Codec::new()))
            .with_stored_fields_format(CountingStoredFields(Arc::clone(counts)))
            .with_knn_vectors_format(CountingVectors(Arc::clone(counts))),
    )
}

// ---------------------------------------------------------------------------
// Indexes
// ---------------------------------------------------------------------------

fn io_error(message: &str) -> LuceneError {
    LuceneError::from(LuceneErrorKind::Io(std::io::Error::other(
        message.to_string(),
    )))
}

fn config(codec: Arc<dyn Codec>, scheduler: Arc<dyn MergeScheduler>) -> Result<IndexWriterConfig> {
    let config = IndexWriterConfig::new();
    config.set_codec(codec)?;
    config.set_use_compound_file(false)?;
    let policy = LogMergePolicy::by_doc_count();
    policy.set_no_cfs_ratio(0.0)?;
    config.set_merge_policy(Some(Arc::new(policy)))?;
    config.set_merge_scheduler(Some(scheduler))?;
    Ok(config)
}

/// A document of every kind of data a merge writes.
fn document(id: usize) -> Result<Document> {
    let mut doc = Document::new();
    doc.add(StringField::new("id", id.to_string(), Store::YES)?);
    doc.add(StoredField::new_string(
        "stored",
        format!("value {id} {}", "abcdefgh".repeat(id % 40)),
    )?);
    let text = FieldType::new();
    text.set_index_options(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS)?;
    text.set_tokenized(true)?;
    text.set_store_term_vectors(true)?;
    text.set_store_term_vector_positions(true)?;
    text.freeze();
    doc.add(Field::new("text", format!("some words {id}"), text)?);
    doc.add(NumericDocValuesField::new("dv", id as i64));
    doc.add(IntPoint::new("point", &[id as i32, 7])?);
    let vector: Vec<f32> = (0..8)
        .map(|d| ((id * 31 + d * 7) % 97) as f32 + 1.0)
        .collect();
    doc.add(KnnFloatVectorField::new(
        "vector",
        vector,
        VectorSimilarityFunction::EUCLIDEAN,
    )?);
    Ok(doc)
}

/// Adds `segments` committed segments of `docs` documents.
fn add_segments(writer: &IndexWriter, segments: usize, docs: usize) -> Result<()> {
    for segment in 0..segments {
        for i in 0..docs {
            writer.add_document(&document(segment * docs + i)?)?;
        }
        writer.commit()?;
    }
    Ok(())
}

fn stored_value(reader: &dyn StoredFieldsReader, doc: i32) -> Result<String> {
    let mut visitor = DocumentStoredFieldVisitor::new();
    reader.document(doc, &mut visitor)?;
    Ok(visitor
        .document()
        .get("stored")
        .expect("every document stores the field"))
}

/// Every document of the index in `dir` reads back, and there are `expected`.
fn assert_documents(dir: &Arc<dyn Directory>, expected: usize) -> Result<()> {
    let reader = directory_reader::open(Arc::clone(dir))?;
    let as_reader = Arc::clone(&reader) as Arc<dyn IndexReader>;
    assert_eq!(as_reader.num_docs(), expected as i32);
    let stored = as_reader.stored_fields()?;
    for doc in 0..as_reader.max_doc() {
        let document = stored.document(doc)?;
        let id: usize = document.get("id").unwrap().parse().unwrap();
        assert_eq!(
            document.get("stored").unwrap(),
            format!("value {id} {}", "abcdefgh".repeat(id % 40))
        );
    }
    drop(stored);
    reader.close()
}

fn codec_readers(reader: &Arc<dyn DirectoryReader>) -> Result<Vec<Arc<dyn CodecReader>>> {
    Ok((Arc::clone(reader) as Arc<dyn IndexReader>)
        .leaves()?
        .iter()
        .map(|leaf| {
            leaf.leaf_reader()
                .as_codec_reader()
                .expect("a segment reader is a CodecReader")
        })
        .collect())
}

/// The names of the temporary files in `dir`.
fn temporary_files(dir: &dyn Directory) -> Result<Vec<String>> {
    let mut names = dir.list_all()?;
    names.retain(|name| name.ends_with(".tmp"));
    Ok(names)
}

fn segment_count(dir: &Arc<dyn Directory>) -> Result<usize> {
    Ok(SegmentInfos::read_latest_commit(Arc::clone(dir))?.size())
}

// ---------------------------------------------------------------------------
// #708: finish_merge after every merge
// ---------------------------------------------------------------------------

/// The readers of segments `_0` and `_1`.
const TWO_SEGMENTS: [&str; 4] = ["_0 stored", "_0 vectors", "_1 stored", "_1 vectors"];

fn a_merge_finishes_each_reader_once() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let counts = Arc::new(Counts::default());
    let writer = IndexWriter::new(
        directory.as_directory(),
        config(
            counting_codec(&counts),
            Arc::new(SerialMergeScheduler::new()),
        )?,
    )?;
    add_segments(&writer, 2, 5)?;
    writer.force_merge(1)?;
    assert_eq!(counts.take_balanced(), TWO_SEGMENTS);
    writer.close()?;
    assert_documents(&directory.as_directory(), 10)?;
    directory.close()
}

fn a_failing_merge_finishes_each_reader_once() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let counts = Arc::new(Counts::default());
    let writer = IndexWriter::new(
        directory.as_directory(),
        config(
            counting_codec(&counts),
            Arc::new(SerialMergeScheduler::new()),
        )?,
    )?;
    add_segments(&writer, 2, 5)?;
    *counts.on_merge.lock().unwrap() = Some(Box::new(|| Err(io_error("the merge failed"))));
    let error = writer.force_merge(1).unwrap_err();
    assert!(error.to_string().contains("the merge failed"), "{error}");
    assert_eq!(counts.take_balanced(), TWO_SEGMENTS);
    writer.rollback()?;
    assert_eq!(segment_count(&directory.as_directory())?, 2);
    directory.close()
}

/// `SerialMergeScheduler` that keeps the merge it runs, so that a test can
/// abort it as `IndexWriter.abortMerges` does.
#[derive(Default)]
struct KeepingScheduler {
    running: Mutex<Option<OneMerge>>,
    executor: std::sync::OnceLock<Arc<SameThreadExecutorService>>,
}

impl std::fmt::Display for KeepingScheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeepingScheduler")
    }
}

impl KeepingScheduler {
    fn abort_running(&self) {
        if let Some(merge) = &*self.running.lock().unwrap() {
            merge.set_aborted();
        }
    }
}

impl MergeScheduler for KeepingScheduler {
    fn merge(&self, merge_source: Arc<dyn MergeSource>, _trigger: MergeTrigger) -> Result<()> {
        while let Some(merge) = merge_source.get_next_merge()? {
            *self.running.lock().unwrap() = Some(merge.clone());
            let result = merge_source.merge(merge);
            *self.running.lock().unwrap() = None;
            result?;
        }
        Ok(())
    }
    fn same_thread_executor(&self) -> &Arc<SameThreadExecutorService> {
        self.executor
            .get_or_init(|| Arc::new(SameThreadExecutorService::new()))
    }
    fn close(&self) -> Result<()> {
        Ok(())
    }
}

fn an_aborted_merge_finishes_each_reader_once() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let counts = Arc::new(Counts::default());
    let scheduler = Arc::new(KeepingScheduler::default());
    let writer = IndexWriter::new(
        directory.as_directory(),
        config(
            counting_codec(&counts),
            Arc::clone(&scheduler) as Arc<dyn MergeScheduler>,
        )?,
    )?;
    add_segments(&writer, 2, 5)?;
    let aborting = Arc::clone(&scheduler);
    *counts.on_merge.lock().unwrap() = Some(Box::new(move || {
        aborting.abort_running();
        Ok(())
    }));
    // An aborted merge is dropped, and not an error of the call that ran it.
    let _ = writer.force_merge(1);
    assert_eq!(counts.take_balanced(), TWO_SEGMENTS);
    *counts.on_merge.lock().unwrap() = None;
    writer.close()?;
    assert_eq!(segment_count(&directory.as_directory())?, 2);
    assert_documents(&directory.as_directory(), 10)?;
    directory.close()
}

/// `addIndexes(CodecReader...)` with live documents, then with none: the
/// second merge has nothing to write and is finished all the same.
fn add_indexes_finishes_each_reader_once() -> Result<()> {
    let source = LuceneTestCase::new_directory();
    let target = LuceneTestCase::new_directory();
    let counts = Arc::new(Counts::default());
    let writer = IndexWriter::new(
        source.as_directory(),
        config(
            counting_codec(&counts),
            Arc::new(SerialMergeScheduler::new()),
        )?,
    )?;
    add_segments(&writer, 2, 5)?;
    let reader = directory_reader::open_with_writer(&*writer)?;
    let readers = codec_readers(&reader)?;

    let adding = IndexWriter::new(
        target.as_directory(),
        config(
            Arc::new(Lucene104Codec::new()),
            Arc::new(SerialMergeScheduler::new()),
        )?,
    )?;
    adding.add_indexes_codec_readers(&readers)?;
    assert_eq!(counts.take_balanced(), TWO_SEGMENTS);

    let deleted: Vec<Arc<dyn CodecReader>> = readers
        .iter()
        .map(|reader| {
            let none: Arc<dyn Bits> = Arc::new(FixedBitSet::new(reader.max_doc() as usize));
            Arc::new(FilterCodecReader::wrap_live_docs(
                Arc::clone(reader),
                Some(none),
                0,
            )) as Arc<dyn CodecReader>
        })
        .collect();
    adding.add_indexes_codec_readers(&deleted)?;
    assert_eq!(counts.take_balanced(), TWO_SEGMENTS);
    adding.close()?;
    assert_documents(&target.as_directory(), 10)?;

    drop((readers, deleted));
    reader.close()?;
    writer.close()?;
    target.close()?;
    source.close()
}

fn an_error_of_finish_merge_fails_the_merge() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let counts = Arc::new(Counts::default());
    let writer = IndexWriter::new(
        directory.as_directory(),
        config(
            counting_codec(&counts),
            Arc::new(SerialMergeScheduler::new()),
        )?,
    )?;
    add_segments(&writer, 2, 5)?;
    counts.fail_finish.store(true, Ordering::SeqCst);
    let error = writer.force_merge(1).unwrap_err();
    assert!(error.to_string().contains("finish_merge failed"), "{error}");
    counts.fail_finish.store(false, Ordering::SeqCst);
    writer.rollback()?;
    let dir = directory.as_directory();
    assert_eq!(segment_count(&dir)?, 2, "the source segments stay");
    assert_documents(&dir, 10)?;
    drop(dir);
    directory.close()
}

// ---------------------------------------------------------------------------
// #739: the merge's own stored fields
// ---------------------------------------------------------------------------

/// The stored-fields reader of the only segment in `dir`, opened as a search
/// opens it.
fn open_stored_fields(dir: &Arc<dyn Directory>) -> Result<Box<dyn StoredFieldsReader>> {
    let infos = SegmentInfos::read_latest_commit(Arc::clone(dir))?;
    let info = &infos.info(0).info;
    let codec = Lucene104Codec::new();
    let field_infos = codec
        .field_infos_format()
        .read(&**dir, info, "", &*DEFAULT_IO_CONTEXT)?;
    codec
        .stored_fields_format()
        .fields_reader(dir, info, &field_infos, &*DEFAULT_IO_CONTEXT)
}

fn one_segment(dir: Arc<dyn Directory>, docs: usize) -> Result<()> {
    let writer = IndexWriter::new(
        dir,
        config(
            Arc::new(Lucene104Codec::new()),
            Arc::new(SerialMergeScheduler::new()),
        )?,
    )?;
    add_segments(&writer, 1, docs)?;
    writer.close()
}

/// Whether an open is the second one a merge makes of a stored-fields file.
fn is_merge_open(name: &str, context: &dyn IOContext) -> bool {
    name.ends_with(".fdt")
        && context.context() == Context::Merge
        && has(context, &DataAccessHint::Sequential)
}

/// A merge whose `.fdt` was deleted since the reader opened it reads through
/// the reader's input, and a missing file of any other cause is raised.
fn a_deleted_data_file_is_merged_through_the_open_input() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    one_segment(directory.as_directory(), 40)?;
    for missing in [true, false] {
        let refused = Arc::new(AtomicUsize::new(0));
        let refusing = Arc::clone(&refused);
        let recorder = Arc::new(Recorder {
            advises: Some(true),
            check: Some(Box::new(move |name, context| {
                if !is_merge_open(name, context) {
                    return Ok(());
                }
                refusing.fetch_add(1, Ordering::SeqCst);
                Err(if missing {
                    LuceneError::from(LuceneErrorKind::Io(
                        rucene::store::java_nio_file::no_such_file_exception(name),
                    ))
                } else {
                    io_error("not missing")
                })
            })),
            ..Recorder::default()
        });
        let dir: Arc<dyn Directory> = Arc::new(HookDirectory::new(
            directory.as_directory(),
            Arc::clone(&recorder),
        ));
        let mut reader = open_stored_fields(&dir)?;
        if missing {
            let merging = reader.get_merge_instance()?;
            for doc in 0..40 {
                assert_eq!(stored_value(&*merging, doc)?, stored_value(&*reader, doc)?);
            }
            merging.finish_merge()?;
        } else {
            let error = reader.get_merge_instance().unwrap_err();
            assert!(error.to_string().contains("not missing"), "{error}");
        }
        assert_eq!(refused.load(Ordering::SeqCst), 1);
        reader.close()?;
        assert!(recorder.opens.all().iter().all(|open| open.closed()));
    }
    directory.close()
}

/// `close()` closes the reader's input and the merges' one, and does nothing
/// the second time; a closed reader hands out no merge instance, and an
/// instance taken before reads no unmapped memory.
fn a_closed_reader_serves_no_merge() -> Result<()> {
    let path = LuceneTestCase::create_temp_dir_prefix("closedReader");
    let mut mmap = MMapDirectory::open(path)?;
    mmap.set_read_advice(MMapDirectory::advise_by_context());
    let dir: Arc<dyn Directory> = Arc::new(mmap);
    one_segment(Arc::clone(&dir), 2000)?;
    for take_instance in [false, true] {
        let mut reader = open_stored_fields(&dir)?;
        let instance = take_instance
            .then(|| reader.get_merge_instance())
            .transpose()?;
        if let Some(instance) = &instance {
            stored_value(&**instance, 3)?;
        }
        reader.close()?;
        reader.close()?;
        let closed = |error: LuceneError| {
            assert!(
                matches!(error.kind, LuceneErrorKind::AlreadyClosed { .. }),
                "{error}"
            );
        };
        closed(reader.get_merge_instance().map(|_| ()).unwrap_err());
        closed(reader.clone_reader().map(|_| ()).unwrap_err());
        closed(stored_value(&*reader, 0).unwrap_err());
        if let Some(instance) = &instance {
            // A document of another chunk than the one the instance holds.
            closed(stored_value(&**instance, 1999).unwrap_err());
        }
    }
    dir.close()
}

/// Merges running at once over the same readers share one second input per
/// reader and write the same documents.
fn concurrent_merges_share_the_second_input() -> Result<()> {
    let source = LuceneTestCase::new_directory();
    let recorder = Arc::new(Recorder {
        advises: Some(true),
        ..Recorder::default()
    });
    let dir: Arc<dyn Directory> = Arc::new(HookDirectory::new(
        source.as_directory(),
        Arc::clone(&recorder),
    ));
    let writer = IndexWriter::new(
        Arc::clone(&dir),
        config(
            Arc::new(Lucene104Codec::new()),
            Arc::new(SerialMergeScheduler::new()),
        )?,
    )?;
    add_segments(&writer, 3, 30)?;
    writer.close()?;
    let reader = directory_reader::open(Arc::clone(&dir))?;
    recorder.opens.clear();
    let start = Arc::new(std::sync::Barrier::new(4));
    let failures: Arc<Mutex<Vec<String>>> = Arc::default();
    let threads: Vec<Thread> = (0..4)
        .map(|_| {
            let readers = codec_readers(&reader).unwrap();
            let (start, failures) = (Arc::clone(&start), Arc::clone(&failures));
            let thread = Thread::unnamed(move || {
                let merged = (|| -> Result<()> {
                    let target: Arc<dyn Directory> =
                        Arc::new(rucene::store::ByteBuffersDirectory::new());
                    let adding = IndexWriter::new(
                        Arc::clone(&target),
                        config(
                            Arc::new(Lucene104Codec::new()),
                            Arc::new(SerialMergeScheduler::new()),
                        )?,
                    )?;
                    start.wait();
                    adding.add_indexes_codec_readers(&readers)?;
                    adding.close()?;
                    assert_documents(&target, 90)
                })();
                if let Err(error) = merged {
                    failures.lock().unwrap().push(error.to_string());
                }
            });
            thread.start();
            thread
        })
        .collect();
    for thread in &threads {
        if let Err(payload) = thread.join() {
            std::panic::resume_unwind(payload);
        }
    }
    drop(threads);
    assert!(failures.lock().unwrap().is_empty(), "{failures:?}");
    let mut merge_opens: Vec<String> = recorder
        .opens
        .all()
        .iter()
        .filter(|open| is_merge_open(&open.name, &*open.context))
        .map(|open| open.name.clone())
        .collect();
    merge_opens.sort();
    let mut data_files: Vec<String> = dir.list_all()?;
    data_files.retain(|name| name.ends_with(".fdt"));
    assert_eq!(merge_opens, data_files, "one second input per reader");
    reader.close()?;
    assert!(
        recorder.opens.all().iter().all(|open| open.closed()),
        "{}",
        recorder.opens
    );
    source.close()
}

/// The bytes of a file between its index header, which holds the segment's
/// random id, and its footer, whose checksum covers that id.
fn body(dir: &dyn Directory, name: &str, codec_name: &str, suffix: &str) -> Result<Vec<u8>> {
    let mut input = dir.open_input(name, &*READONCE_IO_CONTEXT)?;
    let from = codec_util::index_header_length(codec_name, suffix) as i64;
    let length = (input.length() - from - codec_util::footer_length() as i64) as usize;
    input.seek(from)?;
    let mut bytes = vec![0u8; length];
    input.read_bytes(Some(&mut bytes), 0, length)?;
    input.close()?;
    Ok(bytes)
}

/// Reading through the second input changes no byte of the merged stored
/// fields, copied in bulk or, with deletions, document by document.
fn merged_stored_fields_do_not_depend_on_the_input() -> Result<()> {
    for deletions in [false, true] {
        let mut merged = Vec::new();
        for advises in [true, false] {
            let directory = LuceneTestCase::new_directory();
            let recorder = Arc::new(Recorder {
                advises: Some(advises),
                ..Recorder::default()
            });
            let dir: Arc<dyn Directory> = Arc::new(HookDirectory::new(
                directory.as_directory(),
                Arc::clone(&recorder),
            ));
            let writer = IndexWriter::new(
                Arc::clone(&dir),
                config(
                    Arc::new(Lucene104Codec::new()),
                    Arc::new(SerialMergeScheduler::new()),
                )?,
            )?;
            add_segments(&writer, 3, 700)?;
            if deletions {
                for id in (0..2100).step_by(13) {
                    writer
                        .delete_documents_by_terms(vec![Term::from_text("id", &id.to_string())])?;
                }
                writer.commit()?;
            }
            // Open the readers for searching, as the merge finds them.
            let reader = directory_reader::open_with_writer(&*writer)?;
            recorder.opens.clear();
            writer.force_merge(1)?;
            let second_inputs = recorder
                .opens
                .all()
                .iter()
                .filter(|open| is_merge_open(&open.name, &*open.context))
                .count();
            assert_eq!(second_inputs, if advises { 3 } else { 0 });
            reader.close()?;
            writer.close()?;
            let mut names = dir.list_all()?;
            names.retain(|name| name.ends_with(".fdt"));
            assert_eq!(names.len(), 1, "{names:?}");
            merged.push(body(&*dir, &names[0], "Lucene90StoredFieldsFastData", "")?);
            directory.close()?;
        }
        assert!(merged[0].len() > 10_000);
        assert!(merged[0] == merged[1], "deletions={deletions}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Failures and aborts at every file operation
// ---------------------------------------------------------------------------

/// What a merge meets at the chosen file operation.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    /// An `IOException`.
    Error,
    /// A panic that stands for an unchecked exception.
    Panic,
    /// The merge is aborted, and the operation succeeds.
    Abort,
}

/// Counts the file operations once armed, and applies the fault at `at`.
struct FaultAt {
    fault: Fault,
    at: usize,
    armed: AtomicBool,
    operations: AtomicUsize,
    scheduler: Arc<KeepingScheduler>,
}

impl FaultAt {
    fn operation(&self, what: &str, name: &str) -> Result<()> {
        if !self.armed.load(Ordering::SeqCst)
            || self.operations.fetch_add(1, Ordering::SeqCst) != self.at
        {
            return Ok(());
        }
        match self.fault {
            Fault::Error => Err(io_error(&format!("simulated failure to {what} {name}"))),
            Fault::Panic => std::panic::panic_any(format!(
                "java.lang.IllegalStateException: simulated failure to {what} {name}"
            )),
            Fault::Abort => {
                self.scheduler.abort_running();
                Ok(())
            }
        }
    }
}

/// An advised recorder with a fault: every input of a merge that can be opened
/// twice is.
struct Faulty {
    recorder: Recorder,
    fault: FaultAt,
}

impl DirectoryHooks for Faulty {
    fn open_input(
        &self,
        r#in: &dyn Directory,
        name: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexInput>> {
        self.fault.operation("open", name)?;
        self.recorder.open_input(r#in, name, context)
    }
    fn create_output(
        &self,
        r#in: &dyn Directory,
        name: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        self.fault.operation("create", name)?;
        r#in.create_output(name, context)
    }
    fn create_temp_output(
        &self,
        r#in: &dyn Directory,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        self.fault.operation("create temporary", prefix)?;
        r#in.create_temp_output(prefix, suffix, context)
    }
}

/// The default codec, whose vectors are quantized and always get a graph, so
/// that the merge writes temporary query vectors.
fn quantizing_codec() -> Result<Arc<dyn Codec>> {
    Ok(
        rucene_test_framework::util::TestUtil::always_knn_vectors_format(Arc::new(
            Lucene104HnswScalarQuantizedVectorsFormat::with_merge_exec(
                ScalarEncoding::SingleBitQueryNibble,
                DEFAULT_MAX_CONN,
                DEFAULT_BEAM_WIDTH,
                1,
                None,
                0,
            )?,
        )),
    )
}

/// Merges two segments with `fault` at the file operation `at`, and returns
/// whether the merge reached it.
fn merge_with_fault(fault: Fault, at: usize) -> Result<bool> {
    let directory = LuceneTestCase::new_directory();
    let scheduler = Arc::new(KeepingScheduler::default());
    let faulty = Arc::new(Faulty {
        recorder: Recorder {
            advises: Some(true),
            ..Recorder::default()
        },
        fault: FaultAt {
            fault,
            at,
            armed: AtomicBool::new(false),
            operations: AtomicUsize::new(0),
            scheduler: Arc::clone(&scheduler),
        },
    });
    let dir: Arc<dyn Directory> = Arc::new(HookDirectory::new(
        directory.as_directory(),
        Arc::clone(&faulty),
    ));
    let writer = IndexWriter::new(
        Arc::clone(&dir),
        config(quantizing_codec()?, scheduler as Arc<dyn MergeScheduler>)?,
    )?;
    add_segments(&writer, 2, 12)?;
    // The merge finds readers opened for searching.
    let reader = directory_reader::open_with_writer(&*writer)?;

    faulty.fault.armed.store(true, Ordering::SeqCst);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| writer.force_merge(1)));
    faulty.fault.armed.store(false, Ordering::SeqCst);
    let reached = faulty.fault.operations.load(Ordering::SeqCst) > at;
    let context = format!("{fault:?} at operation {at}");
    match (&outcome, fault, reached) {
        (Ok(Ok(())), _, false) | (Ok(_), Fault::Abort, true) => {}
        (Ok(Err(error)), Fault::Error, true) => {
            assert!(
                error.to_string().contains("simulated failure"),
                "{context}: {error}"
            );
        }
        (Err(_), Fault::Panic, true) => {}
        // A failure some reader falls back from, or a close ignores.
        (Ok(Ok(())), _, true) => {}
        (outcome, ..) => panic!("{context}: unexpected {outcome:?}"),
    }
    assert_eq!(
        temporary_files(&*dir)?,
        Vec::<String>::new(),
        "{context}: temporary files left by the merge"
    );
    reader.close()?;
    writer.rollback()?;
    let open: Vec<String> = faulty
        .recorder
        .opens
        .all()
        .iter()
        .filter(|open| !open.closed())
        .map(|open| open.to_string())
        .collect();
    assert_eq!(open, Vec::<String>::new(), "{context}: inputs left open");
    assert_eq!(temporary_files(&*dir)?, Vec::<String>::new(), "{context}");
    // The last commit is intact.
    assert_documents(&dir, 24)?;
    directory.close()?;
    Ok(reached)
}

fn at_every_operation(fault: Fault) -> Result<()> {
    let mut at = 0;
    while merge_with_fault(fault, at)? {
        at += 1;
    }
    assert!(
        at > 30,
        "a merge of every format does more than {at} operations"
    );
    Ok(())
}

fn a_failure_anywhere_leaves_nothing_behind() -> Result<()> {
    at_every_operation(Fault::Error)
}

fn a_panic_anywhere_leaves_nothing_behind() -> Result<()> {
    at_every_operation(Fault::Panic)
}

fn an_abort_anywhere_leaves_nothing_behind() -> Result<()> {
    at_every_operation(Fault::Abort)
}

/// Indexing, deletes, near-real-time readers and concurrent merges over
/// advised inputs end with every document readable and every input closed.
fn concurrent_merges_while_indexing() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let recorder = Arc::new(Recorder {
        advises: Some(true),
        ..Recorder::default()
    });
    let dir: Arc<dyn Directory> = Arc::new(HookDirectory::new(
        directory.as_directory(),
        Arc::clone(&recorder),
    ));
    let writer_config = config(
        quantizing_codec()?,
        Arc::new(ConcurrentMergeScheduler::new()),
    )?;
    let policy = LogMergePolicy::by_doc_count();
    policy.set_merge_factor(3)?;
    policy.set_no_cfs_ratio(if random().next_boolean() { 0.0 } else { 1.0 })?;
    writer_config.set_merge_policy(Some(Arc::new(policy)))?;
    let writer = IndexWriter::new(Arc::clone(&dir), writer_config)?;
    let threads: Vec<Thread> = (0..3usize)
        .map(|t| {
            let writer = Arc::clone(&writer);
            let thread = Thread::unnamed(move || {
                let indexed = (|| -> Result<()> {
                    for i in 0..60 {
                        writer.add_document(&document(t * 1000 + i)?)?;
                        if i % 7 == 6 {
                            let reader = directory_reader::open_with_writer(&*writer)?;
                            let as_reader = Arc::clone(&reader) as Arc<dyn IndexReader>;
                            let stored = as_reader.stored_fields()?;
                            for doc in 0..as_reader.max_doc() {
                                stored.document(doc)?;
                            }
                            drop(stored);
                            reader.close()?;
                        }
                    }
                    Ok(())
                })();
                if let Err(error) = indexed {
                    panic!("java.lang.RuntimeException: {error}");
                }
            });
            thread.start();
            thread
        })
        .collect();
    for thread in &threads {
        if let Err(payload) = thread.join() {
            std::panic::resume_unwind(payload);
        }
    }
    drop(threads);
    writer.force_merge(1)?;
    writer.close()?;
    assert_documents(&dir, 180)?;
    assert!(recorder
        .opens
        .all()
        .iter()
        .any(|open| is_merge_open(&open.name, &*open.context)));
    assert!(
        recorder.opens.all().iter().all(|open| open.closed()),
        "{}",
        recorder.opens
    );
    assert_eq!(temporary_files(&*dir)?, Vec::<String>::new());
    directory.close()
}

fn class_def() -> Arc<Class> {
    class(
        "rucene.MergeOwnReaders",
        vec![
            test("testMergeFinishes", a_merge_finishes_each_reader_once),
            test(
                "testFailingMergeFinishes",
                a_failing_merge_finishes_each_reader_once,
            ),
            test(
                "testAbortedMergeFinishes",
                an_aborted_merge_finishes_each_reader_once,
            ),
            test(
                "testAddIndexesFinishes",
                add_indexes_finishes_each_reader_once,
            ),
            test(
                "testFinishMergeError",
                an_error_of_finish_merge_fails_the_merge,
            ),
            test(
                "testDeletedDataFile",
                a_deleted_data_file_is_merged_through_the_open_input,
            ),
            test("testClosedReader", a_closed_reader_serves_no_merge),
            test(
                "testConcurrentMergesOfOneReader",
                concurrent_merges_share_the_second_input,
            ),
            test(
                "testMergedBytes",
                merged_stored_fields_do_not_depend_on_the_input,
            ),
            test(
                "testFailureAnywhere",
                a_failure_anywhere_leaves_nothing_behind,
            ),
            test("testPanicAnywhere", a_panic_anywhere_leaves_nothing_behind),
            test("testAbortAnywhere", an_abort_anywhere_leaves_nothing_behind),
            test("testMergesWhileIndexing", concurrent_merges_while_indexing),
        ],
    )
}

#[test]
fn merge_own_readers() {
    run(class_def);
}
