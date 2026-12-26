//! Port of `lucene/core/src/test/org/apache/lucene/search/TestGetPrimarySortField.java`.
//!
//! Tests for `Sort#getPrimarySortField(LeafReader)`, which returns the
//! effective primary sort field for a segment, skipping fields that are no-ops
//! because they have no values in the segment or have only a single distinct
//! value according to their skip index.

use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::document::{Document, NumericDocValuesField};
use rucene::error::Result;
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::NoMergePolicy;
use rucene::index::IndexReader;
use rucene::search::{Sort, SortField, SortFieldType};
use rucene_test_framework::util::LuceneTestCase;

use crate::core_support::{assert_equals, assert_not_null, assert_null, class, test};

/// `TestGetPrimarySortField`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.search.TestGetPrimarySortField",
        vec![
            test("testNoIndexSort", test_no_index_sort),
            test(
                "testSortFieldWithoutSkipperIsReturned",
                test_sort_field_without_skipper_is_returned,
            ),
            test(
                "testSortFieldWithMultipleDistinctValuesIsReturned",
                test_sort_field_with_multiple_distinct_values_is_returned,
            ),
            test(
                "testSparseSortFieldValuesIsReturned",
                test_sparse_sort_field_values_is_returned,
            ),
            test(
                "testPrimaryWithNoValuesInSegmentIsSkipped",
                test_primary_with_no_values_in_segment_is_skipped,
            ),
            test(
                "testSingleValuePrimaryIsSkippedToSecondary",
                test_single_value_primary_is_skipped_to_secondary,
            ),
            test(
                "testAllSingleValueFieldsReturnNull",
                test_all_single_value_fields_return_null,
            ),
            test(
                "testPerSegmentEffectivePrimaryWithNoMergePolicy",
                test_per_segment_effective_primary_with_no_merge_policy,
            ),
            test(
                "testSecondaryReverseAttributeIsPreserved",
                test_secondary_reverse_attribute_is_preserved,
            ),
        ],
    )
}

/// `new SortField(field, SortField.Type.LONG, reverse)`.
fn long_field(field: &str, reverse: bool) -> Result<SortField> {
    SortField::new_reverse(Some(field.to_string()), SortFieldType::Long, reverse)
}

/// The document `i` of a test, as pairs of field name, value, and whether the
/// field has a skip index.
type Fields = Vec<(&'static str, i64, bool)>;

fn document(fields: Fields) -> Document {
    let mut doc = Document::new();
    for (field, value, indexed) in fields {
        if indexed {
            doc.add(NumericDocValuesField::indexed_field(field, value));
        } else {
            doc.add(NumericDocValuesField::new(field, value));
        }
    }
    doc
}

/// Indexes `num_docs` documents into one segment sorted by `sort`, and returns
/// the effective primary sort field of its only leaf.
fn primary_of(
    sort: Option<Vec<SortField>>,
    num_docs: i64,
    fields: impl Fn(i64) -> Fields,
) -> Result<Option<SortField>> {
    let dir = LuceneTestCase::new_directory();
    let iwc = IndexWriterConfig::new();
    if let Some(sort) = sort {
        iwc.set_index_sort(Sort::new_fields(sort)?)?;
    }
    let iw = IndexWriter::new(dir.as_directory(), iwc)?;
    for i in 0..num_docs {
        iw.add_document(&document(fields(i)))?;
    }
    iw.force_merge(1)?;
    iw.close()?;
    let reader = directory_reader::open(dir.as_directory())?;
    let leaves = (Arc::clone(&reader) as Arc<dyn IndexReader>).leaves()?;
    let leaf_reader = leaves[0].leaf_reader();
    let result = Sort::get_primary_sort_field(&*leaf_reader);
    drop((leaf_reader, leaves));
    reader.close()?;
    dir.close()?;
    Ok(result)
}

fn assert_field(expected: &str, result: &Option<SortField>) {
    assert_not_null(result);
    assert_equals(&Some(expected), &result.as_ref().and_then(SortField::field));
}

/// A reader with no index sort configured always returns null.
fn test_no_index_sort() -> Result<()> {
    assert_null(&primary_of(None, 1, |_| vec![("field", 42, true)])?);
    Ok(())
}

/// When the sort field has no doc values skip index (plain field), there is no
/// skipper to detect a single-value no-op, but the field exists in
/// `FieldInfos`, so it is returned as is.
fn test_sort_field_without_skipper_is_returned() -> Result<()> {
    let sort = vec![long_field("field", false)?];
    let result = primary_of(Some(sort), 10, |i| vec![("field", i, false)])?;
    assert_field("field", &result);
    Ok(())
}

/// A sort field with a skip index and multiple distinct values is returned as
/// is: it is not a no-op because the skipper's min and max values differ.
fn test_sort_field_with_multiple_distinct_values_is_returned() -> Result<()> {
    let sort = vec![long_field("field", false)?];
    let result = primary_of(Some(sort), 10, |i| vec![("field", i, true)])?;
    assert_field("field", &result);
    Ok(())
}

/// A sort field with a skip index and one distinct value but with documents
/// with no value is returned as is: documents with no value group together and
/// form an implicitly-valued second group.
fn test_sparse_sort_field_values_is_returned() -> Result<()> {
    let sort = vec![long_field("field1", false)?, long_field("field2", false)?];
    let result = primary_of(Some(sort), 10, |i| {
        let mut fields = Vec::new();
        if i != 7 {
            fields.push(("field1", 42, true)); // constant
        }
        fields.push(("field2", i, true));
        fields
    })?;
    assert_field("field1", &result);
    Ok(())
}

/// When the primary sort field has no values at all in a segment, its
/// `FieldInfo` is absent and it is treated as a no-op. The next sort field
/// becomes the effective primary.
fn test_primary_with_no_values_in_segment_is_skipped() -> Result<()> {
    let sort = vec![long_field("field1", false)?, long_field("field2", false)?];
    let result = primary_of(Some(sort), 10, |i| vec![("field2", i, true)])?;
    assert_field("field2", &result);
    Ok(())
}

/// When the primary sort field has a skip index with a single distinct value
/// (skipper min == max), it is a no-op and the next sort field becomes the
/// effective primary.
fn test_single_value_primary_is_skipped_to_secondary() -> Result<()> {
    let sort = vec![long_field("field1", false)?, long_field("field2", false)?];
    let result = primary_of(Some(sort), 10, |i| {
        vec![("field1", 42, true), ("field2", i, true)]
    })?;
    assert_field("field2", &result);
    Ok(())
}

/// When all sort fields have only a single distinct value in the segment,
/// every field is a no-op and null is returned.
fn test_all_single_value_fields_return_null() -> Result<()> {
    let sort = vec![long_field("field1", false)?, long_field("field2", false)?];
    let result = primary_of(Some(sort), 10, |_| {
        vec![("field1", 42, true), ("field2", 7, true)]
    })?;
    assert_null(&result);
    Ok(())
}

/// With `NoMergePolicy` ensuring a fixed three-segment layout, each leaf
/// independently returns its own effective primary sort field: segment 0 has a
/// real primary, segment 1 has an absent primary (no `FieldInfo`), and segment
/// 2 has a constant primary (single distinct value).
fn test_per_segment_effective_primary_with_no_merge_policy() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let iwc = IndexWriterConfig::new();
    iwc.set_merge_policy(Some(NoMergePolicy::instance()))?;
    iwc.set_index_sort(Sort::new_fields(vec![
        long_field("field1", false)?,
        long_field("field2", false)?,
    ])?)?;
    let iw = IndexWriter::new(dir.as_directory(), iwc)?;

    // Segment 0: field1 has two distinct values, so the effective primary is field1
    iw.add_document(&document(vec![("field1", 1, true), ("field2", 10, true)]))?;
    iw.add_document(&document(vec![("field1", 2, true), ("field2", 20, true)]))?;
    iw.commit()?;

    // Segment 1: field1 absent (no FieldInfo), so the effective primary is field2
    iw.add_document(&document(vec![("field2", 30, true)]))?;
    iw.add_document(&document(vec![("field2", 31, true)]))?;
    iw.commit()?;

    // Segment 2: field1 is constant (skipper min == max), so the effective primary is field2
    iw.add_document(&document(vec![("field1", 42, true), ("field2", 40, true)]))?;
    iw.add_document(&document(vec![("field1", 42, true), ("field2", 50, true)]))?;
    iw.commit()?;

    iw.close()?;

    let reader = directory_reader::open(dir.as_directory())?;
    let leaves = (Arc::clone(&reader) as Arc<dyn IndexReader>).leaves()?;
    assert_equals(&3, &leaves.len());

    for (leaf, expected) in leaves.iter().zip(["field1", "field2", "field2"]) {
        assert_field(
            expected,
            &Sort::get_primary_sort_field(&*leaf.leaf_reader()),
        );
    }

    drop(leaves);
    reader.close()?;
    dir.close()?;
    Ok(())
}

/// The reverse attribute of the effective primary sort field is correctly
/// preserved when the initial primary sort field is skipped as a no-op.
fn test_secondary_reverse_attribute_is_preserved() -> Result<()> {
    let sort = vec![
        long_field("field1", false)?, // ascending
        long_field("field2", true)?,  // descending
    ];
    let result = primary_of(Some(sort), 10, |i| {
        vec![("field1", 42, true), ("field2", i, true)]
    })?;
    assert_field("field2", &result);
    Assert::assert_true_msg(
        "secondary sort field should be reversed",
        result.expect("not null").reverse(),
    );
    Ok(())
}
