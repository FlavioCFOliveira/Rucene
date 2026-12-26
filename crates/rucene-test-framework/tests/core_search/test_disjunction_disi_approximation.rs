//! Port of
//! `lucene/core/src/test/org/apache/lucene/search/TestDisjunctionDISIApproximation.java`.

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::error::Result;
use rucene::search::constant_score_scorer::ConstantScoreScorer;
use rucene::search::disi_wrapper::DisiWrapper;
use rucene::search::disjunction_disi_approximation::DisjunctionDISIApproximation;
use rucene::search::doc_id_set_iterator::{range, DocIdSetIterator, NO_MORE_DOCS};
use rucene::search::scorer::{Scorer, ScorerAsIterator};
use rucene::search::ScoreMode;
use rucene::util::FixedBitSet;
use rucene_test_framework::util::TestUtil;

use crate::core_support::{assert_array_equals, assert_equals, class, random, test};

/// `TestDisjunctionDISIApproximation`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.search.TestDisjunctionDISIApproximation",
        vec![
            test("testDocIDRunEnd", test_doc_id_run_end),
            test(
                "testDocIDRunEndOnlyUsesLeadIteratorsWhenBothClausesMatchAndOtherHasLongerRun",
                test_doc_id_run_end_only_uses_lead_iterators_when_both_clauses_match_and_other_has_longer_run,
            ),
            test(
                "testDocIDRunEndDoesNotScanOtherIterators",
                test_doc_id_run_end_does_not_scan_other_iterators,
            ),
            test("testIntoArray", test_into_array),
            test("testIntoArrayReturnsSameDocsAsNextDoc", test_into_array_returns_same_docs_as_next_doc),
            test("testIntoArrayLoadsWindowsThroughTheWrappers", test_into_array_loads_windows_through_the_wrappers),
        ],
    )
}

/// `new ConstantScoreScorer(1f, ScoreMode.COMPLETE_NO_SCORES, DocIdSetIterator.range(min, max))`.
fn scorer(min: i32, max: i32) -> Result<Box<dyn Scorer>> {
    Ok(Box::new(ConstantScoreScorer::from_iterator(
        1.0,
        ScoreMode::COMPLETE_NO_SCORES,
        Box::new(range(min, max)?),
    )))
}

fn three_clauses(lead_cost: i64) -> Result<DisjunctionDISIApproximation> {
    let scorer1 = scorer(10_000, 30_000)?;
    let scorer2 = scorer(20_000, 50_000)?;
    let scorer3 = scorer(60_000, 60_001)?;
    Ok(DisjunctionDISIApproximation::new(
        vec![
            DisiWrapper::new(scorer1, false),
            DisiWrapper::new(scorer2, false),
            DisiWrapper::new(scorer3, false),
        ],
        lead_cost,
    ))
}

fn test_doc_id_run_end() -> Result<()> {
    // High enough to keep all clauses in the lead heap.
    let mut iterator = three_clauses(100_000)?;
    assert_equals(&10_000, &iterator.next_doc()?);
    assert_equals(&30_000, &iterator.doc_id_run_end()?);
    assert_equals(&25_000, &iterator.advance(25_000)?);
    assert_equals(&50_000, &iterator.doc_id_run_end()?);
    assert_equals(&60_000, &iterator.advance(50_000)?);
    assert_equals(&60_001, &iterator.doc_id_run_end()?);
    Ok(())
}

fn test_doc_id_run_end_only_uses_lead_iterators_when_both_clauses_match_and_other_has_longer_run(
) -> Result<()> {
    let heap_scorer = scorer(100, 110)?;
    let other_iterator_scorer = scorer(100, 200)?;
    let mut iterator = DisjunctionDISIApproximation::new(
        vec![
            DisiWrapper::new(heap_scorer, false),
            DisiWrapper::new(other_iterator_scorer, false),
        ],
        // Low enough to put the shorter, lower-cost clause in the lead heap and the longer,
        // higher-cost clause in otherIterators.
        10,
    );
    // Both clauses match doc 100, but the longer otherIterator run is ignored.
    assert_equals(&100, &iterator.next_doc()?);
    assert_equals(&110, &iterator.doc_id_run_end()?);
    Ok(())
}

fn test_doc_id_run_end_does_not_scan_other_iterators() -> Result<()> {
    let mut iterator = three_clauses(1)?;
    assert_equals(&10_000, &iterator.next_doc()?);
    assert_equals(&10_001, &iterator.doc_id_run_end()?);
    assert_equals(&25_000, &iterator.advance(25_000)?);
    assert_equals(&25_001, &iterator.doc_id_run_end()?);
    assert_equals(&60_000, &iterator.advance(50_000)?);
    assert_equals(&60_001, &iterator.doc_id_run_end()?);
    Ok(())
}

/// `disjunction(leadCost, DocIdSetIterator.range(..), ..)`.
fn disjunction(lead_cost: i64, ranges: &[(i32, i32)]) -> Result<DisjunctionDISIApproximation> {
    let mut wrappers = Vec::with_capacity(ranges.len());
    for &(min, max) in ranges {
        wrappers.push(DisiWrapper::new(scorer(min, max)?, false));
    }
    Ok(DisjunctionDISIApproximation::new(wrappers, lead_cost))
}

fn test_into_array() -> Result<()> {
    let mut iterator = disjunction(100_000, &[(10, 20), (15, 30)])?;
    assert_equals(&10, &iterator.next_doc()?);

    // The bulk window is bounded by the length of the target array, so that no match is dropped.
    let mut docs = [0; 8];
    assert_equals(&8, &iterator.into_array(NO_MORE_DOCS, &mut docs)?);
    assert_array_equals(&[10, 11, 12, 13, 14, 15, 16, 17], &docs);
    assert_equals(&18, &iterator.doc_id());

    let mut docs = [0; 64];
    assert_equals(&12, &iterator.into_array(NO_MORE_DOCS, &mut docs)?);
    for (i, doc) in docs[..12].iter().enumerate() {
        assert_equals(&(18 + i as i32), doc);
    }
    assert_equals(&NO_MORE_DOCS, &iterator.doc_id());
    assert_equals(&0, &iterator.into_array(NO_MORE_DOCS, &mut docs)?);
    Ok(())
}

fn test_into_array_returns_same_docs_as_next_doc() -> Result<()> {
    for _iter in 0..100 {
        let max_doc = TestUtil::next_int(&*random(), 1, 20_000);
        let num_clauses = TestUtil::next_int(&*random(), 2, 5);
        let ranges: Vec<(i32, i32)> = (0..num_clauses)
            .map(|_| {
                let min = random().next_int_bound(max_doc);
                (min, TestUtil::next_int(&*random(), min + 1, max_doc + 1))
            })
            .collect();
        let lead_cost = if random().next_boolean() { 1 } else { i64::MAX };

        let mut expected = Vec::new();
        let mut reference = disjunction(lead_cost, &ranges)?;
        let mut doc = reference.next_doc()?;
        while doc != NO_MORE_DOCS {
            expected.push(doc);
            doc = reference.next_doc()?;
        }

        // #intoArray loads doc IDs by windows rather than one at a time, so it may return fewer
        // doc IDs per call than the default implementation. It must still return the exact same
        // doc IDs overall, and never return an empty array while doc IDs below upTo remain.
        let mut actual = Vec::new();
        let mut iterator = disjunction(lead_cost, &ranges)?;
        iterator.next_doc()?;
        while iterator.doc_id() != NO_MORE_DOCS {
            let mut docs = vec![0; TestUtil::next_int(&*random(), 1, 4096) as usize];
            let up_to = iterator.doc_id() + random().next_int_bound(5_000);
            let size = iterator.into_array(up_to, &mut docs)?;
            if size == 0 {
                Assert::assert_true(iterator.doc_id() >= up_to);
                continue;
            }
            Assert::assert_true(size <= docs.len());
            for &doc in &docs[..size] {
                Assert::assert_true(doc < up_to);
                actual.push(doc);
            }
            Assert::assert_true(iterator.doc_id() > docs[size - 1]);
        }
        assert_equals(&expected, &actual);
    }
    Ok(())
}

/// A range that counts its `intoBitSet` calls.
struct CountingRange {
    inner: Box<dyn DocIdSetIterator>,
    loads: Arc<AtomicI32>,
}

impl DocIdSetIterator for CountingRange {
    fn doc_id(&self) -> i32 {
        self.inner.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.inner.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.inner.advance(target)
    }

    fn cost(&self) -> i64 {
        self.inner.cost()
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        self.loads.fetch_add(1, Ordering::Relaxed);
        self.inner.into_bit_set(up_to, bit_set, offset)
    }
}

/// Not in Lucene: the windowed `intoArray` is reached through a
/// `Box<dyn DocIdSetIterator>` and through the iterator view of a scorer. The
/// default body would call `nextDoc()` and never load a clause.
fn test_into_array_loads_windows_through_the_wrappers() -> Result<()> {
    for through_scorer in [false, true] {
        let loads = Arc::new(AtomicI32::new(0));
        let clause = |min, max| -> Result<DisiWrapper> {
            Ok(DisiWrapper::new(
                Box::new(ConstantScoreScorer::from_iterator(
                    1.0,
                    ScoreMode::COMPLETE_NO_SCORES,
                    Box::new(CountingRange {
                        inner: Box::new(range(min, max)?),
                        loads: Arc::clone(&loads),
                    }),
                )),
                false,
            ))
        };
        let approximation: Box<dyn DocIdSetIterator> = Box::new(DisjunctionDISIApproximation::new(
            vec![clause(0, 200)?, clause(100, 300)?],
            100_000,
        ));
        let mut iterator: Box<dyn DocIdSetIterator> = if through_scorer {
            Box::new(ScorerAsIterator::new(Box::new(
                ConstantScoreScorer::from_iterator(
                    1.0,
                    ScoreMode::COMPLETE_NO_SCORES,
                    approximation,
                ),
            )))
        } else {
            approximation
        };
        assert_equals(&0, &iterator.next_doc()?);
        let mut docs = [0; 64];
        assert_equals(&64, &iterator.into_array(NO_MORE_DOCS, &mut docs)?);
        assert_equals(&63, &docs[63]);
        assert_equals(&64, &iterator.doc_id());
        assert_equals(&1, &loads.load(Ordering::Relaxed));
    }
    Ok(())
}
