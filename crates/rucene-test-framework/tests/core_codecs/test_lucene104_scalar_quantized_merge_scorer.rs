//! Port of
//! `lucene/core/src/test/org/apache/lucene/codecs/lucene104/TestLucene104ScalarQuantizedMergeScorer.java`.
//!
//! Tests writer-produced merge scorer data for asymmetric scalar encodings.
//! The writer creates query-side records while writing merged vectors, avoiding
//! the reader's second quantization pass. The tests pin that the read-back is
//! gone, compare both paths' output, and verify that handoff files do not
//! outlive their merge.
//! [`test_panic_leaves_no_hand_off`],
//! [`test_reader_failure_leaves_no_temporary_file`] and
//! [`test_abort_before_the_graph_opens_no_reader`] are beyond Java.
//! `TestHnswMergeAbort#testRollbackDuringQuantizedMerge` covers aborts after
//! the scorer supplier takes ownership.
//!
//! **Divergence (`testHandOffIsSingleUse`).** Java asks the captured handle for
//! a second supplier with a `null` reader, after the merge. Rust has no `null`
//! reader, so the capturing handle asks again with the merged reader, right
//! after the merge got its supplier; the merge then goes on, which also proves
//! that closing the handle did not take the transferred file away.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use randomizedtesting::jdk::exception::Throwable;
use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::codecs::hnsw::flat_vectors::{FlatVectorsReader, MergeScorerData};
use rucene::codecs::knn_vectors::{KnnVectorsFormat, KnnVectorsReader};
use rucene::codecs::lucene104::scalar_quantized_vectors::{
    Lucene104HnswScalarQuantizedVectorsFormat, Lucene104ScalarQuantizedVectorsFormat,
};
use rucene::codecs::lucene99::hnsw_vectors_format::HNSW_GRAPH_THRESHOLD;
use rucene::codecs::norms::NormsProducer;
use rucene::codecs::points::PointsReader;
use rucene::codecs::postings::FieldsProducer;
use rucene::codecs::stored_fields::StoredFieldsReader;
use rucene::codecs::term_vectors::TermVectorsReader;
use rucene::codecs::DocValuesProducer;
use rucene::document::{Document, KnnFloatVectorField, Store, StringField};
use rucene::error::{LuceneError, LuceneErrorKind, Result};
use rucene::index::directory_reader::{self, DirectoryReader};
use rucene::index::field_infos::FieldInfos;
use rucene::index::filter_reader::FilterCodecReader;
use rucene::index::index_reader::CacheHelper;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_scheduler::SerialMergeScheduler;
use rucene::index::segment_infos::SegmentInfos;
use rucene::index::{CodecReader, IndexReader, LeafReader, VectorSimilarityFunction};
use rucene::store::Directory;
use rucene::util::hnsw::CloseableRandomVectorScorerSupplier;
use rucene::util::quantization::ScalarEncoding;
use rucene::util::vector_util;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use crate::core_support::{assert_equals, assert_equals_msg, class, random, test};
use crate::vector_support::{
    GuardedOutput, HnswOverFlatFormat, HookDirectory, HookFlatFormat, InputObserver,
    MergeForScorer, ObservedInput,
};

const DIM: usize = 64;

const DOCS_PER_SEGMENT: usize = 50;

/// Segment size that stays below the default HNSW graph threshold when two
/// segments merge.
const TINY_SEGMENT_DOCS: usize = 200;

const MAX_CONN: i32 = 16;
const BEAM_WIDTH: i32 = 32;

/// A threshold of 0 makes every merge build a graph, so the merge scorer is
/// always requested.
const ALWAYS_GRAPH: i32 = 0;

/// The declaration of `TestLucene104ScalarQuantizedMergeScorer`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.codecs.lucene104.TestLucene104ScalarQuantizedMergeScorer",
        vec![
            test(
                "testMergeDoesNotReadMergedVectorsBack",
                test_merge_does_not_read_merged_vectors_back,
            ),
            test(
                "testNoHandOffWhenNoGraphIsBuilt",
                test_no_hand_off_when_no_graph_is_built,
            ),
            test(
                "testMergeOfRenumberedCodecReaders",
                test_merge_of_renumbered_codec_readers,
            ),
            test("testHandOffIsSingleUse", test_hand_off_is_single_use),
            test(
                "testPhaseOneFailureLeavesNoHandOff",
                test_phase_one_failure_leaves_no_hand_off,
            ),
            test(
                "testHandOffIsReleasedWhenItIsNeverConsumed",
                test_hand_off_is_released_when_it_is_never_consumed,
            ),
            test(
                "testPhaseTwoFailureLeavesNoHandOff",
                test_phase_two_failure_leaves_no_hand_off,
            ),
            test(
                "testMetaFailureLeavesNoHandOff",
                test_meta_failure_leaves_no_hand_off,
            ),
            test(
                "testReaderFailureLeavesNoTemporaryFile",
                test_reader_failure_leaves_no_temporary_file,
            ),
            test(
                "testAbortBeforeTheGraphOpensNoReader",
                test_abort_before_the_graph_opens_no_reader,
            ),
            test("testPanicLeavesNoHandOff", test_panic_leaves_no_hand_off),
        ],
    )
}

fn asymmetric_encodings() -> Vec<ScalarEncoding> {
    let encodings: Vec<_> = ScalarEncoding::VALUES
        .into_iter()
        .filter(|encoding| encoding.is_asymmetric())
        .collect();
    Assert::assert_false_msg("no asymmetric encoding to test", encodings.is_empty());
    encodings
}

fn random_asymmetric_encoding() -> ScalarEncoding {
    let encodings = asymmetric_encodings();
    encodings[random().next_int_bound(encodings.len() as i32) as usize]
}

/// The shipped format: the writer prepares the merge scorer's records.
fn writer_path_format(
    encoding: ScalarEncoding,
    threshold: i32,
) -> Result<Arc<dyn KnnVectorsFormat>> {
    Ok(Arc::new(
        Lucene104HnswScalarQuantizedVectorsFormat::with_merge_exec(
            encoding, MAX_CONN, BEAM_WIDTH, 1, None, threshold,
        )?,
    ))
}

/// `new HnswOverFlatFormat(flat, threshold)` over the Lucene104 flat format
/// whose writer merges with `merge`.
fn hnsw_over_flat(
    encoding: ScalarEncoding,
    threshold: i32,
    merge: MergeForScorer,
) -> Arc<dyn KnnVectorsFormat> {
    Arc::new(HnswOverFlatFormat {
        flat: HookFlatFormat {
            r#in: Arc::new(Lucene104ScalarQuantizedVectorsFormat::with_encoding(
                encoding,
            )),
            merge,
            wrap_reader: None,
        },
        read: Box::new(Lucene104HnswScalarQuantizedVectorsFormat::new()),
        max_conn: MAX_CONN,
        beam_width: BEAM_WIDTH,
        tiny_segments_threshold: threshold,
    })
}

/// Returns the same on-disk format with writer preparation disabled
/// (`NoPrepareFlatFormat`), forcing the `QuantizedVectorsReader` fallback.
/// Tests use it as a read-back control and to retain fallback coverage.
fn reader_path_format(encoding: ScalarEncoding, threshold: i32) -> Arc<dyn KnnVectorsFormat> {
    hnsw_over_flat(
        encoding,
        threshold,
        Arc::new(|writer, field_info, merge_state, _needs_merge_scorer| {
            writer.merge_one_flat_vector_field(field_info, merge_state)?;
            Ok(None)
        }),
    )
}

/// Verifies that the writer path does not read the merged raw float vectors
/// back; the graph build still streams the merged quantized records. Opening
/// the merged reader still reads the raw vector header and checksum, so the
/// limit is one vector rather than zero bytes.
///
/// The reader fallback is a positive control and must stream the entire merged
/// raw vector file.
fn test_merge_does_not_read_merged_vectors_back() -> Result<()> {
    let vector_bytes = (DIM * 4) as i64;
    for encoding in asymmetric_encodings() {
        for similarity in [
            VectorSimilarityFunction::EUCLIDEAN,
            VectorSimilarityFunction::COSINE,
        ] {
            let counts = run_merge(
                writer_path_format(encoding, ALWAYS_GRAPH)?,
                similarity,
                true,
                true,
                DOCS_PER_SEGMENT,
            )?;
            Assert::assert_true_msg(
                &format!(
                    "the merge read the merged vectors back: {} bytes of {encoding:?}/{similarity:?}",
                    counts.merged_raw_bytes_read
                ),
                counts.merged_raw_bytes_read < vector_bytes,
            );
        }
        let fallback = run_merge(
            reader_path_format(encoding, ALWAYS_GRAPH),
            VectorSimilarityFunction::EUCLIDEAN,
            true,
            true,
            DOCS_PER_SEGMENT,
        )?;
        Assert::assert_true_msg(
            &format!(
                "the reader fallback did not stream the merged vectors back: {} bytes for {encoding:?}",
                fallback.merged_raw_bytes_read
            ),
            fallback.merged_raw_bytes_read >= vector_bytes * 2 * DOCS_PER_SEGMENT as i64,
        );
    }
    Ok(())
}

/// Verifies that a merge with no graph never creates a handoff file. This
/// covers an HNSW merge rejected by the graph-size predicate and a flat merge
/// that supplies no predicate to the two-argument merge method.
///
/// The file must never be created, not merely cleaned up.
fn test_no_hand_off_when_no_graph_is_built() -> Result<()> {
    for encoding in asymmetric_encodings() {
        let below_threshold = run_merge(
            writer_path_format(encoding, HNSW_GRAPH_THRESHOLD)?,
            VectorSimilarityFunction::EUCLIDEAN,
            false,
            true,
            TINY_SEGMENT_DOCS,
        )?;
        assert_equals_msg(
            Some("a hand-off file was created for a merge that builds no graph"),
            &Vec::<String>::new(),
            &below_threshold.hand_offs,
        );

        let flat_only = run_merge(
            Arc::new(Lucene104ScalarQuantizedVectorsFormat::with_encoding(
                encoding,
            )),
            VectorSimilarityFunction::EUCLIDEAN,
            false,
            false,
            DOCS_PER_SEGMENT,
        )?;
        assert_equals_msg(
            Some("the flat format prepared merge scorer data nobody can ask for"),
            &Vec::<String>::new(),
            &flat_only.hand_offs,
        );
    }
    Ok(())
}

/// Verifies that `IndexWriter#addIndexes(CodecReader...)` merges readers whose
/// field numbers differ from their underlying segments. The flat writer must
/// resolve the field by name.
fn test_merge_of_renumbered_codec_readers() -> Result<()> {
    let encoding = random_asymmetric_encoding();
    let codec = TestUtil::always_knn_vectors_format(writer_path_format(encoding, ALWAYS_GRAPH)?);
    let config = IndexWriterConfig::new();
    config.set_codec(Arc::clone(&codec))?;
    config.set_use_compound_file(false)?;
    config.merge_policy().set_no_cfs_ratio(0.0)?;
    let source = LuceneTestCase::new_directory();
    let target = LuceneTestCase::new_directory();
    let vectors = random_vectors(2 * DOCS_PER_SEGMENT, VectorSimilarityFunction::EUCLIDEAN)?;
    let writer = IndexWriter::new(source.as_directory(), config)?;
    for (i, vector) in vectors.iter().enumerate() {
        let mut doc = Document::new();
        for f in 0..5 {
            doc.add(StringField::new(
                format!("s{f}"),
                (i % 7).to_string(),
                Store::NO,
            )?);
        }
        doc.add(KnnFloatVectorField::with_euclidean("v", vector)?);
        writer.add_document(&doc)?;
        if i == DOCS_PER_SEGMENT - 1 {
            writer.commit()?;
        }
    }
    writer.commit()?;
    writer.close()?;
    drop(writer);

    let reader = directory_reader::open(source.as_directory())?;
    let config = IndexWriterConfig::new();
    config.set_codec(codec)?;
    config.set_use_compound_file(false)?;
    let writer = IndexWriter::new(target.as_directory(), config)?;
    let mut readers: Vec<Arc<dyn CodecReader>> = Vec::new();
    for context in Arc::clone(&reader).leaves()? {
        readers.push(renumbered(
            context
                .leaf_reader()
                .as_codec_reader()
                .expect("the leaf is a codec reader"),
        )?);
    }
    assert_equals(&2, &readers.len());
    writer.add_indexes_codec_readers(&readers)?;
    writer.force_merge(1)?;
    writer.close()?;
    drop((writer, readers));
    (Arc::clone(&reader) as Arc<dyn IndexReader>).close()?;
    drop(reader);

    assert_no_temp_files(&*target.as_directory())?;
    let reader = directory_reader::open(target.as_directory())?;
    assert_equals(&(vectors.len() as i32), &reader.num_docs());
    assert_equals(&(vectors.len() as i32), &graph_size(&reader)?);
    (Arc::clone(&reader) as Arc<dyn IndexReader>).close()?;
    drop(reader);
    source.close()?;
    target.close()
}

/// A handle that, once the merge took its supplier, asks for a second one,
/// closes, and asks again.
struct AskingAgain {
    r#in: Box<dyn MergeScorerData>,
    /// Whether each later request failed with an `IllegalStateException`.
    later: Arc<Mutex<Vec<bool>>>,
}

impl MergeScorerData for AskingAgain {
    fn scorer_supplier(
        &mut self,
        merged_reader: &dyn FlatVectorsReader,
    ) -> Result<Option<Box<dyn CloseableRandomVectorScorerSupplier>>> {
        let supplier = self.r#in.scorer_supplier(merged_reader)?;
        let mut later = self.later.lock().unwrap_or_else(PoisonError::into_inner);
        let is_illegal_state = |result: Result<_>| match result {
            Err(error) => matches!(error.kind(), LuceneErrorKind::IllegalState { .. }),
            Ok(_) => false,
        };
        later.push(is_illegal_state(self.r#in.scorer_supplier(merged_reader)));
        self.r#in.close()?;
        later.push(is_illegal_state(self.r#in.scorer_supplier(merged_reader)));
        Ok(supplier)
    }

    fn close(&mut self) -> Result<()> {
        self.r#in.close()
    }
}

/// Verifies that each handoff supplies at most one scorer. Closing it after
/// transfer is a no-op, and later supplier requests fail.
fn test_hand_off_is_single_use() -> Result<()> {
    let later = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&later);
    let format = hnsw_over_flat(
        random_asymmetric_encoding(),
        ALWAYS_GRAPH,
        Arc::new(move |writer, field_info, merge_state, needs_merge_scorer| {
            let handle = writer.merge_one_flat_vector_field_for_merge_scorer(
                field_info,
                merge_state,
                needs_merge_scorer,
            )?;
            Ok(handle.map(|r#in| {
                Box::new(AskingAgain {
                    r#in,
                    later: Arc::clone(&captured),
                }) as Box<dyn MergeScorerData>
            }))
        }),
    );
    run_merge(
        format,
        VectorSimilarityFunction::EUCLIDEAN,
        true,
        true,
        DOCS_PER_SEGMENT,
    )?;
    assert_equals_msg(
        Some("one hand-off, refused before and after its close"),
        &vec![true, true],
        &*later.lock().unwrap_or_else(PoisonError::into_inner),
    );
    Ok(())
}

/// `new IOException(message)`.
fn io_error(message: &str) -> LuceneError {
    LuceneError::from(std::io::Error::other(message.to_string()))
}

/// Verifies that a phase-one failure releases an earlier field's unconsumed
/// handoff. The second field fails before the first field's deferred graph work
/// runs, so closing the handle must remove its temporary file.
fn test_phase_one_failure_leaves_no_hand_off() -> Result<()> {
    let first_hand_off = AtomicBool::new(true);
    let dir = HookDirectory::new(LuceneTestCase::new_directory().as_directory())
        .on_create_temp_output(move |dir, prefix, suffix, context| {
            if suffix == "queries" && !first_hand_off.swap(false, Ordering::SeqCst) {
                return Err(io_error(
                    "simulated failure creating the second hand-off file",
                ));
            }
            dir.create_temp_output(prefix, suffix, context)
        });
    assert_merge_fails_without_leftovers(
        dir,
        writer_path_format(random_asymmetric_encoding(), ALWAYS_GRAPH)?,
        false,
    )
}

/// Raises `handed_off` when the hand-off file is created.
fn flag_hand_off(dir: HookDirectory, handed_off: Arc<AtomicBool>) -> HookDirectory {
    dir.on_create_temp_output(move |dir, prefix, suffix, context| {
        let out = dir.create_temp_output(prefix, suffix, context)?;
        if suffix == "queries" {
            handed_off.store(true, Ordering::SeqCst);
        }
        Ok(out)
    })
}

/// Verifies that failure while reopening merged quantized vectors releases the
/// handoff before its scorer supplier consumes it.
fn test_hand_off_is_released_when_it_is_never_consumed() -> Result<()> {
    let handed_off = Arc::new(AtomicBool::new(false));
    let dir = flag_hand_off(
        HookDirectory::new(LuceneTestCase::new_directory().as_directory()),
        Arc::clone(&handed_off),
    )
    .on_open_input(move |dir, name, context| {
        // the merged quantized vectors are opened when the graph build reopens the segment,
        // which is before the handle is asked for anything
        if handed_off.load(Ordering::SeqCst) && name.ends_with(".veq") {
            return Err(io_error(
                "simulated failure reopening the merged quantized vectors",
            ));
        }
        dir.open_input(name, context)
    });
    assert_merge_fails_without_leftovers(
        dir,
        writer_path_format(random_asymmetric_encoding(), ALWAYS_GRAPH)?,
        true,
    )
}

/// Verifies that the handoff is deleted when its scorer cannot open the
/// temporary file.
fn test_phase_two_failure_leaves_no_hand_off() -> Result<()> {
    let dir = HookDirectory::new(LuceneTestCase::new_directory().as_directory()).on_open_input(
        |dir, name, context| {
            if name.contains("queries") {
                return Err(io_error("simulated failure opening the hand-off file"));
            }
            dir.open_input(name, context)
        },
    );
    assert_merge_fails_without_leftovers(
        dir,
        writer_path_format(random_asymmetric_encoding(), ALWAYS_GRAPH)?,
        true,
    )
}

/// Verifies that a metadata-write failure deletes the handoff after its records
/// are written but before it is returned to `Lucene99HnswVectorsWriter`. Only
/// the flat writer knows the temporary file exists in this interval.
fn test_meta_failure_leaves_no_hand_off() -> Result<()> {
    // Start failing metadata writes only after the handoff file has been created.
    let handed_off = Arc::new(AtomicBool::new(false));
    let dir = flag_hand_off(
        HookDirectory::new(LuceneTestCase::new_directory().as_directory()),
        Arc::clone(&handed_off),
    )
    .on_create_output(move |dir, name, context| {
        let out = dir.create_output(name, context)?;
        if !name.ends_with(".vemq") {
            return Ok(out);
        }
        let handed_off = Arc::clone(&handed_off);
        Ok(Box::new(GuardedOutput {
            out,
            before_write: Box::new(move || {
                if handed_off.load(Ordering::SeqCst) {
                    return Err(io_error("simulated failure writing the quantized meta"));
                }
                Ok(())
            }),
        }))
    });
    assert_merge_fails_without_leftovers(
        dir,
        writer_path_format(random_asymmetric_encoding(), ALWAYS_GRAPH)?,
        true,
    )
}

/// Beyond Java: a panic, which stands for Java's unchecked throwables, leaves
/// no handoff either, whichever stage of the merge it interrupts.
fn test_panic_leaves_no_hand_off() -> Result<()> {
    const THROWN: &str = "java.lang.IllegalStateException: simulated failure";
    for encoding in asymmetric_encodings() {
        // opening the handoff, and reopening the merged vectors before that
        for stage in ["queries", ".veq"] {
            let handed_off = Arc::new(AtomicBool::new(false));
            let dir = flag_hand_off(
                HookDirectory::new(LuceneTestCase::new_directory().as_directory()),
                Arc::clone(&handed_off),
            )
            .on_open_input(move |dir, name, context| {
                if handed_off.load(Ordering::SeqCst) && name.contains(stage) {
                    panic!("{THROWN}");
                }
                dir.open_input(name, context)
            });
            assert_merge_fails_without_leftovers(
                dir,
                writer_path_format(encoding, ALWAYS_GRAPH)?,
                true,
            )?;
        }
        // creating the second field's handoff
        let first_hand_off = AtomicBool::new(true);
        let dir = HookDirectory::new(LuceneTestCase::new_directory().as_directory())
            .on_create_temp_output(move |dir, prefix, suffix, context| {
                if suffix == "queries" && !first_hand_off.swap(false, Ordering::SeqCst) {
                    panic!("{THROWN}");
                }
                dir.create_temp_output(prefix, suffix, context)
            });
        assert_merge_fails_without_leftovers(
            dir,
            writer_path_format(encoding, ALWAYS_GRAPH)?,
            false,
        )?;
    }
    Ok(())
}

/// Beyond Java: `getRandomVectorScorerSupplierForMerge` of the reader, the
/// fallback when the writer prepared nothing, deletes the file it writes when
/// writing it, opening it or building the scorer over it fails.
fn test_reader_failure_leaves_no_temporary_file() -> Result<()> {
    struct FailingClone;
    impl InputObserver for FailingClone {
        fn cloned(&self) {
            panic!("java.lang.IllegalStateException: simulated failure building the scorer");
        }
    }
    for encoding in asymmetric_encodings() {
        for stage in ["write", "open", "build"] {
            let dir = HookDirectory::new(LuceneTestCase::new_directory().as_directory())
                .on_create_temp_output(move |dir, prefix, suffix, context| {
                    let out = dir.create_temp_output(prefix, suffix, context)?;
                    if suffix != "queries" || stage != "write" {
                        return Ok(out);
                    }
                    Ok(Box::new(GuardedOutput {
                        out,
                        before_write: Box::new(|| {
                            Err(io_error("simulated failure writing the query vectors"))
                        }),
                    }))
                })
                .on_open_input(move |dir, name, context| {
                    if !name.contains("queries") {
                        return dir.open_input(name, context);
                    }
                    if stage == "open" {
                        return Err(io_error("simulated failure opening the query vectors"));
                    }
                    Ok(Box::new(ObservedInput::new(
                        dir.open_input(name, context)?,
                        Arc::new(FailingClone),
                    )))
                });
            assert_merge_fails_without_leftovers(
                dir,
                reader_path_format(encoding, ALWAYS_GRAPH),
                true,
            )?;
        }
    }
    Ok(())
}

/// Beyond Java: a merge aborted once its flat vectors are written, and before
/// its graph is started, does not open them again (`mergeState.checkAborted()`
/// is the first call of the deferred step of `mergeOneField`).
fn test_abort_before_the_graph_opens_no_reader() -> Result<()> {
    let aborted = Arc::new(AtomicBool::new(false));
    let opened = Arc::new(Mutex::new(Vec::new()));
    let dir = {
        let (aborted, opened) = (Arc::clone(&aborted), Arc::clone(&opened));
        HookDirectory::new(LuceneTestCase::new_directory().as_directory()).on_open_input(
            move |dir, name, context| {
                // `_0` and `_1` are the source segments
                if aborted.load(Ordering::SeqCst)
                    && !name.starts_with("_0")
                    && !name.starts_with("_1")
                {
                    opened
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(name.to_string());
                }
                dir.open_input(name, context)
            },
        )
    };
    let dir: Arc<dyn Directory> = Arc::new(dir);
    let format = {
        let aborted = Arc::clone(&aborted);
        hnsw_over_flat(
            random_asymmetric_encoding(),
            ALWAYS_GRAPH,
            Arc::new(move |writer, field_info, merge_state, needs_merge_scorer| {
                let handle = writer.merge_one_flat_vector_field_for_merge_scorer(
                    field_info,
                    merge_state,
                    needs_merge_scorer,
                )?;
                merge_state
                    .one_merge
                    .as_ref()
                    .expect("a merge of the index writer")
                    .set_aborted();
                aborted.store(true, Ordering::SeqCst);
                Ok(handle)
            }),
        )
    };
    let config = IndexWriterConfig::new();
    config.set_codec(TestUtil::always_knn_vectors_format(format))?;
    config.set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))?;
    config.set_use_compound_file(false)?;
    config.merge_policy().set_no_cfs_ratio(0.0)?;
    let writer = IndexWriter::new(Arc::clone(&dir), config)?;
    let vectors = random_vectors(2 * DOCS_PER_SEGMENT, VectorSimilarityFunction::EUCLIDEAN)?;
    for (i, vector) in vectors.iter().enumerate() {
        let mut doc = Document::new();
        doc.add(KnnFloatVectorField::with_euclidean("v", vector)?);
        writer.add_document(&doc)?;
        if i == DOCS_PER_SEGMENT - 1 {
            writer.commit()?;
        }
    }
    writer.commit()?;
    // the abort is no failure of forceMerge, or it is reported as one
    if let Err(failure) = writer.force_merge(1) {
        Assert::assert_true_msg(
            &format!("unexpected merge failure: {failure:?}"),
            format!("{failure:?}").contains("abort"),
        );
    }
    Assert::assert_true_msg(
        "the merge must reach its vectors",
        aborted.load(Ordering::SeqCst),
    );
    assert_equals_msg(
        Some("files of the merged segment opened after the abort"),
        &Vec::<String>::new(),
        &*opened.lock().unwrap_or_else(PoisonError::into_inner),
    );
    assert_no_temp_files(&*dir)?;
    writer.rollback()?;
    drop(writer);
    dir.close()
}

/// Runs a failing merge of one or two vector fields and verifies that the
/// simulated failure is the one raised and that no temporary files remain.
fn assert_merge_fails_without_leftovers(
    dir: HookDirectory,
    format: Arc<dyn KnnVectorsFormat>,
    single_field: bool,
) -> Result<()> {
    let dir: Arc<dyn Directory> = Arc::new(dir);
    let config = IndexWriterConfig::new();
    config.set_codec(TestUtil::always_knn_vectors_format(format))?;
    config.set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))?;
    config.set_use_compound_file(false)?;
    config.merge_policy().set_no_cfs_ratio(0.0)?;
    let writer = IndexWriter::new(Arc::clone(&dir), config)?;
    let vectors = random_vectors(2 * DOCS_PER_SEGMENT, VectorSimilarityFunction::EUCLIDEAN)?;
    for (i, vector) in vectors.iter().enumerate() {
        let mut doc = Document::new();
        doc.add(KnnFloatVectorField::with_euclidean("v", vector)?);
        if !single_field {
            doc.add(KnnFloatVectorField::with_euclidean(
                "w",
                &vectors[vectors.len() - 1 - i],
            )?);
        }
        writer.add_document(&doc)?;
        if i == DOCS_PER_SEGMENT - 1 {
            writer.commit()?;
        }
    }
    writer.commit()?;
    let rendered = match catch_unwind(AssertUnwindSafe(|| writer.force_merge(1))) {
        Ok(Ok(())) => Assert::fail("the merge did not fail"),
        Ok(Err(failure)) => format!("{failure:?}"),
        Err(payload) => Throwable::from_panic(payload).to_string(),
    };
    Assert::assert_true_msg(
        &format!("unexpected merge failure: {rendered}"),
        rendered.contains("simulated failure"),
    );
    // Check before rollback. When no tragedy is recorded, rollback sweeps unreferenced temporary
    // files and could hide a merge cleanup failure.
    assert_no_temp_files(&*dir)?;
    // the writer may already be unusable after the failed merge, so this is best effort
    let _ = writer.rollback();
    drop(writer);
    dir.close()
}

fn assert_no_temp_files(dir: &dyn Directory) -> Result<()> {
    for file in dir.list_all()? {
        Assert::assert_false_msg(
            &format!("a temporary file outlived the merge: {file}"),
            file.ends_with(".tmp"),
        );
    }
    Ok(())
}

/// Returns the same leaf with every field assigned a number unused by its
/// segment.
fn renumbered(reader: Arc<dyn CodecReader>) -> Result<Arc<dyn CodecReader>> {
    let infos = reader
        .get_field_infos()
        .iter()
        .map(|info| {
            let mut info = (*info).clone();
            info.number += 100;
            info
        })
        .collect();
    Ok(Arc::new(RenumberedCodecReader {
        base: FilterCodecReader::new(Arc::clone(&reader)),
        r#in: reader,
        field_infos: FieldInfos::new(infos)?,
    }))
}

/// The anonymous `FilterCodecReader` of `renumbered`.
struct RenumberedCodecReader {
    base: FilterCodecReader,
    r#in: Arc<dyn CodecReader>,
    field_infos: FieldInfos,
}

impl std::fmt::Display for RenumberedCodecReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.base, f)
    }
}

impl std::fmt::Debug for RenumberedCodecReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenumberedCodecReader")
            .finish_non_exhaustive()
    }
}

impl LeafReader for RenumberedCodecReader {
    crate::forward_leaf_reader!(filter base;
        core,
        num_docs,
        max_doc,
        do_close,
        check_integrity,
        get_meta_data,
        get_live_docs,
        term_vectors,
        stored_fields,
        terms,
        get_numeric_doc_values,
        get_binary_doc_values,
        get_sorted_doc_values,
        get_sorted_numeric_doc_values,
        get_sorted_set_doc_values,
        get_norm_values,
        get_doc_values_skipper,
        get_float_vector_values,
        get_byte_vector_values,
        search_nearest_vectors,
        search_nearest_vectors_byte,
        get_point_values,
    );

    fn as_codec_reader(self: Arc<Self>) -> Option<Arc<dyn CodecReader>> {
        Some(self)
    }

    fn get_field_infos(&self) -> FieldInfos {
        self.field_infos.clone()
    }

    fn get_core_cache_helper(&self) -> Option<Box<dyn CacheHelper>> {
        None
    }

    fn get_reader_cache_helper(&self) -> Option<Box<dyn CacheHelper>> {
        None
    }
}

impl CodecReader for RenumberedCodecReader {
    fn get_fields_reader(&self) -> Result<Option<Box<dyn StoredFieldsReader>>> {
        self.base.get_fields_reader()
    }

    fn get_term_vectors_reader(&self) -> Result<Option<Box<dyn TermVectorsReader>>> {
        self.base.get_term_vectors_reader()
    }

    fn get_norms_reader(&self) -> Result<Option<Arc<dyn NormsProducer>>> {
        self.base.get_norms_reader()
    }

    fn get_doc_values_reader(&self) -> Result<Option<Arc<dyn DocValuesProducer>>> {
        self.base.get_doc_values_reader()
    }

    fn get_postings_reader(&self) -> Result<Option<Arc<dyn FieldsProducer>>> {
        self.base.get_postings_reader()
    }

    fn get_points_reader(&self) -> Result<Option<Arc<dyn PointsReader>>> {
        self.base.get_points_reader()
    }

    fn get_vector_reader(&self) -> Result<Option<Arc<dyn KnnVectorsReader>>> {
        self.base.get_vector_reader()
    }

    fn filter_codec_reader_delegate(&self) -> Option<&Arc<dyn CodecReader>> {
        Some(&self.r#in)
    }
}

/// `record MergeCounts(long mergedRawBytesRead, List<String> handOffs)`.
struct MergeCounts {
    merged_raw_bytes_read: i64,
    hand_offs: Vec<String>,
}

/// The state of `ReadCountingDirectory`: the bytes read from every file,
/// through clones and slices, and the files created.
#[derive(Default)]
struct ReadCounts {
    bytes_read: Mutex<BTreeMap<String, i64>>,
    created: Mutex<BTreeSet<String>>,
}

impl ReadCounts {
    fn bytes_read(&self, name: &str) -> i64 {
        *self
            .bytes_read
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .unwrap_or(&0)
    }

    fn create(&self, name: &str) {
        self.created
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name.to_string());
    }

    fn reset(&self) {
        self.bytes_read
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.created
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Returns query-data files created by either merge-scorer path.
    fn hand_offs_created(&self) -> Vec<String> {
        self.created
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|name| name.contains("queries"))
            .cloned()
            .collect()
    }
}

/// Reports every byte read from the file `name`.
struct FileReads {
    name: String,
    counts: Arc<ReadCounts>,
}

impl InputObserver for FileReads {
    fn read(&self, len: usize) {
        *self
            .counts
            .bytes_read
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(self.name.clone())
            .or_insert(0) += len as i64;
    }
}

/// `new ReadCountingDirectory(in)`.
fn read_counting_directory(r#in: Arc<dyn Directory>, counts: &Arc<ReadCounts>) -> HookDirectory {
    let opened = Arc::clone(counts);
    let created = Arc::clone(counts);
    let created_temp = Arc::clone(counts);
    HookDirectory::new(r#in)
        .on_open_input(move |dir, name, context| {
            Ok(Box::new(ObservedInput::new(
                dir.open_input(name, context)?,
                Arc::new(FileReads {
                    name: name.to_string(),
                    counts: Arc::clone(&opened),
                }),
            )))
        })
        .on_create_output(move |dir, name, context| {
            created.create(name);
            dir.create_output(name, context)
        })
        .on_create_temp_output(move |dir, prefix, suffix, context| {
            let output = dir.create_temp_output(prefix, suffix, context)?;
            created_temp.create(output.name());
            Ok(output)
        })
}

/// Indexes two segments, merges them, and reports what the merge read and what
/// it created. `expect_graph` tells whether the merge is expected to build a
/// graph; `hnsw` whether the format is an HNSW format at all (a flat format
/// builds no graph and has no reader to ask about one).
fn run_merge(
    format: Arc<dyn KnnVectorsFormat>,
    similarity: VectorSimilarityFunction,
    expect_graph: bool,
    hnsw: bool,
    docs_per_segment: usize,
) -> Result<MergeCounts> {
    let vectors = random_vectors(2 * docs_per_segment, similarity)?;
    let counts = Arc::new(ReadCounts::default());
    let dir: Arc<dyn Directory> = Arc::new(read_counting_directory(
        LuceneTestCase::new_directory().as_directory(),
        &counts,
    ));
    let config = IndexWriterConfig::new();
    config.set_codec(TestUtil::always_knn_vectors_format(format))?;
    // keep the raw vector file a file of its own rather than a region of a .cfs
    config.set_use_compound_file(false)?;
    config.merge_policy().set_no_cfs_ratio(0.0)?;
    let writer = IndexWriter::new(Arc::clone(&dir), config)?;
    for (i, vector) in vectors.iter().enumerate() {
        let mut doc = Document::new();
        doc.add(KnnFloatVectorField::new("v", vector, similarity)?);
        writer.add_document(&doc)?;
        if i == docs_per_segment - 1 {
            writer.commit()?;
        }
    }
    writer.commit()?;
    let before_merge = SegmentInfos::read_latest_commit(Arc::clone(&dir))?;
    assert_equals_msg(
        Some("expected two segments to merge"),
        &2,
        &before_merge.size(),
    );
    let mut source_files = Vec::new();
    for info in before_merge.iter() {
        source_files.extend(
            info.files()?
                .iter()
                .map(|f| f.to_string())
                .filter(|f| f.ends_with(".vec")),
        );
    }
    let mut source_raw_bytes = 0;
    for file in &source_files {
        source_raw_bytes += dir.file_length(file)?;
    }
    counts.reset();

    writer.force_merge(1)?;
    writer.commit()?;

    let after_merge = SegmentInfos::read_latest_commit(Arc::clone(&dir))?;
    assert_equals_msg(
        Some("expected one segment after the merge"),
        &1,
        &after_merge.size(),
    );
    let mut merged_raw = None;
    for file in after_merge.info(0).files()?.iter().map(|f| f.to_string()) {
        Assert::assert_false_msg(
            &format!("a temporary file became a segment file: {file}"),
            file.ends_with(".tmp"),
        );
        if file.ends_with(".vec") {
            merged_raw = Some(file);
        }
    }
    let merged_raw = merged_raw.expect("the merged segment has no raw vector file");
    assert_no_temp_files(&*dir)?;

    let source_read: i64 = source_files.iter().map(|f| counts.bytes_read(f)).sum();
    // positive control for the counter: the merge did read the source vectors, in full
    Assert::assert_true_msg(
        &format!("the byte counter saw no read of the source vectors: {source_read}"),
        source_read >= source_raw_bytes,
    );

    if hnsw {
        let reader = directory_reader::open_with_writer(&*writer)?;
        assert_equals_msg(
            Some("graph presence"),
            &expect_graph,
            &(graph_size(&reader)? > 0),
        );
        (Arc::clone(&reader) as Arc<dyn IndexReader>).close()?;
    }
    let result = MergeCounts {
        merged_raw_bytes_read: counts.bytes_read(&merged_raw),
        hand_offs: counts.hand_offs_created(),
    };
    writer.close()?;
    drop(writer);
    dir.close()?;
    Ok(result)
}

fn random_vectors(count: usize, similarity: VectorSimilarityFunction) -> Result<Vec<Vec<f32>>> {
    let random = random();
    (0..count)
        .map(|_| {
            let mut vector: Vec<f32> = (0..DIM).map(|_| random.next_float() * 2.0 - 1.0).collect();
            match similarity {
                // DOT_PRODUCT requires unit vectors; leave COSINE non-unit to exercise
                // normalization.
                VectorSimilarityFunction::DOT_PRODUCT => {
                    vector_util::l2normalize(&mut vector, true)?;
                }
                VectorSimilarityFunction::COSINE => vector.iter_mut().for_each(|v| *v *= 5.0),
                _ => {}
            }
            Ok(vector)
        })
        .collect()
}

/// The size of the graph of field `v` in the only segment.
fn graph_size(reader: &Arc<dyn DirectoryReader>) -> Result<i32> {
    let leaf = LuceneTestCase::get_only_leaf_reader(Arc::clone(reader) as Arc<dyn IndexReader>)?;
    let vectors = leaf
        .as_codec_reader()
        .expect("the leaf is a codec reader")
        .get_vector_reader()?
        .expect("the segment has vectors");
    let field_reader = vectors.get_field_reader("v").unwrap_or(&*vectors);
    let provider = field_reader
        .as_hnsw_graph_provider()
        .expect("the reader provides graphs");
    Ok(provider.get_graph("v")?.size())
}
