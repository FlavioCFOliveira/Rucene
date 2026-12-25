//! Port of
//! `lucene/core/src/test/org/apache/lucene/index/TestGetVectorCountCodecWrappers.java`:
//! tests `KnnVectorsReader#getVectorCount` on codec reader wrappers, followed
//! by the cases of the port's own readers the Java tests leave out.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Once};

use randomizedtesting::jdk::reflect::Class;
use rucene::codecs::knn_vectors::{EmptyKnnVectorsReader, KnnVectorsFormat, KnnVectorsReader};
use rucene::codecs::lucene104::scalar_quantized_vectors::{
    Lucene104HnswScalarQuantizedVectorsFormat, Lucene104ScalarQuantizedVectorsFormat,
};
use rucene::codecs::lucene99::hnsw_vectors_format::Lucene99HnswVectorsFormat;
use rucene::document::{Document, KnnByteVectorField, KnnFloatVectorField, Store, StringField};
use rucene::error::{LuceneErrorKind, Result};
use rucene::index::directory_reader::{self, DirectoryReader};
use rucene::index::field_infos::FieldInfo;
use rucene::index::filter_directory_reader::SlowCodecReaderWrapper;
use rucene::index::filter_reader::FilterLeafReader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::NoMergePolicy;
use rucene::index::sorting_codec_reader::SlowCompositeCodecReaderWrapper;
use rucene::index::{
    CodecReader, IndexReader, LeafReader, ParallelLeafReader, VectorSimilarityFunction,
};
use rucene::store::{ByteBuffersDirectory, Directory};
use rucene_codecs::simpletext::SimpleTextKnnVectorsFormat;
use rucene_test_framework::util::java_exceptions;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use crate::core_support::{assert_equals, class, test};
use crate::vector_support::{HookDirectory, InputObserver, ObservedInput};

/// The declaration of `TestGetVectorCountCodecWrappers`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.index.TestGetVectorCountCodecWrappers",
        vec![test(
            "testSlowCompositeCodecReaderWrapperGetVectorCount",
            test_slow_composite_codec_reader_wrapper_get_vector_count,
        )],
    )
}

fn codec_readers(reader: &Arc<dyn DirectoryReader>) -> Result<Vec<Arc<dyn CodecReader>>> {
    Ok(Arc::clone(reader)
        .leaves()?
        .iter()
        .map(|ctx| {
            ctx.leaf_reader()
                .as_codec_reader()
                .expect("the leaf is a codec reader")
        })
        .collect())
}

fn vector_count(reader: &Arc<dyn CodecReader>, field: &str) -> Result<i32> {
    let infos = reader.get_field_infos();
    reader
        .get_vector_reader()?
        .expect("the reader has a vectors reader")
        .get_vector_count(infos.field_info(field).expect("the field exists"))
}

fn test_slow_composite_codec_reader_wrapper_get_vector_count() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let iwc = IndexWriterConfig::new();
    iwc.set_merge_policy(Some(NoMergePolicy::instance()))?;
    let w = IndexWriter::new(dir.as_directory(), iwc)?;
    for vector in [[1.0f32, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0]] {
        let mut doc = Document::new();
        doc.add(KnnFloatVectorField::new(
            "f",
            vector,
            VectorSimilarityFunction::DOT_PRODUCT,
        )?);
        w.add_document(&doc)?;
        w.commit()?;
    }
    w.close()?;
    drop(w);
    let reader = directory_reader::open(dir.as_directory())?;
    let codec_readers = codec_readers(&reader)?;
    assert_equals(&2, &codec_readers.len());
    let mut expected = 0;
    for codec_reader in &codec_readers {
        expected += codec_reader
            .get_float_vector_values("f")?
            .expect("the segment has vectors")
            .size();
    }
    let composite = SlowCompositeCodecReaderWrapper::wrap(codec_readers)?;
    assert_equals(&expected, &vector_count(&composite, "f")?);
    drop(composite);
    (Arc::clone(&reader) as Arc<dyn IndexReader>).close()?;
    drop(reader);
    dir.close()
}

// -----------------------------------------------------------------------------
// The port's own cases
// -----------------------------------------------------------------------------

/// Writes three segments: vectors on every document, on one document of
/// three, and on none.
fn three_segments(dir: Arc<dyn Directory>, format: Arc<dyn KnnVectorsFormat>) -> Result<()> {
    // `TestUtil.alwaysKnnVectorsFormat` is an `AssertingCodec`, which a segment
    // names; outside a suite nothing has registered it yet.
    static REGISTERED: Once = Once::new();
    REGISTERED.call_once(|| {
        let loader = rucene_test_framework::class_loader();
        rucene::codecs::reload_codecs(loader).unwrap();
        rucene::codecs::knn_vectors::reload_knn_vectors_format(loader).unwrap();
        // Not a service in Java either: only `SimpleTextCodec` serves it.
        rucene::codecs::knn_vectors::register_global_knn_vectors_format(
            "SimpleTextKnnVectorsFormat",
            SimpleTextKnnVectorsFormat::new(),
        )
        .unwrap();
        rucene::codecs::postings::reload_postings_formats(loader).unwrap();
        rucene::codecs::doc_values::reload_doc_values_formats(loader).unwrap();
    });
    let iwc = IndexWriterConfig::new();
    iwc.set_merge_policy(Some(NoMergePolicy::instance()))?;
    iwc.set_use_compound_file(false)?;
    iwc.set_codec(TestUtil::always_knn_vectors_format(format))?;
    let w = IndexWriter::new(dir, iwc)?;
    for every in [1, 3, i32::MAX] {
        for i in 0..9 {
            let mut doc = Document::new();
            doc.add(StringField::new("text", "value".to_string(), Store::NO)?);
            if every != i32::MAX && i % every == 0 {
                doc.add(KnnFloatVectorField::with_euclidean(
                    "float",
                    [i as f32, 1.0],
                )?);
                doc.add(KnnByteVectorField::new(
                    "byte",
                    [i as u8, 1],
                    VectorSimilarityFunction::EUCLIDEAN,
                )?);
            }
            w.add_document(&doc)?;
        }
        w.commit()?;
    }
    w.close()
}

/// `KnnVectorsFormat.EMPTY`'s reader throws `UnsupportedOperationException`.
pub fn the_empty_reader_refuses_to_count() {
    let mut info = FieldInfo::new("f", 0);
    info.vector_dimension = 4;
    let error = EmptyKnnVectorsReader
        .get_vector_count(&info)
        .expect_err("the empty reader counts nothing");
    assert!(
        matches!(error.kind(), LuceneErrorKind::UnsupportedOperation { .. }),
        "{error:?}"
    );
}

/// A field the reader does not know is the `IllegalArgumentException`
/// `field="x" not found` of the per-field reader and of the simple-text one.
pub fn an_unknown_field_is_named_in_the_error() -> Result<()> {
    let formats: [Arc<dyn KnnVectorsFormat>; 2] = [
        Arc::new(Lucene99HnswVectorsFormat::new()),
        Arc::new(SimpleTextKnnVectorsFormat::new()),
    ];
    for format in formats {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        three_segments(Arc::clone(&dir), format)?;
        let reader = directory_reader::open(dir)?;
        let leaf = &codec_readers(&reader)?[0];
        let vectors = leaf.get_vector_reader()?.expect("vectors");
        let own = vectors
            .get_field_reader("float")
            .expect("a per-field reader");
        let mut unknown = FieldInfo::new("x", 4711);
        unknown.vector_dimension = 2;
        for reader in [&*vectors, own] {
            let error = reader
                .get_vector_count(&unknown)
                .expect_err("no such field");
            assert!(
                matches!(error.kind(), LuceneErrorKind::IllegalArgument { message, .. }
                    if message == "field=\"x\" not found"),
                "{error:?}"
            );
        }
    }
    Ok(())
}

/// The byte field of a quantized format is counted by the raw vectors' reader.
pub fn a_byte_field_of_a_quantized_format_is_counted() -> Result<()> {
    let formats: [Arc<dyn KnnVectorsFormat>; 2] = [
        Arc::new(Lucene104ScalarQuantizedVectorsFormat::new()),
        Arc::new(Lucene104HnswScalarQuantizedVectorsFormat::new()),
    ];
    for format in formats {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        three_segments(Arc::clone(&dir), format)?;
        let reader = directory_reader::open(dir)?;
        let leaves = codec_readers(&reader)?;
        for (leaf, expected) in leaves.iter().zip([9, 3]) {
            assert_eq!(vector_count(leaf, "byte")?, expected);
            assert_eq!(vector_count(leaf, "float")?, expected);
        }
    }
    Ok(())
}

/// The slow codec reader counts through the values when what it wraps is no
/// `SegmentReader`, and refuses a field without vectors.
pub fn the_slow_wrapper_counts_without_a_segment_reader() -> Result<()> {
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
    three_segments(Arc::clone(&dir), Arc::new(Lucene99HnswVectorsFormat::new()))?;
    let reader = directory_reader::open(dir)?;
    for (leaf, expected) in codec_readers(&reader)?.iter().zip([9, 3]) {
        let parallel: Arc<dyn LeafReader> = Arc::new(ParallelLeafReader::with_close_flag(
            false,
            vec![Arc::clone(leaf) as Arc<dyn LeafReader>],
        )?);
        let filter: Arc<dyn LeafReader> = Arc::new(FilterLeafReader::new(
            Arc::clone(leaf) as Arc<dyn LeafReader>
        )?);
        for wrapped in [Arc::clone(&parallel), Arc::clone(&filter)] {
            let slow = SlowCodecReaderWrapper::wrap(wrapped)?;
            assert_eq!(vector_count(&slow, "float")?, expected);
            assert_eq!(vector_count(&slow, "byte")?, expected);
        }
        // A field without vectors: `KnnVectorsReader.getVectorCount` refuses it,
        // while the segment's per-field reader has no reader for it to ask.
        let error = vector_count(&SlowCodecReaderWrapper::wrap(parallel)?, "text")
            .expect_err("text has no vectors");
        assert!(error.is_illegal_argument_exception(), "{error:?}");
        let slow = SlowCodecReaderWrapper::wrap(filter)?;
        let error = vector_count(&slow, "text").expect_err("text has no vectors");
        assert_eq!(
            java_exceptions::java_class_name(&error),
            "java.lang.NullPointerException"
        );
    }
    Ok(())
}

/// The composite reader skips a segment that indexes no vectors for the field.
pub fn the_composite_skips_a_segment_without_the_field() -> Result<()> {
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
    three_segments(Arc::clone(&dir), Arc::new(Lucene99HnswVectorsFormat::new()))?;
    let reader = directory_reader::open(dir)?;
    let leaves = codec_readers(&reader)?;
    assert_eq!(leaves.len(), 3);
    let composite = SlowCompositeCodecReaderWrapper::wrap(leaves)?;
    assert_eq!(vector_count(&composite, "float")?, 12);
    assert_eq!(vector_count(&composite, "byte")?, 12);
    Ok(())
}

/// Counts every access to the inputs of a directory.
#[derive(Default)]
struct Accesses(AtomicUsize);

impl InputObserver for Accesses {
    fn read(&self, _len: usize) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    fn cloned(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    fn sliced(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// Every reader of the Lucene formats answers the count from its metadata: no
/// input is read, cloned or sliced, which opening the values does.
pub fn the_count_opens_no_vector_values() -> Result<()> {
    let formats: [Arc<dyn KnnVectorsFormat>; 3] = [
        Arc::new(Lucene99HnswVectorsFormat::new()),
        Arc::new(Lucene104ScalarQuantizedVectorsFormat::new()),
        Arc::new(Lucene104HnswScalarQuantizedVectorsFormat::new()),
    ];
    for format in formats {
        let base: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        three_segments(Arc::clone(&base), format)?;
        let accesses = Arc::new(Accesses::default());
        let observer = Arc::clone(&accesses);
        let dir = HookDirectory::new(base).on_open_input(move |dir, name, context| {
            Ok(Box::new(ObservedInput::new(
                dir.open_input(name, context)?,
                Arc::clone(&observer) as Arc<dyn InputObserver>,
            )))
        });
        let reader = directory_reader::open(Arc::new(dir))?;
        let leaves = codec_readers(&reader)?;
        for (leaf, expected) in leaves.iter().zip([9, 3]) {
            let vectors = leaf.get_vector_reader()?.expect("vectors");
            let infos = leaf.get_field_infos();
            for field in ["float", "byte"] {
                let info = infos.field_info(field).expect("the field exists");
                let before = accesses.0.load(Ordering::SeqCst);
                assert_eq!(vectors.get_vector_count(info)?, expected);
                assert_eq!(
                    accesses.0.load(Ordering::SeqCst),
                    before,
                    "{field} was opened"
                );
            }
            // positive control: opening the values touches the inputs
            let before = accesses.0.load(Ordering::SeqCst);
            vectors.get_float_vector_values("float")?;
            assert!(accesses.0.load(Ordering::SeqCst) > before);
        }
    }
    Ok(())
}
