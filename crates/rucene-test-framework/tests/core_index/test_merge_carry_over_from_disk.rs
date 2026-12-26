//! Port of
//! `lucene/core/src/test/org/apache/lucene/index/TestMergeCarryOverFromDisk.java`
//! (Lucene 10.6.1): an update that resolves onto a segment *while it is being
//! merged* must appear on the merged segment.
//!
//! The Java class has no case for a merge whose carried updates all hit
//! documents deleted meanwhile; `test_merge_carry_over_regressions` holds it,
//! outside the Java class. That overlays keep no in-heap copy is a unit test
//! of `readers_and_updates.rs`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::jdk::thread::Thread;
use randomizedtesting::junit::Assert;
use rucene::document::{
    BinaryDocValuesField, Document, NumericDocValuesField, SortedNumericDocValuesField,
};
use rucene::error::{LuceneError, Result};
use rucene::index::directory_reader;
use rucene::index::doc_values::DocValues;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::TieredMergePolicy;
use rucene::index::merge_scheduler::ConcurrentMergeScheduler;
use rucene::index::{LeafReader, SegmentInfos};
use rucene::store::Directory;
use rucene::util::{BytesRef, InfoStream};
use rucene_test_framework::util::lucene_test_case::TestDirectory;
use rucene_test_framework::util::LuceneTestCase;

use crate::core_support::{assert_array_equals_msg, assert_equals, assert_equals_msg, class, test};
use crate::doc_values_updates_support::{
    id_by_doc, id_doc, id_term, leaf_readers, ndv_update, open_and_close, random_iwc,
    HookedDirectory,
};
use crate::support::{npe, CountDownLatch};

/// `TestMergeCarryOverFromDisk`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.index.TestMergeCarryOverFromDisk",
        vec![
            test(
                "testUpdatesResolvedDuringMergeAreCarriedOver",
                test_updates_resolved_during_merge_are_carried_over,
            ),
            test(
                "testUpdatesResolvedDuringMergeAreCarriedOverWithOverlays",
                test_updates_resolved_during_merge_are_carried_over_with_overlays,
            ),
            test(
                "testFoldedOverlaysCarriedOverDuringMerge",
                test_folded_overlays_carried_over_during_merge,
            ),
            test(
                "testSoftDeleteResolvedDuringMergeIsCarriedOver",
                test_soft_delete_resolved_during_merge_is_carried_over,
            ),
            test(
                "testSoftDeleteResolvedDuringMergeIsCarriedOverWithOverlays",
                test_soft_delete_resolved_during_merge_is_carried_over_with_overlays,
            ),
        ],
    )
}

/// The regression cases that complete the Java class.
pub fn regressions_def() -> Arc<Class> {
    class(
        "org.apache.lucene.index.TestRuceneMergeCarryOverRegressions",
        vec![test(
            "testCarriedUpdatesOfDeletedDocsWriteNoGeneration",
            test_carried_updates_of_deleted_docs_write_no_generation,
        )],
    )
}

/// `MergePausingDirectory`: pauses the first merge output write until the test
/// releases it. `failure` is its `AtomicReference<Throwable>`.
struct MergePause {
    base: TestDirectory,
    dir: Arc<dyn Directory>,
    merge_started: Arc<CountDownLatch>,
    resume_merge: Arc<CountDownLatch>,
    failure: Arc<Mutex<Option<LuceneError>>>,
}

impl MergePause {
    fn new(base: TestDirectory) -> Self {
        let merge_started = Arc::new(CountDownLatch::new(1));
        let resume_merge = Arc::new(CountDownLatch::new(1));
        let (started, resume) = (Arc::clone(&merge_started), Arc::clone(&resume_merge));
        let dir = Arc::new(HookedDirectory::on_create_output(
            base.as_directory(),
            move |_name, context| {
                if context.merge_info().is_some() && started.get_count() > 0 {
                    started.count_down();
                    resume.await_();
                }
                Ok(())
            },
        ));
        MergePause {
            base,
            dir,
            merge_started,
            resume_merge,
            failure: Arc::default(),
        }
    }

    /// Starts `writer.forceMerge(1)` on a background thread, and waits until
    /// the merge has opened its readers and begun writing output.
    fn start_force_merge(&self, writer: &Arc<IndexWriter>) -> Thread {
        let writer = Arc::clone(writer);
        let failure = Arc::clone(&self.failure);
        // A merge that fails before its first output must not leave the test waiting.
        let started = Arc::clone(&self.merge_started);
        let merger = Thread::new("forceMerge", move || {
            if let Err(e) = writer.force_merge(1) {
                failure.lock().unwrap().get_or_insert(e);
            }
            started.count_down();
        });
        merger.start();
        self.merge_started.await_();
        merger
    }

    /// Lets the merge finish; the carry-over in
    /// `commitMergedDeletesAndUpdates` runs here.
    fn finish_merge(&self, merger: &Thread) {
        self.resume_merge.count_down();
        merger.join().expect("the forceMerge thread");
        if let Some(e) = &*self.failure.lock().unwrap() {
            Assert::fail(&format!("forceMerge failed: {e}"));
        }
    }
}

/// `private static Document doc(int id, long ndv, String bdv, long... snv)`.
fn doc(id: i64, ndv: i64, bdv: &str, snv: &[i64]) -> Result<Document> {
    let mut d = id_doc(&id.to_string())?;
    d.add(NumericDocValuesField::new("ndv", ndv));
    d.add(BinaryDocValuesField::new(
        "bdv",
        BytesRef::from_char_sequence(bdv),
    ));
    d.add(SortedNumericDocValuesField::new("svsnv", ndv));
    for &v in snv {
        d.add(SortedNumericDocValuesField::new("snv", v));
    }
    Ok(d)
}

/// The configuration of the three Java bodies.
fn carry_over_config(max_overlays: i32) -> Result<IndexWriterConfig> {
    let conf = random_iwc();
    conf.set_merge_scheduler(Some(Arc::new(ConcurrentMergeScheduler::new())))?;
    conf.set_max_doc_values_overlays(max_overlays)?;
    Ok(conf)
}

/// Two segments; the default merge policy won't auto-merge two small segments.
/// Docs 0-3 are single-valued and create a numeric column on disk; docs 4-7 are
/// genuinely multi-valued ({i, i+1000}).
fn add_two_segments(writer: &IndexWriter) -> Result<()> {
    for i in 0..4 {
        writer.add_document(&doc(i, i, &format!("v{i}"), &[i])?)?;
    }
    writer.commit()?;
    for i in 4..8 {
        writer.add_document(&doc(i, i, &format!("v{i}"), &[i, i + 1000])?)?;
    }
    writer.commit()?;
    Ok(())
}

/// The values of the current document of `dv`.
fn values_of(dv: &mut dyn rucene::index::doc_values::SortedNumericDocValues) -> Result<Vec<i64>> {
    (0..dv.doc_value_count()?)
        .map(|_| dv.next_value())
        .collect()
}

/// `leaf.getSortedNumericDocValues(field)`, dereferenced.
fn sorted_numeric(
    leaf: &Arc<dyn LeafReader>,
    field: &str,
) -> Result<Box<dyn rucene::index::doc_values::SortedNumericDocValues>> {
    Ok(leaf
        .get_sorted_numeric_doc_values(field)?
        .unwrap_or_else(|| npe("getSortedNumericDocValues")))
}

/// Port of `testUpdatesResolvedDuringMergeAreCarriedOver`.
fn test_updates_resolved_during_merge_are_carried_over() -> Result<()> {
    do_updates_resolved_during_merge(0)
}

/// Port of `testUpdatesResolvedDuringMergeAreCarriedOverWithOverlays`.
fn test_updates_resolved_during_merge_are_carried_over_with_overlays() -> Result<()> {
    do_updates_resolved_during_merge(4)
}

/// `doUpdatesResolvedDuringMerge(int maxOverlays)`.
fn do_updates_resolved_during_merge(max_overlays: i32) -> Result<()> {
    let pause = MergePause::new(LuceneTestCase::new_directory());
    let writer = IndexWriter::new(Arc::clone(&pause.dir), carry_over_config(max_overlays)?)?;
    add_two_segments(&writer)?;

    let merger = pause.start_force_merge(&writer);

    // Update numeric, binary, and sorted-numeric values on docs in the now-merging segments, then
    // resolve them to the segments (and disk) by reopening a reader from the writer.
    writer.update_numeric_doc_value(id_term("1"), "ndv", 101)?;
    writer.update_numeric_doc_value(id_term("5"), "ndv", 105)?;
    writer.update_binary_doc_value(
        id_term("2"),
        "bdv",
        BytesRef::from_char_sequence("updated-2"),
    )?;
    writer.update_binary_doc_value(
        id_term("6"),
        "bdv",
        BytesRef::from_char_sequence("updated-6"),
    )?;
    writer.update_sorted_numeric_doc_value(id_term("3"), "snv", 103)?;
    writer.update_sorted_numeric_doc_value(id_term("7"), "snv", 107)?;
    writer.update_sorted_numeric_doc_value(id_term("3"), "svsnv", 103)?;
    writer.update_sorted_numeric_doc_value(id_term("7"), "svsnv", 107)?;
    // Force resolution onto the merging segments (writes DV gens to disk).
    open_and_close(&writer)?;

    pause.finish_merge(&merger);

    // Verify every doc in the merged segment.
    let reader = directory_reader::open_with_writer(&*writer)?;
    let leaves = leaf_readers(&reader)?;
    assert_equals(&1, &leaves.len()); // single merged segment
    let leaf = &leaves[0];
    let mut ndv = leaf
        .get_numeric_doc_values("ndv")?
        .unwrap_or_else(|| npe("ndv"));
    let mut bdv = leaf
        .get_binary_doc_values("bdv")?
        .unwrap_or_else(|| npe("bdv"));
    Assert::assert_true_msg(
        "single-valued SortedNumericDocValues should be a singleton",
        DocValues::is_singleton(&*sorted_numeric(leaf, "svsnv")?),
    );
    let mut snv = sorted_numeric(leaf, "snv")?;
    Assert::assert_false_msg(
        "multi-valued SortedNumericDocValues should not be a singleton",
        DocValues::is_singleton(&*snv),
    );
    let id_by_doc = id_by_doc(leaf)?;
    let mut by_id: HashMap<String, (i64, String, Vec<i64>)> = HashMap::new();
    for d in 0..leaf.max_doc() {
        Assert::assert_true(ndv.advance_exact(d)?);
        Assert::assert_true(bdv.advance_exact(d)?);
        Assert::assert_true(snv.advance_exact(d)?); // doc order, so advanceExact is monotonic
        by_id.insert(
            id_by_doc[&d].clone(),
            (
                ndv.long_value()?,
                bdv.binary_value()?.utf8_to_string()?,
                values_of(&mut *snv)?,
            ),
        );
    }
    // Every doc must hold exactly its expected value after the merge.
    for id in 0..8_i64 {
        let (actual_ndv, actual_bdv, actual_snv) = &by_id[&id.to_string()];
        let expected_ndv = match id {
            1 => 101,
            5 => 105,
            _ => id,
        };
        assert_equals_msg(
            Some(&format!("ndv for doc {id}")),
            &expected_ndv,
            actual_ndv,
        );
        let expected_bdv = match id {
            2 => "updated-2".to_string(),
            6 => "updated-6".to_string(),
            _ => format!("v{id}"),
        };
        assert_equals_msg(
            Some(&format!("bdv for doc {id}")),
            &expected_bdv,
            actual_bdv,
        );
        let expected_snv = match id {
            3 => vec![103],
            7 => vec![107],
            _ if id < 4 => vec![id],
            _ => vec![id, id + 1000],
        };
        assert_array_equals_msg(
            Some(&format!("snv for doc {id}")),
            &expected_snv,
            actual_snv,
        );
    }
    drop((ndv, bdv, snv, leaves));
    reader.close()?;

    writer.close()?;
    pause.base.close()
}

/// Applies more than `maxDocValuesOverlays` updates to one field of a merging
/// segment while the merge is paused, forcing the sparse overlays to fold
/// before the carry-over reads them back.
///
/// Port of `testFoldedOverlaysCarriedOverDuringMerge`.
fn test_folded_overlays_carried_over_during_merge() -> Result<()> {
    let pause = MergePause::new(LuceneTestCase::new_directory());
    // small overlay budget so a handful of updates already triggers a fold
    let writer = IndexWriter::new(Arc::clone(&pause.dir), carry_over_config(4)?)?;
    add_two_segments(&writer)?;

    let merger = pause.start_force_merge(&writer);

    // Many updates to doc 3 (in the first, merging segment), each resolved separately so it becomes
    // a new overlay generation; well past maxDocValuesOverlays, so folds happen mid-merge.
    let mut final_value = -1;
    let mut final_snv = -1;
    for v in 0..20 {
        final_value = 1000 + v;
        final_snv = 2000 + v;
        writer.update_numeric_doc_value(id_term("3"), "ndv", final_value)?;
        writer.update_sorted_numeric_doc_value(id_term("3"), "snv", final_snv)?;
        open_and_close(&writer)?;
    }

    pause.finish_merge(&merger);

    let reader = directory_reader::open_with_writer(&*writer)?;
    let leaves = leaf_readers(&reader)?;
    assert_equals(&1, &leaves.len());
    let leaf = &leaves[0];
    let mut ndv = leaf
        .get_numeric_doc_values("ndv")?
        .unwrap_or_else(|| npe("ndv"));
    let mut snv = sorted_numeric(leaf, "snv")?;
    let mut values = Vec::new();
    let mut snv_values = Vec::new();
    for d in 0..leaf.max_doc() {
        Assert::assert_true(ndv.advance_exact(d)?);
        values.push(ndv.long_value()?);
        Assert::assert_true(snv.advance_exact(d)?);
        snv_values.extend(values_of(&mut *snv)?);
    }
    Assert::assert_true_msg(
        &format!("folded final value {final_value} missing"),
        values.contains(&final_value),
    );
    Assert::assert_true_msg(
        &format!("folded final snv {final_snv} missing"),
        snv_values.contains(&final_snv),
    );
    drop((ndv, snv, leaves));
    reader.close()?;

    writer.close()?;
    pause.base.close()
}

/// Port of `testSoftDeleteResolvedDuringMergeIsCarriedOver`.
fn test_soft_delete_resolved_during_merge_is_carried_over() -> Result<()> {
    do_soft_delete_resolved_during_merge(0)
}

/// Port of `testSoftDeleteResolvedDuringMergeIsCarriedOverWithOverlays`.
fn test_soft_delete_resolved_during_merge_is_carried_over_with_overlays() -> Result<()> {
    do_soft_delete_resolved_during_merge(4)
}

/// `doSoftDeleteResolvedDuringMerge(int maxOverlays)`.
fn do_soft_delete_resolved_during_merge(max_overlays: i32) -> Result<()> {
    let pause = MergePause::new(LuceneTestCase::new_directory());
    let conf = carry_over_config(max_overlays)?;
    conf.set_soft_deletes_field(Some("__soft".to_string()));
    let writer = IndexWriter::new(Arc::clone(&pause.dir), conf)?;
    add_two_segments(&writer)?;

    let merger = pause.start_force_merge(&writer);

    // Replace doc id=1 (in the merging segment): adds a new doc and soft-deletes the old one via a
    // doc-values update to the soft-deletes field. Resolve it onto the merging segment.
    let replacement = doc(1, 101, "updated-1", &[101])?;
    writer.soft_update_document(
        id_term("1"),
        &replacement,
        &[ndv_update("__soft", Some(1))?],
    )?;
    // Also update a sorted-numeric value on a surviving multi-valued doc (id 5, in segment 2).
    writer.update_sorted_numeric_doc_value(id_term("5"), "snv", 205)?;
    open_and_close(&writer)?;

    pause.finish_merge(&merger);

    // Exactly one doc with id=1 must be live (the replacement); the old one must be soft-deleted.
    let reader = directory_reader::open_with_writer(&*writer)?;
    let mut live = 0;
    let mut saw_carried_snv = false;
    for leaf in leaf_readers(&reader)? {
        let mut ndv = leaf
            .get_numeric_doc_values("ndv")?
            .unwrap_or_else(|| npe("ndv"));
        let mut snv = sorted_numeric(&leaf, "snv")?;
        let live_docs = leaf.get_live_docs();
        for d in 0..leaf.max_doc() {
            if live_docs.as_ref().is_some_and(|l| !l.get(d as usize)) {
                continue;
            }
            Assert::assert_true(ndv.advance_exact(d)?);
            Assert::assert_true(snv.advance_exact(d)?); // doc order, so advanceExact is monotonic
            let snv_vals = values_of(&mut *snv)?;
            if ndv.long_value()? == 101 {
                live += 1;
                // the replacement doc is in the single-valued segment
                assert_array_equals_msg(Some("replacement doc snv"), &[101], &snv_vals);
            }
            // doc 5 (multi-valued base) collapsed to a single value by the carried update
            if snv_vals == [205] {
                saw_carried_snv = true;
            }
        }
    }
    assert_equals_msg(Some("exactly one live replacement doc expected"), &1, &live);
    Assert::assert_true_msg("carried sorted-numeric update 205 missing", saw_carried_snv);
    reader.close()?;

    writer.close()?;
    pause.base.close()
}

/// Pauses the merge thread where `IndexWriter.mergeMiddle` reports
/// `"merging " + segString(merge.segments)`: the doc-values updates resolved so
/// far are written, and the merge readers are not open yet.
struct PauseBeforeReaders {
    started: Arc<CountDownLatch>,
    resume: Arc<CountDownLatch>,
}

impl InfoStream for PauseBeforeReaders {
    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.index.TestRuceneMergeCarryOverRegressions$PauseBeforeReaders"
    }

    fn message(&self, component: &str, message: &str) {
        if component == "IW" && message.starts_with("merging _") && self.started.get_count() > 0 {
            self.started.count_down();
            self.resume.await_();
        }
    }

    fn is_enabled(&self, component: &str) -> bool {
        component == "IW"
    }

    fn close(&self) {}
}

/// Regression for `IndexWriter.buildMappedDVUpdatesFromMerging`
/// (`IndexWriter.java`, 10.6.1), which creates a mapped packet only when a
/// document maps to the merged segment: an update resolves during the merge,
/// then every document it hit is deleted before the merge opens its readers.
/// The merged segment gets no doc-values generation; with a survivor it gets
/// one.
///
/// With overlays the carry-over compares the current values with those the
/// merge read (`buildMappedDVUpdatesFromDisk`). `flush` wrote the updates before
/// the readers opened, so the merge read them and nothing is carried.
fn test_carried_updates_of_deleted_docs_write_no_generation() -> Result<()> {
    for max_overlays in [0, 4] {
        for delete_all in [true, false] {
            let mut pause = MergePause::new(LuceneTestCase::new_directory());
            pause.dir = pause.base.as_directory();
            let conf = carry_over_config(max_overlays)?;
            // The random policies may merge the merged segment again, which would
            // fold its generation.
            conf.set_merge_policy(Some(Arc::new(TieredMergePolicy::new())))?;
            conf.set_info_stream(Arc::new(PauseBeforeReaders {
                started: Arc::clone(&pause.merge_started),
                resume: Arc::clone(&pause.resume_merge),
            }))?;
            let writer = IndexWriter::new(Arc::clone(&pause.dir), conf)?;
            add_two_segments(&writer)?;
            open_and_close(&writer)?;
            let merger = pause.start_force_merge(&writer);

            writer.update_numeric_doc_value(id_term("1"), "ndv", 101)?;
            writer.update_numeric_doc_value(id_term("5"), "ndv", 105)?;
            writer.flush()?;
            writer.delete_documents_by_terms(vec![id_term("1")])?;
            if delete_all {
                writer.delete_documents_by_terms(vec![id_term("5")])?;
            }
            writer.flush()?;
            pause.finish_merge(&merger);
            writer.commit()?;

            let sis = SegmentInfos::read_latest_commit(pause.base.as_directory())?;
            let label = format!("overlays={max_overlays} delete_all={delete_all}");
            assert_equals_msg(Some(&label), &1, &sis.size());
            assert_equals_msg(
                Some(&label),
                &(delete_all || max_overlays > 0),
                &sis.info(0).get_doc_values_updates_files().is_empty(),
            );
            let reader = directory_reader::open(pause.base.as_directory())?;
            let mut updated = 0;
            for leaf in leaf_readers(&reader)? {
                let mut ndv = leaf
                    .get_numeric_doc_values("ndv")?
                    .unwrap_or_else(|| npe("ndv"));
                for d in 0..leaf.max_doc() {
                    Assert::assert_true(ndv.advance_exact(d)?);
                    let value = ndv.long_value()?;
                    Assert::assert_true_msg(&label, value != 101 && value != 5);
                    updated += i32::from(value == 105);
                }
            }
            assert_equals_msg(Some(&label), &i32::from(!delete_all), &updated);
            reader.close()?;
            writer.close()?;
            pause.base.close()?;
        }
    }
    Ok(())
}
