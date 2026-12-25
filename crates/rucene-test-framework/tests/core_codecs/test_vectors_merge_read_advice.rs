//! Port of
//! `lucene/core/src/test/org/apache/lucene/codecs/lucene99/TestVectorsMergeReadAdvice.java`.
//!
//! Raw vectors read at random are opened again for merges and sequential
//! values, which share an input when it is efficient for both, closed with the
//! reader.
//!
//! **Divergence (`assertSame(flat, flat.getMergeInstance())`).** The port's
//! `getMergeInstance()` returns a reader of its own that shares the inputs, so
//! the tests keep the half Java asserts next: no input was opened.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::codecs::hnsw::flat_vectors::{
    FlatVectorScorerUtil, FlatVectorsFormat, FlatVectorsReader,
};
use rucene::codecs::knn_vectors::{KnnVectorsFormat, KnnVectorsReader};
use rucene::codecs::lucene104::scalar_quantized_vectors::Lucene104HnswScalarQuantizedVectorsFormat;
use rucene::codecs::lucene99::flat_vectors_format::Lucene99FlatVectorsFormat;
use rucene::codecs::lucene99::hnsw_vectors_format::Lucene99HnswVectorsFormat;
use rucene::codecs::state::SegmentReadState;
use rucene::document::{Document, KnnFloatVectorField};
use rucene::error::{LuceneError, Result};
use rucene::index::directory_reader::{self, DirectoryReader};
use rucene::index::filter_reader::FilterLeafReader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::{IndexReader, LeafReader, VectorSimilarityFunction};
use rucene::store::mmap::MMapDirectory;
use rucene::store::{
    hints_of, merge_io_context_without_info, Context, DataAccessHint, Directory, FileOpenHint,
    IOContext, IndexInput, NoReuseHint, ReadAdvice, ReadOnceHint, DEFAULT_IO_CONTEXT,
};
use rucene_test_framework::util::java_exceptions::expect_throws;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use crate::core_support::{
    assert_array_equals, assert_equals, assert_equals_msg, class, random, test,
};
use crate::vector_support::{HookDirectory, InputObserver, ObservedInput};

const DIM: usize = 8;

/// The declaration of `TestVectorsMergeReadAdvice`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.codecs.lucene99.TestVectorsMergeReadAdvice",
        vec![
            test(
                "testMergeOpensTheVectorsAgain",
                test_merge_opens_the_vectors_again,
            ),
            test(
                "testCompoundMergeOpensTheCompoundFileAgain",
                test_compound_merge_opens_the_compound_file_again,
            ),
            test(
                "testCompoundMergesAndSequentialValues",
                test_compound_merges_and_sequential_values,
            ),
            test(
                "testMergeReadsThroughTheReaderItOpened",
                test_merge_reads_through_the_reader_it_opened,
            ),
            test(
                "testNoSecondInputWhenNotNeeded",
                test_no_second_input_when_not_needed,
            ),
            test(
                "testSequentialInputKeepsTheCallerHints",
                test_sequential_input_keeps_the_caller_hints,
            ),
            test(
                "testOneSequentialInputUntilTheReaderCloses",
                test_one_sequential_input_until_the_reader_closes,
            ),
            test(
                "testNoSecondInputOnceClosed",
                test_no_second_input_once_closed,
            ),
            test("testFailedOpenIsRetried", test_failed_open_is_retried),
            test(
                "testMissingFileReadsThroughTheOpenInput",
                test_missing_file_reads_through_the_open_input,
            ),
            test(
                "testSequentialValuesShareTheMergeInput",
                test_sequential_values_share_the_merge_input,
            ),
            test(
                "testMergesServedApartOpenOnTheirOwn",
                test_merges_served_apart_open_on_their_own,
            ),
            test("testReaderOpenedByAMerge", test_reader_opened_by_a_merge),
            test(
                "testLeafReaderSequentialValues",
                test_leaf_reader_sequential_values,
            ),
        ],
    )
}

/// One `Directory#openInput` call.
struct Open {
    name: String,
    context: Box<dyn IOContext>,
    closed: AtomicBool,
    /// Whether the input was sliced, which is how vectors are read.
    read: AtomicBool,
    /// How often `updateIOContext` was called on it.
    updates: AtomicUsize,
}

impl Open {
    fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn read(&self) -> bool {
        self.read.load(Ordering::SeqCst)
    }
}

impl std::fmt::Debug for Open {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {:?} {:?}{}{}",
            self.name,
            self.context.context(),
            self.context.hints(),
            if self.closed() { " closed" } else { "" },
            if self.read() { " read" } else { "" }
        )
    }
}

/// The list the test and its directory share.
#[derive(Clone, Default)]
struct Opens(Arc<Mutex<Vec<Arc<Open>>>>);

impl Opens {
    fn all(&self) -> Vec<Arc<Open>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn clear(&self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    fn compound(&self) -> Vec<Arc<Open>> {
        let mut opens = self.all();
        opens.retain(|open| open.name.ends_with(".cfs"));
        opens
    }

    /// The opens of the vector data for sequential reads, other than integrity
    /// checks.
    fn sequential(&self) -> Vec<Arc<Open>> {
        let mut opens = self.all();
        opens.retain(|open| {
            open.name.ends_with(".vec")
                && hints_of::<DataAccessHint>(&*open.context).contains(&&DataAccessHint::Sequential)
                && hints_of::<ReadOnceHint>(&*open.context).is_empty()
        });
        opens
    }

    fn assert_all_closed(&self) {
        for open in self.all() {
            Assert::assert_true_msg(&format!("closed with the reader: {open:?}"), open.closed());
        }
    }

    fn assert_sequential_count(&self, expected: usize) -> Vec<Arc<Open>> {
        let sequential = self.sequential();
        assert_equals_msg(
            Some(&format!("{:?}", self.all())),
            &expected,
            &sequential.len(),
        );
        sequential
    }
}

/// What the inputs of a recording directory are efficient for: like
/// memory-mapped inputs using `MMapDirectory#ADVISE_BY_CONTEXT` when
/// `advises`, or for every context, and, if it serves merges apart, only for
/// merges if opened by one and only for other reads otherwise.
#[derive(Clone, Copy)]
struct Efficiency {
    advises: bool,
    merges_apart: bool,
}

const ADVISES: Efficiency = Efficiency {
    advises: true,
    merges_apart: false,
};

/// `RecordingIndexInput`.
struct Recording {
    open: Arc<Open>,
    /// The context the pages of this input were advised with.
    context: Arc<dyn IOContext>,
    efficiency: Efficiency,
}

fn advice(name: &str, context: &dyn IOContext) -> ReadAdvice {
    (MMapDirectory::advise_by_context())(name, context).expect("always an advice")
}

impl InputObserver for Recording {
    fn sliced(&self) {
        self.open.read.store(true, Ordering::SeqCst);
    }

    fn of_slice(&self, context: &dyn IOContext) -> Option<Arc<dyn InputObserver>> {
        Some(Arc::new(Recording {
            open: Arc::clone(&self.open),
            context: context.with_hints(context.hints()).into(),
            efficiency: self.efficiency,
        }))
    }

    fn closed(&self) {
        self.open.closed.store(true, Ordering::SeqCst);
    }

    fn io_context_updated(&self, _context: &dyn IOContext) {
        self.open.updates.fetch_add(1, Ordering::SeqCst);
    }

    fn is_efficient_for(&self, _in: &dyn IndexInput, other: &dyn IOContext) -> bool {
        let context = &*self.context;
        if self.efficiency.merges_apart
            && (other.context() == Context::Merge) != (context.context() == Context::Merge)
        {
            return false;
        }
        if !self.efficiency.advises {
            return true;
        }
        let advice_here = advice(&self.open.name, context);
        let other_advice = advice(&self.open.name, other);
        advice_here == ReadAdvice::Normal
            || other_advice == ReadAdvice::Normal
            || advice_here == other_advice
    }
}

/// `new RecordingDirectory(newDirectory(), opens, advises, mergesApart)`, whose
/// `openInput` first runs `before`.
fn recording_directory_with(
    opens: &Opens,
    efficiency: Efficiency,
    before: impl Fn(&str, &dyn IOContext) -> Result<()> + Send + Sync + 'static,
) -> Arc<dyn Directory> {
    let opens = opens.clone();
    Arc::new(
        HookDirectory::new(LuceneTestCase::new_directory().as_directory()).on_open_input(
            move |dir, name, context| {
                before(name, context)?;
                let open = Arc::new(Open {
                    name: name.to_string(),
                    context: context.with_hints(context.hints()),
                    closed: AtomicBool::new(false),
                    read: AtomicBool::new(false),
                    updates: AtomicUsize::new(0),
                });
                opens
                    .0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(Arc::clone(&open));
                Ok(Box::new(ObservedInput::new(
                    dir.open_input(name, context)?,
                    Arc::new(Recording {
                        open,
                        context: context.with_hints(context.hints()).into(),
                        efficiency,
                    }),
                )))
            },
        ),
    )
}

fn recording_directory(opens: &Opens, efficiency: Efficiency) -> Arc<dyn Directory> {
    recording_directory_with(opens, efficiency, |_, _| Ok(()))
}

fn hnsw() -> Arc<dyn KnnVectorsFormat> {
    Arc::new(Lucene99HnswVectorsFormat::new())
}

/// The formats, and whether each hints `NoReuseHint` for the raw vectors.
fn formats() -> [(Arc<dyn KnnVectorsFormat>, bool); 2] {
    [
        (hnsw(), false),
        (
            Arc::new(Lucene104HnswScalarQuantizedVectorsFormat::new()),
            true,
        ),
    ]
}

fn test_merge_opens_the_vectors_again() -> Result<()> {
    for (format, quantized) in formats() {
        let opens = Opens::default();
        let dir = recording_directory(&opens, ADVISES);
        let w = writer(&dir, format, false)?;
        add_segments(&w, 2)?;
        // open the segments first, so the merge reuses readers that read at random
        let reader = directory_reader::open_with_writer(&*w)?;
        assert_equals(&2, &Arc::clone(&reader).leaves()?.len());
        opens.clear();
        w.force_merge(1)?;
        let sequential = opens.assert_sequential_count(2);
        for open in &sequential {
            Assert::assert_true_msg(&format!("{open:?}"), open.read());
            assert_equals_msg(
                Some(&format!("{open:?}")),
                &Context::Merge,
                &open.context.context(),
            );
            assert_equals_msg(
                Some(&format!("keeps the format's hints: {open:?}")),
                &quantized,
                &!hints_of::<NoReuseHint>(&*open.context).is_empty(),
            );
        }
        // no pages are advised again: the second input took that role (rmp #740)
        for open in opens.all() {
            assert_equals_msg(
                Some(&format!("updateIOContext on {open:?}")),
                &0,
                &open.updates.load(Ordering::SeqCst),
            );
        }
        close(reader)?;
        w.close()?;
        drop(w);
        dir.close()?;
        for open in &sequential {
            Assert::assert_true_msg(&format!("closed with the reader: {open:?}"), open.closed());
        }
    }
    Ok(())
}

/// In a compound segment, a merge opens the compound file again, without
/// advice.
fn test_compound_merge_opens_the_compound_file_again() -> Result<()> {
    let opens = Opens::default();
    let dir = recording_directory(&opens, ADVISES);
    let w = writer(&dir, hnsw(), true)?;
    add_segments(&w, 2)?;
    let reader = directory_reader::open_with_writer(&*w)?;
    assert_equals(&2, &Arc::clone(&reader).leaves()?.len());
    opens.clear();
    w.force_merge(1)?;
    let cfs_opens = opens.compound();
    assert_equals_msg(Some(&format!("{:?}", opens.all())), &2, &cfs_opens.len());
    for open in &cfs_opens {
        Assert::assert_true_msg(&format!("{open:?}"), open.read());
        Assert::assert_true_msg(&format!("{open:?}"), open.context.hints().is_empty());
    }
    close(reader)?;
    w.close()?;
    drop(w);
    dir.close()?;
    for open in &cfs_opens {
        Assert::assert_true_msg(&format!("closed with the reader: {open:?}"), open.closed());
    }
    Ok(())
}

/// In a compound segment, merges and sequential values share one more copy of
/// the file.
fn test_compound_merges_and_sequential_values() -> Result<()> {
    let opens = Opens::default();
    let dir = recording_directory(&opens, ADVISES);
    let w = writer(&dir, hnsw(), true)?;
    add_segments(&w, 1)?;
    w.close()?;
    drop(w);
    let reader = directory_reader::open(Arc::clone(&dir))?;
    with_vectors_reader(&reader, |vectors| {
        opens.clear();
        for _ in 0..2 {
            vectors.get_merge_instance()?;
            vectors.get_float_vector_values_with_access("field", DataAccessHint::Sequential)?;
        }
        assert_equals_msg(
            Some(&format!("{:?}", opens.all())),
            &1,
            &opens.compound().len(),
        );
        Ok(())
    })?;
    close(reader)?;
    opens.assert_all_closed();
    dir.close()
}

/// A reader opened by a merge already reads sequentially.
fn test_merge_reads_through_the_reader_it_opened() -> Result<()> {
    let opens = Opens::default();
    let dir = recording_directory(&opens, ADVISES);
    let w = writer(&dir, hnsw(), false)?;
    add_segments(&w, 2)?;
    opens.clear();
    w.force_merge(1)?;
    w.close()?;
    drop(w);
    opens.assert_sequential_count(0);
    dir.close()
}

/// Nothing is opened again when the input already serves sequential reads.
fn test_no_second_input_when_not_needed() -> Result<()> {
    assert_no_second_input(true, &[Arc::new(DataAccessHint::Sequential)])?;
    assert_no_second_input(
        false,
        &[Arc::new(DataAccessHint::Random), Arc::new(NoReuseHint)],
    )
}

fn assert_no_second_input(advises: bool, hints: &[Arc<dyn FileOpenHint>]) -> Result<()> {
    let opens = Opens::default();
    let dir = recording_directory(
        &opens,
        Efficiency {
            advises,
            merges_apart: false,
        },
    );
    let reader = open_reader(&dir, hnsw())?;
    let flat = flat_reader(&dir, &reader, &*DEFAULT_IO_CONTEXT.with_hints(hints))?;
    opens.clear();
    flat.get_merge_instance_flat()?;
    Assert::assert_true_msg(&format!("{:?}", opens.all()), opens.all().is_empty());
    flat.close()?;
    close(reader)?;
    dir.close()
}

/// `CallerHint.INSTANCE`.
#[derive(Debug, PartialEq, Eq)]
struct CallerHint;

impl FileOpenHint for CallerHint {
    fn same_type(&self, other: &dyn FileOpenHint) -> bool {
        other.as_any().is::<CallerHint>()
    }

    fn hint_equals(&self, other: &dyn FileOpenHint) -> bool {
        other.as_any().is::<CallerHint>()
    }
}

/// The sequential input keeps the caller's hints and only changes the access.
fn test_sequential_input_keeps_the_caller_hints() -> Result<()> {
    let opens = Opens::default();
    let context = DEFAULT_IO_CONTEXT.with_hints(&[
        Arc::new(DataAccessHint::Random),
        Arc::new(NoReuseHint),
        Arc::new(CallerHint),
    ]);
    let dir = recording_directory(&opens, ADVISES);
    let reader = open_reader(&dir, hnsw())?;
    let flat = flat_reader(&dir, &reader, &*context)?;
    opens.clear();
    flat.get_merge_instance_flat()?;
    let sequential = opens.assert_sequential_count(1);
    let context = &*sequential[0].context;
    let hints = format!("{:?}", context.hints());
    Assert::assert_false_msg(&hints, hints_of::<CallerHint>(context).is_empty());
    Assert::assert_false_msg(&hints, hints_of::<NoReuseHint>(context).is_empty());
    Assert::assert_false_msg(
        &hints,
        hints_of::<DataAccessHint>(context).contains(&&DataAccessHint::Random),
    );
    flat.close()?;
    close(reader)?;
    dir.close()
}

/// Sequential values and later merges share one input, kept until the reader
/// closes.
fn test_one_sequential_input_until_the_reader_closes() -> Result<()> {
    for (format, _) in formats() {
        let opens = Opens::default();
        let dir = recording_directory(&opens, ADVISES);
        let reader = open_reader(&dir, format)?;
        {
            let vectors =
                LuceneTestCase::get_only_leaf_reader(Arc::clone(&reader) as Arc<dyn IndexReader>)?
                    .as_codec_reader()
                    .expect("the leaf is a codec reader")
                    .get_vector_reader()?
                    .expect("the segment has vectors");
            opens.clear();

            let random = vectors
                .get_float_vector_values_with_access("field", DataAccessHint::Random)?
                .expect("the field has vectors");
            opens.assert_sequential_count(0);

            let values = vectors
                .get_float_vector_values_with_access("field", DataAccessHint::Sequential)?
                .expect("the field has vectors");
            let sequential = opens.assert_sequential_count(1);
            assert_equals(&Context::Default, &sequential[0].context.context());
            assert_equals(&random.size(), &values.size());
            for ord in 0..random.size() {
                assert_array_equals(&random.vector_value(ord)?, &values.vector_value(ord)?);
            }
        }

        with_vectors_reader(&reader, |field| {
            field.get_merge_instance()?.finish_merge()?;
            assert_equals(
                &(DIM as i32),
                &field
                    .get_merge_instance()?
                    .get_float_vector_values("field")?
                    .expect("the field has vectors")
                    .dimension(),
            );
            Ok(())
        })?;
        let sequential = opens.assert_sequential_count(1);
        Assert::assert_false_msg("kept while the reader is open", sequential[0].closed());
        close(reader)?;
        Assert::assert_true_msg("closed with the reader", sequential[0].closed());
        dir.close()?;
    }
    Ok(())
}

fn test_no_second_input_once_closed() -> Result<()> {
    let opens = Opens::default();
    let dir = recording_directory(&opens, ADVISES);
    let reader = open_reader(&dir, hnsw())?;
    let flat = flat_reader(
        &dir,
        &reader,
        &*DEFAULT_IO_CONTEXT.with_hints(&[Arc::new(DataAccessHint::Random), Arc::new(NoReuseHint)]),
    )?;
    flat.close()?;
    opens.clear();
    expect_throws("org.apache.lucene.store.AlreadyClosedException", || {
        flat.get_merge_instance_flat()
    });
    expect_throws("org.apache.lucene.store.AlreadyClosedException", || {
        flat.get_float_vector_values_with_access("field", DataAccessHint::Sequential)
    });
    opens.assert_sequential_count(0);
    close(reader)?;
    dir.close()
}

fn test_failed_open_is_retried() -> Result<()> {
    let opens = Opens::default();
    let fail = Arc::new(AtomicBool::new(false));
    let failing = Arc::clone(&fail);
    let dir = recording_directory_with(&opens, ADVISES, move |name, context| {
        if failing.load(Ordering::SeqCst)
            && name.ends_with(".vec")
            && hints_of::<DataAccessHint>(context).contains(&&DataAccessHint::Sequential)
        {
            return Err(LuceneError::from(std::io::Error::other("injected")));
        }
        Ok(())
    });
    let reader = open_reader(&dir, hnsw())?;
    with_vectors_reader(&reader, |vectors| {
        opens.clear();
        fail.store(true, Ordering::SeqCst);
        expect_throws("java.io.IOException", || vectors.get_merge_instance());
        opens.assert_sequential_count(0);
        fail.store(false, Ordering::SeqCst);
        vectors.get_merge_instance()?;
        opens.assert_sequential_count(1);
        Ok(())
    })?;
    close(reader)?;
    dir.close()?;
    Assert::assert_true_msg(
        "closed with the reader",
        opens.all().last().expect("an open").closed(),
    );
    Ok(())
}

/// Once the file is gone, merges and searches read through the open input.
fn test_missing_file_reads_through_the_open_input() -> Result<()> {
    let attempts = Arc::new(AtomicUsize::new(0));
    let gone = Arc::new(AtomicBool::new(false));
    let (tried, missing) = (Arc::clone(&attempts), Arc::clone(&gone));
    let dir = recording_directory_with(&Opens::default(), ADVISES, move |name, _| {
        if missing.load(Ordering::SeqCst) && name.ends_with(".vec") {
            tried.fetch_add(1, Ordering::SeqCst);
            return Err(LuceneError::from(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                name.to_string(),
            )));
        }
        Ok(())
    });
    let reader = open_reader(&dir, hnsw())?;
    with_vectors_reader(&reader, |vectors| {
        gone.store(true, Ordering::SeqCst);
        for _ in 0..2 {
            vectors.get_merge_instance()?;
            assert_equals(
                &16,
                &vectors
                    .get_float_vector_values_with_access("field", DataAccessHint::Sequential)?
                    .expect("the field has vectors")
                    .size(),
            );
        }
        assert_equals_msg(
            Some("one attempt for merges and one for searches"),
            &2,
            &attempts.load(Ordering::SeqCst),
        );
        Ok(())
    })?;
    close(reader)?;
    gone.store(false, Ordering::SeqCst);
    dir.close()
}

/// A merge opens with a merge context, and sequential values share its input.
fn test_sequential_values_share_the_merge_input() -> Result<()> {
    let opens = Opens::default();
    let dir = recording_directory(&opens, ADVISES);
    let reader = open_reader(&dir, hnsw())?;
    with_vectors_reader(&reader, |vectors| {
        opens.clear();
        vectors.get_merge_instance()?;
        vectors.get_float_vector_values_with_access("field", DataAccessHint::Sequential)?;
        let sequential = opens.assert_sequential_count(1);
        assert_equals(&Context::Merge, &sequential[0].context.context());
        Ok(())
    })?;
    close(reader)?;
    dir.close()
}

/// A directory that serves merges apart, as with direct I/O for merges, gets a
/// merge open and a search open, whichever comes first, and nothing more.
fn test_merges_served_apart_open_on_their_own() -> Result<()> {
    for merge_first in [true, false] {
        let opens = Opens::default();
        let dir = recording_directory(
            &opens,
            Efficiency {
                advises: true,
                merges_apart: true,
            },
        );
        let reader = open_reader(&dir, hnsw())?;
        with_vectors_reader(&reader, |vectors| {
            opens.clear();
            for _ in 0..2 {
                if merge_first {
                    vectors.get_merge_instance()?;
                    vectors
                        .get_float_vector_values_with_access("field", DataAccessHint::Sequential)?;
                } else {
                    vectors
                        .get_float_vector_values_with_access("field", DataAccessHint::Sequential)?;
                    vectors.get_merge_instance()?;
                }
            }
            Ok(())
        })?;
        let contexts: Vec<Context> = opens
            .sequential()
            .iter()
            .map(|open| open.context.context())
            .collect();
        let expected = if merge_first {
            vec![Context::Merge, Context::Default]
        } else {
            vec![Context::Default, Context::Merge]
        };
        assert_equals_msg(Some(&format!("{:?}", opens.all())), &expected, &contexts);
        close(reader)?;
        dir.close()?;
        opens.assert_all_closed();
    }
    Ok(())
}

/// On a reader a merge opened, merges read through it and sequential values
/// read as searches.
fn test_reader_opened_by_a_merge() -> Result<()> {
    for merges_apart in [true, false] {
        let opens = Opens::default();
        let dir = recording_directory(
            &opens,
            Efficiency {
                advises: true,
                merges_apart,
            },
        );
        let reader = open_reader(&dir, hnsw())?;
        let context = merge_io_context_without_info();
        let flat = flat_reader(
            &dir,
            &reader,
            &*context.with_hints(&[Arc::new(DataAccessHint::Sequential)]),
        )?;
        opens.clear();
        flat.get_merge_instance_flat()?;
        opens.assert_sequential_count(0);
        flat.get_float_vector_values_with_access("field", DataAccessHint::Sequential)?;
        if merges_apart {
            let sequential = opens.assert_sequential_count(1);
            assert_equals(&Context::Default, &sequential[0].context.context());
        } else {
            opens.assert_sequential_count(0);
        }
        flat.close()?;
        close(reader)?;
        dir.close()?;
    }
    Ok(())
}

/// A codec reader reads sequential values through its vectors reader; a filter
/// reader does not.
fn test_leaf_reader_sequential_values() -> Result<()> {
    let opens = Opens::default();
    let dir = recording_directory(&opens, ADVISES);
    let reader = open_reader(&dir, hnsw())?;
    let leaf = LuceneTestCase::get_only_leaf_reader(Arc::clone(&reader) as Arc<dyn IndexReader>)?;
    opens.clear();
    let filtered = FilterLeafReader::new(Arc::clone(&leaf))?;
    Assert::assert_true(
        filtered
            .get_float_vector_values_with_access("field", DataAccessHint::Sequential)?
            .is_some(),
    );
    opens.assert_sequential_count(0);
    Assert::assert_true(
        leaf.get_float_vector_values_with_access("field", DataAccessHint::Sequential)?
            .is_some(),
    );
    opens.assert_sequential_count(1);
    Assert::assert_true(
        leaf.get_float_vector_values_with_access("missing", DataAccessHint::Sequential)?
            .is_none(),
    );
    drop((filtered, leaf));
    close(reader)?;
    dir.close()
}

fn close(reader: Arc<dyn DirectoryReader>) -> Result<()> {
    (reader as Arc<dyn IndexReader>).close()
}

fn writer(
    dir: &Arc<dyn Directory>,
    format: Arc<dyn KnnVectorsFormat>,
    compound: bool,
) -> Result<Arc<IndexWriter>> {
    let iwc = IndexWriterConfig::new();
    iwc.set_codec(TestUtil::always_knn_vectors_format(format))?;
    iwc.set_use_compound_file(compound)?;
    IndexWriter::new(Arc::clone(dir), iwc)
}

fn add_segments(w: &IndexWriter, segments: usize) -> Result<()> {
    for _ in 0..segments {
        for _ in 0..16 {
            let mut doc = Document::new();
            doc.add(KnnFloatVectorField::new(
                "field",
                vector(),
                VectorSimilarityFunction::DOT_PRODUCT,
            )?);
            w.add_document(&doc)?;
        }
        w.commit()?;
    }
    Ok(())
}

/// Opens a reader over a single segment of vectors.
fn open_reader(
    dir: &Arc<dyn Directory>,
    format: Arc<dyn KnnVectorsFormat>,
) -> Result<Arc<dyn DirectoryReader>> {
    let w = writer(dir, format, false)?;
    add_segments(&w, 1)?;
    w.close()?;
    directory_reader::open(Arc::clone(dir))
}

/// A flat vectors reader over the vectors of the only segment, opened with
/// `context`.
fn flat_reader(
    dir: &Arc<dyn Directory>,
    reader: &Arc<dyn DirectoryReader>,
    context: &dyn IOContext,
) -> Result<Box<dyn FlatVectorsReader>> {
    let leaf = LuceneTestCase::get_only_leaf_reader(Arc::clone(reader) as Arc<dyn IndexReader>)?;
    let segment = leaf.as_segment_reader().expect("a segment reader");
    let info = segment.get_segment_info();
    let vector_data = info
        .files()?
        .into_iter()
        .find(|file| file.ends_with(".vec"))
        .expect("the segment has raw vectors");
    // the per-field suffix, between the segment name and the extension
    let suffix = &vector_data[info.info.name.len() + 1..vector_data.len() - ".vec".len()];
    let field_infos = leaf.get_field_infos();
    let mut state = SegmentReadState::new(Arc::clone(dir), &info.info, &field_infos, context);
    state.segment_suffix = suffix.to_string();
    Lucene99FlatVectorsFormat::with_shared_scorer(
        FlatVectorScorerUtil::get_lucene99_flat_vectors_scorer(),
    )
    .fields_reader_flat(&state)
}

/// Runs `body` on the reader of the format holding the vectors of the single
/// segment in `reader`.
fn with_vectors_reader(
    reader: &Arc<dyn DirectoryReader>,
    body: impl FnOnce(&dyn KnnVectorsReader) -> Result<()>,
) -> Result<()> {
    let vectors = LuceneTestCase::get_only_leaf_reader(Arc::clone(reader) as Arc<dyn IndexReader>)?
        .as_codec_reader()
        .expect("the leaf is a codec reader")
        .get_vector_reader()?
        .expect("the segment has vectors");
    body(vectors.get_field_reader("field").unwrap_or(&*vectors))
}

fn vector() -> [f32; DIM] {
    let random = random();
    std::array::from_fn(|_| random.next_float() + 0.01)
}
