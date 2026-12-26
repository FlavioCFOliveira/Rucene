//! Port of
//! `lucene/core/src/test/org/apache/lucene/index/TestSortedNumericDocValuesUpdates.java`
//! (Lucene 10.6.1).
//!
//! The `Map<String, long[]>` of expected values is only read by key or
//! iterated to assert, so it is a `BTreeMap`.

use std::collections::BTreeMap;
use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::document::{Document, SortedNumericDocValuesField};
use rucene::error::Result;
use rucene::index::directory_reader::{self, DirectoryReader};
use rucene::index::doc_values::DocValues;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::NoMergePolicy;
use rucene::index::{LeafReader, SegmentInfos};
use rucene::search::sort::{Sort, SortFieldType};
use rucene::search::sorted_numeric_sort_field::SortedNumericSortField;
use rucene::search::NO_MORE_DOCS;
use rucene_test_framework::util::java_exceptions::expect_throws;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use crate::core_support::{
    assert_array_equals, assert_array_equals_msg, assert_equals, class, random, test, IAE,
};
use crate::doc_values_updates_support::{
    id_by_doc, id_doc, id_term, leaf_readers, plain_iwc, random_iwc, sndv_update,
};
use crate::support::npe;
use crate::test_incremental_doc_values_updates::assert_sparse_over_dense_base;

/// `TestSortedNumericDocValuesUpdates`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.index.TestSortedNumericDocValuesUpdates",
        vec![
            test("testSimpleReplace", test_simple_replace),
            test("testUpdateViaFieldsApi", test_update_via_fields_api),
            test(
                "testMultipleFieldsSameNameLastWins",
                test_multiple_fields_same_name_last_wins,
            ),
            test(
                "testUpdateOverMultiValuedBase",
                test_update_over_multi_valued_base,
            ),
            test(
                "testUpdateKeepsOtherDocsMultiValuedAcrossMerge",
                test_update_keeps_other_docs_multi_valued_across_merge,
            ),
            test(
                "testDenseRewriteOverMultiValuedBase",
                test_dense_rewrite_over_multi_valued_base,
            ),
            test(
                "testFoldToDenseOverMultiValuedBase",
                test_fold_to_dense_over_multi_valued_base,
            ),
            test("testUpdateThenDelete", test_update_then_delete),
            test("testNRTReopenSeesUpdates", test_nrt_reopen_sees_updates),
            test(
                "testStackedUpdatesNewestWins",
                test_stacked_updates_newest_wins,
            ),
            test("testAcrossSegmentsAndMerge", test_across_segments_and_merge),
            test("testRejectWrongType", test_reject_wrong_type),
            test("testRejectIndexSortField", test_reject_index_sort_field),
            test(
                "testFoldsToDenseOnFullCorpusUpdates",
                test_folds_to_dense_on_full_corpus_updates,
            ),
            test(
                "testSparseFoldOverDenseBase",
                test_sparse_fold_over_dense_base,
            ),
            test("testRandom", test_random),
            test("testRandomMultiValued", test_random_multi_valued),
            test(
                "testMixedSingleAndMultiValuedSegments",
                test_mixed_single_and_multi_valued_segments,
            ),
            test(
                "testUpdateAllToSingleValueBecomesSingletonAfterMerge",
                test_update_all_to_single_value_becomes_singleton_after_merge,
            ),
        ],
    )
}

type Values = BTreeMap<String, Vec<i64>>;

/// `private Document doc(int id, long... values)`.
fn doc(id: usize, values: &[i64]) -> Result<Document> {
    let mut doc = id_doc(&key(id))?;
    for &v in values {
        doc.add(SortedNumericDocValuesField::new("val", v));
    }
    Ok(doc)
}

/// `"doc-" + id`.
fn key(id: usize) -> String {
    format!("doc-{id}")
}

/// `private IndexWriterConfig conf()`: exercises both the classic dense
/// rewrite and the sparse-delta overlay.
fn conf() -> Result<IndexWriterConfig> {
    let conf = random_iwc();
    conf.set_max_doc_values_overlays(if random().next_boolean() {
        0
    } else {
        1 + random().next_int_bound(4)
    })?;
    Ok(conf)
}

/// `writer.updateSortedNumericDocValue(new Term("id", "doc-" + id), "val", value)`.
fn update(w: &IndexWriter, id: usize, value: i64) -> Result<()> {
    w.update_sorted_numeric_doc_value(id_term(&key(id)), "val", value)?;
    Ok(())
}

/// `values.get(key)`, dereferenced.
fn get<'a>(values: &'a Values, key: &str) -> &'a [i64] {
    values.get(key).unwrap_or_else(|| npe("values.get(key)"))
}

/// `collect(reader)`: field "val" for all live docs, keyed by "id".
fn collect(reader: &Arc<dyn DirectoryReader>) -> Result<Values> {
    collect_field(reader, "val")
}

/// `collect(reader, field)`.
fn collect_field(reader: &Arc<dyn DirectoryReader>, field: &str) -> Result<Values> {
    let mut result = Values::new();
    for lr in leaf_readers(reader)? {
        let Some(mut dv) = lr.get_sorted_numeric_doc_values(field)? else {
            continue;
        };
        if lr.terms("id")?.is_none() {
            continue;
        }
        let id_by_doc = id_by_doc(&lr)?;
        let live_docs = lr.get_live_docs();
        loop {
            let doc = dv.next_doc()?;
            if doc == NO_MORE_DOCS {
                break;
            }
            if live_docs.as_ref().is_some_and(|l| !l.get(doc as usize)) {
                continue;
            }
            let count = dv.doc_value_count()?;
            let mut arr = Vec::with_capacity(count as usize);
            for _ in 0..count {
                arr.push(dv.next_value()?);
            }
            result.insert(id_by_doc[&doc].clone(), arr);
        }
    }
    Ok(result)
}

/// `try (DirectoryReader reader = DirectoryReader.open(writer)) { collect(reader) }`.
fn collect_nrt(w: &IndexWriter) -> Result<Values> {
    let reader = directory_reader::open_with_writer(w)?;
    let values = collect(&reader)?;
    reader.close()?;
    Ok(values)
}

/// `DocValues.isSingleton(leaf.getSortedNumericDocValues(field))`.
fn is_singleton(leaf: &Arc<dyn LeafReader>, field: &str) -> Result<bool> {
    let dv = leaf
        .get_sorted_numeric_doc_values(field)?
        .unwrap_or_else(|| npe("getSortedNumericDocValues"));
    Ok(DocValues::is_singleton(&*dv))
}

/// `for (e : expected.entrySet()) assertArrayEquals(e.getKey(), e.getValue(), actual.get(e.getKey()))`.
fn assert_values(expected: &Values, actual: &Values) {
    for (k, v) in expected {
        assert_array_equals_msg(Some(k), v, get(actual, k));
    }
}

/// Port of `testSimpleReplace`.
fn test_simple_replace() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let writer = IndexWriter::new(dir.as_directory(), conf()?)?;
    writer.add_document(&doc(0, &[3])?)?;
    writer.add_document(&doc(1, &[5])?)?;
    writer.commit()?;

    update(&writer, 0, 9)?;
    let values = collect_nrt(&writer)?;
    assert_array_equals(&[9], get(&values, "doc-0"));
    assert_array_equals(&[5], get(&values, "doc-1"));
    writer.close()?;
    dir.close()
}

/// Port of `testUpdateViaFieldsApi`.
fn test_update_via_fields_api() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let writer = IndexWriter::new(dir.as_directory(), conf()?)?;
    writer.add_document(&doc(0, &[1])?)?;
    writer.commit()?;

    writer.update_doc_values(id_term("doc-0"), &[sndv_update("val", 42)?])?;
    assert_array_equals(&[42], get(&collect_nrt(&writer)?, "doc-0"));
    writer.close()?;
    dir.close()
}

/// Port of `testMultipleFieldsSameNameLastWins`.
fn test_multiple_fields_same_name_last_wins() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let writer = IndexWriter::new(dir.as_directory(), conf()?)?;
    writer.add_document(&doc(0, &[1])?)?;
    writer.commit()?;
    // two same-named single-valued sorted-numeric fields in one update behave like numeric updates:
    // each is applied and the last one wins (this is not a multi-valued update).
    writer.update_doc_values(
        id_term("doc-0"),
        &[sndv_update("val", 1)?, sndv_update("val", 2)?],
    )?;
    assert_array_equals(&[2], get(&collect_nrt(&writer)?, "doc-0"));
    writer.close()?;
    dir.close()
}

/// Port of `testUpdateOverMultiValuedBase`.
fn test_update_over_multi_valued_base() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let writer = IndexWriter::new(dir.as_directory(), conf()?)?;
    writer.add_document(&doc(0, &[1, 2, 3])?)?; // genuinely multi-valued base
    writer.add_document(&doc(1, &[7, 8])?)?;
    writer.commit()?;

    // updating doc-0 to a single value succeeds even though the column is multi-valued; doc-1 keeps
    // its whole value set.
    update(&writer, 0, 99)?;
    let values = collect_nrt(&writer)?;
    assert_array_equals(&[99], get(&values, "doc-0"));
    assert_array_equals(&[7, 8], get(&values, "doc-1"));
    writer.close()?;
    dir.close()
}

/// Port of `testUpdateKeepsOtherDocsMultiValuedAcrossMerge`.
fn test_update_keeps_other_docs_multi_valued_across_merge() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let conf = conf()?;
    conf.set_max_buffered_docs(2)?;
    let writer = IndexWriter::new(dir.as_directory(), conf)?;
    for i in 0..6 {
        let b = i as i64 * 10;
        writer.add_document(&doc(i, &[b, b + 1, b + 2])?)?; // 3 values each
        if i % 2 == 1 {
            writer.commit()?;
        }
    }
    // update a few docs to a single value; the rest must keep their 3-value sets, through a merge.
    update(&writer, 1, 500)?;
    update(&writer, 4, 501)?;
    writer.force_merge(1)?;
    let values = collect_nrt(&writer)?;
    for i in 0..6 {
        let b = i as i64 * 10;
        let expected = match i {
            1 => vec![500],
            4 => vec![501],
            _ => vec![b, b + 1, b + 2],
        };
        assert_array_equals(&expected, get(&values, &key(i)));
    }
    writer.close()?;
    dir.close()
}

/// `maxDocValuesOverlays == 0` forces a dense full-column rewrite on every
/// update: the matched doc collapses to the single update value while every
/// other doc keeps its whole (sorted) value set read from the base column.
///
/// Port of `testDenseRewriteOverMultiValuedBase`.
fn test_dense_rewrite_over_multi_valued_base() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let conf = plain_iwc();
    conf.set_max_doc_values_overlays(0)?;
    let w = IndexWriter::new(dir.as_directory(), conf)?;
    w.add_document(&doc(0, &[5, 1, 3])?)?; // multi-valued, unsorted input
    w.add_document(&doc(1, &[9, 8])?)?;
    w.add_document(&doc(2, &[2])?)?; // single-valued
    w.commit()?;

    update(&w, 1, 42)?;
    let values = collect_nrt(&w)?;
    assert_array_equals(&[1, 3, 5], get(&values, "doc-0")); // untouched, sorted
    assert_array_equals(&[42], get(&values, "doc-1")); // replaced with a single value
    assert_array_equals(&[2], get(&values, "doc-2")); // untouched

    // overlays are disabled, so the update produced a dense column, not a sparse delta.
    let sis = SegmentInfos::read_latest_commit(dir.as_directory())?;
    Assert::assert_true(sis.info(0).get_doc_values_overlays().is_empty());
    TestUtil::check_index(dir.as_directory())?;
    w.close()?;
    dir.close()
}

/// Drives a fold-to-dense rewrite over a genuinely multi-valued base.
///
/// Port of `testFoldToDenseOverMultiValuedBase`.
fn test_fold_to_dense_over_multi_valued_base() -> Result<()> {
    let num_docs = 10;
    let dir = LuceneTestCase::new_directory();
    let conf = plain_iwc();
    conf.set_max_doc_values_overlays(1)?;
    conf.set_merge_policy(Some(NoMergePolicy::instance()))?;
    let w = IndexWriter::new(dir.as_directory(), conf)?;
    let mut expected = Values::new();
    for i in 0..num_docs {
        let v = i as i64;
        w.add_document(&doc(i, &[v, v + 100])?)?; // two values each; sorted view is {i, i+100}
        expected.insert(key(i), vec![v, v + 100]);
    }
    w.commit()?;

    // Round 1: update 7 of 10 docs (> 50% coverage) so the delta will trigger a fold on the next
    // write. Docs 7, 8, 9 are never touched and stay multi-valued in the base.
    for i in 0..=6 {
        update(&w, i, 1000 + i as i64)?;
        expected.insert(key(i), vec![1000 + i as i64]);
    }
    w.commit()?;

    // Round 2: a single further update now folds to a dense column over the multi-valued base.
    update(&w, 0, 2000)?;
    expected.insert(key(0), vec![2000]);
    w.commit()?;

    // The fold collapses the field back to one dense column, clearing the sparse overlay.
    let sis = SegmentInfos::read_latest_commit(dir.as_directory())?;
    assert_equals(&1, &sis.size());
    Assert::assert_true_msg(
        "fold-to-dense should have cleared the overlay",
        sis.info(0).get_doc_values_overlays().is_empty(),
    );

    let reader = directory_reader::open(dir.as_directory())?;
    assert_values(&expected, &collect(&reader)?);
    reader.close()?;
    TestUtil::check_index(dir.as_directory())?;
    w.close()?;
    dir.close()
}

/// Port of `testUpdateThenDelete`.
fn test_update_then_delete() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let writer = IndexWriter::new(dir.as_directory(), conf()?)?;
    writer.add_document(&doc(0, &[1])?)?;
    writer.add_document(&doc(1, &[3])?)?;
    writer.commit()?;

    update(&writer, 0, 100)?;
    writer.delete_documents_by_terms(vec![id_term("doc-1")])?;
    let values = collect_nrt(&writer)?;
    assert_array_equals(&[100], get(&values, "doc-0"));
    Assert::assert_false(values.contains_key("doc-1"));
    writer.close()?;
    dir.close()
}

/// Port of `testNRTReopenSeesUpdates`.
fn test_nrt_reopen_sees_updates() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let writer = IndexWriter::new(dir.as_directory(), conf()?)?;
    writer.add_document(&doc(0, &[1])?)?;
    let r1 = directory_reader::open_with_writer(&*writer)?;
    assert_array_equals(&[1], get(&collect(&r1)?, "doc-0"));
    update(&writer, 0, 8)?;
    let r2 = directory_reader::open_if_changed(Arc::clone(&r1))?
        .unwrap_or_else(|| Assert::fail_without_message());
    assert_array_equals(&[8], get(&collect(&r2)?, "doc-0"));
    r2.close()?;
    r1.close()?;
    writer.close()?;
    dir.close()
}

/// Port of `testStackedUpdatesNewestWins`.
fn test_stacked_updates_newest_wins() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let conf = conf()?;
    conf.set_max_doc_values_overlays(4)?; // force the overlay path with several stacked deltas
    let writer = IndexWriter::new(dir.as_directory(), conf)?;
    writer.add_document(&doc(0, &[1])?)?;
    writer.add_document(&doc(1, &[2])?)?;
    writer.commit()?;
    for gen in 0..5 {
        update(&writer, 0, gen * 10)?;
        writer.commit()?;
    }
    let values = collect_nrt(&writer)?;
    assert_array_equals(&[40], get(&values, "doc-0"));
    assert_array_equals(&[2], get(&values, "doc-1"));
    writer.close()?;
    dir.close()
}

/// Port of `testAcrossSegmentsAndMerge`.
fn test_across_segments_and_merge() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let conf = conf()?;
    conf.set_max_buffered_docs(2)?;
    let writer = IndexWriter::new(dir.as_directory(), conf)?;
    for i in 0..10 {
        writer.add_document(&doc(i, &[i as i64])?)?;
        if i % 2 == 1 {
            writer.commit()?;
        }
    }
    for i in 0..10 {
        update(&writer, i, i as i64 * 100)?;
    }
    writer.force_merge(1)?;
    let values = collect_nrt(&writer)?;
    for i in 0..10 {
        assert_array_equals_msg(Some(&key(i)), &[i as i64 * 100], get(&values, &key(i)));
    }
    writer.close()?;
    dir.close()
}

/// Port of `testRejectWrongType`.
fn test_reject_wrong_type() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let writer = IndexWriter::new(dir.as_directory(), conf()?)?;
    writer.add_document(&doc(0, &[1])?)?;
    writer.commit()?;
    // "val" is SORTED_NUMERIC; trying to update it as NUMERIC must fail
    expect_throws(IAE, || {
        writer.update_numeric_doc_value(id_term("doc-0"), "val", 5)
    });
    writer.close()?;
    dir.close()
}

/// Port of `testRejectIndexSortField`.
fn test_reject_index_sort_field() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let conf = conf()?;
    conf.set_index_sort(Sort::new_fields(vec![SortedNumericSortField::new(
        "val",
        SortFieldType::Long,
    )?
    .into_sort_field()])?)?;
    let writer = IndexWriter::new(dir.as_directory(), conf)?;
    writer.add_document(&doc(0, &[1])?)?;
    writer.commit()?;
    expect_throws(IAE, || update(&writer, 0, 5));
    writer.close()?;
    dir.close()
}

/// Port of `testFoldsToDenseOnFullCorpusUpdates`.
fn test_folds_to_dense_on_full_corpus_updates() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let conf = plain_iwc();
    conf.set_max_doc_values_overlays(2)?;
    let w = IndexWriter::new(dir.as_directory(), conf)?;
    let num_docs = 40;
    for i in 0..num_docs {
        w.add_document(&doc(i, &[i as i64])?)?;
    }
    let mut expected = 0;
    for round in 0..12 {
        expected = 1000 + round;
        for i in 0..num_docs {
            update(&w, i, expected + i as i64)?;
        }
        w.commit()?;
    }
    let values = collect_nrt(&w)?;
    for i in 0..num_docs {
        assert_array_equals(&[expected + i as i64], get(&values, &key(i)));
    }
    TestUtil::check_index(dir.as_directory())?;
    w.close()?;
    dir.close()
}

/// Port of `testSparseFoldOverDenseBase`.
fn test_sparse_fold_over_dense_base() -> Result<()> {
    let num_docs = 10;
    let dir = LuceneTestCase::new_directory();
    let conf = plain_iwc();
    conf.set_max_doc_values_overlays(1)?;
    conf.set_merge_policy(Some(NoMergePolicy::instance()))?;
    let w = IndexWriter::new(dir.as_directory(), conf)?;
    for i in 0..num_docs {
        w.add_document(&doc(i, &[i as i64])?)?;
    }
    w.commit()?;
    // Update every doc twice: the second round's coverage reaches maxDoc and folds to a dense
    // column, so the field's base becomes a dense generation rather than the core column.
    for round in 1..=2 {
        for i in 0..num_docs {
            update(&w, i, 100 * round + i as i64)?;
        }
        w.commit()?;
    }
    // Now keep updating a single doc across two more folds over the dense base.
    for round in 0..2 {
        update(&w, 0, 999 + round)?;
        w.commit()?;
    }
    assert_sparse_over_dense_base(&dir)?;
    let reader = directory_reader::open(dir.as_directory())?;
    let values = collect(&reader)?;
    assert_array_equals(&[1000], get(&values, "doc-0"));
    for i in 1..num_docs {
        assert_array_equals(&[200 + i as i64], get(&values, &key(i)));
    }
    reader.close()?;
    TestUtil::check_index(dir.as_directory())?;
    w.close()?;
    dir.close()
}

/// The update loop `testRandom` and `testRandomMultiValued` share.
fn random_updates(writer: &IndexWriter, num_docs: usize, expected: &mut Values) -> Result<()> {
    let num_updates = LuceneTestCase::at_least(100);
    for _ in 0..num_updates {
        let id = random().next_int_bound(num_docs as i32) as usize;
        let v = i64::from(random().next_int_bound(1000));
        update(writer, id, v)?;
        expected.insert(key(id), vec![v]); // an update replaces the whole set with one value
        if LuceneTestCase::rarely() {
            writer.commit()?;
        }
        if LuceneTestCase::rarely() {
            writer.force_merge(1 + random().next_int_bound(3))?;
        }
    }
    assert_values(expected, &collect_nrt(writer)?);
    Ok(())
}

/// Port of `testRandom`.
fn test_random() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let writer = IndexWriter::new(dir.as_directory(), conf()?)?;
    let num_docs = LuceneTestCase::at_least(50) as usize;
    let mut expected = Values::new();
    for i in 0..num_docs {
        // start single-valued so every doc can be updated in place
        let v = i64::from(random().next_int_bound(1000));
        writer.add_document(&doc(i, &[v])?)?;
        expected.insert(key(i), vec![v]);
        if LuceneTestCase::rarely() {
            writer.commit()?;
        }
    }
    random_updates(&writer, num_docs, &mut expected)?;
    writer.close()?;
    dir.close()
}

/// Port of `testRandomMultiValued`.
fn test_random_multi_valued() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let conf = random_iwc();
    // Low overlay budget (0..2) so stacked deltas frequently fold to a dense rewrite over the
    // multi-valued base, exercising the base+update dense merge against the model.
    conf.set_max_doc_values_overlays(random().next_int_bound(3))?;
    let writer = IndexWriter::new(dir.as_directory(), conf)?;
    let num_docs = LuceneTestCase::at_least(50) as usize;
    let mut expected = Values::new();
    for i in 0..num_docs {
        // Seed genuinely multi-valued docs (1..4 values).
        let count = 1 + random().next_int_bound(4);
        let mut vals: Vec<i64> = (0..count)
            .map(|_| i64::from(random().next_int_bound(1000)))
            .collect();
        writer.add_document(&doc(i, &vals)?)?;
        vals.sort_unstable(); // a sorted-numeric column returns its values ascending, keeping dups
        expected.insert(key(i), vals);
        if LuceneTestCase::rarely() {
            writer.commit()?;
        }
    }
    random_updates(&writer, num_docs, &mut expected)?;
    writer.close()?;
    dir.close()
}

/// Port of `testMixedSingleAndMultiValuedSegments`.
fn test_mixed_single_and_multi_valued_segments() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let writer = IndexWriter::new(dir.as_directory(), conf()?)?;

    // Alternate segments: even segments hold only single-valued "val" docs (a singleton column on
    // disk), odd segments hold multi-valued "val" docs (a true sorted-numeric column). Every doc
    // also has an always-single-valued "sv" field.
    let num_segments = 6;
    let docs_per_segment = 5;
    let mut expected_val = Values::new();
    let mut expected_sv = Values::new();
    let mut id = 0;
    for s in 0..num_segments {
        let multi_valued = s % 2 == 1;
        for _ in 0..docs_per_segment {
            let v = id as i64;
            let mut doc = id_doc(&key(id))?;
            let sv = v * 7;
            doc.add(SortedNumericDocValuesField::new("sv", sv));
            expected_sv.insert(key(id), vec![sv]);
            let vals = if multi_valued {
                vec![v, v + 1000]
            } else {
                vec![v]
            };
            for &v in &vals {
                doc.add(SortedNumericDocValuesField::new("val", v));
            }
            expected_val.insert(key(id), vals);
            writer.add_document(&doc)?;
            id += 1;
        }
        writer.commit()?; // one segment per iteration
    }
    let total_docs = id;

    // Update every third doc's "val" and its "sv" (which stays single-valued).
    for u in (0..total_docs).step_by(3) {
        update(&writer, u, 5000 + u as i64)?;
        expected_val.insert(key(u), vec![5000 + u as i64]);
        writer.update_sorted_numeric_doc_value(id_term(&key(u)), "sv", 9000 + u as i64)?;
        expected_sv.insert(key(u), vec![9000 + u as i64]);
    }

    writer.force_merge(1)?;

    let reader = directory_reader::open_with_writer(&*writer)?;
    let leaves = leaf_readers(&reader)?;
    assert_equals(&1, &leaves.len());
    // "val" mixes multi-valued docs from the odd segments, so its merged column is not a singleton.
    Assert::assert_false_msg(
        "val column should be multi-valued",
        is_singleton(&leaves[0], "val")?,
    );
    // "sv" was single-valued on every doc and only ever updated with a single value, so its merged
    // column must be a singleton.
    Assert::assert_true_msg(
        "sv column should be a singleton",
        is_singleton(&leaves[0], "sv")?,
    );
    drop(leaves);
    assert_values(&expected_val, &collect(&reader)?);
    assert_values(&expected_sv, &collect_field(&reader, "sv")?);
    reader.close()?;
    writer.commit()?; // persist the merged segment + updates so checkIndex validates them
    TestUtil::check_index(dir.as_directory())?;
    writer.close()?;
    dir.close()
}

/// Port of `testUpdateAllToSingleValueBecomesSingletonAfterMerge`.
fn test_update_all_to_single_value_becomes_singleton_after_merge() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    // Overlays on, so the single-valued updates are written as sparse deltas over the multi-valued
    // base rather than as a dense rewrite.
    let conf = random_iwc();
    conf.set_max_doc_values_overlays(1 + random().next_int_bound(4))?;
    let writer = IndexWriter::new(dir.as_directory(), conf)?;
    let num_docs = 20;
    for i in 0..num_docs {
        let v = i as i64;
        writer.add_document(&doc(i, &[v, v + 100, v + 200])?)?; // 3 values each
    }
    writer.commit()?;

    // Update every doc to a single value.
    let mut expected = Values::new();
    for i in 0..num_docs {
        update(&writer, i, 1000 + i as i64)?;
        expected.insert(key(i), vec![1000 + i as i64]);
    }

    // Add one more (single-valued) doc in its own segment: this guarantees at least two segments,
    // so forceMerge(1) actually runs a merge.
    writer.add_document(&doc(num_docs, &[5000])?)?;
    expected.insert(key(num_docs), vec![5000]);
    writer.commit()?;
    writer.force_merge(1)?;

    let reader = directory_reader::open_with_writer(&*writer)?;
    let leaves = leaf_readers(&reader)?;
    assert_equals(&1, &leaves.len());
    Assert::assert_true_msg(
        "a merged column whose every doc holds a single value should be a singleton",
        is_singleton(&leaves[0], "val")?,
    );
    drop(leaves);
    assert_values(&expected, &collect(&reader)?);
    reader.close()?;
    writer.commit()?;
    TestUtil::check_index(dir.as_directory())?;
    writer.close()?;
    dir.close()
}
