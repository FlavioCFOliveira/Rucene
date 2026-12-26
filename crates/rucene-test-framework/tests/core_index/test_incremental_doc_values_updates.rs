//! Port of
//! `lucene/core/src/test/org/apache/lucene/index/TestIncrementalDocValuesUpdates.java`
//! (Lucene 10.6.1): the incremental doc-values update path
//! (`IndexWriterConfig#setMaxDocValuesOverlays`), where a set-only update is
//! stored as a sparse delta overlaid on the base column at read time and the
//! overlays are folded once they exceed the configured maximum.
//!
//! The `HashMap<String, Long> expected` maps hold the keys `"d0".."dN"` and are
//! only iterated to assert, so they are `Vec`s indexed by the document number.

use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::codecs::codec_util;
use rucene::document::{BinaryDocValuesField, NumericDocValuesField};
use rucene::error::Result;
use rucene::index::codec_reader::CodecReader;
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::NoMergePolicy;
use rucene::index::segment_infos::{VERSION_74, VERSION_86};
use rucene::index::SegmentInfos;
use rucene::search::sort::{Sort, SortField, SortFieldType};
use rucene::store::IndexInput;
use rucene::util::BytesRef;
use rucene_test_framework::util::java_exceptions::expect_throws;
use rucene_test_framework::util::lucene_test_case::TestDirectory;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use crate::core_support::{
    assert_contains, assert_equals, assert_equals_msg, class, random, test, IAE,
};
use crate::doc_values_updates_support::{
    assert_numeric_field, first_doc_of, id_doc, id_term, leaf_readers, ndv_update, open_and_close,
    plain_iwc,
};
use crate::support::npe;

/// `TestIncrementalDocValuesUpdates`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.index.TestIncrementalDocValuesUpdates",
        vec![
            test(
                "testHighBudgetHeavyStackingAndFolding",
                test_high_budget_heavy_stacking_and_folding,
            ),
            test(
                "testRandomizedSetOnlyUpdates",
                test_randomized_set_only_updates,
            ),
            test("testMergeFlattensOverlay", test_merge_flattens_overlay),
            test("testResetRemovesValue", test_reset_removes_value),
            test(
                "testContinuesIndexWrittenWithFeatureDisabled",
                test_continues_index_written_with_feature_disabled,
            ),
            test(
                "testFoldsToDenseOnFullCorpusUpdates",
                test_folds_to_dense_on_full_corpus_updates,
            ),
            test(
                "testMultipleUpdatableFields",
                test_multiple_updatable_fields,
            ),
            test(
                "testUpdatesInterleavedWithDeletes",
                test_updates_interleaved_with_deletes,
            ),
            test("testSortedIndexWithUpdates", test_sorted_index_with_updates),
            test(
                "testAddIndexesFromUpdatedIndex",
                test_add_indexes_from_updated_index,
            ),
            test("testBinarySetOnlyUpdates", test_binary_set_only_updates),
            test(
                "testCannotUpdateSkipIndexedField",
                test_cannot_update_skip_indexed_field,
            ),
            test(
                "testOverlaySegmentRejectedByOlderReaders",
                test_overlay_segment_rejected_by_older_readers,
            ),
            test(
                "testSparseFoldOverDenseBase",
                test_sparse_fold_over_dense_base,
            ),
            test("testSoftDeletesOverOverlay", test_soft_deletes_over_overlay),
            test(
                "testAddIndexesDirectoryCarriesOverlay",
                test_add_indexes_directory_carries_overlay,
            ),
        ],
    )
}

/// `private IndexWriterConfig incrementalConfig()`.
fn incremental_config() -> Result<IndexWriterConfig> {
    let conf = plain_iwc();
    conf.set_max_doc_values_overlays(TestUtil::next_int(&*random(), 1, 6))?;
    Ok(conf)
}

/// `new IndexWriterConfig(new MockAnalyzer(random())).setMaxDocValuesOverlays(n)`.
fn config_with_overlays(n: i32) -> Result<IndexWriterConfig> {
    let conf = plain_iwc();
    conf.set_max_doc_values_overlays(n)?;
    Ok(conf)
}

/// Adds the document `d{i}` with `field = value`.
fn add_numeric(w: &IndexWriter, i: usize, field: &str, value: i64) -> Result<()> {
    let mut d = id_doc(&format!("d{i}"))?;
    d.add(NumericDocValuesField::new(field.to_string(), value));
    w.add_document(&d)?;
    Ok(())
}

/// `for (e : expected.entrySet()) assertNumeric(reader, e.getKey(), e.getValue())`
/// over a reader opened from `w`.
fn assert_all(w: &IndexWriter, field: &str, expected: &[Option<i64>]) -> Result<()> {
    let reader = directory_reader::open_with_writer(w)?;
    for (i, value) in expected.iter().enumerate() {
        if let Some(value) = value {
            assert_numeric_field(&reader, &format!("d{i}"), field, *value)?;
        }
    }
    reader.close()
}

/// `random().nextInt(bound)` as an index.
fn next_index(bound: usize) -> usize {
    random().next_int_bound(bound as i32) as usize
}

/// Exercises a high overlay budget under heavy stacking and repeated folding.
///
/// Port of `testHighBudgetHeavyStackingAndFolding`.
fn test_high_budget_heavy_stacking_and_folding() -> Result<()> {
    let conf = config_with_overlays(16)?;
    let dir = LuceneTestCase::new_directory();
    let w = IndexWriter::new(dir.as_directory(), conf)?;
    let num_docs = LuceneTestCase::at_least(50) as usize;
    let mut expected_a = Vec::new();
    let mut expected_b = Vec::new();
    for i in 0..num_docs {
        let mut d = id_doc(&format!("d{i}"))?;
        d.add(NumericDocValuesField::new("a", i as i64));
        d.add(NumericDocValuesField::new("b", -(i as i64)));
        expected_a.push(Some(i as i64));
        expected_b.push(Some(-(i as i64)));
        w.add_document(&d)?;
    }
    w.commit()?;
    let updates = LuceneTestCase::at_least(300);
    for _ in 0..updates {
        let id = next_index(num_docs);
        let v = random().next_long();
        let field = if random().next_boolean() { "a" } else { "b" };
        w.update_numeric_doc_value(id_term(&format!("d{id}")), field, v)?;
        if field == "a" {
            expected_a[id] = Some(v);
        } else {
            expected_b[id] = Some(v);
        }
        // Resolve each update into its own generation so overlays actually stack (and fold at the
        // budget) rather than collapsing into a single batched write.
        open_and_close(&w)?;
        if LuceneTestCase::rarely() {
            // Keep the segment count (hence the open-handle count) bounded.
            w.force_merge(1 + random().next_int_bound(2))?;
        }
    }
    assert_all(&w, "a", &expected_a)?;
    assert_all(&w, "b", &expected_b)?;
    w.close()?;
    dir.close()
}

/// Random set-only updates across many docs, interleaved with commits and
/// merges.
///
/// Port of `testRandomizedSetOnlyUpdates`.
fn test_randomized_set_only_updates() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let w = IndexWriter::new(dir.as_directory(), incremental_config()?)?;
    let num_docs = LuceneTestCase::at_least(50) as usize;
    let mut expected = Vec::new();
    for i in 0..num_docs {
        expected.push(Some(i as i64));
        add_numeric(&w, i, "val", i as i64)?;
    }
    let updates = LuceneTestCase::at_least(200);
    for _ in 0..updates {
        let id = next_index(num_docs);
        let v = random().next_long();
        w.update_numeric_doc_value(id_term(&format!("d{id}")), "val", v)?;
        expected[id] = Some(v);
        if LuceneTestCase::rarely() {
            w.commit()?;
        }
        if LuceneTestCase::rarely() {
            w.force_merge(1 + random().next_int_bound(3))?;
        }
    }
    assert_all(&w, "val", &expected)?;
    w.close()?;
    dir.close()
}

/// A merge flattens the overlay back into a single dense column that still
/// reads the latest values.
///
/// Port of `testMergeFlattensOverlay`.
fn test_merge_flattens_overlay() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let w = IndexWriter::new(dir.as_directory(), incremental_config()?)?;
    for i in 0..20 {
        add_numeric(&w, i, "val", i as i64)?;
    }
    for round in 0..10 {
        for i in 0..20 {
            w.update_numeric_doc_value(id_term(&format!("d{i}")), "val", 1000 + round * 100 + i)?;
        }
    }
    w.force_merge(1)?;
    let reader = directory_reader::open_with_writer(&*w)?;
    assert_equals(&1, &leaf_readers(&reader)?.len());
    for i in 0..20 {
        assert_numeric_field(&reader, &format!("d{i}"), "val", 1000 + 9 * 100 + i)?;
    }
    reader.close()?;
    w.close()?;
    dir.close()
}

/// Removing a value (null update) falls back to the dense rewrite and is
/// observed as "no value".
///
/// Port of `testResetRemovesValue`.
fn test_reset_removes_value() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let w = IndexWriter::new(dir.as_directory(), incremental_config()?)?;
    add_numeric(&w, 0, "val", 5)?;
    w.update_numeric_doc_value(id_term("d0"), "val", 7)?;
    w.update_doc_values(id_term("d0"), &[ndv_update("val", None)?])?;
    let reader = directory_reader::open_with_writer(&*w)?;
    let mut dv = leaf_readers(&reader)?[0]
        .get_numeric_doc_values("val")?
        .unwrap_or_else(|| npe("getNumericDocValues"));
    Assert::assert_false_msg("value should have been removed", dv.advance_exact(0)?);
    reader.close()?;
    w.close()?;
    dir.close()
}

/// An index whose updates were written with the feature disabled keeps working
/// when it is enabled.
///
/// Port of `testContinuesIndexWrittenWithFeatureDisabled`.
fn test_continues_index_written_with_feature_disabled() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let w = IndexWriter::new(dir.as_directory(), config_with_overlays(0)?)?;
    for i in 0..10 {
        add_numeric(&w, i, "val", i as i64)?;
    }
    // dense update generations, written by the classic path
    for i in 0..10 {
        w.update_numeric_doc_value(id_term(&format!("d{i}")), "val", 100 + i)?;
    }
    w.commit()?;
    w.close()?;
    // reopen with the feature enabled and stack sparse deltas on top of the dense generations
    let w = IndexWriter::new(dir.as_directory(), incremental_config()?)?;
    for i in 0..10 {
        w.update_numeric_doc_value(id_term(&format!("d{i}")), "val", 200 + i)?;
    }
    let expected: Vec<_> = (0..10).map(|i| Some(200 + i)).collect();
    assert_all(&w, "val", &expected)?;
    w.close()?;
    dir.close()
}

/// Repeatedly updating the whole corpus makes the delta generations cover the
/// entire column; the writer then folds back to a single dense column.
///
/// Port of `testFoldsToDenseOnFullCorpusUpdates`.
fn test_folds_to_dense_on_full_corpus_updates() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let w = IndexWriter::new(dir.as_directory(), config_with_overlays(2)?)?;
    let num_docs = 40;
    for i in 0..num_docs {
        add_numeric(&w, i, "val", i as i64)?;
    }
    let mut expected = 0;
    for round in 0..12 {
        expected = 1000 + round;
        for i in 0..num_docs {
            w.update_numeric_doc_value(id_term(&format!("d{i}")), "val", expected + i as i64)?;
        }
        w.commit()?;
    }
    let expected: Vec<_> = (0..num_docs).map(|i| Some(expected + i as i64)).collect();
    assert_all(&w, "val", &expected)?;
    w.close()?;
    dir.close()
}

/// Several updatable fields on the same docs, updated independently. Each
/// field's overlay is tracked separately.
///
/// Port of `testMultipleUpdatableFields`.
fn test_multiple_updatable_fields() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let w = IndexWriter::new(dir.as_directory(), incremental_config()?)?;
    let num_docs = LuceneTestCase::at_least(40) as usize;
    let num_fields = 3;
    // expected[f][i]
    let mut expected = vec![vec![None; num_docs]; num_fields];
    for i in 0..num_docs {
        let mut d = id_doc(&format!("d{i}"))?;
        for f in 0..num_fields {
            let v = (i * 10 + f) as i64;
            d.add(NumericDocValuesField::new(format!("f{f}"), v));
            expected[f][i] = Some(v);
        }
        w.add_document(&d)?;
    }
    let updates = LuceneTestCase::at_least(300);
    for _ in 0..updates {
        let i = next_index(num_docs);
        let f = next_index(num_fields);
        let v = random().next_long();
        w.update_numeric_doc_value(id_term(&format!("d{i}")), &format!("f{f}"), v)?;
        expected[f][i] = Some(v);
        if LuceneTestCase::rarely() {
            w.commit()?;
        }
        if LuceneTestCase::rarely() {
            w.force_merge(1)?;
        }
    }
    for (f, expected) in expected.iter().enumerate() {
        assert_all(&w, &format!("f{f}"), expected)?;
    }
    w.close()?;
    dir.close()
}

/// Updates interleaved with deletes: deleted docs drop out, surviving docs keep
/// their latest value.
///
/// Port of `testUpdatesInterleavedWithDeletes`.
fn test_updates_interleaved_with_deletes() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let w = IndexWriter::new(dir.as_directory(), incremental_config()?)?;
    let num_docs = LuceneTestCase::at_least(60) as usize;
    let mut expected = Vec::new();
    for i in 0..num_docs {
        expected.push(Some(i as i64));
        add_numeric(&w, i, "val", i as i64)?;
    }
    let ops = LuceneTestCase::at_least(300);
    for _ in 0..ops {
        let id = next_index(num_docs);
        if expected[id].is_some() && random().next_int_bound(6) == 0 {
            w.delete_documents_by_terms(vec![id_term(&format!("d{id}"))])?;
            expected[id] = None;
        } else if expected[id].is_some() {
            let v = random().next_long();
            w.update_numeric_doc_value(id_term(&format!("d{id}")), "val", v)?;
            expected[id] = Some(v);
        }
        if LuceneTestCase::rarely() {
            w.commit()?;
        }
    }
    assert_all(&w, "val", &expected)?;
    w.close()?;
    dir.close()
}

/// Doc-values updates on an index that is sorted on a different field: overlay
/// docs are in the sorted order.
///
/// Port of `testSortedIndexWithUpdates`.
fn test_sorted_index_with_updates() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let conf = incremental_config()?;
    conf.set_index_sort(Sort::new_fields(vec![SortField::new(
        Some("sortkey".to_string()),
        SortFieldType::Long,
    )?])?)?;
    let w = IndexWriter::new(dir.as_directory(), conf)?;
    let num_docs = LuceneTestCase::at_least(40) as usize;
    let mut expected = Vec::new();
    for i in 0..num_docs {
        let mut d = id_doc(&format!("d{i}"))?;
        d.add(NumericDocValuesField::new(
            "sortkey",
            i64::from(random().next_int_bound(1000)),
        ));
        d.add(NumericDocValuesField::new("val", i as i64));
        expected.push(Some(i as i64));
        w.add_document(&d)?;
    }
    // Java evaluates `atLeast(200)` on every iteration of the loop.
    let mut u = 0;
    while u < LuceneTestCase::at_least(200) {
        let id = next_index(num_docs);
        let v = random().next_long();
        w.update_numeric_doc_value(id_term(&format!("d{id}")), "val", v)?;
        expected[id] = Some(v);
        if LuceneTestCase::rarely() {
            w.commit()?;
        }
        u += 1;
    }
    assert_all(&w, "val", &expected)?;
    w.close()?;
    dir.close()
}

/// `addIndexes(CodecReader...)` flattens the source overlay into the
/// destination, preserving the latest values.
///
/// Port of `testAddIndexesFromUpdatedIndex`.
fn test_add_indexes_from_updated_index() -> Result<()> {
    let src = LuceneTestCase::new_directory();
    let dst = LuceneTestCase::new_directory();
    let mut expected = Vec::new();
    let w = IndexWriter::new(src.as_directory(), incremental_config()?)?;
    let num_docs = LuceneTestCase::at_least(30) as usize;
    for i in 0..num_docs {
        expected.push(Some(i as i64));
        add_numeric(&w, i, "val", i as i64)?;
    }
    let mut u = 0;
    while u < LuceneTestCase::at_least(150) {
        let id = next_index(num_docs);
        let v = random().next_long();
        w.update_numeric_doc_value(id_term(&format!("d{id}")), "val", v)?;
        expected[id] = Some(v);
        u += 1;
    }
    w.commit()?;
    w.close()?;

    let w = IndexWriter::new(dst.as_directory(), incremental_config()?)?;
    let src2 = directory_reader::open(src.as_directory())?;
    let readers: Vec<Arc<dyn CodecReader>> = leaf_readers(&src2)?
        .into_iter()
        .map(|leaf| {
            leaf.as_codec_reader()
                .unwrap_or_else(|| npe("(CodecReader) leaf"))
        })
        .collect();
    w.add_indexes_codec_readers(&readers)?;
    assert_all(&w, "val", &expected)?;
    drop(readers);
    src2.close()?;
    w.close()?;
    dst.close()?;
    src.close()
}

/// Port of `testBinarySetOnlyUpdates`.
fn test_binary_set_only_updates() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let w = IndexWriter::new(dir.as_directory(), incremental_config()?)?;
    let num_docs = LuceneTestCase::at_least(30) as usize;
    let mut expected = Vec::new();
    for i in 0..num_docs {
        let mut d = id_doc(&format!("d{i}"))?;
        let v = format!("v{i}");
        d.add(BinaryDocValuesField::new(
            "val",
            BytesRef::from_char_sequence(v.as_str()),
        ));
        expected.push(v);
        w.add_document(&d)?;
    }
    let updates = LuceneTestCase::at_least(120);
    for _ in 0..updates {
        let id = next_index(num_docs);
        let v = format!("u{}", random().next_int_bound(1_000_000));
        w.update_binary_doc_value(
            id_term(&format!("d{id}")),
            "val",
            BytesRef::from_char_sequence(v.as_str()),
        )?;
        expected[id] = v;
        if LuceneTestCase::rarely() {
            w.force_merge(1)?;
        }
    }
    let reader = directory_reader::open_with_writer(&*w)?;
    let leaves = leaf_readers(&reader)?;
    for (i, value) in expected.iter().enumerate() {
        let id = format!("d{i}");
        let mut found = false;
        for leaf in &leaves {
            if let Some(doc) = first_doc_of(leaf, &id)? {
                let mut dv = leaf
                    .get_binary_doc_values("val")?
                    .unwrap_or_else(|| npe("getBinaryDocValues"));
                Assert::assert_true_msg(&id, dv.advance_exact(doc)?);
                assert_equals_msg(
                    Some(&id),
                    &BytesRef::from_char_sequence(value.as_str()),
                    &dv.binary_value()?,
                );
                found = true;
                break;
            }
        }
        Assert::assert_true_msg(&format!("id not found: {id}"), found);
    }
    drop(leaves);
    reader.close()?;
    w.close()?;
    dir.close()
}

/// Doc-values updates on a skip-indexed field are rejected up front by
/// `IndexWriter`.
///
/// Port of `testCannotUpdateSkipIndexedField`.
fn test_cannot_update_skip_indexed_field() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let w = IndexWriter::new(dir.as_directory(), incremental_config()?)?;
    let mut d = id_doc("0")?;
    d.add(NumericDocValuesField::indexed_field("val", 1));
    w.add_document(&d)?;
    w.commit()?;
    let e = expect_throws(IAE, || w.update_numeric_doc_value(id_term("0"), "val", 2));
    assert_contains(e.message().unwrap_or_default(), "doc values skip index");
    w.close()?;
    dir.close()
}

/// A reader that predates the feature rejects the index (before any codec)
/// rather than misreading a delta as the whole column, and the overlay
/// round-trips through the segments file.
///
/// Port of `testOverlaySegmentRejectedByOlderReaders`.
fn test_overlay_segment_rejected_by_older_readers() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let w = IndexWriter::new(dir.as_directory(), incremental_config()?)?;
    let mut d = id_doc("0")?;
    d.add(NumericDocValuesField::new("val", 1));
    w.add_document(&d)?;
    w.commit()?;
    w.update_numeric_doc_value(id_term("0"), "val", 2)?; // writes a sparse overlay generation
    w.commit()?;
    w.close()?;
    // The commit records overlay generations, so its segments file is written at VERSION_10_6; a
    // reader that only understands up to VERSION_86 rejects it with IndexFormatTooNewException.
    assert_old_reader_rejects(&dir)?;
    // And the current reader sees the overlay round-tripped through the segments file.
    Assert::assert_true(
        SegmentInfos::read_latest_commit(dir.as_directory())?
            .iter()
            .any(|sci| sci.has_doc_values_overlays()),
    );
    dir.close()
}

/// After the deltas first fold back to a dense column, further updates must
/// keep writing sparse deltas over that dense base.
///
/// Port of `testSparseFoldOverDenseBase`.
fn test_sparse_fold_over_dense_base() -> Result<()> {
    let num_docs = 10;
    let dir = LuceneTestCase::new_directory();
    let conf = config_with_overlays(1)?;
    conf.set_merge_policy(Some(NoMergePolicy::instance()))?;
    let w = IndexWriter::new(dir.as_directory(), conf)?;
    for i in 0..num_docs {
        add_numeric(&w, i, "val", i as i64)?;
    }
    w.commit()?;
    // Update every doc twice: the second round's coverage reaches maxDoc and folds to a dense
    // column, so the field's base becomes a dense generation rather than the core column.
    for round in 1..=2 {
        for i in 0..num_docs {
            w.update_numeric_doc_value(id_term(&format!("d{i}")), "val", 100 * round + i as i64)?;
        }
        w.commit()?;
    }
    // Now keep updating a single doc across two more folds over the dense base.
    for round in 0..2 {
        w.update_numeric_doc_value(id_term("d0"), "val", 999 + round)?;
        w.commit()?;
    }
    // The last fold over the dense base must stay sparse: an overlay whose base is a dense
    // generation (!= -1) with a folded delta, not a full-column rewrite that clears the overlay.
    assert_sparse_over_dense_base(&dir)?;
    let reader = directory_reader::open(dir.as_directory())?;
    assert_numeric_field(&reader, "d0", "val", 1000)?;
    for i in 1..num_docs {
        assert_numeric_field(&reader, &format!("d{i}"), "val", 200 + i as i64)?;
    }
    reader.close()?;
    TestUtil::check_index(dir.as_directory())?;
    w.close()?;
    dir.close()
}

/// The overlay assertions `testSparseFoldOverDenseBase` makes on the last
/// commit.
pub(crate) fn assert_sparse_over_dense_base(dir: &TestDirectory) -> Result<()> {
    let sis = SegmentInfos::read_latest_commit(dir.as_directory())?;
    assert_equals(&1, &sis.size());
    let overlays = sis.info(0).get_doc_values_overlays();
    Assert::assert_false_msg(
        "expected a sparse overlay over the dense base",
        overlays.is_empty(),
    );
    let packed = overlays
        .values()
        .next()
        .unwrap_or_else(|| npe("overlays.values()"));
    Assert::assert_true_msg(
        "base should be a dense generation, not the core column",
        packed[0] != -1,
    );
    Assert::assert_true_msg(
        "expected at least one delta over the dense base",
        packed.len() >= 2,
    );
    Ok(())
}

/// Soft deletes are numeric doc-values updates on the soft-deletes field, so
/// they ride the overlay path too.
///
/// Port of `testSoftDeletesOverOverlay`.
fn test_soft_deletes_over_overlay() -> Result<()> {
    let soft_field = "__soft_deletes";
    let num_docs = 20;
    let dir = LuceneTestCase::new_directory();
    let conf = plain_iwc();
    conf.set_soft_deletes_field(Some(soft_field.to_string()));
    conf.set_max_doc_values_overlays(2)?;
    conf.set_merge_policy(Some(NoMergePolicy::instance()))?;
    let w = IndexWriter::new(dir.as_directory(), conf)?;
    for i in 0..num_docs {
        add_numeric(&w, i, "val", i as i64)?;
    }
    w.commit()?;
    // Soft-delete every even doc, one commit each, so the soft-deletes field accrues deltas that
    // fold and eventually fold to a dense column (coverage reaches half the segment).
    for i in (0..num_docs).step_by(2) {
        w.update_doc_values(
            id_term(&format!("d{i}")),
            &[ndv_update(soft_field, Some(1))?],
        )?;
        w.commit()?;
    }
    let reader = directory_reader::open_with_writer(&*w)?;
    assert_equals(&(num_docs as i32 / 2), &reader.num_docs());
    for i in (1..num_docs).step_by(2) {
        assert_numeric_field(&reader, &format!("d{i}"), "val", i as i64)?;
    }
    reader.close()?;
    TestUtil::check_index(dir.as_directory())?;
    w.close()?;
    dir.close()
}

/// `addIndexes(Directory...)` copies segments as-is via `copySegmentAsIs`, so
/// the copied segment must keep its doc-values overlay rather than flatten it
/// the way the `CodecReader` path does.
///
/// Port of `testAddIndexesDirectoryCarriesOverlay`.
fn test_add_indexes_directory_carries_overlay() -> Result<()> {
    let src = LuceneTestCase::new_directory();
    let dst = LuceneTestCase::new_directory();
    let num_docs = 10;
    let conf = incremental_config()?;
    conf.set_merge_policy(Some(NoMergePolicy::instance()))?;
    let w = IndexWriter::new(src.as_directory(), conf)?;
    for i in 0..num_docs {
        add_numeric(&w, i, "val", i as i64)?;
    }
    w.commit()?;
    for i in 0..num_docs {
        w.update_numeric_doc_value(id_term(&format!("d{i}")), "val", 100 + i as i64)?;
    }
    w.commit()?;
    Assert::assert_true_msg("source segment should carry an overlay", has_overlay(&src)?);
    w.close()?;

    let conf = plain_iwc();
    conf.set_merge_policy(Some(NoMergePolicy::instance()))?;
    let w = IndexWriter::new(dst.as_directory(), conf)?;
    w.add_indexes_dirs(&[src.as_directory()])?;
    w.commit()?;
    Assert::assert_true_msg(
        "copied segment should still carry the overlay",
        has_overlay(&dst)?,
    );
    let expected: Vec<_> = (0..num_docs).map(|i| Some(100 + i as i64)).collect();
    assert_all(&w, "val", &expected)?;
    w.close()?;
    TestUtil::check_index(dst.as_directory())?;
    dst.close()?;
    src.close()
}

/// `private static boolean hasOverlay(Directory dir)`.
fn has_overlay(dir: &TestDirectory) -> Result<bool> {
    Ok(SegmentInfos::read_latest_commit(dir.as_directory())?
        .iter()
        .any(|si| !si.get_doc_values_overlays().is_empty()))
}

/// `private static void assertOldReaderRejects(Directory dir)`.
fn assert_old_reader_rejects(dir: &TestDirectory) -> Result<()> {
    let dir = dir.as_directory();
    let segments_file = SegmentInfos::get_last_commit_segments_file_name_dir(&*dir)?
        .unwrap_or_else(|| npe("getLastCommitSegmentsFileName"));
    let mut input = dir.open_checksum_input(&segments_file)?;
    assert_equals(
        &codec_util::CODEC_MAGIC,
        &codec_util::read_be_int(&mut *input)?,
    );
    expect_throws("org.apache.lucene.index.IndexFormatTooNewException", || {
        codec_util::check_header_no_magic(&mut *input, "segments", VERSION_74, VERSION_86)
    });
    input.close()
}
