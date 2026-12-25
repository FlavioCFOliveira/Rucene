//! Port of `lucene/core/src/test/org/apache/lucene/codecs/lucene99/TestVectorAccessHints.java`:
//! who says how vector files are read — the format that walks them, rather
//! than the one that holds them. Directories decide what to make of it.

use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::codecs::hnsw::flat_vectors::FlatVectorScorerUtil;
use rucene::codecs::lucene104::scalar_quantized_vectors::Lucene104HnswScalarQuantizedVectorsFormat;
use rucene::codecs::lucene99::flat_vectors_format::Lucene99FlatVectorsFormat;
use rucene::codecs::lucene99::hnsw_vectors_format::{
    Lucene99HnswVectorsFormat, DEFAULT_BEAM_WIDTH, DEFAULT_MAX_CONN,
};
use rucene::codecs::state::SegmentReadState;
use rucene::codecs::KnnVectorsFormat;
use rucene::document::{Document, KnnFloatVectorField};
use rucene::error::Result;
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::{IndexReader, SegmentInfos, VectorSimilarityFunction};
use rucene::store::{
    hints_of, DataAccessHint, Directory, FileDataHint, FileTypeHint, IOContext, NoReuseHint,
    ReadOnceHint, DEFAULT_IO_CONTEXT,
};
use rucene::util::quantization::ScalarEncoding;
use rucene_test_framework::index::base_knn_vectors_format_test_case::random_normalized_vector;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use crate::core_support::{assert_equals_msg, class, test};
use crate::hook_directory::{HookDirectory, Open, Opens, Recorder};

const DIM: i32 = 8;
const FIELD: &str = "field";

/// `Lucene99FlatVectorsFormat.VECTOR_DATA_EXTENSION`.
const VECTOR_DATA_EXTENSION: &str = "vec";
/// `Lucene99HnswVectorsFormat.VECTOR_INDEX_EXTENSION`.
const VECTOR_INDEX_EXTENSION: &str = "vex";

/// `TestVectorAccessHints`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.codecs.lucene99.TestVectorAccessHints",
        vec![
            test(
                "testMergedVectorsStateTheirAccessPattern",
                test_merged_vectors_state_their_access_pattern,
            ),
            test(
                "testMergeTemporaryFileStatesItsAccessPattern",
                test_merge_temporary_file_states_its_access_pattern,
            ),
            test(
                "testFlatFormatClaimsNoAccessPattern",
                test_flat_format_claims_no_access_pattern,
            ),
            test(
                "testReadStateAccessHintWins",
                test_read_state_access_hint_wins,
            ),
            test(
                "testQuantizedAndRawVectorsAreReadAtRandom",
                test_quantized_and_raw_vectors_are_read_at_random,
            ),
            test(
                "testWrittenVectorsSayWhatTheyHold",
                test_written_vectors_say_what_they_hold,
            ),
            test(
                "testWrittenRescoreVectorsSayTheyAreNotReused",
                test_written_rescore_vectors_say_they_are_not_reused,
            ),
        ],
    )
}

/// `new RecordingDirectory(newDirectory(), opens, creates)`.
fn recording(r#in: Arc<dyn Directory>) -> (Arc<Recorder>, Arc<dyn Directory>) {
    let recorder = Arc::new(Recorder::default());
    let dir = Arc::new(HookDirectory::new(r#in, Arc::clone(&recorder)));
    (recorder, dir)
}

/// Two segments of 128 vectors, then `opens.clear(); w.forceMerge(1);`.
fn merge_two_segments(
    dir: Arc<dyn Directory>,
    format: Arc<dyn KnnVectorsFormat>,
    recorder: &Recorder,
) -> Result<()> {
    let w = IndexWriter::new(dir, writer_config(format)?)?;
    for _ in 0..2 {
        add_documents(&w, 128)?;
        w.commit()?;
    }
    recorder.opens.clear();
    w.force_merge(1)?;
    w.close()
}

/// The vectors the graph build scores against, reopened from the segment the
/// merge just wrote.
fn test_merged_vectors_state_their_access_pattern() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let (recorder, dir) = recording(directory.as_directory());
    // threshold 0: always build the graph, whatever the segment size
    let format = Lucene99HnswVectorsFormat::with_max_conn_beam_width_threshold(
        DEFAULT_MAX_CONN,
        DEFAULT_BEAM_WIDTH,
        0,
    );
    merge_two_segments(dir, Arc::new(format), &recorder)?;
    let opens = &recorder.opens;
    assert_vector_hints(&opens.ending_with(VECTOR_DATA_EXTENSION), opens);
    directory.close()
}

/// The quantized vectors a merge writes to a temporary file and scores
/// against.
fn test_merge_temporary_file_states_its_access_pattern() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let (recorder, dir) = recording(directory.as_directory());
    // an asymmetric encoding quantizes the query side differently, which is
    // what makes the merge write these query vectors to a temporary file
    let format = Lucene104HnswScalarQuantizedVectorsFormat::with_merge_exec(
        ScalarEncoding::SingleBitQueryNibble,
        DEFAULT_MAX_CONN,
        DEFAULT_BEAM_WIDTH,
        1,
        None,
        0,
    )?;
    merge_two_segments(dir, Arc::new(format), &recorder)?;
    let opens = &recorder.opens;
    let temps: Vec<Arc<Open>> = opens
        .ending_with("tmp")
        .into_iter()
        .filter(|open| open.name.contains("_queries_"))
        .collect();
    assert_not_empty("no temporary file was read back", &temps, opens);
    assert_vector_hints(&temps, opens);
    directory.close()
}

/// Writes 16 vectors with `format` into `dir`.
fn write_sixteen(dir: &Arc<dyn Directory>, format: Arc<dyn KnnVectorsFormat>) -> Result<()> {
    let w = IndexWriter::new(Arc::clone(dir), writer_config(format)?)?;
    add_documents(&w, 16)?;
    w.commit()?;
    w.close()
}

/// `new Lucene99FlatVectorsFormat(FlatVectorScorerUtil
/// .getLucene99FlatVectorsScorer()).fieldsReader(flatReadState(dir,
/// context)).close()`, over the single segment in `dir`.
fn open_flat_reader(dir: &Arc<dyn Directory>, context: &dyn IOContext) -> Result<()> {
    let infos = SegmentInfos::read_latest_commit(Arc::clone(dir))?;
    let info = &infos.info(0).info;
    let field_infos = info
        .codec()
        .expect("a read segment has its codec")
        .field_infos_format()
        .read(&**dir, info, "", &*DEFAULT_IO_CONTEXT)?;
    let mut state = SegmentReadState::new(Arc::clone(dir), info, &field_infos, context);
    state.segment_suffix = "Lucene99HnswVectorsFormat_0".to_string();
    let reader =
        Lucene99FlatVectorsFormat::new(FlatVectorScorerUtil::get_lucene99_flat_vectors_scorer())
            .fields_reader(&state)?;
    reader.close()
}

/// A flat format on its own says nothing about how its vectors are read. Only
/// a format that walks them, like HNSW, knows that, so only it asks for random
/// access.
fn test_flat_format_claims_no_access_pattern() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let (recorder, dir) = recording(directory.as_directory());
    write_sixteen(&dir, Arc::new(Lucene99HnswVectorsFormat::new()))?;
    recorder.opens.clear();
    open_flat_reader(&dir, &*DEFAULT_IO_CONTEXT)?;
    for open in vector_file_opens(&recorder.opens) {
        Assert::assert_true_msg(
            &format!("a flat format assumed how its vectors are read: {open}"),
            hint(&open).is_none(),
        );
    }
    directory.close()
}

/// A caller that says how it reads the vectors is followed, whatever the
/// format would say.
fn test_read_state_access_hint_wins() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let (recorder, dir) = recording(directory.as_directory());
    write_sixteen(&dir, Arc::new(Lucene99HnswVectorsFormat::new()))?;
    recorder.opens.clear();
    let context = DEFAULT_IO_CONTEXT.with_hints(&[
        Arc::new(FileTypeHint::Data),
        Arc::new(FileDataHint::KnnVectors),
        Arc::new(DataAccessHint::Sequential),
    ]);
    open_flat_reader(&dir, &*context)?;
    for open in vector_file_opens(&recorder.opens) {
        assert_equals_msg(
            Some(&format!(
                "the format ignored what the caller asked for: {open}"
            )),
            &Some(DataAccessHint::Sequential),
            &hint(&open),
        );
    }
    directory.close()
}

/// A graph scores the quantized vectors as it walks and reads the raw ones
/// back to rescore. Both are read at random, and both take the access pattern
/// asked of the format holding them.
fn test_quantized_and_raw_vectors_are_read_at_random() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let (recorder, dir) = recording(directory.as_directory());
    let opens = &recorder.opens;
    let format = Arc::new(Lucene104HnswScalarQuantizedVectorsFormat::new());
    let w = IndexWriter::new(dir, writer_config(format)?)?;
    opens.clear();
    add_documents(&w, 16)?;
    w.commit()?;
    let reader = directory_reader::open_with_writer(&*w)?;
    assert_equals_msg(
        None,
        &1,
        &(Arc::clone(&reader) as Arc<dyn IndexReader>)
            .leaves()?
            .len(),
    );
    reader.close()?;
    w.close()?;

    let quantized = opens.ending_with("veq");
    assert_not_empty("no quantized vectors were opened", &quantized, opens);
    for open in &quantized {
        if !open.has(&ReadOnceHint::instance()) {
            assert_equals_msg(
                Some(&format!(
                    "the quantized vectors are scored in graph order: {open}"
                )),
                &Some(DataAccessHint::Random),
                &hint(open),
            );
        }
    }

    for open in vector_file_opens(opens) {
        assert_equals_msg(
            Some(&format!("the raw vectors are rescored at random: {open}")),
            &Some(DataAccessHint::Random),
            &hint(&open),
        );
    }
    directory.close()
}

/// `try (IndexWriter w = new IndexWriter(dir, writerConfig(format))) {
/// addDocuments(w, 16); }`.
fn write_and_close(dir: Arc<dyn Directory>, format: Arc<dyn KnnVectorsFormat>) -> Result<()> {
    let w = IndexWriter::new(dir, writer_config(format)?)?;
    add_documents(&w, 16)?;
    w.close()
}

/// What a writer says about the vector files it creates.
fn test_written_vectors_say_what_they_hold() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let (recorder, dir) = recording(directory.as_directory());
    let creates = &recorder.creates;
    write_and_close(dir, Arc::new(Lucene99HnswVectorsFormat::new()))?;
    for extension in [VECTOR_DATA_EXTENSION, VECTOR_INDEX_EXTENSION] {
        let written = creates.ending_with(extension);
        assert_not_empty("nothing was created", &written, creates);
        for create in &written {
            Assert::assert_true_msg(
                &format!("created without saying it holds vectors: {create}"),
                create.has(&FileDataHint::KnnVectors),
            );
            Assert::assert_false_msg(
                &format!("the vectors a graph searches are worth keeping: {create}"),
                create.has(&NoReuseHint::instance()),
            );
        }
    }
    directory.close()
}

/// The raw vectors a quantized format keeps only to rescore, as they are
/// written.
fn test_written_rescore_vectors_say_they_are_not_reused() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let (recorder, dir) = recording(directory.as_directory());
    let creates = &recorder.creates;
    write_and_close(
        dir,
        Arc::new(Lucene104HnswScalarQuantizedVectorsFormat::new()),
    )?;
    let raw = creates.ending_with(VECTOR_DATA_EXTENSION);
    assert_not_empty("no raw vectors were created", &raw, creates);
    for create in &raw {
        Assert::assert_true_msg(
            &format!("the raw vectors are only read back to rescore: {create}"),
            create.has(&NoReuseHint::instance()),
        );
    }
    let quantized = creates.ending_with("veq");
    assert_not_empty("no quantized vectors created", &quantized, creates);
    for create in &quantized {
        Assert::assert_false_msg(
            &format!("the quantized vectors a graph searches are worth keeping: {create}"),
            create.has(&NoReuseHint::instance()),
        );
    }
    directory.close()
}

/// `Open.hint()`.
fn hint(open: &Open) -> Option<DataAccessHint> {
    hints_of::<DataAccessHint>(&*open.context)
        .first()
        .map(|hint| **hint)
}

fn assert_not_empty(message: &str, found: &[Arc<Open>], all: &Opens) {
    Assert::assert_true_msg(&format!("{message}: {all}"), !found.is_empty());
}

/// `vectorFileOpens(opens)`: opens of the vectors data file, skipping the ones
/// integrity checks make.
fn vector_file_opens(opens: &Opens) -> Vec<Arc<Open>> {
    let mut vector_opens = opens.ending_with(VECTOR_DATA_EXTENSION);
    vector_opens.retain(|open| !open.has(&ReadOnceHint::instance()));
    assert_not_empty("no vectors were opened", &vector_opens, opens);
    vector_opens
}

/// `assertVectorHints(allOpens, opens)`.
fn assert_vector_hints(all_opens: &[Arc<Open>], opens: &Opens) {
    // integrity checks read the file once, front to back, and say so with
    // READONCE
    let vector_opens: Vec<Arc<Open>> = all_opens
        .iter()
        .filter(|open| !open.has(&ReadOnceHint::instance()))
        .cloned()
        .collect();
    assert_not_empty("no vectors were opened", &vector_opens, opens);
    for open in &vector_opens {
        Assert::assert_true_msg(
            &format!("opened without saying it holds vectors: {open}"),
            open.has(&FileDataHint::KnnVectors),
        );
        Assert::assert_true_msg(
            &format!("opened without saying how it is read: {open}"),
            open.has(&DataAccessHint::Random),
        );
    }
}

/// `writerConfig(format)`.
fn writer_config(format: Arc<dyn KnnVectorsFormat>) -> Result<IndexWriterConfig> {
    let iwc = IndexWriterConfig::new();
    iwc.set_codec(TestUtil::always_knn_vectors_format(format))?;
    // keep the vector files out of a compound file so the directory sees them
    // by name
    iwc.set_use_compound_file(false)?;
    Ok(iwc)
}

/// `addDocuments(w, count)`.
fn add_documents(w: &IndexWriter, count: usize) -> Result<()> {
    for _ in 0..count {
        let mut doc = Document::new();
        doc.add(KnnFloatVectorField::new(
            FIELD,
            random_normalized_vector(DIM),
            VectorSimilarityFunction::DOT_PRODUCT,
        )?);
        w.add_document(&doc)?;
    }
    Ok(())
}
