//! Port of `lucene/core/src/test/org/apache/lucene/search/TestTwoPhaseIterator.java`.

use std::sync::Arc;

use randomizedtesting::jdk::random::Random;
use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::error::Result;
use rucene::search::TwoPhaseIterator;
use rucene::util::bit_set::{BitSet, BitSetIterator};
use rucene::util::FixedBitSet;
use rucene_test_framework::search::random_approximation_query::RandomTwoPhaseView;
use rucene_test_framework::util::TestUtil;

use crate::core_support::{assert_equals, assert_equals_msg, class, random, test};

/// `TestTwoPhaseIterator`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.search.TestTwoPhaseIterator",
        vec![
            test(
                "testApplyMaskMatchesLinearScanRestrictedToCandidates",
                test_apply_mask_matches_linear_scan_restricted_to_candidates,
            ),
            test(
                "testApplyMaskNeverSetsBitsOutsideInitialCandidates",
                test_apply_mask_never_sets_bits_outside_initial_candidates,
            ),
            test(
                "testApplyMaskHandlesCandidatesNotReachedByApproximation",
                test_apply_mask_handles_candidates_not_reached_by_approximation,
            ),
            test(
                "testApplyMaskAdvancesApproximationToUpTo",
                test_apply_mask_advances_approximation_to_up_to,
            ),
            test(
                "testApplyMaskDoesNotTouchBitsAtOrBeyondUpTo",
                test_apply_mask_does_not_touch_bits_at_or_beyond_up_to,
            ),
            test(
                "testApplyMaskWithNonZeroOffset",
                test_apply_mask_with_non_zero_offset,
            ),
        ],
    )
}

fn random_bit_set(rng: &dyn Random, num_docs: i32, density: f64) -> FixedBitSet {
    let mut bit_set = FixedBitSet::new(num_docs as usize);
    for d in 0..num_docs as usize {
        if rng.next_double() < density {
            bit_set.set(d);
        }
    }
    bit_set
}

/// `new RandomTwoPhaseView(rng, new BitSetIterator(trueMatches, trueMatches.approximateCardinality()))`.
fn view(rng: &Arc<dyn Random>, true_matches: &FixedBitSet) -> Result<Box<dyn TwoPhaseIterator>> {
    let cost = true_matches.approximate_cardinality() as i64;
    let bits: Arc<dyn BitSet> = Arc::new(true_matches.clone());
    Ok(Box::new(RandomTwoPhaseView::new(
        Arc::clone(rng),
        Box::new(BitSetIterator::new(bits, cost)?),
    )))
}

/// The default `applyMask` must match a linear scan restricted to the initial
/// candidates, across random true-match and candidate densities.
fn test_apply_mask_matches_linear_scan_restricted_to_candidates() -> Result<()> {
    let rng = random();
    for _iter in 0..20 {
        let num_docs = TestUtil::next_int(&*rng, 100, 5000);
        let match_density = rng.next_double();
        let candidate_density = rng.next_double();

        let true_matches = random_bit_set(&*rng, num_docs, match_density);
        let candidates = random_bit_set(&*rng, num_docs, candidate_density);

        let mut expected = candidates.clone();
        expected.and(&true_matches);

        let mut two_phase = view(&rng, &true_matches)?;
        let mut actual = candidates.clone();
        two_phase.apply_mask(num_docs, &mut actual, 0)?;

        assert_equals_msg(
            Some(&format!(
                "applyMask must match linear scan restricted to candidates (numDocs={num_docs}, matchDensity={match_density}, candidateDensity={candidate_density})"
            )),
            &expected,
            &actual,
        );
    }
    Ok(())
}

/// The default `applyMask` must never set a bit that wasn't already a candidate.
fn test_apply_mask_never_sets_bits_outside_initial_candidates() -> Result<()> {
    let rng = random();
    let num_docs = TestUtil::next_int(&*rng, 100, 5000);
    let true_matches = random_bit_set(&*rng, num_docs, rng.next_double());
    let mut candidates = random_bit_set(&*rng, num_docs, rng.next_double());
    let original_candidates = candidates.clone();

    view(&rng, &true_matches)?.apply_mask(num_docs, &mut candidates, 0)?;

    let mut extra = candidates.clone();
    extra.and_not(&original_candidates);
    assert_equals_msg(
        Some("applyMask must never set a bit that wasn't already a candidate"),
        &0,
        &extra.cardinality(),
    );
    Ok(())
}

/// `applyMask` must correctly clear candidates that the approximation doesn't
/// even cover (a candidate bit for a doc where `approximation().advance()`
/// lands past it), without ever calling `matches()` for such a doc.
/// `RandomTwoPhaseView`'s approximation is a superset of the true matches with
/// random extra false-positive positions, so a dense candidate set exercises
/// this alongside genuine confirmations.
fn test_apply_mask_handles_candidates_not_reached_by_approximation() -> Result<()> {
    let rng = random();
    let num_docs = TestUtil::next_int(&*rng, 100, 5000);
    // Sparse true matches so most candidates fall in gaps the approximation may skip over.
    let true_matches = random_bit_set(&*rng, num_docs, 0.01);
    let mut candidates = FixedBitSet::new(num_docs as usize);
    candidates.set_range(0, num_docs as usize); // every doc is a candidate

    let mut expected = candidates.clone();
    expected.and(&true_matches);

    view(&rng, &true_matches)?.apply_mask(num_docs, &mut candidates, 0)?;

    assert_equals(&expected, &candidates);
    Ok(())
}

/// `applyMask` must leave the approximation positioned at or beyond upTo,
/// mirroring `intoBitSet`.
fn test_apply_mask_advances_approximation_to_up_to() -> Result<()> {
    let rng = random();
    let num_docs = TestUtil::next_int(&*rng, 100, 5000);
    let true_matches = random_bit_set(&*rng, num_docs, rng.next_double());
    let mut candidates = random_bit_set(&*rng, num_docs, rng.next_double());

    let mut two_phase = view(&rng, &true_matches)?;
    two_phase.apply_mask(num_docs, &mut candidates, 0)?;

    let doc = two_phase.approximation().doc_id();
    Assert::assert_true_msg(
        &format!(
            "approximation must be positioned at or beyond upTo after applyMask, but was {doc}"
        ),
        doc >= num_docs,
    );
    Ok(())
}

/// The bit set passed to `applyMask` may be larger than the requested window
/// (`upTo - offset`): `DenseConjunctionBulkScorer`'s `windowMatches` is a fixed
/// `WINDOW_SIZE` bit set reused across windows that are often smaller.
/// `applyMask` must not confirm, clear, or otherwise touch bits at or beyond
/// upTo, even though they're addressable in the bit set.
fn test_apply_mask_does_not_touch_bits_at_or_beyond_up_to() -> Result<()> {
    let rng = random();
    let bit_set_length = TestUtil::next_int(&*rng, 200, 5000);
    // strictly smaller than bitSetLength
    let up_to = TestUtil::next_int(&*rng, 10, bit_set_length - 10);

    let mut true_matches = random_bit_set(&*rng, bit_set_length, rng.next_double());
    let mut candidates = random_bit_set(&*rng, bit_set_length, rng.next_double());

    // Guarantee at least one candidate at or beyond upTo that is a false positive (a candidate
    // that is NOT a true match): a buggy implementation that processes bits beyond upTo would
    // observably clear it, since matches() correctly returns false for it.
    let false_positive_doc = TestUtil::next_int(&*rng, up_to, bit_set_length - 1) as usize;
    true_matches.clear(false_positive_doc);
    candidates.set(false_positive_doc);

    let original = candidates.clone();

    let mut expected_below_up_to = candidates.clone();
    expected_below_up_to.and(&true_matches);

    view(&rng, &true_matches)?.apply_mask(up_to, &mut candidates, 0)?;

    for d in 0..up_to as usize {
        assert_equals_msg(
            Some(&format!("bit {d} is below upTo and must match linear scan")),
            &expected_below_up_to.get(d),
            &candidates.get(d),
        );
    }
    for d in up_to as usize..bit_set_length as usize {
        assert_equals_msg(
            Some(&format!(
                "bit {d} is at or beyond upTo and must not be touched by applyMask"
            )),
            &original.get(d),
            &candidates.get(d),
        );
    }
    Ok(())
}

/// `applyMask` must be correct when the mask represents a window offset from
/// doc 0, mirroring how `DenseConjunctionBulkScorer` calls it once per window.
fn test_apply_mask_with_non_zero_offset() -> Result<()> {
    let rng = random();
    let num_docs = TestUtil::next_int(&*rng, 1000, 5000);
    let window_base = TestUtil::next_int(&*rng, 1, num_docs - 500);
    let window_size = TestUtil::next_int(&*rng, 1, 500.min(num_docs - window_base));
    let window_max = window_base + window_size;

    let true_matches = random_bit_set(&*rng, num_docs, rng.next_double());
    let window_candidates = random_bit_set(&*rng, window_size, rng.next_double());

    let mut expected = FixedBitSet::new(window_size as usize);
    for i in 0..window_size as usize {
        if window_candidates.get(i) && true_matches.get(window_base as usize + i) {
            expected.set(i);
        }
    }

    let mut two_phase = view(&rng, &true_matches)?;
    two_phase.approximation().advance(window_base)?;

    let mut actual = window_candidates.clone();
    two_phase.apply_mask(window_max, &mut actual, window_base)?;

    assert_equals(&expected, &actual);
    Ok(())
}
