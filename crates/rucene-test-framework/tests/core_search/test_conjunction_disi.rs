//! Port of `lucene/core/src/test/org/apache/lucene/search/TestConjunctionDISI.java`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

use randomizedtesting::jdk::exception::Throwable;
use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::error::Result;
use rucene::search::conjunction_scorer::ConjunctionScorer;
use rucene::search::scorable::Scorable;
use rucene::search::scorer::Scorer;
use rucene::search::{
    all, range, ConjunctionUtils, ConstantScoreScorer, DocIdSetIterator, ScoreMode, ScorerIterator,
    TwoPhaseIterator, TwoPhaseIteratorAsDocIdSetIterator, NO_MORE_DOCS,
};
use rucene::util::bit_set::BitSetIterator;
use rucene::util::FixedBitSet;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use crate::core_support::{assert_equals, class, expect_throws_panic, random, test};

/// `TestConjunctionDISI`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.search.TestConjunctionDISI",
        vec![
            test("testConjunction", test_conjunction),
            test(
                "testConjunctionApproximation",
                test_conjunction_approximation,
            ),
            test(
                "testRecursiveConjunctionApproximation",
                test_recursive_conjunction_approximation,
            ),
            test("testCollapseSubConjunctionDISIs", || {
                test_collapse_sub_conjunctions(false)
            }),
            test("testCollapseSubConjunctionScorers", || {
                test_collapse_sub_conjunctions(true)
            }),
            test(
                "testIllegalAdvancementOfSubIteratorsTripsAssertion",
                test_illegal_advancement_of_sub_iterators_trips_assertion,
            ),
            test(
                "testBitSetConjunctionDISIDocIDOnExhaust",
                test_bit_set_conjunction_disi_doc_id_on_exhaust,
            ),
            test(
                "testBitSetConjunctionIntoBitSet",
                test_bit_set_conjunction_into_bit_set,
            ),
            test(
                "testBitSetConjunctionIntoBitSetMultipleWindows",
                test_bit_set_conjunction_into_bit_set_multiple_windows,
            ),
            test(
                "testBitSetConjunctionIntoBitSetIgnoresLeadOnlyDocsPastDestination",
                test_bit_set_conjunction_into_bit_set_ignores_lead_only_docs_past_destination,
            ),
            test(
                "testBitSetConjunctionIntoBitSetUsesBulkPathWhenLeadCostIsHigh",
                test_bit_set_conjunction_into_bit_set_uses_bulk_path_when_lead_cost_is_high,
            ),
            test(
                "testBitSetConjunctionIntoBitSetUsesPerDocPathWhenLeadCostIsLow",
                test_bit_set_conjunction_into_bit_set_uses_per_doc_path_when_lead_cost_is_low,
            ),
            test(
                "testBitSetConjunctionIntoBitSetMatchesPerDocIteration",
                test_bit_set_conjunction_into_bit_set_matches_per_doc_iteration,
            ),
        ],
    )
}

const UOE: &str = "java.lang.UnsupportedOperationException";

fn uoe() -> ! {
    Throwable::new(UOE, "ConjunctionDISI should call the two-phase iterator").throw()
}

/// `new BitDocIdSet(set).iterator()`: a `BitSetIterator` whose cost is the
/// set's approximate cardinality.
fn bit_doc_id_set_iterator(set: &FixedBitSet) -> Result<Box<dyn DocIdSetIterator>> {
    let cost = set.approximate_cardinality() as i64;
    Ok(Box::new(BitSetIterator::new(Arc::new(set.clone()), cost)?))
}

/// The anonymous `TwoPhaseIterator` of `approximation(iterator, confirmed)`.
struct Approximation {
    approximation: Box<dyn DocIdSetIterator>,
    confirmed: FixedBitSet,
}

impl TwoPhaseIterator for Approximation {
    fn approximation(&mut self) -> &mut dyn DocIdSetIterator {
        &mut *self.approximation
    }

    fn approximation_ref(&self) -> &dyn DocIdSetIterator {
        &*self.approximation
    }

    fn matches(&mut self) -> Result<bool> {
        Ok(self.confirmed.get(self.approximation.doc_id() as usize))
    }

    fn match_cost(&self) -> f32 {
        5.0 // #operations in FixedBitSet#get()
    }
}

/// Create a {@link TwoPhaseIterator} that will match documents that are
/// both in the provided iterator and in `confirmed`.
fn approximation(
    iterator: Box<dyn DocIdSetIterator>,
    confirmed: FixedBitSet,
) -> Box<dyn TwoPhaseIterator> {
    let approximation = if random().next_boolean() {
        anonymize_iterator(iterator)
    } else {
        iterator
    };
    Box::new(Approximation {
        approximation,
        confirmed,
    })
}

/// The anonymous `DocIdSetIterator` of `anonymizeIterator`.
struct Anonymized(Box<dyn DocIdSetIterator>);

impl DocIdSetIterator for Anonymized {
    fn next_doc(&mut self) -> Result<i32> {
        self.0.next_doc()
    }

    fn doc_id(&self) -> i32 {
        self.0.doc_id()
    }

    fn cost(&self) -> i64 {
        // Java returns `it.docID()` here.
        i64::from(self.0.doc_id())
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.0.advance(target)
    }
}

/// Return an anonym class so that ConjunctionDISI cannot optimize it like it
/// does eg. for BitSetIterators.
fn anonymize_iterator(it: Box<dyn DocIdSetIterator>) -> Box<dyn DocIdSetIterator> {
    Box::new(Anonymized(it))
}

/// The iteration the anonymous `Scorer` of `scorer(it, twoPhaseIterator)`
/// holds: `it`, which is `asDocIdSetIterator(twoPhaseIterator)` when the
/// two-phase iterator is not null.
enum ScorerView {
    Plain(Box<dyn DocIdSetIterator>),
    TwoPhase(Box<dyn TwoPhaseIterator>),
}

impl DocIdSetIterator for ScorerView {
    fn doc_id(&self) -> i32 {
        match self {
            ScorerView::Plain(it) => it.doc_id(),
            // `asDocIdSetIterator(tpi).docID()` is the approximation's.
            ScorerView::TwoPhase(tpi) => tpi.approximation_ref().doc_id(),
        }
    }

    fn next_doc(&mut self) -> Result<i32> {
        match self {
            ScorerView::Plain(it) => it.next_doc(),
            ScorerView::TwoPhase(_) => uoe(),
        }
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        match self {
            ScorerView::Plain(it) => it.advance(target),
            ScorerView::TwoPhase(_) => uoe(),
        }
    }

    fn cost(&self) -> i64 {
        match self {
            ScorerView::Plain(it) => it.cost(),
            ScorerView::TwoPhase(_) => uoe(),
        }
    }
}

/// The anonymous `Scorer`.
struct TestScorer {
    view: ScorerView,
}

impl Scorable for TestScorer {
    fn score(&mut self) -> Result<f32> {
        Ok(0.0)
    }
}

impl Scorer for TestScorer {
    fn iterator(&mut self) -> &mut dyn DocIdSetIterator {
        &mut self.view
    }

    fn two_phase_iterator(&mut self) -> Option<&mut dyn TwoPhaseIterator> {
        match &mut self.view {
            ScorerView::Plain(_) => None,
            ScorerView::TwoPhase(tpi) => Some(&mut **tpi),
        }
    }

    fn doc_id(&self) -> i32 {
        match &self.view {
            ScorerView::Plain(it) => it.doc_id(),
            ScorerView::TwoPhase(_) => uoe(),
        }
    }

    fn get_max_score(&mut self, _up_to: i32) -> Result<f32> {
        Ok(0.0)
    }
}

/// `scorer(TwoPhaseIterator)`.
fn scorer_two_phase(two_phase_iterator: Box<dyn TwoPhaseIterator>) -> Box<dyn Scorer> {
    Box::new(TestScorer {
        view: ScorerView::TwoPhase(two_phase_iterator),
    })
}

/// `scorer(conj, TwoPhaseIterator.unwrap(conj))`.
fn test_scorer_of(conj: ScorerIterator) -> TestScorer {
    TestScorer {
        view: match conj {
            ScorerIterator::Simple(it) => ScorerView::Plain(it),
            ScorerIterator::TwoPhase(tpi) => ScorerView::TwoPhase(tpi),
        },
    }
}

fn random_set(max_doc: i32) -> FixedBitSet {
    let step = TestUtil::next_int(&*random(), 1, 10);
    let mut set = FixedBitSet::new(max_doc as usize);
    let mut doc = random().next_int_bound(step);
    while doc < max_doc {
        set.set(doc as usize);
        doc += TestUtil::next_int(&*random(), 1, step);
    }
    set
}

fn clear_random_bits(other: &FixedBitSet) -> FixedBitSet {
    let mut set = FixedBitSet::new(other.length());
    set.or_set(other);
    for i in 0..set.length() {
        if random().next_boolean() {
            set.clear(i);
        }
    }
    set
}

fn intersect(bit_sets: &[FixedBitSet]) -> FixedBitSet {
    let mut intersection = FixedBitSet::new(bit_sets[0].length());
    intersection.or_set(&bit_sets[0]);
    for b in &bit_sets[1..] {
        intersection.and(b);
    }
    intersection
}

fn to_bit_set(max_doc: i32, iterator: &mut dyn DocIdSetIterator) -> Result<FixedBitSet> {
    let mut set = FixedBitSet::new(max_doc as usize);
    let mut doc = iterator.next_doc()?;
    while doc != NO_MORE_DOCS {
        set.set(doc as usize);
        doc = iterator.next_doc()?;
    }
    Ok(set)
}

/// `TwoPhaseIterator.asDocIdSetIterator(...)` of a conjunction, or the
/// conjunction itself.
fn into_disi(conjunction: ScorerIterator) -> Box<dyn DocIdSetIterator> {
    conjunction.into_doc_id_set_iterator()
}

fn css(score_mode: ScoreMode, it: Box<dyn DocIdSetIterator>) -> Box<dyn Scorer> {
    Box::new(ConstantScoreScorer::from_iterator(0.0, score_mode, it))
}

/// The three-way choice of `testConjunction` and
/// `testRecursiveConjunctionApproximation`; returns the scorer, its set and
/// whether it has an approximation.
fn random_scorer_3(max_doc: i32) -> Result<(Box<dyn Scorer>, FixedBitSet, bool)> {
    let set = random_set(max_doc);
    Ok(match random().next_int_bound(3) {
        0 => {
            let it = anonymize_iterator(bit_doc_id_set_iterator(&set)?);
            (css(ScoreMode::TOP_SCORES, it), set, false)
        }
        1 => {
            let it = bit_doc_id_set_iterator(&set)?;
            (css(ScoreMode::TOP_SCORES, it), set, false)
        }
        _ => {
            let confirmed = clear_random_bits(&set);
            let approximation = approximation(bit_doc_id_set_iterator(&set)?, confirmed.clone());
            (scorer_two_phase(approximation), confirmed, true)
        }
    })
}

fn test_conjunction() -> Result<()> {
    let iters = LuceneTestCase::at_least(100);
    for _iter in 0..iters {
        let max_doc = TestUtil::next_int(&*random(), 100, 10000);
        let num_iterators = TestUtil::next_int(&*random(), 2, 5);
        let mut sets = Vec::new();
        let mut iterators = Vec::new();
        for _ in 0..num_iterators {
            let (scorer, set, _) = random_scorer_3(max_doc)?;
            sets.push(set);
            iterators.push(scorer);
        }

        let mut conjunction = into_disi(ConjunctionUtils::intersect_scorers(iterators)?);
        assert_equals(&intersect(&sets), &to_bit_set(max_doc, &mut *conjunction)?);
    }
    Ok(())
}

fn test_conjunction_approximation() -> Result<()> {
    let iters = LuceneTestCase::at_least(100);
    for _iter in 0..iters {
        let max_doc = TestUtil::next_int(&*random(), 100, 10000);
        let num_iterators = TestUtil::next_int(&*random(), 2, 5);
        let mut sets = Vec::new();
        let mut iterators = Vec::new();
        let mut has_approximation = false;
        for _ in 0..num_iterators {
            let set = random_set(max_doc);
            if random().next_boolean() {
                let it = bit_doc_id_set_iterator(&set)?;
                sets.push(set);
                iterators.push(css(ScoreMode::COMPLETE_NO_SCORES, it));
            } else {
                let confirmed = clear_random_bits(&set);
                let approximation =
                    approximation(bit_doc_id_set_iterator(&set)?, confirmed.clone());
                sets.push(confirmed);
                iterators.push(scorer_two_phase(approximation));
                has_approximation = true;
            }
        }

        let conjunction = ConjunctionUtils::intersect_scorers(iterators)?;
        let two_phase_iterator = match conjunction {
            ScorerIterator::TwoPhase(tpi) => Some(tpi),
            ScorerIterator::Simple(_) => None,
        };
        assert_equals(&has_approximation, &two_phase_iterator.is_some());
        if has_approximation {
            let mut disi = TwoPhaseIteratorAsDocIdSetIterator::new(
                two_phase_iterator.expect("has approximation"),
            );
            assert_equals(&intersect(&sets), &to_bit_set(max_doc, &mut disi)?);
        }
    }
    Ok(())
}

fn test_recursive_conjunction_approximation() -> Result<()> {
    let iters = LuceneTestCase::at_least(100);
    for _iter in 0..iters {
        let max_doc = TestUtil::next_int(&*random(), 100, 10000);
        let num_iterators = TestUtil::next_int(&*random(), 2, 5);
        let mut sets = Vec::new();
        // The first iterator, then the `scorer(conj, unwrap(conj))` of each
        // conjunction built over it.
        let mut first: Option<Box<dyn Scorer>> = None;
        let mut conjunction: Option<TestScorer> = None;
        let mut has_approximation = false;
        for _ in 0..num_iterators {
            let (new_iterator, set, approximated) = random_scorer_3(max_doc)?;
            sets.push(set);
            has_approximation |= approximated;

            if first.is_none() && conjunction.is_none() {
                first = Some(new_iterator);
            } else {
                let current: Box<dyn Scorer> = match conjunction.take() {
                    Some(c) => Box::new(c),
                    None => first.take().expect("the first iterator"),
                };
                let conj = ConjunctionUtils::intersect_scorers(vec![current, new_iterator])?;
                conjunction = Some(test_scorer_of(conj));
            }
        }

        // `numIterators >= 2`, so the conjunction is a scorer of this test.
        let conjunction = conjunction.expect("at least two iterators");
        let two_phase_iterator = match conjunction.view {
            ScorerView::TwoPhase(tpi) => Ok(tpi),
            ScorerView::Plain(it) => Err(it),
        };
        assert_equals(&has_approximation, &two_phase_iterator.is_ok());
        match two_phase_iterator {
            Ok(tpi) => {
                let mut disi = TwoPhaseIteratorAsDocIdSetIterator::new(tpi);
                assert_equals(&intersect(&sets), &to_bit_set(max_doc, &mut disi)?);
            }
            Err(mut it) => {
                // `conjunction.iterator()`.
                assert_equals(&intersect(&sets), &to_bit_set(max_doc, &mut *it)?);
            }
        }
    }
    Ok(())
}

/// `testCollapseSubConjunctions(boolean)`.
fn test_collapse_sub_conjunctions(wrap_with_scorer: bool) -> Result<()> {
    let iters = LuceneTestCase::at_least(100);
    for _iter in 0..iters {
        let max_doc = TestUtil::next_int(&*random(), 100, 10000);
        let num_iterators = TestUtil::next_int(&*random(), 5, 10);
        let mut sets = Vec::new();
        let mut scorers: Vec<Box<dyn Scorer>> = Vec::new();
        for _ in 0..num_iterators {
            let set = random_set(max_doc);
            if random().next_boolean() {
                let it = bit_doc_id_set_iterator(&set)?;
                sets.push(set);
                scorers.push(css(ScoreMode::TOP_SCORES, it));
            } else {
                let confirmed = clear_random_bits(&set);
                let approximation =
                    approximation(bit_doc_id_set_iterator(&set)?, confirmed.clone());
                sets.push(confirmed);
                scorers.push(scorer_two_phase(approximation));
            }
        }

        // make some sub sequences into sub conjunctions
        let sub_iters = LuceneTestCase::at_least(3);
        let mut sub_iter = 0;
        while sub_iter < sub_iters && scorers.len() > 3 {
            let sub_seq_start =
                TestUtil::next_int(&*random(), 0, scorers.len() as i32 - 2) as usize;
            let sub_seq_end =
                TestUtil::next_int(&*random(), sub_seq_start as i32 + 2, scorers.len() as i32)
                    as usize;
            let sub_iterators: Vec<Box<dyn Scorer>> =
                scorers.drain(sub_seq_start..sub_seq_end).collect();
            let sub_conjunction: Box<dyn Scorer> = if wrap_with_scorer {
                Box::new(ConjunctionScorer::new(sub_iterators, Vec::new())?)
            } else {
                match ConjunctionUtils::intersect_scorers(sub_iterators)? {
                    ScorerIterator::Simple(it) => css(ScoreMode::TOP_SCORES, it),
                    ScorerIterator::TwoPhase(tpi) => Box::new(ConstantScoreScorer::from_iterator(
                        0.0,
                        ScoreMode::TOP_SCORES,
                        Box::new(TwoPhaseIteratorAsDocIdSetIterator::new(tpi)),
                    )),
                }
            };
            scorers.insert(sub_seq_start, sub_conjunction);
            sub_iter += 1;
        }

        if scorers.len() == 1 {
            // ConjunctionDISI needs two iterators
            scorers.push(css(ScoreMode::TOP_SCORES, Box::new(all(max_doc)?)));
        }

        let mut conjunction = into_disi(ConjunctionUtils::intersect_scorers(scorers)?);
        assert_equals(&intersect(&sets), &to_bit_set(max_doc, &mut *conjunction)?);
    }
    Ok(())
}

/// A sub-iterator the test also keeps a handle on, as Java keeps the
/// `iterators` array while the conjunction holds the same objects.
///
/// **Divergence from Lucene 10.5.0.** A boxed iterator given to the
/// conjunction is moved into it; the test advances it from outside through
/// this shared view. Every sub-iterator has the same cost here, so
/// `ConjunctionUtils` puts none of them on its bit-set path either way.
struct Shared(Rc<RefCell<Box<dyn DocIdSetIterator>>>);

impl DocIdSetIterator for Shared {
    fn doc_id(&self) -> i32 {
        self.0.borrow().doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.0.borrow_mut().next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.0.borrow_mut().advance(target)
    }

    fn cost(&self) -> i64 {
        self.0.borrow().cost()
    }
}

fn test_illegal_advancement_of_sub_iterators_trips_assertion() -> Result<()> {
    LuceneTestCase::assume_true(
        "Assertions must be enabled for this test!",
        LuceneTestCase::ASSERTS_ARE_ENABLED,
    );
    let max_doc = 100;
    let num_iterators = TestUtil::next_int(&*random(), 2, 5);
    let set = random_set(max_doc);

    let mut iterators = Vec::new();
    for _ in 0..num_iterators {
        iterators.push(Rc::new(RefCell::new(bit_doc_id_set_iterator(&set)?)));
    }
    let mut conjunction = into_disi(ConjunctionUtils::intersect_iterators(
        iterators
            .iter()
            .map(|it| Box::new(Shared(Rc::clone(it))) as Box<dyn DocIdSetIterator>)
            .collect(),
    )?);
    let idx = TestUtil::next_int(&*random(), 0, iterators.len() as i32 - 1) as usize;
    iterators[idx].borrow_mut().next_doc()?; // illegally advancing one of the sub-iterators outside of the conjunction

    let ex = expect_throws_panic("java.lang.AssertionError", || {
        let _ = conjunction.next_doc();
    });
    assert_equals(
        &Some("Sub-iterators of ConjunctionDISI are not on the same document!".to_string()),
        &ex.message().map(str::to_string),
    );
    Ok(())
}

fn test_bit_set_conjunction_disi_doc_id_on_exhaust() -> Result<()> {
    let num_bit_set_iterators = TestUtil::next_int(&*random(), 2, 5);
    let mut iterators: Vec<Box<dyn DocIdSetIterator>> = Vec::new();
    let max_bit_set_length = 1000;
    let min_bit_set_length = 2;
    let lead_max_doc = max_bit_set_length + 1;
    let mut bit_sets = Vec::new();
    for _ in 0..num_bit_set_iterators {
        let bit_set_length = TestUtil::next_int(&*random(), min_bit_set_length, max_bit_set_length);
        let mut bit_set = FixedBitSet::new(bit_set_length as usize);
        bit_set.set_range(0, bit_set_length as usize - 1);
        bit_sets.push(bit_doc_id_set_iterator(&bit_set)?);
    }
    iterators.extend(bit_sets);
    // `iterators[iterators.length - 1]`: the lead is the last element.
    iterators.push(Box::new(range(lead_max_doc, lead_max_doc + 1)?));

    let mut conjunction = into_disi(ConjunctionUtils::intersect_iterators(iterators)?);
    assert_equals(&NO_MORE_DOCS, &conjunction.next_doc()?);
    assert_equals(&NO_MORE_DOCS, &conjunction.doc_id());
    Ok(())
}

/// A bit set of `length` bits with the given documents set.
fn bits_of(length: usize, docs: &[usize]) -> FixedBitSet {
    let mut bits = FixedBitSet::new(length);
    for &doc in docs {
        bits.set(doc);
    }
    bits
}

/// `bitSetConjunction(lead, bitSetFilters...)`.
fn bit_set_conjunction(
    lead: &FixedBitSet,
    bit_set_filters: &[&FixedBitSet],
) -> Result<Box<dyn DocIdSetIterator>> {
    let mut iterators = vec![anonymize_iterator(bit_doc_id_set_iterator(lead)?)];
    for filter in bit_set_filters {
        iterators.push(bit_doc_id_set_iterator(filter)?);
    }
    Ok(into_disi(ConjunctionUtils::intersect_iterators(iterators)?))
}

fn test_bit_set_conjunction_into_bit_set() -> Result<()> {
    let max_doc = 9000;
    let lead = bits_of(max_doc, &[1, 2, 4, 4097, 4100, 8190]);
    let filter1 = bits_of(max_doc, &[2, 4, 4100, 8190]);
    let filter2 = bits_of(max_doc, &[2, 4100, 8190]);

    let mut conjunction = bit_set_conjunction(&lead, &[&filter1, &filter2])?;
    assert_equals(&2, &conjunction.next_doc()?);

    let mut actual = FixedBitSet::new(max_doc);
    actual.set(1234);
    conjunction.into_bit_set(5000, &mut actual, 0)?;

    let expected = bits_of(max_doc, &[2, 1234, 4100]);
    assert_equals(&expected, &actual);
    assert_equals(&8190, &conjunction.doc_id());
    assert_equals(&NO_MORE_DOCS, &conjunction.next_doc()?);
    Ok(())
}

fn test_bit_set_conjunction_into_bit_set_multiple_windows() -> Result<()> {
    let docs = bits_of(9000, &[2, 4100, 8190]);
    let mut conjunction = bit_set_conjunction(&docs, &[&docs])?;
    assert_equals(&2, &conjunction.next_doc()?);

    let mut first_window = FixedBitSet::new(4096);
    conjunction.into_bit_set(4096, &mut first_window, 0)?;
    Assert::assert_true(first_window.get(2));
    assert_equals(&1, &first_window.cardinality());
    assert_equals(&4100, &conjunction.doc_id());

    let mut second_window = FixedBitSet::new(4096);
    conjunction.into_bit_set(8192, &mut second_window, 4096)?;
    Assert::assert_true(second_window.get(4));
    Assert::assert_true(second_window.get(4094));
    assert_equals(&2, &second_window.cardinality());
    assert_equals(&NO_MORE_DOCS, &conjunction.doc_id());
    Ok(())
}

fn test_bit_set_conjunction_into_bit_set_ignores_lead_only_docs_past_destination() -> Result<()> {
    let lead = bits_of(20, &[2, 10]);
    let filter = bits_of(20, &[2]);

    let mut conjunction = bit_set_conjunction(&lead, &[&filter])?;
    assert_equals(&2, &conjunction.next_doc()?);

    let mut actual = FixedBitSet::new(5);
    conjunction.into_bit_set(20, &mut actual, 0)?;
    Assert::assert_true(actual.get(2));
    assert_equals(&1, &actual.cardinality());
    assert_equals(&NO_MORE_DOCS, &conjunction.doc_id());
    Ok(())
}

fn test_bit_set_conjunction_into_bit_set_uses_bulk_path_when_lead_cost_is_high() -> Result<()> {
    assert_into_bit_set_calls(4096, 1)
}

fn test_bit_set_conjunction_into_bit_set_uses_per_doc_path_when_lead_cost_is_low() -> Result<()> {
    assert_into_bit_set_calls(4, 0)
}

/// The shared body of the two tests above.
fn assert_into_bit_set_calls(lead_cost: i64, expected_calls: i32) -> Result<()> {
    let max_doc = 9000;
    let into_bit_set_calls = Arc::new(AtomicI32::new(0));
    let lead = CountingDocIdSetIterator {
        docs: vec![2, 4, 4100, 8190],
        cost: lead_cost,
        index: 0,
        doc: -1,
        into_bit_set_calls: Arc::clone(&into_bit_set_calls),
    };
    let mut filter = FixedBitSet::new(max_doc);
    filter.set_range(0, max_doc);

    let mut conjunction = into_disi(ConjunctionUtils::intersect_iterators(vec![
        Box::new(lead),
        bit_doc_id_set_iterator(&filter)?,
    ])?);
    assert_equals(&2, &conjunction.next_doc()?);

    let mut actual = FixedBitSet::new(4096);
    conjunction.into_bit_set(4096, &mut actual, 0)?;
    Assert::assert_true(actual.get(2));
    Assert::assert_true(actual.get(4));
    assert_equals(&2, &actual.cardinality());
    assert_equals(&expected_calls, &into_bit_set_calls.load(Ordering::Relaxed));
    assert_equals(&4100, &conjunction.doc_id());
    Ok(())
}

/// `CountingDocIdSetIterator`.
struct CountingDocIdSetIterator {
    docs: Vec<i32>,
    cost: i64,
    index: usize,
    doc: i32,
    into_bit_set_calls: Arc<AtomicI32>,
}

impl DocIdSetIterator for CountingDocIdSetIterator {
    fn doc_id(&self) -> i32 {
        self.doc
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.doc = self.docs.get(self.index).copied().unwrap_or(NO_MORE_DOCS);
        self.index += 1;
        Ok(self.doc)
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        while self.doc < target {
            self.next_doc()?;
        }
        Ok(self.doc)
    }

    fn cost(&self) -> i64 {
        self.cost
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        self.into_bit_set_calls.fetch_add(1, Ordering::Relaxed);
        // `super.intoBitSet(upTo, bitSet, offset)`.
        while self.doc < up_to {
            bit_set.set((self.doc - offset) as usize);
            self.next_doc()?;
        }
        Ok(())
    }
}

/// Not in Lucene: the bulk and the per-doc `intoBitSet` set the same bits and
/// leave the same position, with one lead and with several.
fn test_bit_set_conjunction_into_bit_set_matches_per_doc_iteration() -> Result<()> {
    let max_doc = 12_000;
    for iter in 0..60 {
        let num_leads = 1 + iter % 3;
        let lead_density = 1 + random().next_int_bound(6);
        let random_bits = |bound: i32| {
            let mut bits = FixedBitSet::new(max_doc as usize);
            for doc in 0..max_doc as usize {
                if random().next_int_bound(bound) == 0 {
                    bits.set(doc);
                }
            }
            bits
        };
        let leads: Vec<FixedBitSet> = (0..num_leads).map(|_| random_bits(lead_density)).collect();
        let filters: Vec<FixedBitSet> = (0..1 + iter % 2).map(|_| random_bits(2)).collect();
        let mut expected_docs = intersect(&leads);
        for filter in &filters {
            expected_docs.and(filter);
        }

        for cost in [1, i64::from(max_doc)] {
            let mut iterators: Vec<Box<dyn DocIdSetIterator>> = Vec::new();
            for lead in &leads {
                iterators.push(Box::new(CountingDocIdSetIterator {
                    docs: (0..max_doc).filter(|&d| lead.get(d as usize)).collect(),
                    cost,
                    index: 0,
                    doc: -1,
                    into_bit_set_calls: Arc::default(),
                }));
            }
            for filter in &filters {
                iterators.push(Box::new(BitSetIterator::new(
                    Arc::new(filter.clone()),
                    i64::from(max_doc) * 2,
                )?));
            }
            let mut conjunction = into_disi(ConjunctionUtils::intersect_iterators(iterators)?);
            conjunction.next_doc()?;
            let mut actual = FixedBitSet::new(max_doc as usize);
            let mut up_to = 0;
            while conjunction.doc_id() != NO_MORE_DOCS {
                up_to = conjunction.doc_id().max(up_to) + 1 + random().next_int_bound(6_000);
                let window_base = conjunction.doc_id();
                let mut window = FixedBitSet::new((up_to - window_base) as usize);
                conjunction.into_bit_set(up_to, &mut window, window_base)?;
                for doc in window_base..up_to {
                    if window.get((doc - window_base) as usize) {
                        actual.set(doc as usize);
                    }
                }
                let next = (up_to..max_doc)
                    .find(|&d| expected_docs.get(d as usize))
                    .unwrap_or(NO_MORE_DOCS);
                assert_equals(&next, &conjunction.doc_id());
            }
            assert_equals(&expected_docs, &actual);
        }
    }
    Ok(())
}
