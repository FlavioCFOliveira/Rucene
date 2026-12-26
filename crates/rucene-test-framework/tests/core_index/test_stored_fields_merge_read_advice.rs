//! Port of `lucene/core/src/test/org/apache/lucene/index/TestStoredFieldsMergeReadAdvice.java`:
//! stored fields read at random get a second input for sequential reads,
//! shared by merges and closed with the reader.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::codecs::stored_fields::StoredFieldsReader;
use rucene::document::{Document, StoredField};
use rucene::error::{LuceneError, LuceneErrorKind, Result};
use rucene::index::directory_reader::{self, DirectoryReader};
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::IndexReader;
use rucene::store::{Context, DataAccessHint, Directory, NoReuseHint, ReadOnceHint};
use rucene_test_framework::util::java_exceptions::expect_throws;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use crate::core_support::{assert_equals_msg, class, test};
use crate::hook_directory::{HookDirectory, Open, Opens, Recorder};

/// `TestStoredFieldsMergeReadAdvice`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.index.TestStoredFieldsMergeReadAdvice",
        vec![
            test(
                "testMergeOpensTheStoredFieldsAgain",
                test_merge_opens_the_stored_fields_again,
            ),
            test(
                "testDataIsWrittenSequentiallyAndNotReused",
                test_data_is_written_sequentially_and_not_reused,
            ),
            test(
                "testOneSequentialInputUntilTheReaderCloses",
                test_one_sequential_input_until_the_reader_closes,
            ),
            test(
                "testNoSecondInputWhenNotNeeded",
                test_no_second_input_when_not_needed,
            ),
            test("testFailedOpenIsRetried", test_failed_open_is_retried),
        ],
    )
}

fn recorder(advises: bool) -> Recorder {
    Recorder {
        advises: Some(advises),
        ..Recorder::default()
    }
}

/// `new RecordingDirectory(in, opens, advises)`.
fn recording(r#in: Arc<dyn Directory>, recorder: &Arc<Recorder>) -> Arc<dyn Directory> {
    Arc::new(HookDirectory::new(r#in, Arc::clone(recorder)))
}

fn test_merge_opens_the_stored_fields_again() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let recorder = Arc::new(recorder(true));
    let w = writer(recording(directory.as_directory(), &recorder))?;
    add_segments(&w, 2)?;
    // open the segments first, so the merge reuses readers that read at random
    let reader = directory_reader::open_with_writer(&*w)?;
    assert_equals_msg(
        None,
        &2,
        &(Arc::clone(&reader) as Arc<dyn IndexReader>)
            .leaves()?
            .len(),
    );
    recorder.opens.clear();
    w.force_merge(1)?;
    let sequential = sequential_opens(&recorder.opens);
    assert_equals_msg(Some(&recorder.opens.to_string()), &2, &sequential.len());
    reader.close()?;
    w.close()?;
    for open in &sequential {
        Assert::assert_true_msg(&format!("closed with the reader: {open}"), open.closed());
    }
    directory.close()
}

fn test_data_is_written_sequentially_and_not_reused() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let recorder = Arc::new(Recorder::default());
    let w = writer(recording(directory.as_directory(), &recorder))?;
    add_segments(&w, 2)?;
    w.force_merge(1)?;
    w.close()?;
    let data_writes = recorder.creates.ending_with("fdt");
    assert_equals_msg(
        Some(&format!("two flushes and a merge: {}", recorder.creates)),
        &3,
        &data_writes.len(),
    );
    for write in &data_writes {
        let message = write.to_string();
        Assert::assert_true_msg(&message, write.has(&DataAccessHint::Sequential));
        Assert::assert_true_msg(&message, write.has(&NoReuseHint::instance()));
    }
    directory.close()
}

/// Merges share one input, kept until the reader closes.
fn test_one_sequential_input_until_the_reader_closes() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let recorder = Arc::new(recorder(true));
    let reader = open_reader(recording(directory.as_directory(), &recorder))?;
    let fields = fields_reader(&reader)?;
    recorder.opens.clear();
    fields.get_merge_instance()?.finish_merge()?;
    fields.get_merge_instance()?;
    let sequential = sequential_opens(&recorder.opens);
    assert_equals_msg(Some(&recorder.opens.to_string()), &1, &sequential.len());
    Assert::assert_false_msg("kept while the reader is open", sequential[0].closed());
    drop(fields);
    reader.close()?;
    Assert::assert_true_msg("closed with the reader", sequential[0].closed());
    directory.close()
}

/// Nothing is opened again when the input already serves sequential reads.
fn test_no_second_input_when_not_needed() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let recorder = Arc::new(recorder(false));
    let reader = open_reader(recording(directory.as_directory(), &recorder))?;
    let fields = fields_reader(&reader)?;
    recorder.opens.clear();
    fields.get_merge_instance()?;
    assert_equals_msg(
        Some(&recorder.opens.to_string()),
        &0,
        &recorder.opens.all().len(),
    );
    drop(fields);
    reader.close()?;
    directory.close()
}

fn test_failed_open_is_retried() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let fail = Arc::new(AtomicBool::new(false));
    let failing = Arc::clone(&fail);
    let recorder = Arc::new(Recorder {
        advises: Some(true),
        check: Some(Box::new(move |name, context| {
            if failing.load(Ordering::SeqCst)
                && name.ends_with(".fdt")
                && crate::hook_directory::has(context, &DataAccessHint::Sequential)
            {
                return Err(LuceneError::from(LuceneErrorKind::Io(
                    std::io::Error::other("injected"),
                )));
            }
            Ok(())
        })),
        ..Recorder::default()
    });
    let reader = open_reader(recording(directory.as_directory(), &recorder))?;
    let fields = fields_reader(&reader)?;
    recorder.opens.clear();
    fail.store(true, Ordering::SeqCst);
    expect_throws("java.io.IOException", || fields.get_merge_instance());
    assert_equals_msg(
        Some(&recorder.opens.to_string()),
        &0,
        &sequential_opens(&recorder.opens).len(),
    );
    fail.store(false, Ordering::SeqCst);
    fields.get_merge_instance()?;
    assert_equals_msg(
        Some(&recorder.opens.to_string()),
        &1,
        &sequential_opens(&recorder.opens).len(),
    );
    drop(fields);
    reader.close()?;
    Assert::assert_true_msg(
        "closed with the reader",
        recorder
            .opens
            .all()
            .last()
            .is_some_and(|open| open.closed()),
    );
    directory.close()
}

/// `writer(dir)`.
fn writer(dir: Arc<dyn Directory>) -> Result<Arc<IndexWriter>> {
    let iwc = IndexWriterConfig::new();
    iwc.set_codec(TestUtil::get_default_codec())?;
    iwc.set_use_compound_file(false)?;
    IndexWriter::new(dir, iwc)
}

/// `addSegments(w, segments)`.
fn add_segments(w: &IndexWriter, segments: usize) -> Result<()> {
    for _ in 0..segments {
        for i in 0..64 {
            let mut doc = Document::new();
            doc.add(StoredField::new_string("field", format!("value {i}"))?);
            w.add_document(&doc)?;
        }
        w.commit()?;
    }
    Ok(())
}

/// `openReader(dir)`: a reader over a single segment of stored fields.
fn open_reader(dir: Arc<dyn Directory>) -> Result<Arc<dyn DirectoryReader>> {
    let w = writer(Arc::clone(&dir))?;
    add_segments(&w, 1)?;
    w.close()?;
    directory_reader::open(dir)
}

/// `((CodecReader) getOnlyLeafReader(reader)).getFieldsReader()`.
fn fields_reader(reader: &Arc<dyn DirectoryReader>) -> Result<Box<dyn StoredFieldsReader>> {
    let leaf = LuceneTestCase::get_only_leaf_reader(Arc::clone(reader) as Arc<dyn IndexReader>)?;
    let codec_reader = leaf
        .as_codec_reader()
        .expect("a segment reader is a CodecReader");
    Ok(codec_reader
        .get_fields_reader()?
        .expect("the segment has stored fields"))
}

/// `sequentialOpens(opens)`: the opens of the data file for sequential reads,
/// other than integrity checks.
fn sequential_opens(opens: &Opens) -> Vec<Arc<Open>> {
    let sequential: Vec<Arc<Open>> = opens
        .ending_with("fdt")
        .into_iter()
        .filter(|open| open.has(&DataAccessHint::Sequential))
        .filter(|open| !open.has(&ReadOnceHint::instance()))
        .collect();
    for open in &sequential {
        Assert::assert_true_msg(&open.to_string(), open.has(&NoReuseHint::instance()));
        Assert::assert_true_msg(&open.to_string(), open.context.context() == Context::Merge);
    }
    sequential
}
