//! Port of `lucene/core/src/test/org/apache/lucene/search/TestDocValuesRangeIteratorIntoBitSet.java`.
//!
//! Tests the `intoBitSet()` bulk path of `DocValuesRangeIterator` over
//! single-valued numeric doc values, including YES, YES_IF_PRESENT, and MAYBE
//! block states.
//!
//! Lucene 10.6.1 declares most of these methods a second time, with the same
//! body, in `TestSkipBlockRangeIteratorBitSetOperations`: both classes run the
//! one port. The bodies both classes gained with the evaluation of encoded
//! values, and the ones only the other class has
//! (`testSortedNumericGcd...`), are here.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use randomizedtesting::jdk::random::Random;
use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::document::{
    Document, NumericDocValuesField, SortedDocValuesField, SortedNumericDocValuesField,
};
use rucene::error::Result;
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::{
    DocValues, DocValuesIterator, IndexReader, LeafReader, NumericDocValues, SortedDocValues,
    SortedNumericDocValues,
};
use rucene::search::dense_conjunction_bulk_scorer::WINDOW_SIZE;
use rucene::search::index_searcher::IndexSearcher;
use rucene::search::{DocIdSetIterator, DocValuesRangeIterator, TwoPhaseIterator, NO_MORE_DOCS};
use rucene::util::{BytesRef, FixedBitSet};
use rucene_test_framework::util::LuceneTestCase;

use super::test_skip_block_range_iterator_bit_set_operations::{
    assert_two_phase_is_wired_in, into_bit_set_methods, lucene104_config, npe, IntoBitSet,
    DOC_COUNT,
};
use crate::core_search::support::{fixture_class, ftest};
use crate::core_support::{assert_equals, assert_equals_msg, random};

/// `TestDocValuesRangeIteratorIntoBitSet`.
pub fn class_def() -> Arc<Class> {
    let mut methods = into_bit_set_methods();
    methods.extend(encoded_range_methods());
    methods.extend([
        ftest(
            "testOrdinalIntoBitSetMatchesLinearScan",
            test_ordinal_into_bit_set_matches_linear_scan,
        ),
        ftest(
            "testOrdinalTwoPhaseIteratorIsWired",
            test_ordinal_two_phase_iterator_is_wired,
        ),
        ftest(
            "testOrdinalRangeIntoBitSetMatchesPerDocEvaluation",
            test_ordinal_range_into_bit_set_matches_per_doc_evaluation,
        ),
        ftest(
            "testSingletonDelegatesRangeIntoBitSet",
            test_singleton_delegates_range_into_bit_set,
        ),
        ftest("testGcdEncodingOverflow", test_gcd_encoding_overflow),
        ftest(
            "testGcdEncoding64BitOpenBounds",
            test_gcd_encoding_64_bit_open_bounds,
        ),
        ftest(
            "testGcdEncodingLessThan64BitOpenBounds",
            test_gcd_encoding_less_than_64_bit_open_bounds,
        ),
        ftest(
            "testGcdEncodingRangeIntoBitSetRandomized",
            test_gcd_encoding_range_into_bit_set_randomized,
        ),
    ]);
    fixture_class::<IntoBitSet>(
        "org.apache.lucene.search.TestDocValuesRangeIteratorIntoBitSet",
        methods,
    )
}

/// The methods of encoded values both classes declare.
pub fn encoded_range_methods() -> Vec<randomizedtesting::jdk::reflect::Method> {
    vec![
        ftest(
            "testRangeIntoBitSetMatchesPerDocEvaluationWithDeltaEncoding",
            |_: &mut IntoBitSet| {
                assert_range_into_bit_set_matches_per_doc_evaluation(
                    "delta-only encoded range must match decoded evaluation",
                    |doc| DELTA + doc,
                    DELTA + 127,
                    DELTA + 4097,
                )
            },
        ),
        ftest(
            "testRangeIntoBitSetMatchesPerDocEvaluationWithGcdEncoding",
            |_: &mut IntoBitSet| {
                assert_range_into_bit_set_matches_per_doc_evaluation(
                    "gcd encoded range must match decoded evaluation",
                    |doc| doc * 1_000,
                    123_456,
                    4_567_890,
                )
            },
        ),
        ftest(
            "testRangeIntoBitSetMatchesPerDocEvaluationWithGcdAndDeltaEncoding",
            |_: &mut IntoBitSet| {
                assert_range_into_bit_set_matches_per_doc_evaluation(
                    "gcd+delta encoded range must match decoded evaluation",
                    |doc| DELTA + doc * 100,
                    DELTA + 123,
                    DELTA + 456_789,
                )
            },
        ),
        ftest(
            "testRangeIntoBitSetMatchesPerDocEvaluationWhenGcdRangeFallsBetweenValues",
            |_: &mut IntoBitSet| {
                assert_range_into_bit_set_matches_per_doc_evaluation(
                    "gcd encoded gap range must match no docs",
                    |doc| 10 + doc * 5,
                    11,
                    14,
                )
            },
        ),
        ftest(
            "testRangeIntoBitSetMatchesPerDocEvaluationWithOpenLowerBound",
            |_: &mut IntoBitSet| {
                assert_range_into_bit_set_matches_per_doc_evaluation(
                    "open Long.MIN_VALUE lower bound must saturate and match all docs up to the \
                     upper bound",
                    |doc| DELTA + doc,
                    i64::MIN,
                    DELTA + 127,
                )
            },
        ),
        ftest(
            "testRangeIntoBitSetMatchesPerDocEvaluationWithOpenUpperBound",
            |_: &mut IntoBitSet| {
                assert_range_into_bit_set_matches_per_doc_evaluation(
                    "open Long.MAX_VALUE upper bound must saturate and match all docs from the \
                     lower bound",
                    |doc| DELTA + doc * 100,
                    DELTA + 50 * 100,
                    i64::MAX,
                )
            },
        ),
        ftest(
            "testRangeIntoBitSetMatchesPerDocEvaluationWithBothOpenBounds",
            |_: &mut IntoBitSet| {
                assert_range_into_bit_set_matches_per_doc_evaluation(
                    "fully open range must match every doc",
                    |doc| DELTA + doc * 100,
                    i64::MIN,
                    i64::MAX,
                )
            },
        ),
        // Stored values are non-negative (min == delta), but the query lower bound is below delta
        // so (minValue - delta) is negative even though Math.subtractExact succeeds. This exercises
        // the Math.max(0, encodedMin) clamp.
        ftest(
            "testRangeIntoBitSetMatchesPerDocEvaluationWithNegativeEncodedLowerBound",
            |_: &mut IntoBitSet| {
                assert_range_into_bit_set_matches_per_doc_evaluation(
                    "negative encoded lower bound must clamp to 0 and match docs up to the upper \
                     bound",
                    |doc| DELTA + doc,
                    DELTA - 50,
                    DELTA + 100,
                )
            },
        ),
        // The whole query range is below the stored minimum, so encodedMin > encodedMax after the
        // bound transformation and the SIMD path is skipped without iterating.
        ftest(
            "testRangeIntoBitSetMatchesPerDocEvaluationWithRangeBelowStoredValues",
            |_: &mut IntoBitSet| {
                assert_range_into_bit_set_matches_per_doc_evaluation(
                    "query range below stored values must match no docs",
                    |doc| DELTA + doc * 100,
                    DELTA - 1_000,
                    DELTA - 1,
                )
            },
        ),
        ftest(
            "testRangeIntoBitSetMatchesPerDocEvaluationWithRangeAboveStoredValues",
            |_: &mut IntoBitSet| {
                let max = DELTA + (i64::from(DOC_COUNT) - 1) * 100;
                assert_range_into_bit_set_matches_per_doc_evaluation(
                    "query range above stored values must match no docs",
                    |doc| DELTA + doc * 100,
                    max + 1,
                    max + 1_000,
                )
            },
        ),
        ftest(
            "testRangeIntoBitSetMatchesPerDocEvaluationWithFullGcdDeltaRange",
            |_: &mut IntoBitSet| {
                assert_range_into_bit_set_matches_per_doc_evaluation(
                    "full gcd+delta encoded range must match all docs",
                    |doc| DELTA + doc * 100,
                    DELTA,
                    DELTA + (i64::from(DOC_COUNT) - 1) * 100,
                )
            },
        ),
        ftest(
            "testRangeIntoBitSetMatchesPerDocEvaluationWithSingleGcdDeltaValue",
            |_: &mut IntoBitSet| {
                let value = DELTA + 123 * 100;
                assert_range_into_bit_set_matches_per_doc_evaluation(
                    "single gcd+delta encoded value range must match one doc",
                    |doc| DELTA + doc * 100,
                    value,
                    value,
                )
            },
        ),
        ftest(
            "testSortedNumericRangeIntoBitSetVaryingCardinality",
            test_sorted_numeric_range_into_bit_set_varying_cardinality,
        ),
    ]
}

/// The methods only `TestSkipBlockRangeIteratorBitSetOperations` declares.
pub fn sorted_numeric_gcd_methods() -> Vec<randomizedtesting::jdk::reflect::Method> {
    vec![
        // GCD-encoded sorted numeric doc values with fixed cardinality.
        ftest(
            "testSortedNumericGcdEncodedRangeIntoBitSet",
            |_: &mut IntoBitSet| {
                do_test_sorted_numeric_gcd_range_into_bit_set(true, 3, 7, 1_000_000)
            },
        ),
        // Delta-only encoded sorted numeric doc values.
        ftest(
            "testSortedNumericDeltaOnlyRangeIntoBitSet",
            |_: &mut IntoBitSet| {
                do_test_sorted_numeric_gcd_range_into_bit_set(true, 2, 1, 1_700_000_000_000)
            },
        ),
        // GCD-encoded sparse sorted numeric doc values.
        ftest(
            "testSortedNumericGcdEncodedSparseRangeIntoBitSet",
            |_: &mut IntoBitSet| {
                do_test_sorted_numeric_gcd_range_into_bit_set(false, 4, 100, 500_000)
            },
        ),
        // Negative values to exercise saturating shift overflow paths.
        ftest(
            "testSortedNumericGcdNegativeValuesRangeIntoBitSet",
            |_: &mut IntoBitSet| {
                do_test_sorted_numeric_gcd_range_into_bit_set(true, 3, 7, -1_000_000_000)
            },
        ),
        ftest(
            "testSortedNumericGcdVariableCardinalityRangeIntoBitSet",
            test_sorted_numeric_gcd_variable_cardinality_range_into_bit_set,
        ),
        ftest(
            "testSortedNumericGcdBoundsBetweenMultiplesRangeIntoBitSet",
            test_sorted_numeric_gcd_bounds_between_multiples_range_into_bit_set,
        ),
        ftest(
            "testSortedNumericGcdRangeIntoBitSetRandomized",
            test_sorted_numeric_gcd_range_into_bit_set_randomized,
        ),
    ]
}

// ---- Helpers ----

/// The `long delta = 1_000_000L` of the tests above.
const DELTA: i64 = 1_000_000;

/// The scaffold every test repeats: an index of `num_docs` documents, merged to
/// one segment, and `check` over its one leaf.
fn with_index(
    num_docs: i32,
    mut fill: impl FnMut(i32, &mut Document),
    check: impl FnOnce(&dyn LeafReader) -> Result<()>,
) -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let w = IndexWriter::new(dir.as_directory(), lucene104_config()?)?;
    for doc_id in 0..num_docs {
        let mut doc = Document::new();
        fill(doc_id, &mut doc);
        w.add_document(&doc)?;
    }
    w.force_merge(1)?;
    w.close()?;

    let reader = directory_reader::open(dir.as_directory())?;
    let leaves = (Arc::clone(&reader) as Arc<dyn IndexReader>).leaves()?;
    Assert::assert_equals(1, leaves.len());
    let checked = check(&*leaves[0].leaf_reader());
    drop(leaves);
    reader.close()?;
    checked?;
    dir.close()
}

fn numeric(leaf: &dyn LeafReader, field: &str) -> Result<Box<dyn NumericDocValues>> {
    Ok(leaf.get_numeric_doc_values(field)?.unwrap_or_else(npe))
}

fn sorted_numeric(leaf: &dyn LeafReader, field: &str) -> Result<Box<dyn SortedNumericDocValues>> {
    Ok(leaf
        .get_sorted_numeric_doc_values(field)?
        .unwrap_or_else(npe))
}

fn sorted(leaf: &dyn LeafReader, field: &str) -> Result<Box<dyn SortedDocValues>> {
    Ok(leaf.get_sorted_doc_values(field)?.unwrap_or_else(npe))
}

/// The bits `getNumericDocValues(field).rangeIntoBitSet(0, numDocs, min, max, bits, 0)` sets.
fn numeric_range(
    leaf: &dyn LeafReader,
    field: &str,
    num_docs: i32,
    min: i64,
    max: i64,
) -> Result<FixedBitSet> {
    let mut bits = FixedBitSet::new(num_docs as usize);
    numeric(leaf, field)?.range_into_bit_set(0, num_docs, min, max, &mut bits, 0)?;
    Ok(bits)
}

/// The bits `getSortedNumericDocValues(field).rangeIntoBitSet(0, numDocs, min, max, bits, 0)` sets.
fn sorted_numeric_range(
    leaf: &dyn LeafReader,
    field: &str,
    num_docs: i32,
    min: i64,
    max: i64,
) -> Result<FixedBitSet> {
    let mut bits = FixedBitSet::new(num_docs as usize);
    sorted_numeric(leaf, field)?.range_into_bit_set(0, num_docs, min, max, &mut bits, 0)?;
    Ok(bits)
}

/// The documents of `sn` with a value in the range, evaluated one by one.
fn expected_sorted_numeric(
    leaf: &dyn LeafReader,
    num_docs: i32,
    query_min: i64,
    query_max: i64,
) -> Result<FixedBitSet> {
    let mut expected = FixedBitSet::new(num_docs as usize);
    let mut values = sorted_numeric(leaf, "sn")?;
    for doc_id in 0..num_docs {
        if values.advance_exact(doc_id)? {
            for _ in 0..values.doc_value_count()? {
                let value = values.next_value()?;
                if value >= query_min {
                    if value <= query_max {
                        expected.set(doc_id as usize);
                    }
                    break;
                }
            }
        }
    }
    Ok(expected)
}

/// `FixedBitSet` with the given bits.
fn bits(num_docs: i32, set: impl IntoIterator<Item = i32>) -> FixedBitSet {
    let mut bits = FixedBitSet::new(num_docs as usize);
    for doc in set {
        bits.set(doc as usize);
    }
    bits
}

/// `assertRangeIntoBitSetMatchesPerDocEvaluation(String, long[], long, long)`,
/// over `rangeValues(DOC_COUNT, value)`.
fn assert_range_into_bit_set_matches_per_doc_evaluation(
    message: &str,
    value: impl Fn(i64) -> i64,
    range_min: i64,
    range_max: i64,
) -> Result<()> {
    with_index(
        DOC_COUNT,
        |i, doc| {
            doc.add(NumericDocValuesField::indexed_field(
                "val",
                value(i64::from(i)),
            ));
        },
        |leaf| {
            let mut expected = FixedBitSet::new(DOC_COUNT as usize);
            let mut slow_dv = numeric(leaf, "val")?;
            for d in 0..DOC_COUNT {
                if slow_dv.advance_exact(d)? {
                    let value = slow_dv.long_value()?;
                    if value >= range_min && value <= range_max {
                        expected.set(d as usize);
                    }
                }
            }
            let actual = numeric_range(leaf, "val", DOC_COUNT, range_min, range_max)?;
            assert_equals_msg(Some(message), &expected, &actual);
            Ok(())
        },
    )
}

/// `testSortedNumericRangeIntoBitSetVaryingCardinality`.
fn test_sorted_numeric_range_into_bit_set_varying_cardinality(_f: &mut IntoBitSet) -> Result<()> {
    let num_docs = 4096 * 2;
    for cardinality in [2, 3, 4, 5, 7, 8] {
        with_index(
            num_docs,
            |doc_id, doc| {
                let first_value = (i64::from(doc_id) * 13) % 100;
                for i in 0..cardinality {
                    doc.add(SortedNumericDocValuesField::indexed_field(
                        "sn",
                        first_value + i * 3,
                    ));
                }
            },
            |leaf| {
                let expected = expected_sorted_numeric(leaf, num_docs, 20, 40)?;
                let actual = sorted_numeric_range(leaf, "sn", num_docs, 20, 40)?;
                assert_equals(&expected, &actual);
                Ok(())
            },
        )?;
    }
    Ok(())
}

// ---- TestSkipBlockRangeIteratorBitSetOperations ----

/// `private void doTestSortedNumericGcdRangeIntoBitSet(boolean, int, long, long)`.
fn do_test_sorted_numeric_gcd_range_into_bit_set(
    dense: bool,
    cardinality: i64,
    gcd: i64,
    offset: i64,
) -> Result<()> {
    let num_docs = 4096 * 2;
    with_index(
        num_docs,
        |doc_id, doc| {
            if dense || doc_id % 3 != 0 {
                let base = ((i64::from(doc_id) * 13) % 100) * gcd + offset;
                for i in 0..cardinality {
                    doc.add(SortedNumericDocValuesField::indexed_field(
                        "sn",
                        base + i * gcd,
                    ));
                }
            }
        },
        |leaf| {
            let query_min = 20 * gcd + offset;
            let query_max = 40 * gcd + offset;
            let expected = expected_sorted_numeric(leaf, num_docs, query_min, query_max)?;
            let actual = sorted_numeric_range(leaf, "sn", num_docs, query_min, query_max)?;
            assert_equals_msg(
                Some(&format!(
                    "GCD sorted numeric (dense={dense}, card={cardinality}, gcd={gcd}, offset={offset})"
                )),
                &expected,
                &actual,
            );
            Ok(())
        },
    )
}

/// `testSortedNumericGcdVariableCardinalityRangeIntoBitSet`: the per-doc
/// fallback loop (`rawValues != null`, `denseFixedCardinality == -1`) rather
/// than the fixed-cardinality fast path.
fn test_sorted_numeric_gcd_variable_cardinality_range_into_bit_set(
    _f: &mut IntoBitSet,
) -> Result<()> {
    let num_docs = 4096 * 2;
    let (gcd, offset) = (100, 500_000);
    with_index(
        num_docs,
        |doc_id, doc| {
            let base = ((i64::from(doc_id) * 13) % 100) * gcd + offset;
            for i in 0..i64::from(doc_id % 3) + 1 {
                doc.add(SortedNumericDocValuesField::indexed_field(
                    "sn",
                    base + i * gcd,
                ));
            }
        },
        |leaf| {
            let query_min = 20 * gcd + offset;
            let query_max = 40 * gcd + offset;
            let expected = expected_sorted_numeric(leaf, num_docs, query_min, query_max)?;
            let actual = sorted_numeric_range(leaf, "sn", num_docs, query_min, query_max)?;
            assert_equals_msg(
                Some("GCD sorted numeric variable cardinality"),
                &expected,
                &actual,
            );
            Ok(())
        },
    )
}

/// `testSortedNumericGcdBoundsBetweenMultiplesRangeIntoBitSet`: query bounds
/// that fall between GCD multiples take the `transformGcdBounds` null
/// early-exit (no raw value can match).
fn test_sorted_numeric_gcd_bounds_between_multiples_range_into_bit_set(
    _f: &mut IntoBitSet,
) -> Result<()> {
    let num_docs = 4096 * 2;
    let (gcd, offset) = (1000, 500_000);
    with_index(
        num_docs,
        |doc_id, doc| {
            let base = ((i64::from(doc_id) * 13) % 100) * gcd + offset;
            for i in 0..3 {
                doc.add(SortedNumericDocValuesField::indexed_field(
                    "sn",
                    base + i * gcd,
                ));
            }
        },
        |leaf| {
            let query_min = 20 * gcd + offset + 1;
            let query_max = 21 * gcd + offset - 1;
            let actual = sorted_numeric_range(leaf, "sn", num_docs, query_min, query_max)?;
            assert_equals_msg(
                Some("GCD bounds between multiples should match zero docs"),
                &0,
                &(actual.cardinality() as i32),
            );
            Ok(())
        },
    )
}

/// `testSortedNumericGcdRangeIntoBitSetRandomized`.
fn test_sorted_numeric_gcd_range_into_bit_set_randomized(_f: &mut IntoBitSet) -> Result<()> {
    let rng = random();
    for _iter in 0..10 {
        let dense = rng.next_boolean();
        let variable_cardinality = rng.next_boolean();
        let cardinality = rng.next_int_range(1, 6);
        let gcd = rng.next_long_range(2, 1000);
        let offset = rng.next_long_range(0, 1_000_000_000);
        let num_docs = rng.next_int_range(4096, 4096 * 3);
        with_index(
            num_docs,
            |doc_id, doc| {
                if dense || doc_id % 3 != 0 {
                    let base = rng.next_long_range(0, 100) * gcd + offset;
                    let doc_cardinality = if variable_cardinality {
                        rng.next_int_range(1, 6)
                    } else {
                        cardinality
                    };
                    for i in 0..i64::from(doc_cardinality) {
                        doc.add(SortedNumericDocValuesField::indexed_field(
                            "sn",
                            base + i * gcd,
                        ));
                    }
                }
            },
            |leaf| {
                let mut query_min = rng.next_long_range(0, 50) * gcd + offset;
                let mut query_max = rng.next_long_range(50, 100) * gcd + offset;
                if rng.next_boolean() {
                    query_min += rng.next_long_range(1, gcd);
                    query_max -= rng.next_long_range(1, gcd);
                }
                let expected = expected_sorted_numeric(leaf, num_docs, query_min, query_max)?;
                let actual = sorted_numeric_range(leaf, "sn", num_docs, query_min, query_max)?;
                assert_equals_msg(
                    Some(&format!(
                        "GCD sorted numeric randomized (dense={dense}, card={cardinality}, gcd={gcd}, offset={offset})"
                    )),
                    &expected,
                    &actual,
                );
                Ok(())
            },
        )?;
    }
    Ok(())
}

// ---- TestDocValuesRangeIteratorIntoBitSet ----

/// `testOrdinalIntoBitSetMatchesLinearScan`: a dense field with values
/// repeating every 100 docs, queried over an ordinal range.
fn test_ordinal_into_bit_set_matches_linear_scan(_f: &mut IntoBitSet) -> Result<()> {
    with_index(DOC_COUNT, add_ordinal, |leaf| {
        let window = leaf.max_doc().min(WINDOW_SIZE);

        // Linear scan reference
        let mut expected = FixedBitSet::new(WINDOW_SIZE as usize);
        let mut ref_values = sorted(leaf, "ord")?;
        for d in 0..window {
            if ref_values.advance_exact(d)? && (20..=40).contains(&ref_values.ord_value()?) {
                expected.set(d as usize);
            }
        }

        let skipper = leaf.get_doc_values_skipper("ord")?;
        let dv = sorted(leaf, "ord")?;
        Assert::assert_true_msg("Field must have a skip index", skipper.is_some());
        let mut iter = DocValuesRangeIterator::for_ordinal_range(dv, skipper, 20, 40);
        iter.approximation().next_doc()?;
        let mut actual = FixedBitSet::new(WINDOW_SIZE as usize);
        iter.into_bit_set(window, &mut actual, 0)?;
        assert_equals_msg(
            Some("Ordinal intoBitSet must match linear scan"),
            &expected.cardinality(),
            &actual.cardinality(),
        );
        assert_equals_msg(
            Some("No bits should differ for ordinal range"),
            &expected,
            &actual,
        );
        Ok(())
    })
}

/// `SortedDocValuesField.indexedField("ord", String.format("%03d", i % 100))`.
fn add_ordinal(i: i32, doc: &mut Document) {
    doc.add(SortedDocValuesField::indexed_field(
        "ord",
        BytesRef::from_char_sequence(&format!("{:03}", i % 100)),
    ));
}

/// `testOrdinalTwoPhaseIteratorIsWired`.
fn test_ordinal_two_phase_iterator_is_wired(_f: &mut IntoBitSet) -> Result<()> {
    let ord_dir = LuceneTestCase::new_directory();
    let w = IndexWriter::new(ord_dir.as_directory(), lucene104_config()?)?;
    for i in 0..10000 {
        let mut doc = Document::new();
        add_ordinal(i, &mut doc);
        w.add_document(&doc)?;
    }
    w.force_merge(1)?;
    w.close()?;

    let ord_reader = directory_reader::open(ord_dir.as_directory())?;
    let q = SortedDocValuesField::new_slow_range_query(
        "ord",
        Some(BytesRef::from_char_sequence("020")),
        Some(BytesRef::from_char_sequence("040")),
        true,
        true,
    );
    let searcher = IndexSearcher::new(Arc::clone(&ord_reader) as Arc<dyn IndexReader>)?;
    assert_two_phase_is_wired_in(
        &ord_reader,
        &searcher,
        &q,
        "Ordinal range query on single-valued field with skip index must use a \
         DocValuesRangeIterator",
    )?;
    drop(searcher);
    ord_reader.close()?;
    ord_dir.close()
}

/// `testOrdinalRangeIntoBitSetMatchesPerDocEvaluation`: ordinalRangeIntoBitSet
/// (bulk/fast path) produces the exact same results as per-doc evaluation
/// (slow path) across random data.
fn test_ordinal_range_into_bit_set_matches_per_doc_evaluation(_f: &mut IntoBitSet) -> Result<()> {
    let rng = random();
    for _iter in 0..10 {
        let num_docs = rng.next_int_range(4096, 4096 * 5);
        let num_unique = rng.next_int_range(10, 500);
        // Random range selectivity in terms of ordinals
        let min_ord = rng.next_int_range(0, num_unique / 2);
        let max_ord = min_ord + rng.next_int_range(1, num_unique / 2);
        with_index(
            num_docs,
            |i, doc| {
                doc.add(SortedDocValuesField::indexed_field(
                    "val",
                    BytesRef::from_char_sequence(&format!("{:05}", i % num_unique)),
                ));
            },
            |leaf| {
                // Slow path: per-doc evaluation via advanceExact + ordValue
                let mut expected = FixedBitSet::new(num_docs as usize);
                let mut slow_dv = sorted(leaf, "val")?;
                for d in 0..num_docs {
                    if slow_dv.advance_exact(d)?
                        && (min_ord..=max_ord).contains(&slow_dv.ord_value()?)
                    {
                        expected.set(d as usize);
                    }
                }
                // Fast path: ordinalRangeIntoBitSet
                let mut actual = FixedBitSet::new(num_docs as usize);
                sorted(leaf, "val")?.ordinal_range_into_bit_set(
                    0,
                    num_docs,
                    i64::from(min_ord),
                    i64::from(max_ord),
                    &mut actual,
                    0,
                )?;
                assert_equals_msg(
                    Some(&format!(
                        "ordinalRangeIntoBitSet must match per-doc evaluation (numDocs={num_docs}, \
                         numUnique={num_unique}, range=[{min_ord},{max_ord}])"
                    )),
                    &expected,
                    &actual,
                );
                Ok(())
            },
        )?;
    }
    Ok(())
}

/// The anonymous `NumericDocValues` of `testSingletonDelegatesRangeIntoBitSet`,
/// whose value is its document.
struct SpyNumericDocValues {
    doc: i32,
    delegated: Arc<AtomicBool>,
}

const SPY_MAX_DOC: i32 = 100;

impl DocIdSetIterator for SpyNumericDocValues {
    fn doc_id(&self) -> i32 {
        self.doc
    }
    fn next_doc(&mut self) -> Result<i32> {
        self.advance(self.doc + 1)
    }
    fn advance(&mut self, target: i32) -> Result<i32> {
        self.doc = target;
        Ok(if target < SPY_MAX_DOC {
            target
        } else {
            NO_MORE_DOCS
        })
    }
    fn cost(&self) -> i64 {
        i64::from(SPY_MAX_DOC)
    }
}

impl DocValuesIterator for SpyNumericDocValues {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.doc = target;
        Ok(true)
    }
}

impl NumericDocValues for SpyNumericDocValues {
    fn long_value(&self) -> Result<i64> {
        Ok(i64::from(self.doc))
    }
    fn range_into_bit_set(
        &mut self,
        from_doc: i32,
        to_doc: i32,
        min_value: i64,
        max_value: i64,
        bit_set: &mut FixedBitSet,
        offset: i32,
    ) -> Result<()> {
        self.delegated.store(true, Ordering::SeqCst);
        // `super.rangeIntoBitSet(...)`.
        for doc in from_doc..to_doc {
            if self.advance_exact(doc)? && (min_value..=max_value).contains(&self.long_value()?) {
                bit_set.set((doc - offset) as usize);
            }
        }
        Ok(())
    }
}

/// `testSingletonDelegatesRangeIntoBitSet`.
fn test_singleton_delegates_range_into_bit_set(_f: &mut IntoBitSet) -> Result<()> {
    let delegated = Arc::new(AtomicBool::new(false));
    let mut singleton = DocValues::singleton_numeric(Box::new(SpyNumericDocValues {
        doc: -1,
        delegated: Arc::clone(&delegated),
    }))?;
    let mut bit_set = FixedBitSet::new(SPY_MAX_DOC as usize);
    singleton.range_into_bit_set(0, SPY_MAX_DOC, 20, 40, &mut bit_set, 0)?;
    Assert::assert_true_msg(
        "Expected delegation to NumericDocValues.rangeIntoBitSet",
        delegated.load(Ordering::SeqCst),
    );
    Assert::assert_true_msg("Expected some bits set", bit_set.cardinality() > 0);
    Ok(())
}

/// `writeGcdEncoding64BitIndex(Directory, int)`: one document of it.
fn gcd_encoding_64_bit_document(doc_id: i32, doc: &mut Document) {
    let value = match doc_id {
        0 => i64::MIN,
        1 => i64::MAX,
        2 => -1,
        3 => 0,
        4 => 1,
        _ => i64::from(doc_id),
    };
    let second = 1000 + i64::from(doc_id);
    doc.add(NumericDocValuesField::new("numeric", value));
    doc.add(SortedNumericDocValuesField::new("sorted_numeric", value));
    doc.add(SortedNumericDocValuesField::new("sorted_numeric", second));
    if doc_id % 2 == 0 {
        for value in [value, second] {
            doc.add(SortedNumericDocValuesField::new(
                "sparse_sorted_numeric",
                value,
            ));
        }
    }
}

/// `testGcdEncodingOverflow`.
fn test_gcd_encoding_overflow(_f: &mut IntoBitSet) -> Result<()> {
    let num_docs = 300;
    with_index(num_docs, gcd_encoding_64_bit_document, |leaf| {
        assert_equals(
            &bits(num_docs, 2..5),
            &numeric_range(leaf, "numeric", num_docs, -1, 1)?,
        );
        assert_equals(
            &bits(num_docs, 2..5),
            &sorted_numeric_range(leaf, "sorted_numeric", num_docs, -1, 1)?,
        );
        assert_equals(
            &bits(num_docs, [2, 4]),
            &sorted_numeric_range(leaf, "sparse_sorted_numeric", num_docs, -1, 1)?,
        );
        Ok(())
    })
}

/// `testGcdEncoding64BitOpenBounds`: bitsPerValue = 64.
fn test_gcd_encoding_64_bit_open_bounds(_f: &mut IntoBitSet) -> Result<()> {
    let num_docs = 300;
    with_index(num_docs, gcd_encoding_64_bit_document, |leaf| {
        // open low Bounds
        let open_lower = bits(num_docs, [0, 2]);
        assert_equals(
            &open_lower,
            &numeric_range(leaf, "numeric", num_docs, i64::MIN, -1)?,
        );
        for field in ["sorted_numeric", "sparse_sorted_numeric"] {
            assert_equals(
                &open_lower,
                &sorted_numeric_range(leaf, field, num_docs, i64::MIN, -1)?,
            );
        }

        // open upper Bounds
        assert_equals(
            &bits(num_docs, [1].into_iter().chain(3..num_docs)),
            &numeric_range(leaf, "numeric", num_docs, 0, i64::MAX)?,
        );
        assert_equals(
            &bits(num_docs, 0..num_docs),
            &sorted_numeric_range(leaf, "sorted_numeric", num_docs, 0, i64::MAX)?,
        );
        assert_equals(
            &bits(num_docs, (0..num_docs).step_by(2)),
            &sorted_numeric_range(leaf, "sparse_sorted_numeric", num_docs, 0, i64::MAX)?,
        );
        Ok(())
    })
}

/// `testGcdEncodingLessThan64BitOpenBounds`: bitsPerValue < 64.
fn test_gcd_encoding_less_than_64_bit_open_bounds(_f: &mut IntoBitSet) -> Result<()> {
    let num_docs = 10;
    with_index(
        num_docs,
        |doc_id, doc| {
            let positive = 2 + i64::from(doc_id) * 2;
            let negative = -20 + i64::from(doc_id) * 2;
            doc.add(NumericDocValuesField::new("positive", positive));
            doc.add(NumericDocValuesField::new("negative", negative));
            if doc_id % 2 == 0 {
                for (field, value) in [
                    ("sparse_positive", positive),
                    ("sparse_positive", positive + 2),
                    ("sparse_negative", negative),
                    ("sparse_negative", negative + 2),
                ] {
                    doc.add(SortedNumericDocValuesField::new(field, value));
                }
            }
        },
        |leaf| {
            assert_equals(
                &bits(num_docs, 0..3),
                &numeric_range(leaf, "positive", num_docs, i64::MIN, 6)?,
            );
            assert_equals(
                &bits(num_docs, 7..10),
                &numeric_range(leaf, "negative", num_docs, -6, i64::MAX)?,
            );
            assert_equals(
                &bits(num_docs, []),
                &sorted_numeric_range(leaf, "sparse_positive", num_docs, i64::MIN, i64::MIN + 500)?,
            );
            assert_equals(
                &bits(num_docs, [0, 2, 4]),
                &sorted_numeric_range(leaf, "sparse_positive", num_docs, i64::MIN, 10)?,
            );
            assert_equals(
                &bits(num_docs, [6, 8]),
                &sorted_numeric_range(leaf, "sparse_negative", num_docs, -8, i64::MAX)?,
            );
            Ok(())
        },
    )
}

/// `testGcdEncodingRangeIntoBitSetRandomized`.
fn test_gcd_encoding_range_into_bit_set_randomized(_f: &mut IntoBitSet) -> Result<()> {
    let num_docs = 512 + random().next_int_bound(10000);
    for dense in [true, false] {
        for value_count in [1, 2] {
            for include_extremes in [false, true] {
                do_test_gcd_encoding_range_into_bit_set_randomized(
                    num_docs,
                    dense,
                    value_count,
                    include_extremes,
                )?;
            }
        }
    }
    Ok(())
}

/// `private void doTestGcdEncodingRangeIntoBitSetRandomized(int, boolean, int, boolean)`.
fn do_test_gcd_encoding_range_into_bit_set_randomized(
    num_docs: i32,
    dense: bool,
    value_count: usize,
    include_extremes: bool,
) -> Result<()> {
    let gcd = random().next_long_range(2, 1000);
    let delta = random().next_long_range(-1_000_000_000, 1_000_000_000);
    let extremes = [i64::MIN, i64::MIN + 1, -1, 0, 1, i64::MAX - 1, i64::MAX];
    // The values of each document; none for a document without the fields.
    let mut indexed_values: Vec<Vec<i64>> = Vec::new();
    for _ in 0..num_docs {
        let mut values = Vec::new();
        if dense || random().next_boolean() {
            for _ in 0..value_count {
                let mut value = delta + gcd * i64::from(random().next_int_bound(10_000));
                if include_extremes && random().next_boolean() {
                    value = extremes[random().next_int_bound(extremes.len() as i32) as usize];
                }
                values.push(value);
            }
        }
        indexed_values.push(values);
    }
    let fill = |doc_id: i32, doc: &mut Document| {
        for (i, &value) in indexed_values[doc_id as usize].iter().enumerate() {
            doc.add(SortedNumericDocValuesField::indexed_field(
                "sorted_numeric",
                value,
            ));
            if i == 0 {
                doc.add(NumericDocValuesField::indexed_field("numeric", value));
            }
        }
    };
    with_index(num_docs, fill, |leaf| {
        let mut ranges = vec![
            (i64::MIN, i64::MIN),
            (i64::MAX, i64::MAX),
            (i64::MIN, i64::MIN + 1),
            (i64::MAX - 1, i64::MAX),
            (i64::MIN, -1),
            (1, i64::MAX),
            (i64::MIN, i64::MAX),
            (-1, 1),
        ];
        for _query in 0..30 + random().next_int_bound(20) {
            let a = delta + random().next_long_bound(10000 * gcd);
            let b = a + i64::from(random().next_int_bound(10000));
            ranges.push((a.min(b), a.max(b)));
        }
        for (min, max) in ranges {
            let from_doc = random().next_int_bound(num_docs - 5);
            let to_doc = random().next_int_range(from_doc + 1, num_docs);
            for field in ["numeric", "sorted_numeric"] {
                let mut expected = FixedBitSet::new((to_doc - from_doc) as usize);
                for doc in from_doc..to_doc {
                    let values = &indexed_values[doc as usize];
                    let count = if field == "numeric" {
                        values.len().min(1)
                    } else {
                        values.len()
                    };
                    if values[..count].iter().any(|v| (min..=max).contains(v)) {
                        expected.set((doc - from_doc) as usize);
                    }
                }
                let mut actual = FixedBitSet::new((to_doc - from_doc) as usize);
                if field == "numeric" {
                    numeric(leaf, field)?.range_into_bit_set(
                        from_doc,
                        to_doc,
                        min,
                        max,
                        &mut actual,
                        from_doc,
                    )?;
                } else {
                    sorted_numeric(leaf, field)?.range_into_bit_set(
                        from_doc,
                        to_doc,
                        min,
                        max,
                        &mut actual,
                        from_doc,
                    )?;
                }
                assert_equals(&expected, &actual);
            }
        }
        Ok(())
    })
}
