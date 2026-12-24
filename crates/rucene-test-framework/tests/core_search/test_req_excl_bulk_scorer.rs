//! Port of `lucene/core/src/test/org/apache/lucene/search/TestReqExclBulkScorer.java`.

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::error::Result;
use rucene::search::constant_score_bulk_scorer::ConstantScoreBulkScorer;
use rucene::search::constant_score_scorer::ConstantScoreScorer;
use rucene::search::doc_id_set::DocIdSet;
use rucene::search::doc_id_set_iterator as disi;
use rucene::search::req_excl_bulk_scorer::{ReqExclBulkScorer, WindowBits};
use rucene::search::req_excl_scorer::ReqExclScorer;
use rucene::search::scorable::{Scorable, SimpleScorable};
use rucene::search::{
    BulkScorer, CollectionResult, DocIdSetIterator, LeafCollector, ScoreMode, Scorer, NO_MORE_DOCS,
};
use rucene::util::bit_set::{BitSet, BitSetIterator};
use rucene::util::{Bits, DocIdSetBuilder, FixedBitSet};
use rucene_test_framework::search::random_approximation_query::RandomTwoPhaseView;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use crate::core_support::{assert_array_equals, assert_equals, class, random, test};

/// `TestReqExclBulkScorer`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.search.TestReqExclBulkScorer",
        vec![
            test("testRandom", test_random),
            test("testRandomTwoPhase", test_random_two_phase),
            test("testDenseScore", test_dense_score),
            test("testSparseScore", test_sparse_score),
            test("testWindowBitsApplyMask", test_window_bits_apply_mask),
            test(
                "testDenseExclusionScoresByWindow",
                test_dense_exclusion_scores_by_window,
            ),
            test(
                "testAcceptDocsShorterThanMax",
                test_accept_docs_shorter_than_max,
            ),
        ],
    )
}

/// Port of `TestReqExclBulkScorer.testRandom`.
fn test_random() -> Result<()> {
    let iters = LuceneTestCase::at_least(10);
    for _iter in 0..iters {
        do_test_random(false)?;
    }
    Ok(())
}

/// Port of `TestReqExclBulkScorer.testRandomTwoPhase`.
fn test_random_two_phase() -> Result<()> {
    let iters = LuceneTestCase::at_least(10);
    for _iter in 0..iters {
        do_test_random(true)?;
    }
    Ok(())
}

/// The anonymous `BulkScorer` over `req.iterator()`.
struct ReqBulkScorer {
    iterator: Box<dyn DocIdSetIterator>,
}

impl BulkScorer for ReqBulkScorer {
    fn score(
        &mut self,
        collector: &mut dyn LeafCollector,
        accept_docs: Option<&dyn Bits>,
        min: i32,
        max: i32,
    ) -> CollectionResult<i32> {
        // Java's `collect(doc)` takes no scorer; this one is never read.
        let mut scorable = SimpleScorable::new();
        let mut doc = self.iterator.doc_id();
        if self.iterator.doc_id() < min {
            doc = self.iterator.advance(min)?;
        }
        while doc < max {
            if accept_docs.is_none_or(|a| a.get(doc as usize)) {
                collector.collect(doc, &mut scorable)?;
            }
            doc = self.iterator.next_doc()?;
        }
        Ok(doc)
    }

    fn cost(&self) -> i64 {
        self.iterator.cost()
    }
}

/// The anonymous `LeafCollector` setting `actualMatches`.
struct MatchesCollector<'a> {
    actual_matches: &'a mut FixedBitSet,
}

impl LeafCollector for MatchesCollector<'_> {
    fn set_scorer(&mut self, _scorer: &mut dyn Scorable) -> Result<()> {
        Ok(())
    }

    fn collect(&mut self, doc: i32, _scorer: &mut dyn Scorable) -> CollectionResult<()> {
        self.actual_matches.set(doc as usize);
        Ok(())
    }
}

/// `FixedBitSet.getBits()`.
fn words(set: &FixedBitSet) -> Vec<u64> {
    set.get_bits()
        .iter()
        .map(|w| w.load(Ordering::Relaxed))
        .collect()
}

/// `public void doTestRandom(boolean twoPhase)`.
fn do_test_random(two_phase: bool) -> Result<()> {
    let max_doc = TestUtil::next_int(&*random(), 1, 1000);
    let mut req_builder = DocIdSetBuilder::new(max_doc);
    let mut excl_builder = DocIdSetBuilder::new(max_doc);
    let num_included_docs = TestUtil::next_int(&*random(), 1, max_doc);
    let num_excluded_docs = TestUtil::next_int(&*random(), 1, max_doc);
    {
        let mut req_adder = req_builder.grow(num_included_docs);
        for _i in 0..num_included_docs {
            req_adder.add(random().next_int_bound(max_doc));
        }
    }
    {
        let mut excl_adder = excl_builder.grow(num_excluded_docs);
        for _i in 0..num_excluded_docs {
            excl_adder.add(random().next_int_bound(max_doc));
        }
    }

    let req: Box<dyn DocIdSet> = req_builder.build()?;
    let excl: Box<dyn DocIdSet> = excl_builder.build()?;

    let req_bulk_scorer = Box::new(ReqBulkScorer {
        iterator: req.iterator()?.expect("a non-null iterator"),
    });

    let mut req_excl = if two_phase {
        ReqExclBulkScorer::from_two_phase(
            req_bulk_scorer,
            Box::new(RandomTwoPhaseView::new(
                random(),
                excl.iterator()?.expect("a non-null iterator"),
            )),
        )
    } else {
        ReqExclBulkScorer::from_iterator(
            req_bulk_scorer,
            excl.iterator()?.expect("a non-null iterator"),
        )
    };
    let mut actual_matches = FixedBitSet::new(max_doc as usize);
    let mut accepted_docs = FixedBitSet::new(max_doc as usize);
    for doc in 0..max_doc as usize {
        if random().next_boolean() {
            accepted_docs.set(doc);
        }
    }
    let read_only = accepted_docs.as_read_only_bits();
    let accept_docs: Option<&dyn Bits> = if random().next_boolean() {
        None
    } else {
        Some(&read_only)
    };
    if random().next_boolean() {
        req_excl
            .score(
                &mut MatchesCollector {
                    actual_matches: &mut actual_matches,
                },
                accept_docs,
                0,
                NO_MORE_DOCS,
            )
            .map_err(|e| e.into_lucene_error())?;
    } else {
        let mut next = 0;
        while next < max_doc {
            let min = next;
            let max = min + random().next_int_bound(10);
            next = req_excl
                .score(
                    &mut MatchesCollector {
                        actual_matches: &mut actual_matches,
                    },
                    accept_docs,
                    min,
                    max,
                )
                .map_err(|e| e.into_lucene_error())?;
            Assert::assert_true(next >= max);
        }
    }

    let mut expected_matches = FixedBitSet::new(max_doc as usize);
    expected_matches.or(&mut *req.iterator()?.expect("a non-null iterator"))?;
    let mut excluded_set = FixedBitSet::new(max_doc as usize);
    excluded_set.or(&mut *excl.iterator()?.expect("a non-null iterator"))?;
    expected_matches.and_not(&excluded_set);
    if accept_docs.is_some() {
        expected_matches.and(&accepted_docs);
    }

    assert_array_equals(&words(&expected_matches), &words(&actual_matches));
    Ok(())
}

/// `new BitSetIterator(bits, bits.cardinality())`.
fn bits_iterator(bits: &FixedBitSet) -> Result<Box<dyn DocIdSetIterator>> {
    let cost = bits.cardinality() as i64;
    let bits: Arc<dyn BitSet> = Arc::new(bits.clone());
    Ok(Box::new(BitSetIterator::new(bits, cost)?))
}

/// `new ConstantScoreBulkScorer(0f, ScoreMode.COMPLETE_NO_SCORES, iterator)`.
fn constant(iterator: Box<dyn DocIdSetIterator>) -> Result<Box<dyn BulkScorer>> {
    Ok(Box::new(ConstantScoreBulkScorer::from_iterator(
        0.0,
        ScoreMode::COMPLETE_NO_SCORES,
        iterator,
    )?))
}

/// Scores `[0, max)` into a new bit set of `maxDoc` bits.
fn collect(
    scorer: &mut dyn BulkScorer,
    accept_docs: Option<&dyn Bits>,
    max_doc: i32,
) -> Result<(i32, FixedBitSet)> {
    let mut actual_matches = FixedBitSet::new(max_doc as usize);
    let next = scorer
        .score(
            &mut MatchesCollector {
                actual_matches: &mut actual_matches,
            },
            accept_docs,
            0,
            max_doc,
        )
        .map_err(|e| e.into_lucene_error())?;
    Ok((next, actual_matches))
}

/// Port of `TestReqExclBulkScorer.testDenseScore`.
fn test_dense_score() -> Result<()> {
    let max_doc = 10_000;
    let mut required = FixedBitSet::new(max_doc);
    let mut excluded = FixedBitSet::new(max_doc);
    let mut accepted = FixedBitSet::new(max_doc);
    let mut expected = FixedBitSet::new(max_doc);

    let has_delete = random().next_boolean();

    for doc in 0..max_doc {
        if doc % 3 == 1 {
            required.set(doc);
        }
        if doc & 1 == 0 {
            excluded.set(doc);
        }

        if required.get(doc) && !excluded.get(doc) {
            expected.set(doc);
        }

        if has_delete {
            if doc % 5 != 0 {
                accepted.set(doc);
            } else {
                expected.clear(doc);
            }
        }
    }
    let read_only = accepted.as_read_only_bits();
    let accept_docs = has_delete.then_some(&read_only as &dyn Bits);

    let mut scorer = ReqExclBulkScorer::from_iterator(
        constant(bits_iterator(&required)?)?,
        bits_iterator(&excluded)?,
    );
    let (next, actual) = collect(&mut scorer, accept_docs, max_doc as i32)?;
    assert_equals(&NO_MORE_DOCS, &next);
    assert_array_equals(&words(&expected), &words(&actual));
    Ok(())
}

/// Port of `TestReqExclBulkScorer.testSparseScore`.
fn test_sparse_score() -> Result<()> {
    let max_doc = 10_000;
    let mut excluded = FixedBitSet::new(max_doc);
    let mut accepted = FixedBitSet::new(max_doc);
    let mut expected = FixedBitSet::new(max_doc);
    expected.set_range(0, max_doc);

    excluded.set(42);
    excluded.set(600);

    expected.clear(42);
    expected.clear(600);

    let has_delete = random().next_boolean();
    if has_delete {
        accepted.set_range(0, max_doc);
        accepted.clear(42);
        accepted.clear(601);
        expected.clear(42);
        expected.clear(601);
    }
    let read_only = accepted.as_read_only_bits();
    let accept_docs = has_delete.then_some(&read_only as &dyn Bits);

    let mut scorer = ReqExclBulkScorer::from_iterator(
        constant(Box::new(disi::all(max_doc as i32)?))?,
        bits_iterator(&excluded)?,
    );
    let (next, collected) = collect(&mut scorer, accept_docs, max_doc as i32)?;
    assert_equals(&NO_MORE_DOCS, &next);
    assert_array_equals(&words(&expected), &words(&collected));
    Ok(())
}

/// Port of `TestReqExclBulkScorer.testWindowBitsApplyMask`.
fn test_window_bits_apply_mask() -> Result<()> {
    let mut window_bits = WindowBits::new();
    window_bits.reset(100, 108, 1_000);
    window_bits.window_mask.set(1);
    window_bits.window_mask.set(3);
    window_bits.window_mask.set(6);

    // intersection
    let mut target = FixedBitSet::new(12);
    target.set_range(0, 12);
    target.clear(5);
    window_bits.apply_mask(&mut target, 98)?;
    let mut expected = FixedBitSet::new(12);
    // 100+1-98=3
    // 100+6-98=8
    expected.set(3);
    expected.set(8);
    assert_array_equals(&words(&expected), &words(&target));

    // no intersection
    for offset in [96, 108] {
        let mut target = FixedBitSet::new(4);
        target.set_range(0, 4);
        window_bits.apply_mask(&mut target, offset)?;
        assert_equals(&0, &target.cardinality());
    }
    Ok(())
}

/// Counts the calls to the `score` of the bulk scorer it wraps.
struct CountingBulkScorer {
    inner: Box<dyn BulkScorer>,
    calls: Arc<AtomicI32>,
}

impl BulkScorer for CountingBulkScorer {
    fn score(
        &mut self,
        collector: &mut dyn LeafCollector,
        accept_docs: Option<&dyn Bits>,
        min: i32,
        max: i32,
    ) -> CollectionResult<i32> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.inner.score(collector, accept_docs, min, max)
    }

    fn cost(&self) -> i64 {
        self.inner.cost()
    }
}

/// Not in Lucene: a dense exclusion over 10,000 documents calls the required
/// scorer once per window of 4,096 documents, and once more with `min == max`,
/// which finds the first match past `max`.
fn test_dense_exclusion_scores_by_window() -> Result<()> {
    let max_doc = 10_000;
    let mut excluded = FixedBitSet::new(max_doc);
    for doc in (0..max_doc).step_by(2) {
        excluded.set(doc);
    }
    let calls = Arc::new(AtomicI32::new(0));
    let req = CountingBulkScorer {
        inner: constant(Box::new(disi::all(max_doc as i32 + 1)?))?,
        calls: Arc::clone(&calls),
    };
    let mut scorer = ReqExclBulkScorer::from_iterator(Box::new(req), bits_iterator(&excluded)?);
    let (_, actual) = collect(&mut scorer, None, max_doc as i32)?;
    assert_equals(&(max_doc / 2), &actual.cardinality());
    assert_equals(&0, &FixedBitSet::intersection_count(&actual, &excluded));
    assert_equals(&4, &calls.load(Ordering::Relaxed));
    Ok(())
}

/// Not in Lucene: accept docs shorter than `max` give the hits of the
/// per-document `ReqExclScorer` below their length, and none past it.
fn test_accept_docs_shorter_than_max() -> Result<()> {
    let max_doc = 10_000;
    for accepted_length in [1, 4_095, 4_096, 4_097, 6_000, 8_192] {
        let mut excluded = FixedBitSet::new(max_doc);
        let mut accepted = FixedBitSet::new(accepted_length);
        for doc in 0..max_doc {
            if random().next_int_bound(3) == 0 {
                excluded.set(doc);
            }
            if doc < accepted_length && random().next_int_bound(4) != 0 {
                accepted.set(doc);
            }
        }

        let scorer = |iterator| {
            Box::new(ConstantScoreScorer::from_iterator(
                0.0,
                ScoreMode::COMPLETE_NO_SCORES,
                iterator,
            )) as Box<dyn Scorer>
        };
        let mut per_doc = ReqExclScorer::new(
            scorer(Box::new(disi::all(max_doc as i32)?)),
            scorer(bits_iterator(&excluded)?),
        );
        let mut expected = FixedBitSet::new(max_doc);
        let iterator = per_doc.iterator();
        let mut doc = iterator.next_doc()?;
        while (doc as usize) < accepted_length {
            if accepted.get(doc as usize) {
                expected.set(doc as usize);
            }
            doc = iterator.next_doc()?;
        }

        let mut bulk = ReqExclBulkScorer::from_iterator(
            Box::new(ReqBulkScorer {
                iterator: Box::new(disi::all(max_doc as i32)?),
            }),
            bits_iterator(&excluded)?,
        );
        let read_only = accepted.as_read_only_bits();
        let (_, actual) = collect(&mut bulk, Some(&TailRejecting(&read_only)), max_doc as i32)?;
        assert_array_equals(&words(&expected), &words(&actual));
    }
    Ok(())
}

/// Short accept docs that must never be read past their length.
#[derive(Debug)]
struct TailRejecting<'a>(&'a dyn Bits);

impl Bits for TailRejecting<'_> {
    fn get(&self, index: usize) -> bool {
        assert!(index < self.0.length(), "read past the accept docs");
        self.0.get(index)
    }

    fn length(&self) -> usize {
        self.0.length()
    }

    fn apply_mask(&self, bit_set: &mut FixedBitSet, offset: usize) -> Result<()> {
        self.0.apply_mask(bit_set, offset)
    }
}
