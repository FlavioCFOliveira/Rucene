//! Port of
//! `lucene/core/src/test/org/apache/lucene/index/TestMergeDuringUnfinishedDocValuesUpdate.java`
//! (Lucene 10.6.1): updates a doc-values field that none of the segments being
//! merged contains yet, with the update still in flight when the merge runs,
//! and checks the merged index keeps the update.

use std::sync::{Arc, Mutex};

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::jdk::thread::Thread;
use randomizedtesting::junit::Assert;
use rucene::document::{BinaryDocValuesField, Document, NumericDocValuesField};
use rucene::error::Result;
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::{MergeSpecification, MergeTrigger, NoMergePolicy, OneMerge};
use rucene::index::merge_scheduler::SerialMergeScheduler;
use rucene::index::multi_reader::reader_util;
use rucene::index::IndexReader;
use rucene::search::term_query::TermQuery;
use rucene::search::IndexSearcher;
use rucene::store::{ByteBuffersDirectory, Directory};
use rucene::util::{BytesRef, InfoStream};
use rucene_test_framework::util::TestUtil;

use crate::core_support::{assert_equals, class, test};
use crate::doc_values_updates_support::{id_doc, id_term};
use crate::support::{npe, CountDownLatch, FilterMergePolicyOverrides};

/// `TestMergeDuringUnfinishedDocValuesUpdate`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.index.TestMergeDuringUnfinishedDocValuesUpdate",
        vec![test(
            "testUpdateToFieldNewToSegmentSurvivesConcurrentMerge",
            test_update_to_field_new_to_segment_survives_concurrent_merge,
        )],
    )
}

/// `pauseLateAfterApply`: pauses the "late" update once it has applied its
/// packet, so the merge runs while it is in flight.
struct PauseLateAfterApply {
    held: CountDownLatch,
    release: CountDownLatch,
}

impl InfoStream for PauseLateAfterApply {
    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.index.TestMergeDuringUnfinishedDocValuesUpdate$1"
    }

    fn message(&self, _component: &str, message: &str) {
        if Thread::current().name() == "late" && message.contains("done inner apply del packet") {
            self.held.count_down();
            self.release.await_millis(60_000);
        }
    }

    fn is_enabled(&self, component: &str) -> bool {
        component == "BD"
    }

    fn close(&self) {}
}

/// Port of `testUpdateToFieldNewToSegmentSurvivesConcurrentMerge`.
fn test_update_to_field_new_to_segment_survives_concurrent_merge() -> Result<()> {
    let stream = Arc::new(PauseLateAfterApply {
        held: CountDownLatch::new(1),
        release: CountDownLatch::new(1),
    });
    let merge_first_two_on_request = FilterMergePolicyOverrides::new(
        NoMergePolicy::instance(),
        Some(Arc::new(|_super, trigger, infos, _context| {
            if trigger != MergeTrigger::Explicit {
                return Ok(None);
            }
            let mut spec = MergeSpecification::new();
            spec.add(OneMerge::new(infos.as_list()[0..2].to_vec())?);
            Ok(Some(spec))
        })),
        None,
    );
    let iwc = IndexWriterConfig::new();
    iwc.set_codec(TestUtil::get_default_codec())?;
    iwc.set_merge_policy(Some(Arc::new(merge_first_two_on_request)))?;
    iwc.set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))?;
    iwc.set_info_stream(Arc::clone(&stream) as Arc<dyn InfoStream>)?;

    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let w = IndexWriter::new(Arc::clone(&dir), iwc)?;
    // Two segments to merge. "tag" is absent from both.
    let mut a = id_doc("a")?;
    a.add(NumericDocValuesField::new("num", 0));
    w.add_document(&a)?;
    w.flush()?;
    w.add_document(&Document::new())?;
    w.flush()?;

    w.update_numeric_doc_value(id_term("a"), "num", 7)?;
    let mut c = Document::new();
    c.add(BinaryDocValuesField::new(
        "tag",
        BytesRef::from_char_sequence("c"),
    ));
    w.add_document(&c)?;
    w.flush_next_buffer()?;

    // Give "a" a "tag" value: a field new to the two segments being merged.
    let outcome: Arc<Mutex<Option<Result<()>>>> = Arc::default();
    let late = {
        let w = Arc::clone(&w);
        let outcome = Arc::clone(&outcome);
        Thread::new("late", move || {
            let result = (|| {
                w.update_binary_doc_value(id_term("a"), "tag", BytesRef::from_char_sequence("a"))?;
                w.add_document(&Document::new())?;
                w.flush_next_buffer()?;
                Ok(())
            })();
            *outcome.lock().unwrap() = Some(result);
        })
    };
    late.start();
    Assert::assert_true(stream.held.await_millis(60_000));
    let merged = w.maybe_merge();
    // `finally`
    stream.release.count_down();
    late.join().expect("the late thread");
    merged?;
    // `lateUpdate.get()`
    outcome
        .lock()
        .unwrap()
        .take()
        .unwrap_or_else(|| npe("lateUpdate.get()"))?;

    let reader = directory_reader::open_with_writer(&*w)?;
    let ir = Arc::clone(&reader) as Arc<dyn IndexReader>;
    assert_equals(&4, &reader.num_docs());
    let hits =
        IndexSearcher::new(Arc::clone(&ir))?.search(Arc::new(TermQuery::new(id_term("a"))), 1)?;
    assert_equals(&1, &hits.total_hits.value());
    let doc_id = hits.score_docs[0].doc;
    let leaves = Arc::clone(&reader).leaves()?;
    let leaf = &leaves[reader_util::sub_index_from_leaves(doc_id, &leaves) as usize];
    let seg_doc = doc_id - leaf.doc_base();
    let mut num = leaf
        .leaf_reader()
        .get_numeric_doc_values("num")?
        .unwrap_or_else(|| npe("num"));
    Assert::assert_true(num.advance_exact(seg_doc)?);
    assert_equals(&7, &num.long_value()?);
    let mut tag = leaf
        .leaf_reader()
        .get_binary_doc_values("tag")?
        .unwrap_or_else(|| npe("tag"));
    Assert::assert_true(tag.advance_exact(seg_doc)?);
    assert_equals(&BytesRef::from_char_sequence("a"), &tag.binary_value()?);
    drop((num, tag, ir));
    reader.close()?;
    w.close()?;
    dir.close()
}
