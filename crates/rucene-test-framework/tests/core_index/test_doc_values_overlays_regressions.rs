//! Rucene's own cases of the incremental doc-values updates Lucene 10.6 added
//! (`ReadersAndUpdates.java`, 10.6.1), which no Java test covers.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::document::{Document, NumericDocValuesField};
use rucene::error::{LuceneError, Result};
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::NoMergePolicy;
use rucene::index::SegmentInfos;
use rucene::store::{ByteBuffersDirectory, Directory};
use rucene_test_framework::util::java_exceptions::expect_throws;
use rucene_test_framework::util::TestUtil;

use crate::core_support::{assert_equals, assert_equals_msg, class, test, IAE};
use crate::doc_values_updates_support::{
    assert_numeric_field, id_doc, id_term, ndv_update, open_and_close, HookedDirectory,
};

/// `TestRuceneDocValuesOverlaysRegressions`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.index.TestRuceneDocValuesOverlaysRegressions",
        vec![
            test(
                "testFailedSecondFieldKeepsTheFirstFieldsOverlay",
                test_failed_second_field_keeps_the_first_fields_overlay,
            ),
            test(
                "testDirectoryHoldsOnlyLiveFiles",
                test_directory_holds_only_live_files,
            ),
            test("testNegativeOverlaysAreRejected", test_negative_overlays),
        ],
    )
}

fn config(max_overlays: i32) -> Result<IndexWriterConfig> {
    let iwc = IndexWriterConfig::new();
    iwc.set_codec(TestUtil::get_default_codec())?;
    iwc.set_merge_policy(Some(NoMergePolicy::instance()))?;
    iwc.set_max_doc_values_overlays(max_overlays)?;
    Ok(iwc)
}

/// Eight documents with the numeric fields `f` and `g`, in one segment.
fn add_documents(w: &IndexWriter) -> Result<()> {
    for i in 0..8 {
        let mut d: Document = id_doc(&i.to_string())?;
        d.add(NumericDocValuesField::new("f", i));
        d.add(NumericDocValuesField::new("g", -i));
        w.add_document(&d)?;
    }
    w.commit()?;
    Ok(())
}

fn update_both(w: &IndexWriter, id: &str, value: i64) -> Result<()> {
    w.update_doc_values(
        id_term(id),
        &[
            ndv_update("f", Some(value))?,
            ndv_update("g", Some(-value))?,
        ],
    )?;
    Ok(())
}

/// The files of `dir`, the lock left out.
fn listing(dir: &dyn Directory) -> Result<BTreeSet<String>> {
    Ok(dir
        .list_all()?
        .into_iter()
        .filter(|name| name != "write.lock")
        .collect())
}

/// The write of the second of two updated fields fails:
/// `ReadersAndUpdates.writeFieldUpdates` deletes the files it wrote and leaves
/// the first field's overlay entry as it was, and the next attempt writes one
/// delta for each field.
fn test_failed_second_field_keeps_the_first_fields_overlay() -> Result<()> {
    let base: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    // The number of doc-values metadata files the next writes may create, or
    // -1 for no limit.
    let allowed = Arc::new(AtomicI32::new(-1));
    let dir: Arc<dyn Directory> = Arc::new(HookedDirectory::on_create_output(Arc::clone(&base), {
        let allowed = Arc::clone(&allowed);
        move |name, _context| {
            if name.ends_with(".dvm")
                && allowed
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                        (n >= 0).then_some(n - 1)
                    })
                    .is_ok_and(|n| n == 0)
            {
                return Err(LuceneError::from(std::io::Error::other("injected")));
            }
            Ok(())
        }
    }));
    let w = IndexWriter::new(Arc::clone(&dir), config(4)?)?;
    add_documents(&w)?;
    update_both(&w, "1", 10)?;
    w.commit()?;
    let infos = SegmentInfos::read_latest_commit(Arc::clone(&base))?;
    let before = infos.info(0).get_doc_values_overlays();
    assert_equals(&2, &before.len());
    let files = listing(&*base)?;

    update_both(&w, "2", 20)?;
    allowed.store(1, Ordering::Release);
    let error = match w.commit() {
        Err(e) => e,
        Ok(_) => Assert::fail("the injected failure was lost"),
    };
    Assert::assert_true_msg(&error.to_string(), error.to_string().contains("injected"));
    assert_equals_msg(Some("partial files are deleted"), &files, &listing(&*base)?);

    allowed.store(-1, Ordering::Release);
    w.commit()?;
    let infos = SegmentInfos::read_latest_commit(Arc::clone(&base))?;
    let after = infos.info(0).get_doc_values_overlays();
    assert_equals(&2, &after.len());
    for (field, generations) in before.iter() {
        // base, newest delta, the delta of the first commit.
        let now = infos.info(0).get_doc_values_overlay(field).unwrap();
        let message = format!("field {field}: {generations:?} then {now:?}");
        assert_equals_msg(Some(&message), &3, &now.len());
        assert_equals_msg(Some(&message), &generations[0], &now[0]);
        assert_equals_msg(Some(&message), &generations[1], &now[2]);
        Assert::assert_true_msg(&message, now[1] > generations[1]);
    }
    let reader = directory_reader::open_with_writer(&*w)?;
    for (id, value) in [("0", 0), ("1", 10), ("2", 20), ("3", 3)] {
        assert_numeric_field(&reader, id, "f", value)?;
        assert_numeric_field(&reader, id, "g", -value)?;
    }
    reader.close()?;
    w.close()?;
    TestUtil::check_index(base)?;
    Ok(())
}

/// After every commit the directory holds the files the commit names and no
/// other: the generations a fold replaces are deleted.
fn test_directory_holds_only_live_files() -> Result<()> {
    for max_overlays in [0, 1, 2] {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let w = IndexWriter::new(Arc::clone(&dir), config(max_overlays)?)?;
        add_documents(&w)?;
        for round in 0..8i64 {
            let id = (round % 3).to_string();
            match round {
                // A removal rewrites the column.
                5 => {
                    w.update_doc_values(id_term(&id), &[ndv_update("f", None)?])?;
                }
                _ if round % 2 == 0 => update_both(&w, &id, 100 + round)?,
                _ => {
                    w.update_numeric_doc_value(id_term(&id), "g", round)?;
                }
            }
            if round == 3 {
                // A generation that no commit names.
                open_and_close(&w)?;
                update_both(&w, "7", 70)?;
            }
            w.commit()?;
            let infos = SegmentInfos::read_latest_commit(Arc::clone(&dir))?;
            let live: BTreeSet<String> = infos.files(true)?.into_iter().collect();
            assert_equals_msg(
                Some(&format!("overlays={max_overlays} round={round}")),
                &live,
                &listing(&*dir)?,
            );
        }
        w.close()?;
        TestUtil::check_index(dir)?;
    }
    Ok(())
}

/// `IndexWriterConfig.setMaxDocValuesOverlays` refuses a negative number.
fn test_negative_overlays() -> Result<()> {
    let iwc = IndexWriterConfig::new();
    let error = expect_throws(IAE, || iwc.set_max_doc_values_overlays(-1));
    assert_equals(
        &Some("maxDocValuesOverlays must be >= 0; got -1".to_string()),
        &error.message().map(|m| m.to_string()),
    );
    assert_equals(&0, &iwc.live().max_doc_values_overlays());
    Ok(())
}
