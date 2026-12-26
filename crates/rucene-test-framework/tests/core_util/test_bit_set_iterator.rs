//! Port of `lucene/core/src/test/org/apache/lucene/util/TestBitSetIterator.java`.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::error::Result;
use rucene::search::{DocIdSetIterator, NO_MORE_DOCS};
use rucene::util::bit_set::{BitSet, BitSetIterator, MAX_RUN_END_SCAN};
use rucene::util::{FixedBitSet, SparseFixedBitSet};
use rucene_test_framework::util::lucene_test_case::TEST_NIGHTLY;
use rucene_test_framework::util::test_util::TestUtil;

use crate::core_support::{assert_equals, class, random, test};

/// `TestBitSetIterator`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.util.TestBitSetIterator",
        vec![
            test("testDocIDRunEndContiguous", test_doc_id_run_end_contiguous),
            test(
                "testDocIDRunEndFullFixedBitSet",
                test_doc_id_run_end_full_fixed_bit_set,
            ),
            test(
                "testDocIDRunEndFullSparseBitSet",
                test_doc_id_run_end_full_sparse_bit_set,
            ),
            test(
                "testDocIDRunEndAdvanceFixedBitSet",
                test_doc_id_run_end_advance_fixed_bit_set,
            ),
            test(
                "testDocIDRunEndSparseFixedBitSet",
                test_doc_id_run_end_sparse_fixed_bit_set,
            ),
            test(
                "testRandomDocIDRunEndFixedBitSet",
                test_random_doc_id_run_end_fixed_bit_set,
            ),
            test(
                "testRandomDocIDRunEndSparseFixedBitSet",
                test_random_doc_id_run_end_sparse_fixed_bit_set,
            ),
            test(
                "testDocIDRunEndScanIsBounded",
                test_doc_id_run_end_scan_is_bounded,
            ),
            test(
                "testDocIDRunEndAfterMovingBackwards",
                test_doc_id_run_end_after_moving_backwards,
            ),
            test(
                "testDocIDRunEndAfterSetDocIdOnModifiedBitSet",
                test_doc_id_run_end_after_set_doc_id_on_modified_bit_set,
            ),
            test(
                "testRandomDocIDRunEndLongRuns",
                test_random_doc_id_run_end_long_runs,
            ),
        ],
    )
}

fn test_doc_id_run_end_contiguous() -> Result<()> {
    let total_docs = random().next_int_range(1_000, 10_000);
    let min_doc = random().next_int_bound(total_docs - 2);
    let max_doc = random().next_int_range(min_doc + 1, total_docs);
    let mut fbs: Box<dyn BitSet> = if random().next_boolean() {
        Box::new(FixedBitSet::new(total_docs as usize))
    } else {
        Box::new(SparseFixedBitSet::new(total_docs as usize)?)
    };
    for d in min_doc..max_doc {
        fbs.set(d as usize);
    }
    let cardinality = fbs.cardinality() as i64;
    let mut it = BitSetIterator::new(Arc::from(fbs), cardinality)?;
    assert_equals(&min_doc, &it.advance(0)?);
    assert_equals(&max_doc, &it.doc_id_run_end()?);
    assert_equals(&NO_MORE_DOCS, &it.advance(max_doc)?);
    Ok(())
}

fn test_doc_id_run_end_full_fixed_bit_set() -> Result<()> {
    let n = 500;
    let mut fbs = FixedBitSet::new(n as usize);
    fbs.set_range(0, n as usize);
    let mut it = BitSetIterator::new(Arc::new(fbs), n as i64)?;
    assert_equals(&0, &it.next_doc()?);
    assert_equals(&n, &it.doc_id_run_end()?);
    assert_equals(&42, &it.advance(42)?);
    assert_equals(&n, &it.doc_id_run_end()?);
    Ok(())
}

fn test_doc_id_run_end_full_sparse_bit_set() -> Result<()> {
    let n = 500;
    let mut bs = SparseFixedBitSet::new(n as usize)?;
    for i in 0..n {
        bs.set(i as usize);
    }
    let mut it = BitSetIterator::new(Arc::new(bs), n as i64)?;
    assert_equals(&0, &it.next_doc()?);
    assert_equals(&n, &it.doc_id_run_end()?);
    assert_equals(&42, &it.advance(42)?);
    assert_equals(&n, &it.doc_id_run_end()?);
    Ok(())
}

fn test_doc_id_run_end_advance_fixed_bit_set() -> Result<()> {
    let mut fbs = FixedBitSet::new(2_000);
    for d in 100..800 {
        fbs.set(d);
    }
    let fbs: Arc<dyn BitSet> = Arc::new(fbs);
    let mut it = BitSetIterator::new(Arc::clone(&fbs), fbs.cardinality() as i64)?;
    assert_equals(&100, &it.advance(50)?);
    assert_equals(&expected_doc_id_run_end(&*fbs, 100), &it.doc_id_run_end()?);
    assert_equals(&400, &it.advance(400)?);
    assert_equals(&expected_doc_id_run_end(&*fbs, 400), &it.doc_id_run_end()?);
    assert_equals(&799, &it.advance(799)?);
    assert_equals(&expected_doc_id_run_end(&*fbs, 799), &it.doc_id_run_end()?);
    Ok(())
}

fn test_doc_id_run_end_sparse_fixed_bit_set() -> Result<()> {
    let n = 30_000;
    let mut sbs = SparseFixedBitSet::new(n)?;
    for d in 12_000..12_100 {
        sbs.set(d);
    }
    for d in 20_000..20_003 {
        sbs.set(d);
    }
    let sbs: Arc<dyn BitSet> = Arc::new(sbs);
    let mut it = BitSetIterator::new(Arc::clone(&sbs), sbs.cardinality() as i64)?;
    assert_doc_id_run_end_matches_iterator(&mut it, &*sbs)
}

fn test_random_doc_id_run_end_fixed_bit_set() -> Result<()> {
    let r = random();
    let iters = if *TEST_NIGHTLY { 200 } else { 40 };
    for _ in 0..iters {
        let n = TestUtil::next_int(&*r, 1, 40_000);
        let mut fbs = FixedBitSet::new(n as usize);
        let num_sets = TestUtil::next_int(&*r, 0, n.min(8_000));
        for _ in 0..num_sets {
            fbs.set(r.next_int_bound(n) as usize);
        }
        let fbs: Arc<dyn BitSet> = Arc::new(fbs);
        if fbs.cardinality() == 0 {
            assert_equals(
                &NO_MORE_DOCS,
                &BitSetIterator::new(Arc::clone(&fbs), 0)?.next_doc()?,
            );
            continue;
        }
        let mut it = BitSetIterator::new(Arc::clone(&fbs), fbs.cardinality() as i64)?;
        assert_doc_id_run_end_matches_iterator(&mut it, &*fbs)?;
    }
    Ok(())
}

fn test_random_doc_id_run_end_sparse_fixed_bit_set() -> Result<()> {
    let r = random();
    let iters = if *TEST_NIGHTLY { 200 } else { 40 };
    for _ in 0..iters {
        let n = TestUtil::next_int(&*r, 1, 40_000);
        let mut sbs = SparseFixedBitSet::new(n as usize)?;
        let num_sets = TestUtil::next_int(&*r, 0, n.min(8_000));
        for _ in 0..num_sets {
            sbs.set(r.next_int_bound(n) as usize);
        }
        let sbs: Arc<dyn BitSet> = Arc::new(sbs);
        if sbs.cardinality() == 0 {
            assert_equals(
                &NO_MORE_DOCS,
                &BitSetIterator::new(Arc::clone(&sbs), 0)?.next_doc()?,
            );
            continue;
        }
        let mut it = BitSetIterator::new(Arc::clone(&sbs), sbs.cardinality() as i64)?;
        assert_doc_id_run_end_matches_iterator(&mut it, &*sbs)?;
    }
    Ok(())
}

/// `expectedDocIDRunEnd(bits, doc)`.
fn expected_doc_id_run_end(bits: &dyn BitSet, doc: i32) -> i32 {
    let mut end = doc + 1;
    let len = doc + (bits.length() as i32 - doc).min(MAX_RUN_END_SCAN);
    while end < len && bits.get(end as usize) {
        end += 1;
    }
    end
}

/// `assertDocIDRunEndMatchesIterator(it, bits)`.
fn assert_doc_id_run_end_matches_iterator(
    it: &mut BitSetIterator,
    bits: &dyn BitSet,
) -> Result<()> {
    let mut d = it.next_doc()?;
    while d != NO_MORE_DOCS {
        Assert::assert_true(bits.get(d as usize));
        assert_equals(&expected_doc_id_run_end(bits, d), &it.doc_id_run_end()?);
        d = it.next_doc()?;
    }
    Ok(())
}

fn test_doc_id_run_end_scan_is_bounded() -> Result<()> {
    let max = MAX_RUN_END_SCAN;
    let n = 2 * max + 5;
    let mut fbs = FixedBitSet::new(n as usize);
    fbs.set_range(0, n as usize);
    let mut it = BitSetIterator::new(Arc::new(fbs), i64::from(n))?;
    assert_equals(&0, &it.next_doc()?);
    assert_equals(&max, &it.doc_id_run_end()?);
    assert_equals(&10, &it.advance(10)?);
    assert_equals(&(10 + max), &it.doc_id_run_end()?);
    assert_equals(&(2 * max), &it.advance(2 * max)?);
    assert_equals(&n, &it.doc_id_run_end()?);
    Ok(())
}

fn test_doc_id_run_end_after_moving_backwards() -> Result<()> {
    let mut fbs = FixedBitSet::new(1_000);
    fbs.set_range(0, 100);
    fbs.set_range(101, 300);
    let cardinality = fbs.cardinality() as i64;
    let mut it = BitSetIterator::new(Arc::new(fbs), cardinality)?;
    assert_equals(&150, &it.advance(150)?);
    assert_equals(&300, &it.doc_id_run_end()?);
    it.set_doc_id(50);
    assert_equals(&100, &it.doc_id_run_end()?);
    Ok(())
}

fn test_doc_id_run_end_after_set_doc_id_on_modified_bit_set() -> Result<()> {
    let mut fbs = FixedBitSet::new(1_000);
    fbs.set_range(0, 300);
    let cardinality = fbs.cardinality() as i64;
    let fbs = Arc::new(fbs);
    let mut it = BitSetIterator::new(Arc::clone(&fbs) as Arc<dyn BitSet>, cardinality)?;
    assert_equals(&50, &it.advance(50)?);
    assert_equals(&300, &it.doc_id_run_end()?);
    // `fbs.clear(100)`, on the bit set the iterator shares.
    fbs.get_bits()[100 >> 6].fetch_and(!(1u64 << (100 & 63)), Ordering::Relaxed);
    let doc = it.doc_id();
    it.set_doc_id(doc);
    assert_equals(&100, &it.doc_id_run_end()?);
    Ok(())
}

fn test_random_doc_id_run_end_long_runs() -> Result<()> {
    let r = random();
    let iters = if *TEST_NIGHTLY { 50 } else { 10 };
    for _ in 0..iters {
        let n = TestUtil::next_int(&*r, 1, 4 * MAX_RUN_END_SCAN);
        let mut bits: Box<dyn BitSet> = if r.next_boolean() {
            Box::new(FixedBitSet::new(n as usize))
        } else {
            Box::new(SparseFixedBitSet::new(n as usize)?)
        };
        let num_runs = TestUtil::next_int(&*r, 1, 10);
        for _ in 0..num_runs {
            let start = r.next_int_bound(n);
            let end = TestUtil::next_int(&*r, start, n);
            for d in start..end {
                bits.set(d as usize);
            }
        }
        let bits: Arc<dyn BitSet> = Arc::from(bits);
        let mut it = BitSetIterator::new(Arc::clone(&bits), i64::from(n))?;
        let mut d = it.next_doc()?;
        while d != NO_MORE_DOCS {
            Assert::assert_true(bits.get(d as usize));
            assert_equals(&expected_doc_id_run_end(&*bits, d), &it.doc_id_run_end()?);
            d = it.advance(d + 1 + r.next_int_bound(5_000))?;
        }
    }
    Ok(())
}
