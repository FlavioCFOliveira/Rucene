//! Port of `lucene/core/src/test/org/apache/lucene/search/TestDenseConjunctionBulkScorer.java`.
//!
//! Java's `new DenseConjunctionBulkScorer(List<DocIdSetIterator>,
//! List<TwoPhaseIterator>, maxDoc, score)` is Rucene's
//! `DenseConjunctionBulkScorer::new(Vec<ConjunctionMember>, …)`: the two Java
//! lists are passed as one member list, plain iterators first, in the order
//! of the Java lists (`dense` below).

use std::sync::atomic::{AtomicI32, AtomicI64, Ordering};
use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::error::Result;
use rucene::search::constant_score_scorer::ConstantScoreScorer;
use rucene::search::doc_id_set_iterator as disi;
use rucene::search::scorable::Scorable;
use rucene::search::scorer::ScorerAsTwoPhaseIterator;
use rucene::search::{
    BulkScorer, CollectionError, CollectionResult, ConjunctionMember, DenseConjunctionBulkScorer,
    DocIdSetIterator, DocIdStream, FilterDocIdSetIterator, LeafCollector, ScoreMode,
    TwoPhaseIterator, NO_MORE_DOCS, WINDOW_SIZE,
};
use rucene::util::bit_set::{BitSet, BitSetIterator};
use rucene::util::{Bits, FixedBitSet};
use rucene_test_framework::search::asserting_bulk_scorer::AssertingBulkScorer;
use rucene_test_framework::search::random_approximation_query::RandomTwoPhaseView;

use crate::core_support::{assert_array_equals, assert_equals, class, random, shuffle, test};

/// `TestDenseConjunctionBulkScorer`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.search.TestDenseConjunctionBulkScorer",
        vec![
            test("testSameMatches", test_same_matches),
            test("testApplyAcceptDocs", test_apply_accept_docs),
            test("testEmptyIntersection", test_empty_intersection),
            test("testClustered", test_clustered),
            test("testSparseAfter2ndClause", test_sparse_after2nd_clause),
            test("testMatchAllNoLiveDocs", test_match_all_no_live_docs),
            test("testMatchAllWithLiveDocs", test_match_all_with_live_docs),
            test("testOneClauseNoLiveDocs", test_one_clause_no_live_docs),
            test("testOneClauseWithLiveDocs", test_one_clause_with_live_docs),
            test(
                "testStopOnMinCompetitiveScore",
                test_stop_on_min_competitive_score,
            ),
            test(
                "testTwoPhaseRunCollectedAsRange",
                test_two_phase_run_collected_as_range,
            ),
            test("testRangeIntersection", test_range_intersection),
            test(
                "testRangeIntersectionWithLiveDocs",
                test_range_intersection_with_live_docs,
            ),
            test("testMixedRangeIntersection", test_mixed_range_intersection),
            test(
                "testMixedRangeIntersectionWithLiveDocs",
                test_mixed_range_intersection_with_live_docs,
            ),
            test("testTwoPhaseIterators", test_two_phase_iterators),
            test(
                "testTwoPhaseIteratorsWithLiveDocs",
                test_two_phase_iterators_with_live_docs,
            ),
            test("testMixedTwoPhaseIterators", test_mixed_two_phase_iterators),
            test(
                "testTwoPhaseRangeIntersection",
                test_two_phase_range_intersection,
            ),
            test(
                "testMixedTwoPhaseRangeIntersection",
                test_mixed_two_phase_range_intersection,
            ),
            test(
                "testMixedRangeIntersectionTwoPhase1",
                test_mixed_range_intersection_two_phase1,
            ),
            test(
                "testMixedRangeIntersectionTwoPhase2",
                test_mixed_range_intersection_two_phase2,
            ),
            test(
                "testTwoPhaseDefaultRunEndIsPartitionInvariant",
                test_two_phase_default_run_end_is_partition_invariant,
            ),
            test(
                "testTwoPhaseIteratorsOrderedByMatchCost",
                test_two_phase_iterators_ordered_by_match_cost,
            ),
            test(
                "testLongRunWithLiveDocsIsScannedOnce",
                test_long_run_with_live_docs_is_scanned_once,
            ),
            test(
                "testLongRunWithSparseClauseIsScannedOnce",
                test_long_run_with_sparse_clause_is_scanned_once,
            ),
            test(
                "testApplyMaskOverrideIsReachedThroughTheWrappers",
                test_apply_mask_override_is_reached_through_the_wrappers,
            ),
        ],
    )
}

type Disi = Box<dyn DocIdSetIterator>;
type Tpi = Box<dyn TwoPhaseIterator>;

/// `new BitSetIterator(bits, bits.approximateCardinality())`.
fn bsi(bits: &Arc<FixedBitSet>) -> Result<Disi> {
    let cost = bits.approximate_cardinality() as i64;
    Ok(Box::new(BitSetIterator::new(
        Arc::clone(bits) as Arc<dyn BitSet>,
        cost,
    )?))
}

/// `new BitSetIterator(bits, cost)`.
fn bsi_cost(bits: &Arc<FixedBitSet>, cost: i64) -> Result<Disi> {
    Ok(Box::new(BitSetIterator::new(
        Arc::clone(bits) as Arc<dyn BitSet>,
        cost,
    )?))
}

/// `new RandomTwoPhaseView(random(), disi)`.
fn rtpv(disi: Disi) -> Tpi {
    Box::new(RandomTwoPhaseView::new(random(), disi))
}

/// `DocIdSetIterator.range(min, max)`.
fn range(min: i32, max: i32) -> Result<Disi> {
    Ok(Box::new(disi::range(min, max)?))
}

/// `new DenseConjunctionBulkScorer(iterators, twoPhases, maxDoc, 0f)`.
fn dense(iterators: Vec<Disi>, two_phases: Vec<Tpi>, max_doc: i32) -> Result<Box<dyn BulkScorer>> {
    let mut members: Vec<ConjunctionMember> = iterators
        .into_iter()
        .map(ConjunctionMember::from_iterator)
        .collect();
    members.extend(
        two_phases
            .into_iter()
            .map(ConjunctionMember::from_two_phase),
    );
    Ok(Box::new(DenseConjunctionBulkScorer::new(
        members, max_doc, 0.0,
    )?))
}

/// `AssertingBulkScorer.wrap(random(), scorer, maxDoc)`.
fn asserting(scorer: Box<dyn BulkScorer>, max_doc: i32) -> Box<dyn BulkScorer> {
    AssertingBulkScorer::wrap(random(), Some(scorer), max_doc).expect("non-null scorer")
}

/// `scorer.score(collector, acceptDocs, 0, NO_MORE_DOCS)`.
fn score(
    scorer: &mut dyn BulkScorer,
    collector: &mut dyn LeafCollector,
    accept_docs: Option<&dyn Bits>,
) -> Result<()> {
    scorer
        .score(collector, accept_docs, 0, NO_MORE_DOCS)
        .map_err(CollectionError::into_lucene_error)?;
    Ok(())
}

/// The anonymous `LeafCollector` that sets each collected doc in `result`.
struct ResultCollector<'a> {
    result: &'a mut FixedBitSet,
}

impl LeafCollector for ResultCollector<'_> {
    fn set_scorer(&mut self, _scorer: &mut dyn Scorable) -> Result<()> {
        Ok(())
    }

    fn collect(&mut self, doc: i32, _scorer: &mut dyn Scorable) -> CollectionResult<()> {
        self.result.set(doc as usize);
        Ok(())
    }
}

/// Scores `scorer` into a new `FixedBitSet(maxDoc)` through
/// [`ResultCollector`].
fn collect_result(
    scorer: &mut dyn BulkScorer,
    max_doc: i32,
    accept_docs: Option<&dyn Bits>,
) -> Result<FixedBitSet> {
    let mut result = FixedBitSet::new(max_doc as usize);
    score(
        scorer,
        &mut ResultCollector {
            result: &mut result,
        },
        accept_docs,
    )?;
    Ok(result)
}

/// `private static class CountingLeafCollector implements LeafCollector`.
#[derive(Default)]
struct CountingLeafCollector {
    count: i32,
}

impl LeafCollector for CountingLeafCollector {
    fn set_scorer(&mut self, _scorer: &mut dyn Scorable) -> Result<()> {
        Ok(())
    }

    fn collect(&mut self, _doc: i32, _scorer: &mut dyn Scorable) -> CollectionResult<()> {
        self.count += 1;
        Ok(())
    }

    fn collect_stream(
        &mut self,
        stream: &mut dyn DocIdStream,
        _scorer: &mut dyn Scorable,
    ) -> CollectionResult<()> {
        self.count += stream.count()?;
        Ok(())
    }
}

/// Scores `scorer` through a new [`CountingLeafCollector`] and returns its
/// count.
fn count(scorer: &mut dyn BulkScorer, accept_docs: Option<&dyn Bits>) -> Result<i32> {
    let mut collector = CountingLeafCollector::default();
    score(scorer, &mut collector, accept_docs)?;
    Ok(collector.count)
}

/// A new `FixedBitSet(maxDoc)` with every `step`-th bit from `start` below
/// `end` set (`for (int i = start; i < end; i += step) bits.set(i)`).
fn stepped(max_doc: i32, start: i32, end: i32, step: i32) -> FixedBitSet {
    let mut bits = FixedBitSet::new(max_doc as usize);
    let mut i = start;
    while i < end {
        bits.set(i as usize);
        i += step;
    }
    bits
}

fn words(bits: &FixedBitSet) -> Vec<u64> {
    bits.get_bits()
        .iter()
        .map(|w| w.load(Ordering::Relaxed))
        .collect()
}

fn test_same_matches() -> Result<()> {
    let max_doc = 100_000;
    let mut clause1 = FixedBitSet::new(max_doc as usize);
    let mut clause2 = FixedBitSet::new(max_doc as usize);
    let mut clause3 = FixedBitSet::new(max_doc as usize);
    let mut i = 0;
    while i < max_doc {
        clause1.set(i as usize);
        clause2.set(i as usize);
        clause3.set(i as usize);
        i += 2;
    }
    let (clause1, clause2, clause3) = (Arc::new(clause1), Arc::new(clause2), Arc::new(clause3));
    let scorer = dense(
        vec![bsi(&clause1)?, bsi(&clause2)?, bsi(&clause3)?],
        vec![],
        max_doc,
    )?;
    // AssertingBulkScorer randomly splits the scored range into smaller ranges
    let mut scorer = asserting(scorer, max_doc);
    let result = collect_result(&mut *scorer, max_doc, None)?;

    assert_equals(&*clause1, &result);

    // Now exercise DocIdStream.count()
    let mut scorer = dense(
        vec![bsi(&clause1)?, bsi(&clause2)?, bsi(&clause3)?],
        vec![],
        max_doc,
    )?;
    assert_equals(&(clause1.cardinality() as i32), &count(&mut *scorer, None)?);
    Ok(())
}

fn test_apply_accept_docs() -> Result<()> {
    let max_doc = 100_000;
    let mut clause1 = FixedBitSet::new(max_doc as usize);
    let mut clause2 = FixedBitSet::new(max_doc as usize);
    clause1.set_range(0, max_doc as usize);
    clause2.set_range(0, max_doc as usize);
    let accept_docs = stepped(max_doc, 0, max_doc, 2);
    let (clause1, clause2) = (Arc::new(clause1), Arc::new(clause2));
    let scorer = dense(vec![bsi(&clause1)?, bsi(&clause2)?], vec![], max_doc)?;
    // AssertingBulkScorer randomly splits the scored range into smaller ranges
    let mut scorer = asserting(scorer, max_doc);
    let result = collect_result(&mut *scorer, max_doc, Some(&accept_docs))?;

    assert_equals(&accept_docs, &result);

    // Now exercise DocIdStream.count()
    let mut scorer = dense(vec![bsi(&clause1)?, bsi(&clause2)?], vec![], max_doc)?;
    assert_equals(
        &(accept_docs.cardinality() as i32),
        &count(&mut *scorer, Some(&accept_docs))?,
    );
    Ok(())
}

fn test_empty_intersection() -> Result<()> {
    let max_doc = 100_000;
    let mut clause1 = FixedBitSet::new(max_doc as usize);
    let mut clause2 = FixedBitSet::new(max_doc as usize);
    let mut i = 0;
    while i < max_doc - 1 {
        clause1.set(i as usize);
        clause2.set((i + 1) as usize);
        i += 2;
    }
    let (clause1, clause2) = (Arc::new(clause1), Arc::new(clause2));
    let scorer = dense(vec![bsi(&clause1)?, bsi(&clause2)?], vec![], max_doc)?;
    // AssertingBulkScorer randomly splits the scored range into smaller ranges
    let mut scorer = asserting(scorer, max_doc);
    let result = collect_result(&mut *scorer, max_doc, None)?;

    Assert::assert_true(result.scan_is_empty());

    // Now exercise DocIdStream.count()
    let mut scorer = dense(vec![bsi(&clause1)?, bsi(&clause2)?], vec![], max_doc)?;
    assert_equals(&0, &count(&mut *scorer, None)?);
    Ok(())
}

fn test_clustered() -> Result<()> {
    let max_doc = 100_000;
    let mut clause1 = FixedBitSet::new(max_doc as usize);
    let mut clause2 = FixedBitSet::new(max_doc as usize);
    let mut clause3 = FixedBitSet::new(max_doc as usize);
    clause1.set_range(10_000, 90_000);
    clause2.set_range(0, 80_000);
    clause3.set_range(20_000, 100_000);
    let (clause1, clause2, clause3) = (Arc::new(clause1), Arc::new(clause2), Arc::new(clause3));
    let scorer = dense(
        vec![bsi(&clause1)?, bsi(&clause2)?, bsi(&clause3)?],
        vec![],
        max_doc,
    )?;
    // AssertingBulkScorer randomly splits the scored range into smaller ranges
    let mut scorer = asserting(scorer, max_doc);
    let result = collect_result(&mut *scorer, max_doc, None)?;

    let mut expected = FixedBitSet::new(max_doc as usize);
    expected.set_range(20_000, 80_000);
    assert_array_equals(&words(&expected), &words(&result));
    assert_equals(&expected, &result);

    // Now exercise DocIdStream.count()
    let mut scorer = dense(
        vec![bsi(&clause1)?, bsi(&clause2)?, bsi(&clause3)?],
        vec![],
        max_doc,
    )?;
    assert_equals(
        &(expected.cardinality() as i32),
        &count(&mut *scorer, None)?,
    );
    Ok(())
}

fn test_sparse_after2nd_clause() -> Result<()> {
    let max_doc = 100_000;
    // 13 and 17 are primes, so their only intersection is on multiples of both 13 and 17
    // Likewise, 19 is prime, so the only intersection of the conjunction is on multiples of 13, 17
    // and 19
    let clause1 = Arc::new(stepped(max_doc, 0, max_doc, 13));
    let clause2 = Arc::new(stepped(max_doc, 0, max_doc, 17));
    let clause3 = Arc::new(stepped(max_doc, 0, max_doc, 19));
    let scorer = dense(
        vec![bsi(&clause1)?, bsi(&clause2)?, bsi(&clause3)?],
        vec![],
        max_doc,
    )?;
    // AssertingBulkScorer randomly splits the scored range into smaller ranges
    let mut scorer = asserting(scorer, max_doc);
    let result = collect_result(&mut *scorer, max_doc, None)?;

    let expected = stepped(max_doc, 0, max_doc, 13 * 17 * 19);
    assert_equals(&expected, &result);

    // Now exercise DocIdStream.count()
    let mut scorer = dense(
        vec![bsi(&clause1)?, bsi(&clause2)?, bsi(&clause3)?],
        vec![],
        max_doc,
    )?;
    assert_equals(
        &(expected.cardinality() as i32),
        &count(&mut *scorer, None)?,
    );
    Ok(())
}

fn test_match_all_no_live_docs() -> Result<()> {
    let max_doc = 100_000;
    let scorer = dense(vec![Box::new(disi::all(max_doc)?)], vec![], max_doc)?;
    // AssertingBulkScorer randomly splits the scored range into smaller ranges
    let mut scorer = asserting(scorer, max_doc);
    let mut result = collect_result(&mut *scorer, max_doc, None)?;

    result.flip_range(0, max_doc as usize);
    assert_equals(&NO_MORE_DOCS, &BitSet::next_set_bit(&result, 0));

    // Now exercise DocIdStream.count()
    let mut scorer = dense(vec![Box::new(disi::all(max_doc)?)], vec![], max_doc)?;
    assert_equals(&max_doc, &count(&mut *scorer, None)?);
    Ok(())
}

fn test_match_all_with_live_docs() -> Result<()> {
    let max_doc = 100_000;
    let scorer = dense(vec![Box::new(disi::all(max_doc)?)], vec![], max_doc)?;
    // AssertingBulkScorer randomly splits the scored range into smaller ranges
    let mut scorer = asserting(scorer, max_doc);
    let mut accept_docs = stepped(max_doc, 30_000, max_doc, 3);
    accept_docs.set_range(10_000, 20_000);
    let result = collect_result(&mut *scorer, max_doc, Some(&accept_docs))?;

    assert_equals(&accept_docs, &result);

    // Now exercise DocIdStream.count()
    let mut scorer = dense(vec![Box::new(disi::all(max_doc)?)], vec![], max_doc)?;
    assert_equals(
        &(accept_docs.cardinality() as i32),
        &count(&mut *scorer, Some(&accept_docs))?,
    );
    Ok(())
}

fn test_one_clause_no_live_docs() -> Result<()> {
    let max_doc = 100_000;
    let clause1 = Arc::new(stepped(max_doc, 0, max_doc, 2));
    let scorer = dense(vec![bsi(&clause1)?], vec![], max_doc)?;
    // AssertingBulkScorer randomly splits the scored range into smaller ranges
    let mut scorer = asserting(scorer, max_doc);
    let result = collect_result(&mut *scorer, max_doc, None)?;

    assert_equals(&*clause1, &result);

    // Now exercise DocIdStream.count()
    let mut scorer = dense(vec![bsi(&clause1)?], vec![], max_doc)?;
    assert_equals(&(clause1.cardinality() as i32), &count(&mut *scorer, None)?);
    Ok(())
}

fn test_one_clause_with_live_docs() -> Result<()> {
    let max_doc = 100_000;
    let clause1 = Arc::new(stepped(max_doc, 0, max_doc, 2));
    let scorer = dense(vec![bsi(&clause1)?], vec![], max_doc)?;
    // AssertingBulkScorer randomly splits the scored range into smaller ranges
    let mut scorer = asserting(scorer, max_doc);
    let mut accept_docs = stepped(max_doc, 30_000, max_doc, 3);
    accept_docs.set_range(10_000, 20_000);
    let result = collect_result(&mut *scorer, max_doc, Some(&accept_docs))?;

    let mut expected = FixedBitSet::new(max_doc as usize);
    expected.or_set(&accept_docs);
    expected.and(&clause1);
    assert_equals(&expected, &result);

    // Now exercise DocIdStream.count()
    let mut scorer = dense(vec![bsi(&clause1)?], vec![], max_doc)?;
    assert_equals(
        &(expected.cardinality() as i32),
        &count(&mut *scorer, Some(&accept_docs))?,
    );
    Ok(())
}

/// The anonymous `LeafCollector` of `testStopOnMinCompetitiveScore`; the
/// scorable Java stores in `setScorer` is the one each `collect` receives.
struct MinCompetitiveCollector<'a> {
    result: &'a mut FixedBitSet,
}

impl LeafCollector for MinCompetitiveCollector<'_> {
    fn set_scorer(&mut self, _scorer: &mut dyn Scorable) -> Result<()> {
        Ok(())
    }

    fn collect(&mut self, doc: i32, scorable: &mut dyn Scorable) -> CollectionResult<()> {
        self.result.set(doc as usize);
        if doc == 50_000 {
            // `Float.MIN_VALUE`.
            scorable.set_min_competitive_score(f32::from_bits(1))?;
        }
        // It should never go above the doc when setMinCompetitiveScore was called, plus the
        // window size
        Assert::assert_true(doc < 50_000 + WINDOW_SIZE);
        Ok(())
    }
}

fn test_stop_on_min_competitive_score() -> Result<()> {
    let max_doc = 100_000;
    let clause1 = Arc::new(stepped(max_doc, 0, max_doc, 2));
    let clause2 = Arc::new(stepped(max_doc, 0, max_doc, 5));
    let scorer = dense(vec![bsi(&clause1)?, bsi(&clause2)?], vec![], max_doc)?;
    // AssertingBulkScorer randomly splits the scored range into smaller ranges
    let mut scorer = asserting(scorer, max_doc);
    let mut result = FixedBitSet::new(max_doc as usize);
    score(
        &mut *scorer,
        &mut MinCompetitiveCollector {
            result: &mut result,
        },
        None,
    )?;
    Ok(())
}

/// The anonymous `TwoPhaseIterator` of `testTwoPhaseRunCollectedAsRange`.
struct RunTwoPhase {
    approximation: Disi,
}

impl TwoPhaseIterator for RunTwoPhase {
    fn approximation(&mut self) -> &mut dyn DocIdSetIterator {
        &mut *self.approximation
    }

    fn approximation_ref(&self) -> &dyn DocIdSetIterator {
        &*self.approximation
    }

    fn matches(&mut self) -> Result<bool> {
        Ok(true) // every doc in the run matches, like a YES block
    }

    fn match_cost(&self) -> f32 {
        1.0
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        self.approximation().doc_id_run_end()
    }
}

/// The anonymous `LeafCollector` of `testTwoPhaseRunCollectedAsRange`.
struct RangeOnlyCollector<'a> {
    collected_via_range: &'a mut [i32; 1],
}

impl LeafCollector for RangeOnlyCollector<'_> {
    fn set_scorer(&mut self, _scorer: &mut dyn Scorable) -> Result<()> {
        Ok(())
    }

    fn collect(&mut self, _doc: i32, _scorer: &mut dyn Scorable) -> CollectionResult<()> {
        Assert::fail("a fully-matching run must be collected via collectRange, not per-doc")
    }

    fn collect_stream(
        &mut self,
        _stream: &mut dyn DocIdStream,
        _scorer: &mut dyn Scorable,
    ) -> CollectionResult<()> {
        Assert::fail(
            "a fully-matching run must be collected via collectRange, not as a bit-set stream",
        )
    }

    fn collect_range(
        &mut self,
        min: i32,
        max: i32,
        _scorer: &mut dyn Scorable,
    ) -> CollectionResult<()> {
        Assert::assert_true(min >= 10_000);
        Assert::assert_true(max <= 60_000);
        self.collected_via_range[0] += max - min;
        Ok(())
    }
}

/// A two-phase clause that reports a real `TwoPhaseIterator#docIDRunEnd()`
/// run — as `DocValuesRangeIterator`'s block iterator does for
/// fully-matching YES blocks — must be collected via
/// `LeafCollector#collectRange`, never materialized into a bit set or
/// visited per-doc. This guards the collectRange fast path for doc-values
/// ranges: the two-phase unification routes ranges through this scorer as
/// two-phase clauses, so the run has to survive `DisiWrapper#docIDRunEnd()`
/// delegating to the two-phase. The existing two-phase tests use
/// `RandomTwoPhaseView`, whose approximation reports no run, so they
/// exercise only the bit-set path.
fn test_two_phase_run_collected_as_range() -> Result<()> {
    let max_doc = 100_000;
    let two_phase: Tpi = Box::new(RunTwoPhase {
        approximation: range(10_000, 60_000)?,
    });
    let mut scorer = dense(vec![], vec![two_phase], max_doc)?;
    let mut collected_via_range = [0];
    score(
        &mut *scorer,
        &mut RangeOnlyCollector {
            collected_via_range: &mut collected_via_range,
        },
        None,
    )?;
    assert_equals(&50_000, &collected_via_range[0]);
    Ok(())
}

/// The anonymous `LeafCollector` of `testRangeIntersection`: matches are
/// collected as a single `DocIdStream`.
struct SingleStreamCollector {
    called: bool,
    expected: i32,
}

impl LeafCollector for SingleStreamCollector {
    fn set_scorer(&mut self, _scorer: &mut dyn Scorable) -> Result<()> {
        Ok(())
    }

    fn collect(&mut self, _doc: i32, _scorer: &mut dyn Scorable) -> CollectionResult<()> {
        Assert::fail_without_message()
    }

    fn collect_stream(
        &mut self,
        stream: &mut dyn DocIdStream,
        _scorer: &mut dyn Scorable,
    ) -> CollectionResult<()> {
        Assert::assert_false(self.called);
        self.called = true;
        let expected = &mut self.expected;
        stream.for_each(&mut |doc: i32| -> CollectionResult<()> {
            assert_equals(&*expected, &doc);
            *expected += 1;
            Ok(())
        })
    }

    fn finish(&mut self) -> Result<()> {
        assert_equals(&60_001, &self.expected);
        Ok(())
    }
}

fn test_range_intersection() -> Result<()> {
    let max_doc = 100_000;
    let clause1 = range(10_000, 60_000)?;
    let clause2 = range(30_000, 80_000)?;
    let mut clauses = vec![clause1, clause2];
    shuffle(&mut clauses, &*random());

    let mut scorer = dense(clauses, vec![], max_doc)?;
    // Matches are collected as a single DocIdStream
    score(
        &mut *scorer,
        &mut SingleStreamCollector {
            called: false,
            expected: 30_000,
        },
        None,
    )?;

    let clause1 = range(10_000, 60_000)?;
    let clause2 = range(30_000, 80_000)?;
    let mut clauses = vec![clause1, clause2];
    shuffle(&mut clauses, &*random());
    let mut scorer = dense(clauses, vec![], max_doc)?;
    assert_equals(&30_000, &count(&mut *scorer, None)?);
    Ok(())
}

fn test_range_intersection_with_live_docs() -> Result<()> {
    let max_doc = 100_000;
    let clause1 = range(10_000, 60_000)?;
    let clause2 = range(30_000, 80_000)?;
    let mut clauses = vec![clause1, clause2];
    shuffle(&mut clauses, &*random());

    let accept_docs = stepped(max_doc, 0, max_doc, 2);

    let scorer = dense(clauses, vec![], max_doc)?;
    // AssertingBulkScorer randomly splits the scored range into smaller ranges
    let mut scorer = asserting(scorer, max_doc);
    let result = collect_result(&mut *scorer, max_doc, Some(&accept_docs))?;

    let expected = stepped(max_doc, 30_000, 60_000, 2);
    assert_equals(&expected, &result);

    // Now exercise DocIdStream.count()
    let clause1 = range(10_000, 60_000)?;
    let clause2 = range(30_000, 80_000)?;
    let mut clauses = vec![clause1, clause2];
    shuffle(&mut clauses, &*random());
    let mut scorer = dense(clauses, vec![], max_doc)?;
    assert_equals(
        &(expected.cardinality() as i32),
        &count(&mut *scorer, Some(&accept_docs))?,
    );
    Ok(())
}

/// The anonymous `FilterDocIdSetIterator` of `testMixedRangeIntersection`.
struct NoIntoBitSetIterator {
    filter: FilterDocIdSetIterator,
}

impl DocIdSetIterator for NoIntoBitSetIterator {
    fn doc_id(&self) -> i32 {
        self.filter.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.filter.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.filter.advance(target)
    }

    fn cost(&self) -> i64 {
        self.filter.cost()
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        self.filter.inner.doc_id_run_end()
    }

    fn into_bit_set(
        &mut self,
        _up_to: i32,
        _bit_set: &mut FixedBitSet,
        _offset: i32,
    ) -> Result<()> {
        Assert::fail(
            "intoBitSet should not be called if scoring windows get aligned with #docIDRunEnd",
        )
    }
}

fn test_mixed_range_intersection() -> Result<()> {
    let max_doc = 80_000;
    let clause2 = Arc::new(stepped(max_doc, 0, max_doc, 2));
    let range_iterator: Disi = Box::new(NoIntoBitSetIterator {
        filter: FilterDocIdSetIterator::new(range(10_000, 50_000)?),
    });
    let mut clauses = vec![range_iterator, bsi_cost(&clause2, 40_000)?];
    shuffle(&mut clauses, &*random());
    let mut scorer = dense(clauses, vec![], max_doc)?;
    let result = collect_result(&mut *scorer, max_doc, None)?;

    let expected = stepped(max_doc, 10_000, 50_000, 2);
    assert_equals(&expected, &result);

    // Now exercise DocIdStream.count()
    let mut clauses = vec![range(10_000, 50_000)?, bsi_cost(&clause2, 40_000)?];
    shuffle(&mut clauses, &*random());
    let mut scorer = dense(clauses, vec![], max_doc)?;
    assert_equals(
        &(expected.cardinality() as i32),
        &count(&mut *scorer, None)?,
    );
    Ok(())
}

fn test_mixed_range_intersection_with_live_docs() -> Result<()> {
    let max_doc = 100_000;
    let clause2 = Arc::new(stepped(max_doc, 0, max_doc, 3));
    let mut clauses = vec![range(10_000, 60_000)?, bsi_cost(&clause2, 50_000)?];
    shuffle(&mut clauses, &*random());

    let accept_docs = stepped(max_doc, 0, max_doc, 2);

    let scorer = dense(clauses, vec![], max_doc)?;
    // AssertingBulkScorer randomly splits the scored range into smaller ranges
    let mut scorer = asserting(scorer, max_doc);
    let result = collect_result(&mut *scorer, max_doc, Some(&accept_docs))?;

    let expected = stepped(max_doc, 10_002, 60_000, 6);
    assert_equals(&expected, &result);

    // Now exercise DocIdStream.count()
    let mut clauses = vec![range(10_000, 60_000)?, bsi_cost(&clause2, 50_000)?];
    shuffle(&mut clauses, &*random());
    let mut scorer = dense(clauses, vec![], max_doc)?;
    assert_equals(
        &(expected.cardinality() as i32),
        &count(&mut *scorer, Some(&accept_docs))?,
    );
    Ok(())
}

fn test_two_phase_iterators() -> Result<()> {
    let max_doc = 100_000;
    let clause1 = Arc::new(stepped(max_doc, 0, max_doc, 3));
    let clause2 = Arc::new(stepped(max_doc, 0, max_doc, 5));
    let clause3 = Arc::new(stepped(max_doc, 0, max_doc, 7));
    let two_phases = vec![
        rtpv(bsi(&clause1)?),
        rtpv(bsi(&clause2)?),
        rtpv(bsi(&clause3)?),
    ];
    let scorer = dense(vec![], two_phases, max_doc)?;
    let mut scorer = asserting(scorer, max_doc);
    let result = collect_result(&mut *scorer, max_doc, None)?;

    let expected = stepped(max_doc, 0, max_doc, 3 * 5 * 7);
    assert_equals(&expected, &result);

    // Now exercise DocIdStream.count()
    let two_phases = vec![
        rtpv(bsi(&clause1)?),
        rtpv(bsi(&clause2)?),
        rtpv(bsi(&clause3)?),
    ];
    let mut scorer = dense(vec![], two_phases, max_doc)?;
    assert_equals(
        &(expected.cardinality() as i32),
        &count(&mut *scorer, None)?,
    );
    Ok(())
}

fn test_two_phase_iterators_with_live_docs() -> Result<()> {
    let max_doc = 100_000;
    let clause1 = Arc::new(stepped(max_doc, 0, max_doc, 3));
    let clause2 = Arc::new(stepped(max_doc, 0, max_doc, 5));
    let accept_docs = stepped(max_doc, 0, max_doc, 2);
    let two_phases = vec![rtpv(bsi(&clause1)?), rtpv(bsi(&clause2)?)];
    let scorer = dense(vec![], two_phases, max_doc)?;
    let mut scorer = asserting(scorer, max_doc);
    let result = collect_result(&mut *scorer, max_doc, Some(&accept_docs))?;

    let expected = stepped(max_doc, 0, max_doc, 2 * 3 * 5);
    assert_equals(&expected, &result);

    // Now exercise DocIdStream.count()
    let two_phases = vec![rtpv(bsi(&clause1)?), rtpv(bsi(&clause2)?)];
    let mut scorer = dense(vec![], two_phases, max_doc)?;
    assert_equals(
        &(expected.cardinality() as i32),
        &count(&mut *scorer, Some(&accept_docs))?,
    );
    Ok(())
}

fn test_mixed_two_phase_iterators() -> Result<()> {
    let max_doc = 100_000;
    let clause1 = Arc::new(stepped(max_doc, 0, max_doc, 3));
    let clause2 = Arc::new(stepped(max_doc, 0, max_doc, 5));
    let clause3 = Arc::new(stepped(max_doc, 0, max_doc, 7));
    let iterators = vec![bsi(&clause2)?];
    let two_phases = vec![rtpv(bsi(&clause1)?), rtpv(bsi(&clause3)?)];
    let scorer = dense(iterators, two_phases, max_doc)?;
    let mut scorer = asserting(scorer, max_doc);
    let result = collect_result(&mut *scorer, max_doc, None)?;

    let expected = stepped(max_doc, 0, max_doc, 3 * 5 * 7);
    assert_equals(&expected, &result);

    // Now exercise DocIdStream.count()
    let iterators = vec![bsi(&clause2)?];
    let two_phases = vec![rtpv(bsi(&clause1)?), rtpv(bsi(&clause3)?)];
    let mut scorer = dense(iterators, two_phases, max_doc)?;
    assert_equals(
        &(expected.cardinality() as i32),
        &count(&mut *scorer, None)?,
    );
    Ok(())
}

/// The anonymous `LeafCollector` of the two-phase range intersections:
/// matches arrive in order, as ranges and/or bit-set windows.
struct InOrderCollector {
    expected: i32,
}

impl LeafCollector for InOrderCollector {
    fn set_scorer(&mut self, _scorer: &mut dyn Scorable) -> Result<()> {
        Ok(())
    }

    fn collect(&mut self, doc: i32, _scorer: &mut dyn Scorable) -> CollectionResult<()> {
        assert_equals(&self.expected, &doc);
        self.expected += 1;
        Ok(())
    }

    fn collect_stream(
        &mut self,
        stream: &mut dyn DocIdStream,
        _scorer: &mut dyn Scorable,
    ) -> CollectionResult<()> {
        let expected = &mut self.expected;
        stream.for_each(&mut |doc: i32| -> CollectionResult<()> {
            assert_equals(&*expected, &doc);
            *expected += 1;
            Ok(())
        })
    }

    fn finish(&mut self) -> Result<()> {
        assert_equals(&60_001, &self.expected);
        Ok(())
    }
}

fn test_two_phase_range_intersection() -> Result<()> {
    let max_doc = 100_000;
    let clause1 = range(10_000, 60_000)?;
    let clause2 = range(30_000, 80_000)?;
    let clause3 = range(20_000, 70_000)?;
    let mut clauses = vec![rtpv(clause1), rtpv(clause2), rtpv(clause3)];
    shuffle(&mut clauses, &*random());

    let mut scorer = dense(vec![], clauses, max_doc)?;
    // Matches arrive in order, as ranges and/or bit-set windows.
    score(
        &mut *scorer,
        &mut InOrderCollector { expected: 30_000 },
        None,
    )?;

    let clause1 = range(10_000, 60_000)?;
    let clause2 = range(30_000, 80_000)?;
    let clause3 = range(20_000, 70_000)?;
    let mut clauses = vec![rtpv(clause1), rtpv(clause2), rtpv(clause3)];
    shuffle(&mut clauses, &*random());

    let mut scorer = dense(vec![], clauses, max_doc)?;
    assert_equals(&30_000, &count(&mut *scorer, None)?);
    Ok(())
}

fn test_mixed_two_phase_range_intersection() -> Result<()> {
    let max_doc = 100_000;
    let clause1 = range(10_000, 60_000)?;
    let clause2 = range(30_000, 80_000)?;
    let clause3 = range(20_000, 70_000)?;

    let two_phases = vec![rtpv(clause2), rtpv(clause3)];
    let mut scorer = dense(vec![clause1], two_phases, max_doc)?;
    // Matches arrive in order, as ranges and/or bit-set windows.
    score(
        &mut *scorer,
        &mut InOrderCollector { expected: 30_000 },
        None,
    )?;

    let clause1 = range(10_000, 60_000)?;
    let clause2 = range(30_000, 80_000)?;
    let clause3 = range(20_000, 70_000)?;

    let two_phases = vec![rtpv(clause2), rtpv(clause3)];
    let mut scorer = dense(vec![clause1], two_phases, max_doc)?;
    assert_equals(&30_000, &count(&mut *scorer, None)?);
    Ok(())
}

fn test_mixed_range_intersection_two_phase1() -> Result<()> {
    let max_doc = 100_000;
    let clause1 = range(10_000, 60_000)?;
    let clause2 = Arc::new(stepped(max_doc, 0, max_doc, 2));

    let iterators = vec![bsi_cost(&clause2, clause2.cardinality() as i64)?];
    let two_phases = vec![rtpv(clause1)];
    let scorer = dense(iterators, two_phases, max_doc)?;
    // AssertingBulkScorer randomly splits the scored range into smaller ranges
    let mut scorer = asserting(scorer, max_doc);
    let result = collect_result(&mut *scorer, max_doc, None)?;

    let expected = stepped(max_doc, 10_000, 60_000, 2);
    assert_equals(&expected, &result);

    // Now exercise DocIdStream.count()
    let clause1 = range(10_000, 60_000)?;
    let iterators = vec![bsi_cost(&clause2, clause2.cardinality() as i64)?];
    let two_phases = vec![rtpv(clause1)];
    let mut scorer = dense(iterators, two_phases, max_doc)?;
    assert_equals(
        &(expected.cardinality() as i32),
        &count(&mut *scorer, None)?,
    );
    Ok(())
}

fn test_mixed_range_intersection_two_phase2() -> Result<()> {
    let max_doc = 100_000;
    let clause1 = range(10_000, 60_000)?;
    let clause2 = Arc::new(stepped(max_doc, 0, max_doc, 2));

    let a = rtpv(clause1);
    let b = rtpv(bsi_cost(&clause2, clause2.cardinality() as i64)?);
    let scorer = dense(vec![], vec![a, b], max_doc)?;
    // AssertingBulkScorer randomly splits the scored range into smaller ranges
    let mut scorer = asserting(scorer, max_doc);
    let result = collect_result(&mut *scorer, max_doc, None)?;

    let expected = stepped(max_doc, 10_000, 60_000, 2);
    assert_equals(&expected, &result);

    // Now exercise DocIdStream.count()
    let clause1 = range(10_000, 60_000)?;
    let a = rtpv(clause1);
    let b = rtpv(bsi_cost(&clause2, clause2.cardinality() as i64)?);
    let mut scorer = dense(vec![], vec![a, b], max_doc)?;
    assert_equals(
        &(expected.cardinality() as i32),
        &count(&mut *scorer, None)?,
    );
    Ok(())
}

/// The anonymous `TwoPhaseIterator(DocIdSetIterator.all(maxDoc))` of the tests
/// below: it relies on the default `docIDRunEnd()` and counts its `matches()`
/// calls.
struct PredicateTwoPhase {
    approximation: Disi,
    matching: fn(i32) -> bool,
    match_cost: f32,
    calls: Arc<AtomicI32>,
}

impl PredicateTwoPhase {
    fn over_all(max_doc: i32, matching: fn(i32) -> bool, match_cost: f32) -> Self {
        Self {
            approximation: Box::new(disi::all(max_doc).expect("maxDoc is not negative")),
            matching,
            match_cost,
            calls: Arc::default(),
        }
    }
}

impl TwoPhaseIterator for PredicateTwoPhase {
    fn approximation(&mut self) -> &mut dyn DocIdSetIterator {
        &mut *self.approximation
    }

    fn approximation_ref(&self) -> &dyn DocIdSetIterator {
        &*self.approximation
    }

    fn matches(&mut self) -> Result<bool> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok((self.matching)(self.approximation.doc_id()))
    }

    fn match_cost(&self) -> f32 {
        self.match_cost
    }
}

/// A two-phase clause that relies on the default `docIDRunEnd()`, which reports
/// no matching run, because the current approximation doc is only a candidate
/// until `matches()` confirms it, must produce the same matches however the doc
/// space is split into scoring windows. That partition invariance is what
/// intra-segment search concurrency relies on: a segment scored in one pass and
/// the same segment scored as adjacent sub-ranges must agree. A per-doc
/// (width-1) partition is the strongest such split and forces every window to
/// go through `matches()` confirmation rather than the `collectRange` fast
/// path, which must never collect an unconfirmed doc.
fn test_two_phase_default_run_end_is_partition_invariant() -> Result<()> {
    let max_doc = 5_000;
    // The approximation is positioned on every doc; matches() confirms a non-trivial subset.
    let matching = |doc: i32| doc % 3 != 0;
    let new_two_phase_scorer = || {
        dense(
            vec![],
            vec![Box::new(PredicateTwoPhase::over_all(
                max_doc, matching, 1.0,
            ))],
            max_doc,
        )
    };

    let mut expected = FixedBitSet::new(max_doc as usize);
    for doc in 0..max_doc {
        if matching(doc) {
            expected.set(doc as usize);
        }
    }

    // Whole range in one pass.
    let single_pass = collect_result(&mut *new_two_phase_scorer()?, max_doc, None)?;
    assert_equals(&expected, &single_pass);

    // Same range as adjacent width-1 windows must collect exactly the same docs.
    let mut per_doc = FixedBitSet::new(max_doc as usize);
    let mut scorer = new_two_phase_scorer()?;
    let mut collector = ResultCollector {
        result: &mut per_doc,
    };
    for doc in 0..max_doc {
        scorer
            .score(&mut collector, None, doc, doc + 1)
            .map_err(CollectionError::into_lucene_error)?;
    }
    assert_equals(&expected, &per_doc);
    Ok(())
}

/// When two two-phase clauses tie on approximation cost, the scorer must still
/// confirm the clause with the cheaper `matchCost()` first, so that it thins
/// out candidates before the more expensive confirmation runs. The clauses are
/// passed to the constructor with the expensive one first, so any observed
/// ordering comes purely from the `matchCost` tie-break.
fn test_two_phase_iterators_ordered_by_match_cost() -> Result<()> {
    let max_doc = 100_000;

    // A plain (non-two-phase) leading clause that matches every other doc.
    let lead = bsi(&Arc::new(stepped(max_doc, 0, max_doc, 2)))?;

    // Cheap to confirm, and selective: only matches 1 in 8 candidates.
    let cheap = PredicateTwoPhase::over_all(max_doc, |doc| doc % 8 == 0, 1.0);
    // Expensive to confirm, and matches everything it's asked about.
    let expensive = PredicateTwoPhase::over_all(max_doc, |_| true, 1000.0);
    let cheap_calls = Arc::clone(&cheap.calls);
    let expensive_calls = Arc::clone(&expensive.calls);

    let mut scorer = dense(
        vec![lead],
        vec![Box::new(expensive), Box::new(cheap)],
        max_doc,
    )?;
    let result = collect_result(&mut *scorer, max_doc, None)?;
    assert_equals(&stepped(max_doc, 0, max_doc, 8), &result);

    // The cheap clause runs first and thins out the candidate set, so the expensive clause, even
    // though it matches every candidate it's asked about, gets confirmed less often. Without the
    // matchCost tie-break, both clauses tie on approximation cost and the expensive one would be
    // confirmed just as often as the cheap one.
    let (cheap_calls, expensive_calls) = (
        cheap_calls.load(Ordering::Relaxed),
        expensive_calls.load(Ordering::Relaxed),
    );
    Assert::assert_true_msg(
        &format!(
            "expensive matchCost clause should be confirmed less often than the cheap one: cheap={cheap_calls} expensive={expensive_calls}"
        ),
        expensive_calls < cheap_calls,
    );
    Ok(())
}

fn test_long_run_with_live_docs_is_scanned_once() -> Result<()> {
    let max_doc = 1 << 20;
    let clause = Arc::new(ScanCountingBitSet::all_set(max_doc));
    let mut accept_docs = FixedBitSet::new(max_doc as usize);
    accept_docs.set_range(0, max_doc as usize);
    accept_docs.clear(max_doc as usize / 2);
    let mut scorer = dense(
        vec![Box::new(BitSetIterator::new(
            Arc::clone(&clause) as Arc<dyn BitSet>,
            i64::from(max_doc),
        )?)],
        vec![],
        max_doc,
    )?;
    assert_equals(&(max_doc - 1), &count(&mut *scorer, Some(&accept_docs))?);
    // Windows are WINDOW_SIZE docs because of deleted docs, the run must not be rescanned for
    // every window.
    clause.assert_scanned_at_most(2 * i64::from(max_doc));
    Ok(())
}

fn test_long_run_with_sparse_clause_is_scanned_once() -> Result<()> {
    let max_doc = 1 << 20;
    let clause1 = Arc::new(ScanCountingBitSet::all_set(max_doc));
    let clause2 = Arc::new(stepped(max_doc, 0, max_doc, 2));
    let mut scorer = dense(
        vec![
            Box::new(BitSetIterator::new(
                Arc::clone(&clause1) as Arc<dyn BitSet>,
                i64::from(max_doc),
            )?),
            bsi_cost(&clause2, clause2.cardinality() as i64)?,
        ],
        vec![],
        max_doc,
    )?;
    assert_equals(&(max_doc / 2), &count(&mut *scorer, None)?);
    // Windows are WINDOW_SIZE docs because clause2 has no long runs, the run of clause1 must not
    // be rescanned for every window.
    clause1.assert_scanned_at_most(2 * i64::from(max_doc));
    Ok(())
}

/// A `BitSet` that counts how many bits `nextClearBit(int, int)` scans.
#[derive(Debug)]
struct ScanCountingBitSet {
    inner: FixedBitSet,
    scanned_bits: AtomicI64,
}

impl ScanCountingBitSet {
    fn all_set(length: i32) -> Self {
        let mut inner = FixedBitSet::new(length as usize);
        inner.set_range(0, length as usize);
        Self {
            inner,
            scanned_bits: AtomicI64::new(0),
        }
    }

    fn assert_scanned_at_most(&self, max: i64) {
        let scanned = self.scanned_bits.load(Ordering::Relaxed);
        Assert::assert_true_msg(&format!("scanned {scanned} bits"), scanned <= max);
    }
}

impl Bits for ScanCountingBitSet {
    fn get(&self, index: usize) -> bool {
        self.inner.get(index)
    }

    fn length(&self) -> usize {
        self.inner.length()
    }
}

impl std::fmt::Display for ScanCountingBitSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ScanCountingBitSet")
    }
}

impl rucene::util::Accountable for ScanCountingBitSet {
    fn ram_bytes_used(&self) -> i64 {
        rucene::util::Accountable::ram_bytes_used(&self.inner)
    }
}

impl BitSet for ScanCountingBitSet {
    fn set(&mut self, i: usize) {
        self.inner.set(i);
    }

    fn get_and_set(&mut self, i: usize) -> bool {
        self.inner.get_and_set(i)
    }

    fn clear(&mut self, i: usize) {
        self.inner.clear(i);
    }

    fn clear_range(&mut self, start_index: usize, end_index: usize) {
        self.inner.clear_range(start_index, end_index);
    }

    fn cardinality(&self) -> usize {
        self.inner.cardinality()
    }

    fn approximate_cardinality(&self) -> usize {
        BitSet::approximate_cardinality(&self.inner)
    }

    fn prev_set_bit(&self, index: i32) -> i32 {
        BitSet::prev_set_bit(&self.inner, index)
    }

    fn next_set_bit_in_range(&self, start: i32, end: i32) -> i32 {
        BitSet::next_set_bit_in_range(&self.inner, start, end)
    }

    fn next_clear_bit_in_range(&self, start: i32, upper_bound: i32) -> i32 {
        let res = BitSet::next_clear_bit_in_range(&self.inner, start, upper_bound);
        let end = if res == NO_MORE_DOCS {
            upper_bound
        } else {
            res + 1
        };
        self.scanned_bits
            .fetch_add(i64::from(end - start), Ordering::Relaxed);
        res
    }
}

/// A clause that overrides both bulk methods and counts the calls to each.
struct CountingBulkTwoPhase {
    inner: PredicateTwoPhase,
    masks: Arc<AtomicI32>,
    loads: Arc<AtomicI32>,
}

impl TwoPhaseIterator for CountingBulkTwoPhase {
    fn approximation(&mut self) -> &mut dyn DocIdSetIterator {
        self.inner.approximation()
    }

    fn approximation_ref(&self) -> &dyn DocIdSetIterator {
        self.inner.approximation_ref()
    }

    fn matches(&mut self) -> Result<bool> {
        self.inner.matches()
    }

    fn match_cost(&self) -> f32 {
        self.inner.match_cost()
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        self.loads.fetch_add(1, Ordering::Relaxed);
        self.inner.into_bit_set(up_to, bit_set, offset)
    }

    fn apply_mask(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        self.masks.fetch_add(1, Ordering::Relaxed);
        self.inner.apply_mask(up_to, bit_set, offset)
    }
}

/// Not in Lucene: a trailing two-phase clause is confirmed through its own
/// `applyMask` in every window, and never loaded with `intoBitSet`, through a
/// `Box<dyn TwoPhaseIterator>` and through the two-phase view of a scorer.
fn test_apply_mask_override_is_reached_through_the_wrappers() -> Result<()> {
    let max_doc = 5 * WINDOW_SIZE;
    for through_scorer in [false, true] {
        let masks = Arc::new(AtomicI32::new(0));
        let loads = Arc::new(AtomicI32::new(0));
        let clause: Tpi = Box::new(CountingBulkTwoPhase {
            inner: PredicateTwoPhase::over_all(max_doc, |doc| doc % 5 != 0, 1.0),
            masks: Arc::clone(&masks),
            loads: Arc::clone(&loads),
        });
        let member = if through_scorer {
            let scorer = ConstantScoreScorer::from_two_phase(0.0, ScoreMode::COMPLETE, clause);
            ConjunctionMember::from_two_phase(Box::new(ScorerAsTwoPhaseIterator::new(Box::new(
                scorer,
            ))))
        } else {
            ConjunctionMember::from_two_phase(Box::new(clause))
        };
        let lead = Arc::new(stepped(max_doc, 0, max_doc, 2));
        let mut scorer = DenseConjunctionBulkScorer::new(
            vec![ConjunctionMember::from_iterator(bsi(&lead)?), member],
            max_doc,
            0.0,
        )?;
        let actual = collect_result(&mut scorer, max_doc, None)?;
        let mut expected = FixedBitSet::new(max_doc as usize);
        for doc in (0..max_doc).step_by(2) {
            if doc % 5 != 0 {
                expected.set(doc as usize);
            }
        }
        assert_equals(&expected, &actual);
        assert_equals(&5, &masks.load(Ordering::Relaxed));
        assert_equals(&0, &loads.load(Ordering::Relaxed));
    }
    Ok(())
}
