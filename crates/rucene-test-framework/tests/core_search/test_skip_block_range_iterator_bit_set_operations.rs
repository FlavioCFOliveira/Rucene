//! Port of `lucene/core/src/test/org/apache/lucene/search/TestSkipBlockRangeIteratorBitSetOperations.java`.
//!
//! Tests the `intoBitSet()` and `applyMask()` bulk paths of `DocValuesRangeIterator` over single-valued
//! numeric doc values, including YES, YES_IF_PRESENT, and MAYBE block states.
//!
//! `TestSkipBlockRangeIteratorBitSetOperations extends BaseDocValuesSkipperTests`,
//! whose helpers are `base_doc_values_skipper_tests`.

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::codecs::lucene104::codec::Lucene104Codec;
use rucene::document::doc_values_queries::OrdinalRangeIteratorSupplier;
use rucene::document::{Document, NumericDocValuesField, SortedNumericDocValuesField};
use rucene::error::Result;
use rucene::index::directory_reader::{self, DirectoryReader};
use rucene::index::doc_values::DocValues;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::{
    DocValuesIterator, IndexReader, LeafReaderContext, NumericDocValues, SortedNumericDocValues,
};
use rucene::search::constant_score_scorer_supplier::{
    ConstantScoreScorerSupplier, SingleIteratorSupplier,
};
use rucene::search::dense_conjunction_bulk_scorer::WINDOW_SIZE;
use rucene::search::index_searcher::IndexSearcher;
use rucene::search::two_phase_iterator::ScorerIterator;
use rucene::search::{
    BooleanQueryBuilder, DocIdSetIterator, DocValuesRangeIterator, Occur, Query, ScoreMode,
    TwoPhaseIterator, TwoPhaseIteratorAsDocIdSetIterator, NO_MORE_DOCS,
};
use rucene::store::Directory;
use rucene::util::bit_set::BitSet;
use rucene::util::FixedBitSet;
use rucene_test_framework::util::lucene_test_case::{Nightly, TestDirectory};
use rucene_test_framework::util::LuceneTestCase;

use crate::core_search::base_doc_values_skipper_tests::{doc_values, doc_values_skipper};
use crate::core_search::support::{fixture_class, ftest, set_up, tear_down};
use crate::core_search::test_doc_values_range_iterator_into_bit_set::{
    encoded_range_methods, sorted_numeric_gcd_methods,
};
use crate::core_support::{assert_equals, assert_equals_msg, random};

// Use enough docs to span at least 4 skip blocks (default skip block size = 4096 docs).
pub(super) const DOC_COUNT: i32 = 4096 * 4;

/// The instance of `TestSkipBlockRangeIteratorBitSetOperations`.
#[derive(Default)]
pub struct IntoBitSet {
    dir: Option<TestDirectory>,
    reader: Option<Arc<dyn DirectoryReader>>,
    searcher: Option<IndexSearcher>,
    values: Vec<i64>,
}

impl IntoBitSet {
    fn reader(&self) -> &Arc<dyn DirectoryReader> {
        self.reader.as_ref().expect("setUp ran")
    }

    fn searcher(&self) -> &IndexSearcher {
        self.searcher.as_ref().expect("setUp ran")
    }
}

/// `TestSkipBlockRangeIteratorBitSetOperations`.
pub fn class_def() -> Arc<Class> {
    // The methods of 10.6.1 over encoded values.
    let mut methods = encoded_range_methods();
    methods.extend(sorted_numeric_gcd_methods());
    methods.extend(vec![
        set_up(into_bit_set_set_up),
        tear_down(into_bit_set_tear_down),
        ftest(
            "testTwoPhaseIteratorIsWired",
            test_two_phase_iterator_is_wired,
        ),
        ftest(
            "testMultiValuedTwoPhaseIteratorIsWired",
            test_multi_valued_two_phase_iterator_is_wired,
        ),
        ftest(
            "testSingleFieldRangeCorrectness",
            test_single_field_range_correctness,
        ),
        ftest(
            "testMultiFieldRangeCorrectness",
            test_multi_field_range_correctness,
        ),
        ftest("testResultsAreRepeatable", test_results_are_repeatable),
        ftest(
            "testSingleFieldWithRestrictiveSecondClause",
            test_single_field_with_restrictive_second_clause,
        ),
        ftest(
            "testIntoBitSetAdvancesWhenUpToIsBlockBoundary",
            test_into_bit_set_advances_when_up_to_is_block_boundary,
        ),
        ftest(
            "testIntoBitSetMatchesLinearScan",
            test_into_bit_set_matches_linear_scan,
        ),
        ftest(
            "testIntoBitSetMatchesLinearScanHuge",
            test_into_bit_set_matches_linear_scan_huge,
        )
        .annotate(Nightly),
        ftest(
            "testIntoBitSetAllMatchRange",
            test_into_bit_set_all_match_range,
        ),
        ftest(
            "testIntoBitSetAllMatchRangeHuge",
            test_into_bit_set_all_match_range_huge,
        )
        .annotate(Nightly),
        ftest(
            "testIntoBitSetNoMatchRange",
            test_into_bit_set_no_match_range,
        ),
        ftest(
            "testIntoBitSetNoMatchRangeHuge",
            test_into_bit_set_no_match_range_huge,
        )
        .annotate(Nightly),
        ftest("testIntoBitSetSparseField", test_into_bit_set_sparse_field),
        ftest(
            "testIntoBitSetSparseFieldHuge",
            test_into_bit_set_sparse_field_huge,
        )
        .annotate(Nightly),
        ftest("testIterationCorrectness", test_iteration_correctness),
        ftest(
            "testIterationCorrectnessHuge",
            test_iteration_correctness_huge,
        )
        .annotate(Nightly),
        ftest(
            "testAllBlockTypesWithFakeSkipper",
            test_all_block_types_with_fake_skipper,
        ),
        ftest(
            "testRangeIntoBitSetMatchesPerDocEvaluation",
            test_range_into_bit_set_matches_per_doc_evaluation,
        ),
        ftest(
            "testSortedNumericRangeIntoBitSetDenseFixedCardinality",
            test_sorted_numeric_range_into_bit_set_dense_fixed_cardinality,
        ),
        ftest(
            "testSortedNumericRangeIntoBitSetDenseVariableCardinality",
            test_sorted_numeric_range_into_bit_set_dense_variable_cardinality,
        ),
        ftest(
            "testSortedNumericRangeIntoBitSetSparseFixedCardinality",
            test_sorted_numeric_range_into_bit_set_sparse_fixed_cardinality,
        ),
        ftest(
            "testSortedNumericRangeIntoBitSetSparseVariableCardinality",
            test_sorted_numeric_range_into_bit_set_sparse_variable_cardinality,
        ),
        ftest(
            "testApplyMaskWithFullCandidateSetMatchesIntoBitSet",
            test_apply_mask_with_full_candidate_set_matches_into_bit_set,
        ),
        ftest(
            "testApplyMaskNeverSetsBitsOutsideInitialCandidates",
            test_apply_mask_never_sets_bits_outside_initial_candidates,
        ),
        ftest(
            "testApplyMaskMatchesLinearScanRestrictedToCandidates",
            test_apply_mask_matches_linear_scan_restricted_to_candidates,
        ),
        ftest(
            "testApplyMaskLeavesYesBlockCandidatesSet",
            test_apply_mask_leaves_yes_block_candidates_set,
        ),
        ftest(
            "testApplyMaskClearsAbsentCandidatesInYesIfPresentBlock",
            test_apply_mask_clears_absent_candidates_in_yes_if_present_block,
        ),
        ftest(
            "testApplyMaskConfirmsIndividualCandidatesInMaybeBlock",
            test_apply_mask_confirms_individual_candidates_in_maybe_block,
        ),
        ftest(
            "testApplyMaskTouchesNoDocValuesWhenNoCandidates",
            test_apply_mask_touches_no_doc_values_when_no_candidates,
        ),
        ftest(
            "testApplyMaskAdvancesApproximationToUpTo",
            test_apply_mask_advances_approximation_to_up_to,
        ),
        ftest(
            "testApplyMaskClearsLeadingNoGap",
            test_apply_mask_clears_leading_no_gap,
        ),
        ftest(
            "testApplyMaskWhenApproximationStartsAtOrPastUpTo",
            test_apply_mask_when_approximation_starts_at_or_past_up_to,
        ),
        ftest(
            "testApplyMaskMaybeBlockUsesVectorizedPath",
            test_apply_mask_maybe_block_uses_vectorized_path,
        ),
        ftest(
            "testApplyMaskMatchesPerDocEvaluationOnRealIndex",
            test_apply_mask_matches_per_doc_evaluation_on_real_index,
        ),
        ftest(
            "testSingletonDelegatesRangeIntoBitSet",
            test_singleton_delegates_range_into_bit_set,
        ),
    ]);
    fixture_class::<IntoBitSet>(
        "org.apache.lucene.search.TestSkipBlockRangeIteratorBitSetOperations",
        methods,
    )
}

/// The methods `TestDocValuesRangeIteratorIntoBitSet` declares with the same
/// body, `setUp` and `tearDown` included.
pub(super) fn into_bit_set_methods() -> Vec<randomizedtesting::jdk::reflect::Method> {
    vec![
        set_up(into_bit_set_set_up),
        tear_down(into_bit_set_tear_down),
        ftest(
            "testTwoPhaseIteratorIsWired",
            test_two_phase_iterator_is_wired,
        ),
        ftest(
            "testMultiValuedTwoPhaseIteratorIsWired",
            test_multi_valued_two_phase_iterator_is_wired,
        ),
        ftest(
            "testSingleFieldRangeCorrectness",
            test_single_field_range_correctness,
        ),
        ftest(
            "testMultiFieldRangeCorrectness",
            test_multi_field_range_correctness,
        ),
        ftest("testResultsAreRepeatable", test_results_are_repeatable),
        ftest(
            "testSingleFieldWithRestrictiveSecondClause",
            test_single_field_with_restrictive_second_clause,
        ),
        ftest(
            "testIntoBitSetAdvancesWhenUpToIsBlockBoundary",
            test_into_bit_set_advances_when_up_to_is_block_boundary,
        ),
        ftest(
            "testIntoBitSetMatchesLinearScan",
            test_into_bit_set_matches_linear_scan,
        ),
        ftest(
            "testIntoBitSetMatchesLinearScanHuge",
            test_into_bit_set_matches_linear_scan_huge,
        )
        .annotate(Nightly),
        ftest(
            "testIntoBitSetAllMatchRange",
            test_into_bit_set_all_match_range,
        ),
        ftest(
            "testIntoBitSetAllMatchRangeHuge",
            test_into_bit_set_all_match_range_huge,
        )
        .annotate(Nightly),
        ftest(
            "testIntoBitSetNoMatchRange",
            test_into_bit_set_no_match_range,
        ),
        ftest(
            "testIntoBitSetNoMatchRangeHuge",
            test_into_bit_set_no_match_range_huge,
        )
        .annotate(Nightly),
        ftest("testIntoBitSetSparseField", test_into_bit_set_sparse_field),
        ftest(
            "testIntoBitSetSparseFieldHuge",
            test_into_bit_set_sparse_field_huge,
        )
        .annotate(Nightly),
        ftest("testIterationCorrectness", test_iteration_correctness),
        ftest(
            "testIterationCorrectnessHuge",
            test_iteration_correctness_huge,
        )
        .annotate(Nightly),
        ftest(
            "testAllBlockTypesWithFakeSkipper",
            test_all_block_types_with_fake_skipper,
        ),
        ftest(
            "testRangeIntoBitSetMatchesPerDocEvaluation",
            test_range_into_bit_set_matches_per_doc_evaluation,
        ),
        ftest(
            "testSortedNumericRangeIntoBitSetDenseFixedCardinality",
            test_sorted_numeric_range_into_bit_set_dense_fixed_cardinality,
        ),
        ftest(
            "testSortedNumericRangeIntoBitSetDenseVariableCardinality",
            test_sorted_numeric_range_into_bit_set_dense_variable_cardinality,
        ),
        ftest(
            "testSortedNumericRangeIntoBitSetSparseFixedCardinality",
            test_sorted_numeric_range_into_bit_set_sparse_fixed_cardinality,
        ),
        ftest(
            "testSortedNumericRangeIntoBitSetSparseVariableCardinality",
            test_sorted_numeric_range_into_bit_set_sparse_variable_cardinality,
        ),
    ]
}

/// `new IndexWriterConfig().setCodec(new Lucene104Codec())`.
pub(super) fn lucene104_config() -> Result<IndexWriterConfig> {
    let iwc = IndexWriterConfig::new();
    iwc.set_codec(Arc::new(Lucene104Codec::new()))?;
    Ok(iwc)
}

fn into_bit_set_set_up(f: &mut IntoBitSet) -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let iwc = lucene104_config()?;
    let w = IndexWriter::new(dir.as_directory(), iwc)?;
    f.values = vec![0; DOC_COUNT as usize];
    for i in 0..DOC_COUNT as usize {
        f.values[i] = (i % 100) as i64; // deterministic: 0..99 repeating
        let mut doc = Document::new();
        doc.add(NumericDocValuesField::indexed_field("age", f.values[i]));
        doc.add(SortedNumericDocValuesField::indexed_field(
            "multi_age",
            f.values[i] - 1000,
        ));
        doc.add(SortedNumericDocValuesField::indexed_field(
            "multi_age",
            f.values[i],
        ));
        doc.add(NumericDocValuesField::indexed_field(
            "score",
            (i as i64 * 7) % 1000,
        ));
        w.add_document(&doc)?;
    }
    w.force_merge(1)?;
    let reader = directory_reader::open_with_writer(&*w)?;
    w.close()?;
    let searcher = IndexSearcher::new(Arc::clone(&reader) as Arc<dyn IndexReader>)?;
    f.dir = Some(dir);
    f.reader = Some(reader);
    f.searcher = Some(searcher);
    Ok(())
}

fn into_bit_set_tear_down(f: &mut IntoBitSet) -> Result<()> {
    f.searcher = None;
    if let Some(reader) = f.reader.take() {
        reader.close()?;
    }
    if let Some(dir) = f.dir.take() {
        dir.close()?;
    }
    Ok(())
}

/// `r.leaves()`.
fn leaves_of(r: &Arc<dyn DirectoryReader>) -> Result<Vec<Arc<LeafReaderContext>>> {
    (Arc::clone(r) as Arc<dyn IndexReader>).leaves()
}

/// `NullPointerException` for a `null` the test dereferences.
pub(super) fn npe<T>() -> T {
    randomizedtesting::jdk::exception::throw_without_message("java.lang.NullPointerException")
}

/// The shared body of `testTwoPhaseIteratorIsWired` and
/// `testMultiValuedTwoPhaseIteratorIsWired`.
fn assert_two_phase_is_wired(f: &IntoBitSet, q: &Arc<dyn Query>, message: &str) -> Result<()> {
    assert_two_phase_is_wired_in(f.reader(), f.searcher(), q, message)
}

/// [`assert_two_phase_is_wired`] over the given reader and searcher.
pub(super) fn assert_two_phase_is_wired_in(
    reader: &Arc<dyn DirectoryReader>,
    searcher: &IndexSearcher,
    q: &Arc<dyn Query>,
    message: &str,
) -> Result<()> {
    let leaves = leaves_of(reader)?;
    let ctx = &leaves[0];
    let weight = Arc::clone(q).create_weight(searcher, ScoreMode::COMPLETE_NO_SCORES, 1.0)?;
    let ss = weight.scorer_supplier(ctx)?;
    Assert::assert_true_msg("ScorerSupplier must not be null", ss.is_some());
    let mut ss = ss.unwrap_or_else(npe);

    // Java's anonymous `ConstantScoreScorerSupplier`s are two types here.
    let iter = ss.as_any_mut().and_then(|a| {
        if let Some(css) = a.downcast_mut::<ConstantScoreScorerSupplier<SingleIteratorSupplier>>() {
            Some(css.iterator(i64::MAX))
        } else {
            a.downcast_mut::<ConstantScoreScorerSupplier<OrdinalRangeIteratorSupplier>>()
                .map(|css| css.iterator(i64::MAX))
        }
    });
    Assert::assert_true_msg(
        "ScorerSupplier must be a ConstantScoreScorerSupplier",
        iter.is_some(),
    );
    let iter = iter.unwrap_or_else(|| {
        randomizedtesting::jdk::exception::throw_without_message("java.lang.ClassCastException")
    })?;
    // `TwoPhaseIterator.unwrap(iter)`.
    let two_phase = match &iter {
        ScorerIterator::TwoPhase(two_phase) => Some(two_phase),
        ScorerIterator::Simple(_) => None,
    };
    Assert::assert_true_msg(
        &format!(
            "{message}, but got: {}",
            if two_phase.is_none() {
                "DocIdSetIterator"
            } else {
                "TwoPhaseIterator"
            }
        ),
        two_phase
            .and_then(|t| t.two_phase_as_any())
            .is_some_and(|a| a.is::<DocValuesRangeIterator>()),
    );
    Ok(())
}

/// Verifies that SortedNumericDocValuesRangeQuery wires a DocValuesRangeIterator two-phase when
/// the field has a skip index and is single-valued.
///
/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testTwoPhaseIteratorIsWired`.
fn test_two_phase_iterator_is_wired(f: &mut IntoBitSet) -> Result<()> {
    // Use a range that won't be rewritten to MatchAll or MatchNone
    let q = SortedNumericDocValuesField::new_slow_range_query("age", 20, 40);
    assert_two_phase_is_wired(
        f,
        &q,
        "Range query on single-valued field with skip index must use a DocValuesRangeIterator",
    )
}

/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testMultiValuedTwoPhaseIteratorIsWired`.
fn test_multi_valued_two_phase_iterator_is_wired(f: &mut IntoBitSet) -> Result<()> {
    let q = SortedNumericDocValuesField::new_slow_range_query("multi_age", 20, 40);
    assert_two_phase_is_wired(
        f,
        &q,
        "Range query on multi-valued field with skip index must use a DocValuesRangeIterator",
    )?;
    assert_equals(
        &f.searcher()
            .count(SortedNumericDocValuesField::new_slow_range_query(
                "age", 20, 40,
            ))?,
        &f.searcher().count(q)?,
    );
    Ok(())
}

/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testSingleFieldRangeCorrectness`.
fn test_single_field_range_correctness(f: &mut IntoBitSet) -> Result<()> {
    // Count expected matches by scanning values[] directly
    let mut expected = 0;
    for &v in &f.values {
        if (20..=40).contains(&v) {
            expected += 1;
        }
    }
    Assert::assert_true_msg(
        "Should have some matches with controlled data",
        expected > 0,
    );

    let q = SortedNumericDocValuesField::new_slow_range_query("age", 20, 40);
    assert_equals_msg(
        Some("Single-field count must match linear scan"),
        &expected,
        &f.searcher().count(q)?,
    );
    Ok(())
}

/// `new BooleanQuery.Builder().add(a, FILTER).add(b, FILTER).build()`.
fn filters(a: Arc<dyn Query>, b: Arc<dyn Query>) -> Result<Arc<dyn Query>> {
    let mut builder = BooleanQueryBuilder::new();
    builder.add(a, Occur::FILTER)?;
    builder.add(b, Occur::FILTER)?;
    Ok(Arc::new(builder.build()))
}

/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testMultiFieldRangeCorrectness`.
fn test_multi_field_range_correctness(f: &mut IntoBitSet) -> Result<()> {
    let mut expected_both = 0;
    for i in 0..DOC_COUNT as usize {
        let age = f.values[i];
        let score = (i as i64 * 7) % 1000;
        if (20..=40).contains(&age) && (100..=500).contains(&score) {
            expected_both += 1;
        }
    }

    let age_only = SortedNumericDocValuesField::new_slow_range_query("age", 20, 40);
    let score_only = SortedNumericDocValuesField::new_slow_range_query("score", 100, 500);
    let both = filters(Arc::clone(&age_only), Arc::clone(&score_only))?;

    let s = f.searcher();
    assert_equals_msg(
        Some("Multi-field count must match linear scan"),
        &expected_both,
        &s.count(Arc::clone(&both))?,
    );
    Assert::assert_true_msg(
        "Conjunction must be <= age-only count",
        s.count(Arc::clone(&both))? <= s.count(age_only)?,
    );
    Assert::assert_true_msg(
        "Conjunction must be <= score-only count",
        s.count(both)? <= s.count(score_only)?,
    );
    Ok(())
}

/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testResultsAreRepeatable`.
fn test_results_are_repeatable(f: &mut IntoBitSet) -> Result<()> {
    let q = filters(
        SortedNumericDocValuesField::new_slow_range_query("age", 20, 40),
        SortedNumericDocValuesField::new_slow_range_query("score", 100, 500),
    )?;

    let count1 = f.searcher().count(Arc::clone(&q))?;
    let count2 = f.searcher().count(q)?;
    assert_equals_msg(Some("Results must be deterministic"), &count1, &count2);
    Ok(())
}

/// Single-field range with a restrictive second clause exercises the single-field bitset path via
/// DenseConjunctionBulkScorer. Uses a second range query on a different field as the restrictive
/// clause — MatchAllDocsQuery is not used because BooleanQuery rewrites it away.
///
/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testSingleFieldWithRestrictiveSecondClause`.
fn test_single_field_with_restrictive_second_clause(f: &mut IntoBitSet) -> Result<()> {
    // age in [20,40] AND score in [0,0]..score=0 only for docs where (i*7)%1000==0, i.e., i=0
    let age_q = SortedNumericDocValuesField::new_slow_range_query("age", 0, 99); // matches all
    let score_q = SortedNumericDocValuesField::new_slow_range_query("score", 0, 0); // very restrictive

    let mut expected_score0 = 0;
    for i in 0..i64::from(DOC_COUNT) {
        if (i * 7) % 1000 == 0 {
            expected_score0 += 1;
        }
    }

    let combined = filters(age_q, score_q)?;

    assert_equals_msg(
        Some("Should match only docs where score=0"),
        &expected_score0,
        &f.searcher().count(combined)?,
    );
    Ok(())
}

/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testIntoBitSetAdvancesWhenUpToIsBlockBoundary`.
fn test_into_bit_set_advances_when_up_to_is_block_boundary(_f: &mut IntoBitSet) -> Result<()> {
    let query_min = 10;
    let query_max = 20;

    let values = doc_values(query_min, query_max)?;
    let skipper = doc_values_skipper(query_min, query_max, true);
    let mut iter = DocValuesRangeIterator::for_range(values, Some(skipper), query_min, query_max);
    assert_equals(&0, &iter.approximation().next_doc()?);

    let mut bit_set = FixedBitSet::new(2048);
    iter.into_bit_set(128, &mut bit_set, 0)?;

    assert_equals_msg(
        Some("All docs in the YES block must match"),
        &128,
        &bit_set.cardinality(),
    );
    let doc = iter.approximation().doc_id();
    Assert::assert_true_msg(
        &format!(
            "approximation must skip the NO block that starts at the block boundary, but was {doc}"
        ),
        doc >= 512,
    );

    // Continue filling the bitset in a second window, as DenseConjunctionBulkScorer does.
    iter.into_bit_set(2048, &mut bit_set, 0)?;
    let mut expected = FixedBitSet::new(2048);
    let mut values = doc_values(query_min, query_max)?;
    let mut d = values.next_doc()?;
    while d != NO_MORE_DOCS && d < 2048 {
        if values.long_value()? >= query_min && values.long_value()? <= query_max {
            expected.set(d as usize);
        }
        d = values.next_doc()?;
    }
    let mut diff = expected.clone();
    diff.and_not(&bit_set);
    assert_equals_msg(
        Some("Second intoBitSet window must not miss matching docs"),
        &0,
        &diff.cardinality(),
    );
    Ok(())
}

/// Directly tests intoBitSet() against a linear scan reference.
///
/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testIntoBitSetMatchesLinearScan`.
fn test_into_bit_set_matches_linear_scan(f: &mut IntoBitSet) -> Result<()> {
    do_test_into_bit_set_matches_linear_scan(f.reader())
}

/// `try (Directory hugeDir = newDirectory()) { buildIndex(hugeDir, 4096 * 100); try
/// (DirectoryReader r = DirectoryReader.open(hugeDir)) { body(r); } }`.
fn with_huge_index(body: fn(&Arc<dyn DirectoryReader>) -> Result<()>) -> Result<()> {
    let huge_dir = LuceneTestCase::new_directory();
    let result = (|| -> Result<()> {
        build_index(&huge_dir.as_directory(), 4096 * 100)?;
        let r = directory_reader::open(huge_dir.as_directory())?;
        let outcome = body(&r);
        let closed = r.close();
        outcome.and(closed)
    })();
    let closed = huge_dir.close();
    result.and(closed)
}

/// Large-scale version — 100 skip blocks
///
/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testIntoBitSetMatchesLinearScanHuge`.
fn test_into_bit_set_matches_linear_scan_huge(_f: &mut IntoBitSet) -> Result<()> {
    with_huge_index(do_test_into_bit_set_matches_linear_scan)
}

/// `private void doTestIntoBitSetMatchesLinearScan(DirectoryReader r)`.
fn do_test_into_bit_set_matches_linear_scan(r: &Arc<dyn DirectoryReader>) -> Result<()> {
    let leaves = leaves_of(r)?;
    let ctx = &leaves[0];
    let max_doc = ctx.leaf_reader().max_doc();
    let window_size = WINDOW_SIZE; // 4096

    let mut expected = FixedBitSet::new(window_size as usize);
    let mut ref_values = ctx
        .leaf_reader()
        .get_numeric_doc_values("age")?
        .unwrap_or_else(npe);
    for d in 0..max_doc.min(window_size) {
        if ref_values.advance_exact(d)?
            && ref_values.long_value()? >= 20
            && ref_values.long_value()? <= 40
        {
            expected.set(d as usize);
        }
    }

    let skipper = ctx.leaf_reader().get_doc_values_skipper("age")?;
    let dv = ctx
        .leaf_reader()
        .get_numeric_doc_values("age")?
        .unwrap_or_else(npe);
    Assert::assert_true_msg("Field must have a skip index", skipper.is_some());

    let mut iter = DocValuesRangeIterator::for_range(dv, skipper, 20, 40);
    iter.approximation().next_doc()?;

    let mut actual = FixedBitSet::new(window_size as usize);
    iter.into_bit_set(max_doc.min(window_size), &mut actual, 0)?;

    assert_equals_msg(
        Some("intoBitSet must set exactly the same bits as linear scan"),
        &expected.cardinality(),
        &actual.cardinality(),
    );
    let mut diff = expected.clone();
    diff.xor(&actual);
    assert_equals_msg(Some("No bits should differ"), &0, &diff.cardinality());
    Ok(())
}

/// Tests YES block path — range covers all values, all docs match.
///
/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testIntoBitSetAllMatchRange`.
fn test_into_bit_set_all_match_range(f: &mut IntoBitSet) -> Result<()> {
    do_test_into_bit_set_all_match_range(f.reader())
}

/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testIntoBitSetAllMatchRangeHuge`.
fn test_into_bit_set_all_match_range_huge(_f: &mut IntoBitSet) -> Result<()> {
    with_huge_index(do_test_into_bit_set_all_match_range)
}

/// `private void doTestIntoBitSetAllMatchRange(DirectoryReader r)`.
fn do_test_into_bit_set_all_match_range(r: &Arc<dyn DirectoryReader>) -> Result<()> {
    let leaves = leaves_of(r)?;
    let ctx = &leaves[0];
    let max_doc = ctx.leaf_reader().max_doc();

    let skipper = ctx.leaf_reader().get_doc_values_skipper("age")?;
    let dv = ctx
        .leaf_reader()
        .get_numeric_doc_values("age")?
        .unwrap_or_else(npe);
    Assert::assert_true(skipper.is_some());

    let mut iter = DocValuesRangeIterator::for_range(dv, skipper, 0, 99);
    iter.approximation().next_doc()?;

    let mut bit_set = FixedBitSet::new(max_doc as usize);
    iter.into_bit_set(max_doc, &mut bit_set, 0)?;

    assert_equals_msg(
        Some("All docs should match range [0,99]"),
        &(max_doc as usize),
        &bit_set.cardinality(),
    );
    Ok(())
}

/// Tests NO block path — range matches nothing.
///
/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testIntoBitSetNoMatchRange`.
fn test_into_bit_set_no_match_range(f: &mut IntoBitSet) -> Result<()> {
    do_test_into_bit_set_no_match_range(f.reader())
}

/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testIntoBitSetNoMatchRangeHuge`.
fn test_into_bit_set_no_match_range_huge(_f: &mut IntoBitSet) -> Result<()> {
    with_huge_index(do_test_into_bit_set_no_match_range)
}

/// `private void doTestIntoBitSetNoMatchRange(DirectoryReader r)`.
fn do_test_into_bit_set_no_match_range(r: &Arc<dyn DirectoryReader>) -> Result<()> {
    let leaves = leaves_of(r)?;
    let ctx = &leaves[0];
    let max_doc = ctx.leaf_reader().max_doc();

    let skipper = ctx.leaf_reader().get_doc_values_skipper("age")?;
    let dv = ctx
        .leaf_reader()
        .get_numeric_doc_values("age")?
        .unwrap_or_else(npe);
    Assert::assert_true(skipper.is_some());

    let mut iter = DocValuesRangeIterator::for_range(dv, skipper, 200, 300);
    iter.approximation().next_doc()?;

    let mut bit_set = FixedBitSet::new(max_doc as usize);
    iter.into_bit_set(max_doc, &mut bit_set, 0)?;

    assert_equals_msg(
        Some("No docs should match out-of-range query"),
        &0,
        &bit_set.cardinality(),
    );
    Ok(())
}

/// Tests YES_IF_PRESENT block path — sparse field, only even docs have a value.
///
/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testIntoBitSetSparseField`.
fn test_into_bit_set_sparse_field(_f: &mut IntoBitSet) -> Result<()> {
    do_test_into_bit_set_sparse_field(1000)
}

/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testIntoBitSetSparseFieldHuge`.
fn test_into_bit_set_sparse_field_huge(_f: &mut IntoBitSet) -> Result<()> {
    do_test_into_bit_set_sparse_field(4096 * 20)
}

/// `private void doTestIntoBitSetSparseField(int numDocs)`.
fn do_test_into_bit_set_sparse_field(num_docs: i32) -> Result<()> {
    let sparse_dir = LuceneTestCase::new_directory();
    let result = (|| -> Result<()> {
        let iwc = lucene104_config()?;
        let w = IndexWriter::new(sparse_dir.as_directory(), iwc)?;
        let mut expected_docs: Vec<i32> = Vec::new();
        for i in 0..num_docs {
            let mut doc = Document::new();
            if i % 2 == 0 {
                // All values within [20, 40] so blocks are YES_IF_PRESENT (not MAYBE)
                let val = 20 + i64::from(i % 21);
                doc.add(NumericDocValuesField::indexed_field("sparse", val));
                expected_docs.push(i);
            }
            w.add_document(&doc)?;
        }
        w.force_merge(1)?;
        let sparse_reader = directory_reader::open_with_writer(&*w)?;
        let r = (|| -> Result<()> {
            w.close()?;
            let leaves = leaves_of(&sparse_reader)?;
            let ctx = &leaves[0];

            let skipper = ctx.leaf_reader().get_doc_values_skipper("sparse")?;
            let dv = ctx
                .leaf_reader()
                .get_numeric_doc_values("sparse")?
                .unwrap_or_else(npe);
            if skipper.is_none() {
                return Ok(());
            }

            let mut iter = DocValuesRangeIterator::for_range(dv, skipper, 20, 40);
            iter.approximation().next_doc()?;

            let mut bit_set = FixedBitSet::new(num_docs as usize);
            iter.into_bit_set(num_docs, &mut bit_set, 0)?;

            assert_equals_msg(
                Some("Sparse field intoBitSet must match expected count"),
                &expected_docs.len(),
                &bit_set.cardinality(),
            );
            let mut i = 1;
            while i < num_docs {
                Assert::assert_false_msg(
                    &format!("Odd doc {i} has no value and must not be set"),
                    bit_set.get(i as usize),
                );
                i += 2;
            }
            Ok(())
        })();
        let closed = sparse_reader.close();
        r.and(closed)
    })();
    let closed = sparse_dir.close();
    result.and(closed)
}

/// Tests nextDoc() and advance() return the same docs as a linear scan.
///
/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testIterationCorrectness`.
fn test_iteration_correctness(f: &mut IntoBitSet) -> Result<()> {
    do_test_iteration_correctness(f.reader())
}

/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testIterationCorrectnessHuge`.
fn test_iteration_correctness_huge(_f: &mut IntoBitSet) -> Result<()> {
    with_huge_index(do_test_iteration_correctness)
}

/// `TwoPhaseIterator.asDocIdSetIterator(DocValuesRangeIterator.forRange(dv, skipper, 20, 40))`
/// over a fresh skipper and doc values of `age`.
fn age_iterator(
    ctx: &LeafReaderContext,
) -> Result<TwoPhaseIteratorAsDocIdSetIterator<DocValuesRangeIterator>> {
    let skipper = ctx.leaf_reader().get_doc_values_skipper("age")?;
    let dv = ctx
        .leaf_reader()
        .get_numeric_doc_values("age")?
        .unwrap_or_else(npe);
    Ok(TwoPhaseIteratorAsDocIdSetIterator::new(Box::new(
        DocValuesRangeIterator::for_range(dv, skipper, 20, 40),
    )))
}

/// `private void doTestIterationCorrectness(DirectoryReader r)`.
fn do_test_iteration_correctness(r: &Arc<dyn DirectoryReader>) -> Result<()> {
    let leaves = leaves_of(r)?;
    let ctx = &leaves[0];

    let mut expected: Vec<i32> = Vec::new();
    let mut ref_values = ctx
        .leaf_reader()
        .get_numeric_doc_values("age")?
        .unwrap_or_else(npe);
    for d in 0..ctx.leaf_reader().max_doc() {
        if ref_values.advance_exact(d)?
            && ref_values.long_value()? >= 20
            && ref_values.long_value()? <= 40
        {
            expected.push(d);
        }
    }
    Assert::assert_true_msg("Test requires some matching docs", !expected.is_empty());

    // Test 1: nextDoc() returns all matching docs in order
    let skipper = ctx.leaf_reader().get_doc_values_skipper("age")?;
    Assert::assert_true(skipper.is_some());
    let dv = ctx
        .leaf_reader()
        .get_numeric_doc_values("age")?
        .unwrap_or_else(npe);

    let mut iter = TwoPhaseIteratorAsDocIdSetIterator::new(Box::new(
        DocValuesRangeIterator::for_range(dv, skipper, 20, 40),
    ));
    let mut actual: Vec<i32> = Vec::new();
    let mut d = iter.next_doc()?;
    while d != NO_MORE_DOCS {
        actual.push(d);
        d = iter.next_doc()?;
    }
    assert_equals_msg(
        Some("nextDoc() must return same docs as expected"),
        &expected,
        &actual,
    );

    // Test 2: advance() forward through the iterator with random skips.
    // Uses a single iterator instance and advances forward multiple times,
    // verifying each advance lands on the correct next matching doc.
    let mut iter = age_iterator(ctx)?;
    let rng = random();
    let mut idx = 0usize;
    while idx < expected.len() {
        let target = expected[idx];
        let doc = iter.advance(target)?;
        assert_equals_msg(
            Some(&format!("advance({target}) must return the target")),
            &target,
            &doc,
        );
        // Skip forward by a random amount (1-5 matching docs)
        idx += (rng.next_int_bound(5) + 1) as usize;
    }

    // Test 3: advance() to a non-matching doc lands on the next match.
    // Picks random targets between consecutive matches and verifies
    // advance returns the next matching doc after the target.
    let mut iter = age_iterator(ctx)?;
    let mut prev_doc = -1;
    let mut i = 0;
    while i < expected.len() && i < 20 {
        let match_doc = expected[i];
        if match_doc > prev_doc + 1 {
            // Target a gap between previous position and this match
            let target = prev_doc + 1 + rng.next_int_bound(match_doc - prev_doc - 1);
            let doc = iter.advance(target)?;
            assert_equals_msg(
                Some(&format!(
                    "advance({target}) must skip to next match at {match_doc}"
                )),
                &match_doc,
                &doc,
            );
            prev_doc = doc;
        } else {
            prev_doc = match_doc;
        }
        i += 1;
    }

    // Test 4: advance() past all docs returns NO_MORE_DOCS
    let mut iter = age_iterator(ctx)?;
    let doc = iter.advance(ctx.leaf_reader().max_doc())?;
    assert_equals(&NO_MORE_DOCS, &doc);
    Ok(())
}

/// Helper: builds an index with `numDocs` docs, values = i % 100.
///
/// `private void buildIndex(Directory dir, int numDocs)`.
fn build_index(dir: &Arc<dyn Directory>, num_docs: i32) -> Result<()> {
    let iwc = lucene104_config()?;
    let w = IndexWriter::new(Arc::clone(dir), iwc)?;
    let result = (|| -> Result<()> {
        for i in 0..num_docs {
            let mut doc = Document::new();
            doc.add(NumericDocValuesField::indexed_field(
                "age",
                i64::from(i % 100),
            ));
            w.add_document(&doc)?;
        }
        w.force_merge(1)
    })();
    let closed = w.close();
    result.and(closed)
}

/// Tests the DocValuesRangeIterator iteration and intoBitSet paths using the fake NumericDocValues
/// and DocValuesSkipper from BaseDocValuesSkipperTests, which exercises all block types (YES, NO,
/// MAYBE, YES_IF_PRESENT) across both dense and sparse regions.
///
/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testAllBlockTypesWithFakeSkipper`.
fn test_all_block_types_with_fake_skipper(_f: &mut IntoBitSet) -> Result<()> {
    let query_min = 10;
    let query_max = 20;

    // Collect expected matching docs by brute-force scan (up to 2048, the skipper's range)
    let mut expected: Vec<i32> = Vec::new();
    let mut ref_values = doc_values(query_min, query_max)?;
    let mut d = ref_values.next_doc()?;
    while d != NO_MORE_DOCS && d < 2048 {
        let v = ref_values.long_value()?;
        if v >= query_min && v <= query_max {
            expected.push(d);
        }
        d = ref_values.next_doc()?;
    }
    Assert::assert_true_msg("Should have matching docs", !expected.is_empty());

    // Test nextDoc() through all block types
    let values = doc_values(query_min, query_max)?;
    let skipper = doc_values_skipper(query_min, query_max, true);
    let mut iter = TwoPhaseIteratorAsDocIdSetIterator::new(Box::new(
        DocValuesRangeIterator::for_range(values, Some(skipper), query_min, query_max),
    ));
    let mut actual: Vec<i32> = Vec::new();
    let mut d = iter.next_doc()?;
    while d != NO_MORE_DOCS {
        actual.push(d);
        d = iter.next_doc()?;
    }
    assert_equals_msg(
        Some("Must return same docs across all block types"),
        &expected,
        &actual,
    );

    // Test advance() across block types:
    // - advance into YES block (docs 0-127)
    // - advance into NO block, should skip to MAYBE (docs 512+)
    // - advance into MAYBE block
    // - advance into YES_IF_PRESENT block (docs 1024+, sparse)
    // - advance past end
    let values = doc_values(query_min, query_max)?;
    let skipper = doc_values_skipper(query_min, query_max, true);
    let mut iter = TwoPhaseIteratorAsDocIdSetIterator::new(Box::new(
        DocValuesRangeIterator::for_range(values, Some(skipper), query_min, query_max),
    ));

    // advance into YES block — should land exactly on target
    assert_equals(&50, &iter.advance(50)?);
    // advance within same YES block
    assert_equals(&100, &iter.advance(100)?);
    // advance into NO block (128-511) — should skip to first MAYBE match (doc 514)
    let doc = iter.advance(200)?;
    Assert::assert_true_msg(
        &format!("advance(200) should skip NO blocks, got {doc}"),
        doc >= 512,
    );
    Assert::assert_true_msg(
        "advance(200) result must be in expected",
        expected.contains(&doc),
    );
    // advance into sparse region (YES_IF_PRESENT, docs 1024+)
    let doc = iter.advance(1024)?;
    Assert::assert_true_msg(
        &format!("advance(1024) should find a doc >= 1024, got {doc}"),
        doc >= 1024,
    );
    Assert::assert_true_msg(
        "advance(1024) result must be in expected",
        expected.contains(&doc),
    );
    // advance past all docs
    assert_equals(&NO_MORE_DOCS, &iter.advance(2048)?);

    // Test intoBitSet() across all block types
    let values = doc_values(query_min, query_max)?;
    let skipper = doc_values_skipper(query_min, query_max, true);
    let mut range_iter =
        DocValuesRangeIterator::for_range(values, Some(skipper), query_min, query_max);
    let first_doc = range_iter.approximation().next_doc()?;

    let mut bit_set = FixedBitSet::new(2048);
    range_iter.into_bit_set(2048, &mut bit_set, 0)?;

    // All expected docs after firstDoc should be set
    for &expected_doc in &expected {
        if expected_doc > first_doc {
            Assert::assert_true_msg(
                &format!("Doc {expected_doc} should be set in bitset"),
                bit_set.get(expected_doc as usize),
            );
        }
    }
    // No unexpected docs should be set
    let mut d = bit_set.next_set_bit(0);
    while d != NO_MORE_DOCS {
        Assert::assert_true_msg(
            &format!("Doc {d} set in bitset but not in expected"),
            expected.contains(&d),
        );
        d = if ((d + 1) as usize) < bit_set.length() {
            bit_set.next_set_bit(d + 1)
        } else {
            NO_MORE_DOCS
        };
    }
    Ok(())
}

/// Tests that rangeIntoBitSet (SIMD/fast path) produces the exact same results as per-doc
/// evaluation (slow path) across random data with various densities and range selectivities.
///
/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testRangeIntoBitSetMatchesPerDocEvaluation`.
fn test_range_into_bit_set_matches_per_doc_evaluation(_f: &mut IntoBitSet) -> Result<()> {
    let rng = random();
    for _iter in 0..10 {
        let num_docs = rng.next_int_range(4096, 4096 * 5);
        let max_value = i64::from(rng.next_int_range(100, 10000));
        // Random range selectivity
        let range_min = rng.next_long_range(0, max_value / 2);
        let range_max = range_min + rng.next_long_range(1, max_value / 2);

        let dir = LuceneTestCase::new_directory();
        let result = (|| -> Result<()> {
            {
                let iwc = lucene104_config()?;
                let w = IndexWriter::new(dir.as_directory(), iwc)?;
                let written = (|| -> Result<()> {
                    for _i in 0..num_docs {
                        let mut doc = Document::new();
                        doc.add(NumericDocValuesField::indexed_field(
                            "val",
                            rng.next_long_range(0, max_value),
                        ));
                        w.add_document(&doc)?;
                    }
                    w.force_merge(1)
                })();
                let closed = w.close();
                written.and(closed)?;
            }

            let reader = directory_reader::open(dir.as_directory())?;
            let r = (|| -> Result<()> {
                let leaves = leaves_of(&reader)?;
                let ctx = &leaves[0];

                // Slow path: per-doc evaluation
                let mut expected = FixedBitSet::new(num_docs as usize);
                let mut slow_dv = ctx
                    .leaf_reader()
                    .get_numeric_doc_values("val")?
                    .unwrap_or_else(npe);
                for d in 0..num_docs {
                    if slow_dv.advance_exact(d)? {
                        let v = slow_dv.long_value()?;
                        if v >= range_min && v <= range_max {
                            expected.set(d as usize);
                        }
                    }
                }

                // Fast path: rangeIntoBitSet
                let mut actual = FixedBitSet::new(num_docs as usize);
                let mut fast_dv = ctx
                    .leaf_reader()
                    .get_numeric_doc_values("val")?
                    .unwrap_or_else(npe);
                fast_dv.range_into_bit_set(0, num_docs, range_min, range_max, &mut actual, 0)?;

                assert_equals_msg(
                    Some(&format!(
                        "rangeIntoBitSet must match per-doc evaluation (numDocs={num_docs}, range=[{range_min},{range_max}])"
                    )),
                    &expected,
                    &actual,
                );
                Ok(())
            })();
            let closed = reader.close();
            r.and(closed)
        })();
        let closed = dir.close();
        result.and(closed)?;
    }
    Ok(())
}

/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testSortedNumericRangeIntoBitSetDenseFixedCardinality`.
fn test_sorted_numeric_range_into_bit_set_dense_fixed_cardinality(
    _f: &mut IntoBitSet,
) -> Result<()> {
    do_test_sorted_numeric_range_into_bit_set(true, true)
}

/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testSortedNumericRangeIntoBitSetDenseVariableCardinality`.
fn test_sorted_numeric_range_into_bit_set_dense_variable_cardinality(
    _f: &mut IntoBitSet,
) -> Result<()> {
    do_test_sorted_numeric_range_into_bit_set(true, false)
}

/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testSortedNumericRangeIntoBitSetSparseFixedCardinality`.
fn test_sorted_numeric_range_into_bit_set_sparse_fixed_cardinality(
    _f: &mut IntoBitSet,
) -> Result<()> {
    do_test_sorted_numeric_range_into_bit_set(false, true)
}

/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testSortedNumericRangeIntoBitSetSparseVariableCardinality`.
fn test_sorted_numeric_range_into_bit_set_sparse_variable_cardinality(
    _f: &mut IntoBitSet,
) -> Result<()> {
    do_test_sorted_numeric_range_into_bit_set(false, false)
}

/// `private void doTestSortedNumericRangeIntoBitSet(boolean dense, boolean fixedCardinality)`.
fn do_test_sorted_numeric_range_into_bit_set(dense: bool, fixed_cardinality: bool) -> Result<()> {
    let num_docs = 4096 * 2;
    let dir = LuceneTestCase::new_directory();
    let result = (|| -> Result<()> {
        {
            let iwc = lucene104_config()?;
            let w = IndexWriter::new(dir.as_directory(), iwc)?;
            let written = (|| -> Result<()> {
                for doc_id in 0..num_docs {
                    let mut doc = Document::new();
                    if dense || doc_id % 3 != 0 {
                        let value_count = if fixed_cardinality {
                            4
                        } else {
                            1 + (doc_id & 3)
                        };
                        let first_value = (i64::from(doc_id) * 13) % 100;
                        for i in 0..value_count {
                            doc.add(SortedNumericDocValuesField::indexed_field(
                                "sn",
                                first_value + i64::from(i) * 3,
                            ));
                        }
                    }
                    w.add_document(&doc)?;
                }
                w.force_merge(1)
            })();
            let closed = w.close();
            written.and(closed)?;
        }

        let reader = directory_reader::open(dir.as_directory())?;
        let r = (|| -> Result<()> {
            let leaves = leaves_of(&reader)?;
            let ctx = &leaves[0];
            let mut expected = FixedBitSet::new(num_docs as usize);
            let mut expected_values = ctx
                .leaf_reader()
                .get_sorted_numeric_doc_values("sn")?
                .unwrap_or_else(npe);
            for doc_id in 0..num_docs {
                if expected_values.advance_exact(doc_id)? {
                    let count = expected_values.doc_value_count()?;
                    for _i in 0..count {
                        let value = expected_values.next_value()?;
                        if value >= 20 {
                            if value <= 40 {
                                expected.set(doc_id as usize);
                            }
                            break;
                        }
                    }
                }
            }

            let mut actual = FixedBitSet::new(num_docs as usize);
            ctx.leaf_reader()
                .get_sorted_numeric_doc_values("sn")?
                .unwrap_or_else(npe)
                .range_into_bit_set(0, num_docs, 20, 40, &mut actual, 0)?;
            assert_equals(&expected, &actual);
            Ok(())
        })();
        let closed = reader.close();
        r.and(closed)
    })();
    let closed = dir.close();
    result.and(closed)
}

const QUERY_MIN: i64 = 10;
const QUERY_MAX: i64 = 20;

/// `DocValuesRangeIterator.forRange(docValues(queryMin, queryMax),
/// docValuesSkipper(queryMin, queryMax, true), queryMin, queryMax)`.
fn fake_range_iterator() -> Result<DocValuesRangeIterator> {
    Ok(DocValuesRangeIterator::for_range(
        doc_values(QUERY_MIN, QUERY_MAX)?,
        Some(doc_values_skipper(QUERY_MIN, QUERY_MAX, true)),
        QUERY_MIN,
        QUERY_MAX,
    ))
}

/// With every doc a candidate, `applyMask` must confirm exactly the same docs
/// as `intoBitSet` would set from scratch.
fn test_apply_mask_with_full_candidate_set_matches_into_bit_set(_f: &mut IntoBitSet) -> Result<()> {
    let mut into_bit_set_iter = fake_range_iterator()?;
    into_bit_set_iter.approximation().next_doc()?;
    let mut expected = FixedBitSet::new(2048);
    into_bit_set_iter.into_bit_set(2048, &mut expected, 0)?;

    let mut mask_iter = fake_range_iterator()?;
    mask_iter.approximation().next_doc()?;
    let mut all_candidates = FixedBitSet::new(2048);
    all_candidates.set_range(0, 2048);
    mask_iter.apply_mask(2048, &mut all_candidates, 0)?;

    assert_equals_msg(
        Some("applyMask with every doc a candidate must match intoBitSet"),
        &expected,
        &all_candidates,
    );
    Ok(())
}

/// `applyMask` must only ever clear candidate bits, never set new ones.
fn test_apply_mask_never_sets_bits_outside_initial_candidates(_f: &mut IntoBitSet) -> Result<()> {
    let mut iter = fake_range_iterator()?;
    iter.approximation().next_doc()?;

    let rng = random();
    let mut candidates = FixedBitSet::new(2048);
    for d in 0..2048 {
        if rng.next_int_bound(5) == 0 {
            candidates.set(d);
        }
    }
    let original_candidates = candidates.clone();

    iter.apply_mask(2048, &mut candidates, 0)?;

    let mut extra = candidates.clone();
    extra.and_not(&original_candidates);
    assert_equals_msg(
        Some("applyMask must never set a bit that wasn't already a candidate"),
        &0,
        &extra.cardinality(),
    );
    Ok(())
}

/// Directly tests `applyMask()` against a linear scan restricted to a random
/// candidate set, across all block types (YES, NO, MAYBE, YES_IF_PRESENT).
fn test_apply_mask_matches_linear_scan_restricted_to_candidates(_f: &mut IntoBitSet) -> Result<()> {
    let rng = random();
    let mut candidates = FixedBitSet::new(2048);
    for d in 0..2048 {
        if rng.next_boolean() {
            candidates.set(d);
        }
    }

    let mut ref_values = doc_values(QUERY_MIN, QUERY_MAX)?;
    let mut expected = FixedBitSet::new(2048);
    let mut d = ref_values.next_doc()?;
    while d != NO_MORE_DOCS && d < 2048 {
        if candidates.get(d as usize)
            && ref_values.long_value()? >= QUERY_MIN
            && ref_values.long_value()? <= QUERY_MAX
        {
            expected.set(d as usize);
        }
        d = ref_values.next_doc()?;
    }

    let mut iter = fake_range_iterator()?;
    iter.approximation().next_doc()?;
    let mut actual = candidates.clone();
    iter.apply_mask(2048, &mut actual, 0)?;

    assert_equals_msg(
        Some("applyMask must match linear scan restricted to candidates"),
        &expected,
        &actual,
    );
    Ok(())
}

/// A YES block means every doc in it matches, so its candidate bits must remain untouched.
fn test_apply_mask_leaves_yes_block_candidates_set(_f: &mut IntoBitSet) -> Result<()> {
    let mut iter = fake_range_iterator()?;
    iter.approximation().next_doc()?;

    // Docs [0, 128) are dense and within [queryMin, queryMax]: a YES block.
    let mut candidates = FixedBitSet::new(2048);
    candidates.set_range(0, 128);
    iter.apply_mask(128, &mut candidates, 0)?;

    assert_equals_msg(
        Some("Every candidate in a YES block must remain set"),
        &128,
        &candidates.cardinality(),
    );
    Ok(())
}

/// A YES_IF_PRESENT block means every doc that has a value matches; `applyMask`
/// must clear candidates whose doc has no value while leaving present
/// candidates set.
fn test_apply_mask_clears_absent_candidates_in_yes_if_present_block(
    _f: &mut IntoBitSet,
) -> Result<()> {
    let mut iter = fake_range_iterator()?;
    // Docs [1088, 1152) are sparse (only even docs have a value) but every present value is
    // within [queryMin, queryMax]: a YES_IF_PRESENT block.
    assert_equals(&1088, &iter.approximation().advance(1088)?);

    let mut candidates = FixedBitSet::new(2048);
    candidates.set_range(1088, 1152);
    iter.apply_mask(1152, &mut candidates, 0)?;

    for d in 1088..1152 {
        if d % 2 == 0 {
            Assert::assert_true_msg(
                &format!("Present doc {d} in a YES_IF_PRESENT block must remain a candidate"),
                candidates.get(d),
            );
        } else {
            Assert::assert_true_msg(
                &format!("Absent doc {d} must be cleared"),
                !candidates.get(d),
            );
        }
    }
    Ok(())
}

/// A MAYBE block has no block-level shortcut; `applyMask` must confirm each
/// candidate doc individually against the predicate.
fn test_apply_mask_confirms_individual_candidates_in_maybe_block(
    _f: &mut IntoBitSet,
) -> Result<()> {
    // Docs [512, 1024) mix in-range and out-of-range values depending on (d/2)%3: a MAYBE block.
    let mut ref_values = doc_values(QUERY_MIN, QUERY_MAX)?;
    let mut expected = FixedBitSet::new(2048);
    for d in 512..1024 {
        ref_values.advance_exact(d)?;
        if ref_values.long_value()? >= QUERY_MIN && ref_values.long_value()? <= QUERY_MAX {
            expected.set(d as usize);
        }
    }
    Assert::assert_true_msg(
        "Test requires a genuine mix of matches and non-matches",
        expected.cardinality() > 0 && expected.cardinality() < 512,
    );

    let mut iter = fake_range_iterator()?;
    iter.approximation().advance(512)?;

    let mut candidates = FixedBitSet::new(2048);
    candidates.set_range(512, 1024);
    iter.apply_mask(1024, &mut candidates, 0)?;

    assert_equals_msg(
        Some("applyMask must confirm each candidate individually in a MAYBE block"),
        &expected,
        &candidates,
    );
    Ok(())
}

/// The anonymous counting `NumericDocValues` of the tests below: `calls` counts
/// the calls that read or move the values, `range_calls` those to
/// `rangeIntoBitSet`.
struct CountingNumericDocValues {
    delegate: Box<dyn NumericDocValues>,
    calls: Arc<AtomicI32>,
    range_calls: Arc<AtomicI32>,
}

impl DocIdSetIterator for CountingNumericDocValues {
    fn doc_id(&self) -> i32 {
        self.delegate.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.delegate.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.delegate.advance(target)
    }

    fn cost(&self) -> i64 {
        self.delegate.cost()
    }
}

impl DocValuesIterator for CountingNumericDocValues {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.delegate.advance_exact(target)
    }
}

impl NumericDocValues for CountingNumericDocValues {
    fn long_value(&self) -> Result<i64> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.delegate.long_value()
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
        self.range_calls.fetch_add(1, Ordering::Relaxed);
        // `super.rangeIntoBitSet(...)`: the default, per-doc implementation.
        for doc in from_doc..to_doc {
            if self.advance_exact(doc)? {
                let v = self.long_value()?;
                if v >= min_value && v <= max_value {
                    bit_set.set((doc - offset) as usize);
                }
            }
        }
        Ok(())
    }
}

/// A [`CountingNumericDocValues`] over the fake values, in a range iterator.
fn counting_range_iterator() -> Result<(DocValuesRangeIterator, Arc<AtomicI32>, Arc<AtomicI32>)> {
    let calls = Arc::new(AtomicI32::new(0));
    let range_calls = Arc::new(AtomicI32::new(0));
    let counting = CountingNumericDocValues {
        delegate: doc_values(QUERY_MIN, QUERY_MAX)?,
        calls: Arc::clone(&calls),
        range_calls: Arc::clone(&range_calls),
    };
    let iter = DocValuesRangeIterator::for_range(
        Box::new(counting),
        Some(doc_values_skipper(QUERY_MIN, QUERY_MAX, true)),
        QUERY_MIN,
        QUERY_MAX,
    );
    Ok((iter, calls, range_calls))
}

/// When there are no candidates anywhere in the requested range, `applyMask`
/// must never touch doc values, not even to bulk-scan presence for a
/// YES_IF_PRESENT block or evaluate the predicate for a MAYBE block.
fn test_apply_mask_touches_no_doc_values_when_no_candidates(_f: &mut IntoBitSet) -> Result<()> {
    let (mut iter, calls, _) = counting_range_iterator()?;
    // approximation() is the block iterator over the skipper, not `counting`, so positioning it
    // never touches doc values.
    iter.approximation().next_doc()?;
    assert_equals(&0, &calls.load(Ordering::Relaxed));

    let mut no_candidates = FixedBitSet::new(2048); // nothing is a candidate anywhere
    iter.apply_mask(2048, &mut no_candidates, 0)?;

    assert_equals_msg(
        Some("applyMask must not touch doc values when there are no candidates"),
        &0,
        &calls.load(Ordering::Relaxed),
    );
    assert_equals(&0, &no_candidates.cardinality());
    Ok(())
}

/// `applyMask` must leave the approximation positioned at or beyond upTo,
/// mirroring `intoBitSet`.
fn test_apply_mask_advances_approximation_to_up_to(_f: &mut IntoBitSet) -> Result<()> {
    let mut iter = fake_range_iterator()?;
    assert_equals(&0, &iter.approximation().next_doc()?);

    let mut candidates = FixedBitSet::new(2048);
    candidates.set_range(0, 128);
    iter.apply_mask(128, &mut candidates, 0)?;

    let doc = iter.approximation().doc_id();
    Assert::assert_true_msg(
        &format!(
            "approximation must be positioned at or beyond upTo after applyMask, but was {doc}"
        ),
        doc >= 128,
    );
    Ok(())
}

/// Regression test for a leading NO-gap: if the caller has already advanced the
/// approximation past `offset` into a `[offset, blockStart)` span that doesn't
/// intersect the query range at all, `applyMask` must still clear any
/// candidates sitting in that gap rather than leaving them untouched because no
/// block ever "lands" on them.
fn test_apply_mask_clears_leading_no_gap(_f: &mut IntoBitSet) -> Result<()> {
    let mut iter = fake_range_iterator()?;

    // 300 is inside the [256, 512) NO region (values queryMin-1, entirely out of range), so
    // advancing from there jumps straight past it: exactly what DenseConjunctionBulkScorer's
    // own advance(windowBase) does for a middle clause.
    let window_base = 300;
    let landed_at = iter.approximation().advance(window_base)?;
    Assert::assert_true_msg(
        "test requires advancing from within a NO region to jump forward",
        landed_at > window_base,
    );

    let mut candidates = FixedBitSet::new((2048 - window_base) as usize);
    let length = candidates.length();
    candidates.set_range(0, length); // every doc from windowBase onward is a candidate
    iter.apply_mask(2048, &mut candidates, window_base)?;

    for d in window_base..landed_at {
        Assert::assert_true_msg(
            &format!("doc {d} is in the leading NO gap and must be cleared"),
            !candidates.get((d - window_base) as usize),
        );
    }
    Ok(())
}

/// Regression test for the degenerate case where the approximation is already
/// positioned at or beyond `upTo` when `applyMask` is called, because the whole
/// requested window falls inside a NO gap. The while loop body never runs, so
/// `applyMask` must still clear every candidate via the trailing gap check.
fn test_apply_mask_when_approximation_starts_at_or_past_up_to(_f: &mut IntoBitSet) -> Result<()> {
    let mut iter = fake_range_iterator()?;

    let window_base = 300;
    let landed_at = iter.approximation().advance(window_base)?;
    let up_to = window_base + 50;
    Assert::assert_true_msg(
        "test requires the approximation to land beyond a small window",
        landed_at >= up_to,
    );

    let mut candidates = FixedBitSet::new((up_to - window_base) as usize);
    let length = candidates.length();
    candidates.set_range(0, length);
    iter.apply_mask(up_to, &mut candidates, window_base)?;

    assert_equals_msg(
        Some("the whole window is a NO gap; every candidate must be cleared"),
        &0,
        &candidates.cardinality(),
    );
    Ok(())
}

/// Regression test ensuring the MAYBE branch of `applyMask` keeps confirming
/// via the bulk (SIMD-capable) `NumericDocValues#rangeIntoBitSet` path instead
/// of falling back to a scalar per-doc `matches()` loop.
fn test_apply_mask_maybe_block_uses_vectorized_path(_f: &mut IntoBitSet) -> Result<()> {
    let (mut iter, _, range_calls) = counting_range_iterator()?;
    // Docs [512, 1024) mix in-range and out-of-range values: a MAYBE region.
    iter.approximation().advance(512)?;

    let mut candidates = FixedBitSet::new(2048);
    candidates.set_range(512, 1024);
    iter.apply_mask(1024, &mut candidates, 0)?;

    Assert::assert_true_msg(
        "MAYBE block confirmation must use the vectorized rangeIntoBitSet path, not a scalar per-doc fallback",
        range_calls.load(Ordering::Relaxed) > 0,
    );
    Ok(())
}

/// Randomized end-to-end check on a real index: `applyMask` must match per-doc
/// evaluation restricted to a random candidate set, across random data and
/// range selectivities.
fn test_apply_mask_matches_per_doc_evaluation_on_real_index(_f: &mut IntoBitSet) -> Result<()> {
    let rng = random();
    for _iter in 0..10 {
        let num_docs = rng.next_int_range(4096, 4096 * 3);
        let max_value = i64::from(rng.next_int_range(100, 10000));
        let range_min = rng.next_long_range(0, max_value / 2);
        let range_max = range_min + rng.next_long_range(1, max_value / 2);

        let dir = LuceneTestCase::new_directory();
        let w = IndexWriter::new(dir.as_directory(), lucene104_config()?)?;
        let mut values = vec![0i64; num_docs as usize];
        for value in &mut values {
            *value = rng.next_long_range(0, max_value);
            let mut doc = Document::new();
            doc.add(NumericDocValuesField::indexed_field("val", *value));
            w.add_document(&doc)?;
        }
        w.force_merge(1)?;
        w.close()?;

        let reader = directory_reader::open(dir.as_directory())?;
        let leaves = leaves_of(&reader)?;
        let leaf = leaves[0].leaf_reader();
        let skipper = leaf.get_doc_values_skipper("val")?;
        Assert::assert_true_msg("Field must have a skip index", skipper.is_some());

        let mut candidates = FixedBitSet::new(num_docs as usize);
        for d in 0..num_docs as usize {
            if rng.next_int_bound(3) != 0 {
                candidates.set(d);
            }
        }

        let mut expected = candidates.clone();
        for (d, value) in values.iter().enumerate() {
            if expected.get(d) && !(range_min..=range_max).contains(value) {
                expected.clear(d);
            }
        }

        let dv = leaf.get_numeric_doc_values("val")?.unwrap_or_else(npe);
        let mut range_iter = DocValuesRangeIterator::for_range(dv, skipper, range_min, range_max);
        range_iter.approximation().next_doc()?;
        let mut actual = candidates.clone();
        range_iter.apply_mask(num_docs, &mut actual, 0)?;

        assert_equals_msg(
            Some(&format!(
                "applyMask must match per-doc evaluation restricted to candidates (numDocs={num_docs}, range=[{range_min},{range_max}])"
            )),
            &expected,
            &actual,
        );
        drop((range_iter, leaf, leaves));
        reader.close()?;
        dir.close()?;
    }
    Ok(())
}

/// Port of `TestSkipBlockRangeIteratorBitSetOperations.testSingletonDelegatesRangeIntoBitSet`.
fn test_singleton_delegates_range_into_bit_set(_f: &mut IntoBitSet) -> Result<()> {
    let range_calls = Arc::new(AtomicI32::new(0));
    let spy = CountingNumericDocValues {
        delegate: Box::new(DocIdValues { doc: -1 }),
        calls: Arc::new(AtomicI32::new(0)),
        range_calls: Arc::clone(&range_calls),
    };
    let mut singleton = DocValues::singleton_numeric(Box::new(spy))?;
    let mut bit_set = FixedBitSet::new(DOC_ID_VALUES_MAX_DOC as usize);
    singleton.range_into_bit_set(0, DOC_ID_VALUES_MAX_DOC, 20, 40, &mut bit_set, 0)?;

    Assert::assert_true_msg(
        "Expected delegation to NumericDocValues.rangeIntoBitSet",
        range_calls.load(Ordering::Relaxed) > 0,
    );
    Assert::assert_true_msg("Expected some bits set", bit_set.cardinality() > 0);
    Ok(())
}

const DOC_ID_VALUES_MAX_DOC: i32 = 100;

/// The dense values of `testSingletonDelegatesRangeIntoBitSet`: each document
/// holds its own ID.
struct DocIdValues {
    doc: i32,
}

impl DocIdSetIterator for DocIdValues {
    fn doc_id(&self) -> i32 {
        self.doc
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.advance(self.doc + 1)
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.doc = target;
        Ok(if target < DOC_ID_VALUES_MAX_DOC {
            target
        } else {
            NO_MORE_DOCS
        })
    }

    fn cost(&self) -> i64 {
        i64::from(DOC_ID_VALUES_MAX_DOC)
    }
}

impl DocValuesIterator for DocIdValues {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.doc = target;
        Ok(true)
    }
}

impl NumericDocValues for DocIdValues {
    fn long_value(&self) -> Result<i64> {
        Ok(i64::from(self.doc))
    }
}
