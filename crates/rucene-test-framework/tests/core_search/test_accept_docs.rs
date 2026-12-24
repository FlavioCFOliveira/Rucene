//! Port of `lucene/core/src/test/org/apache/lucene/search/TestAcceptDocs.java`.

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::error::Result;
use rucene::search::{
    all, from_iterator_supplier, from_live_docs, AcceptDocs, DocIdSetIterator,
    DocIdSetIteratorSupplier, FilterDocIdSetIterator, NO_MORE_DOCS,
};
use rucene::util::bit_set::{BitSet, BitSetIterator};
use rucene::util::{Bits, FixedBitSet, MatchNoBits};
use rucene_test_framework::util::java_exceptions::expect_throws;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use crate::core_support::{assert_equals, assert_equals_msg, class, random, test, IAE};

const NPE: &str = "java.lang.NullPointerException";

/// `TestAcceptDocs`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.search.TestAcceptDocs",
        vec![
            test("testValidation", test_validation),
            test(
                "testIteratorIgnoresDeletedDocs",
                test_iterator_ignores_deleted_docs,
            ),
            test("testIteratorIsNew", test_iterator_is_new),
            test(
                "testDenseIteratorIsConsumedInBulkWhenSegmentHasDeletions",
                test_dense_iterator_is_consumed_in_bulk_when_segment_has_deletions,
            ),
            test(
                "testRandomBitsAreMatchesIntersectedWithLiveDocs",
                test_random_bits_are_matches_intersected_with_live_docs,
            ),
        ],
    )
}

/// `() -> null`: a supplier producing `null` iterators.
struct NullSupplier;

impl DocIdSetIteratorSupplier for NullSupplier {
    fn get(&mut self) -> Result<Option<Box<dyn DocIdSetIterator>>> {
        Ok(None)
    }
}

/// `() -> DocIdSetIterator.all(maxDoc)`.
fn all_supplier(max_doc: i32) -> impl FnMut() -> Result<Box<dyn DocIdSetIterator>> {
    move || Ok(Box::new(all(max_doc)?) as Box<dyn DocIdSetIterator>)
}

fn test_validation() -> Result<()> {
    // iterator supplier must be non-null
    expect_throws(NPE, || {
        from_iterator_supplier::<NullSupplier>(None, None, 1)
    });
    // iterator supplier may not produce null iterators
    expect_throws(NPE, || {
        from_iterator_supplier(Some(NullSupplier), None, 1)?.iterator()
    });
    // Bits length != maxDoc
    expect_throws(IAE, || {
        from_live_docs(Some(Box::new(MatchNoBits::new(3))), 4)
    });
    Ok(())
}

fn test_iterator_ignores_deleted_docs() -> Result<()> {
    let max_doc = 5;
    let deleted_doc = 3;
    let mut live_docs = FixedBitSet::new(max_doc as usize);
    let len = live_docs.length();
    live_docs.set_range(0, len);
    live_docs.clear(deleted_doc as usize);
    // `liveDocs.asReadOnlyBits()`, one read-only view per `AcceptDocs`
    // (Java shares the view; both read the same bit set).
    let bits_accept_docs = from_live_docs(Some(Box::new(live_docs.as_read_only_bits())), max_doc)?;
    let iterator_accept_docs = from_iterator_supplier(
        Some(all_supplier(max_doc)),
        Some(Box::new(live_docs.as_read_only_bits())),
        max_doc,
    )?;
    let accept_docs_list: Vec<Box<dyn AcceptDocs>> =
        vec![Box::new(bits_accept_docs), Box::new(iterator_accept_docs)];
    for mut accept_docs in accept_docs_list {
        let accept_bits = accept_docs.bits()?.expect("deleted docs");
        assert_equals(&(max_doc as usize), &accept_bits.length());
        for i in 0..max_doc {
            assert_equals(&(i != deleted_doc), &accept_bits.get(i as usize));
        }

        let mut iterator = accept_docs.iterator()?;
        for i in 0..max_doc {
            if i != deleted_doc {
                assert_equals(&i, &iterator.next_doc()?);
            }
        }
        assert_equals(&NO_MORE_DOCS, &iterator.next_doc()?);
    }
    Ok(())
}

fn test_iterator_is_new() -> Result<()> {
    let max_doc = 5;
    let bits_accept_docs = from_live_docs(None, max_doc)?;
    let iterator_accept_docs = from_iterator_supplier(Some(all_supplier(max_doc)), None, max_doc)?;
    let accept_docs_list: Vec<Box<dyn AcceptDocs>> =
        vec![Box::new(bits_accept_docs), Box::new(iterator_accept_docs)];
    for mut accept_docs in accept_docs_list {
        let mut iterator = accept_docs.iterator()?;
        assert_equals(&-1, &iterator.doc_id());
        iterator.next_doc()?;
        iterator = accept_docs.iterator()?;
        assert_equals(&-1, &iterator.doc_id());
        // Triggers lazy loading of matches into a bit set when created from an iterator
        accept_docs.bits()?;
        iterator = accept_docs.iterator()?;
        assert_equals(&-1, &iterator.doc_id());
        iterator.next_doc()?;
        iterator = accept_docs.iterator()?;
        assert_equals(&-1, &iterator.doc_id());
    }
    Ok(())
}

/// A `BitSetIterator` that counts calls to `nextDoc()`. The bulk
/// `BitSetIterator#intoBitSet` implementation remains visible to callers.
struct CountingBitSetIterator {
    inner: BitSetIterator,
    next_doc_calls: Arc<AtomicI32>,
}

impl DocIdSetIterator for CountingBitSetIterator {
    fn doc_id(&self) -> i32 {
        self.inner.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.next_doc_calls.fetch_add(1, Ordering::Relaxed);
        self.inner.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.inner.advance(target)
    }

    fn cost(&self) -> i64 {
        self.inner.cost()
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        self.inner.into_bit_set(up_to, bit_set, offset)
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        self.inner.doc_id_run_end()
    }
}

/// `new BitSetIterator(filter, cost)`.
fn bit_set_iterator(filter: &FixedBitSet, cost: i64) -> Result<BitSetIterator> {
    BitSetIterator::new(Arc::new(filter.clone()) as Arc<dyn BitSet>, cost)
}

/// Dense accept docs must be loaded through `DocIdSetIterator#intoBitSet`,
/// which `BitSetIterator` implements by copying whole words, and only then be
/// masked with live docs via `Bits#applyMask`. Filtering the iterator upfront
/// would fall back to one `nextDoc()` call per matching doc. Both approaches
/// return the same bits, so this can only be observed by counting calls on the
/// source iterator.
fn test_dense_iterator_is_consumed_in_bulk_when_segment_has_deletions() -> Result<()> {
    let iters = LuceneTestCase::at_least(20);
    for _iter in 0..iters {
        let max_doc = TestUtil::next_int(&*random(), 1024, 1 << 16);

        // Match every `step`th doc, so that the cost is always >= maxDoc >> 7 and AcceptDocs
        // loads matches into a FixedBitSet.
        let mut filter = FixedBitSet::new(max_doc as usize);
        let step = TestUtil::next_int(&*random(), 1, 16);
        let mut doc = random().next_int_bound(step);
        while doc < max_doc {
            filter.set(doc as usize);
            doc += step;
        }
        let filter_cardinality = filter.cardinality() as i32;
        Assert::assert_true(filter_cardinality > (max_doc >> 7));

        // A segment that has deletions, ie. a non-null liveDocs: none, one, or many deleted docs.
        let mut live_docs = FixedBitSet::new(max_doc as usize);
        live_docs.set_range(0, max_doc as usize);
        let delete_count = match random().next_int_bound(3) {
            0 => 0,
            1 => 1,
            _ => TestUtil::next_int(&*random(), 2, max_doc),
        };
        for _ in 0..delete_count {
            live_docs.clear(random().next_int_bound(max_doc) as usize);
        }

        let next_doc_calls = Arc::new(AtomicI32::new(0));
        let iterators_pulled = Arc::new(AtomicI32::new(0));
        let supplier = {
            let (filter, calls, pulled) = (
                filter.clone(),
                Arc::clone(&next_doc_calls),
                Arc::clone(&iterators_pulled),
            );
            move || -> Result<Box<dyn DocIdSetIterator>> {
                pulled.fetch_add(1, Ordering::Relaxed);
                Ok(Box::new(CountingBitSetIterator {
                    inner: bit_set_iterator(&filter, i64::from(filter_cardinality))?,
                    next_doc_calls: Arc::clone(&calls),
                }))
            }
        };
        let mut accept_docs = from_iterator_supplier(
            Some(supplier),
            Some(Box::new(live_docs.as_read_only_bits())),
            max_doc,
        )?;

        let accept_bits = accept_docs.bits()?.expect("deleted docs");

        // The bit set must be built from a single bulk pass over the source iterator.
        assert_equals(&1, &iterators_pulled.load(Ordering::Relaxed));
        let calls = next_doc_calls.load(Ordering::Relaxed);
        Assert::assert_true_msg(
            &format!(
                "iterator was consumed one doc at a time: {calls} nextDoc() calls for {filter_cardinality} matching docs"
            ),
            calls <= 2,
        );

        // Loading in bulk must not change the result.
        let mut expected = filter.clone();
        expected.and(&live_docs);
        assert_bits(
            &expected,
            &*accept_bits,
            max_doc,
            i64::from(filter_cardinality),
        );
        assert_equals(&(expected.cardinality() as i64), &accept_docs.cost()?);
    }
    Ok(())
}

fn assert_bits(expected: &FixedBitSet, accept_bits: &dyn Bits, max_doc: i32, cost: i64) {
    assert_equals(&(max_doc as usize), &accept_bits.length());
    for doc in 0..max_doc as usize {
        assert_equals_msg(
            Some(&format!("doc={doc} maxDoc={max_doc} cardinality={cost}")),
            &expected.get(doc),
            &accept_bits.get(doc),
        );
    }
}

/// The bits exposed by `AcceptDocs#bits()` are always the matches of the
/// iterator intersected with live docs, on both sides of the `maxDoc >> 7`
/// dense/sparse boundary and whatever the number of deleted docs.
fn test_random_bits_are_matches_intersected_with_live_docs() -> Result<()> {
    let iters = LuceneTestCase::at_least(100);
    for _iter in 0..iters {
        let max_doc = TestUtil::next_int(&*random(), 1, 5000);
        let threshold = max_doc >> 7; // AcceptDocs' dense/sparse boundary

        let target_cardinality = match random().next_int_bound(6) {
            0 => 0,
            1 => 0.max(threshold - 1),
            2 => threshold,
            3 => threshold + 1,
            4 => max_doc,
            _ => TestUtil::next_int(&*random(), 0, max_doc),
        }
        .min(max_doc);

        let mut filter = FixedBitSet::new(max_doc as usize);
        let mut cardinality = 0;
        while cardinality < target_cardinality {
            if !filter.get_and_set(random().next_int_bound(max_doc) as usize) {
                cardinality += 1;
            }
        }
        let cost = filter.cardinality() as i64;

        // None, one or many deleted docs -- and sometimes a segment with no deletions at all.
        let mut live_docs = FixedBitSet::new(max_doc as usize);
        live_docs.set_range(0, max_doc as usize);
        let live_docs_bits: Option<Box<dyn Bits>> = if random().next_int_bound(5) == 0 {
            None // no deletions
        } else {
            let delete_count = match random().next_int_bound(3) {
                0 => 0,
                1 => 1,
                _ => TestUtil::next_int(&*random(), 1, max_doc),
            };
            for _ in 0..delete_count {
                live_docs.clear(random().next_int_bound(max_doc) as usize);
            }
            Some(Box::new(live_docs.as_read_only_bits()))
        };

        let mut expected = filter.clone();
        expected.and(&live_docs);

        // Half of the time, hide the fact that the source is a BitSetIterator behind a
        // FilterDocIdSetIterator, which uses the default impl of intoBitSet, so that the generic
        // path gets the same coverage as the optimized one.
        let opaque = random().next_boolean();
        let source = filter.clone();
        let supplier = move || -> Result<Box<dyn DocIdSetIterator>> {
            let iterator = bit_set_iterator(&source, cost)?;
            Ok(if opaque {
                Box::new(FilterDocIdSetIterator::new(Box::new(iterator)))
            } else {
                Box::new(iterator)
            })
        };
        let mut accept_docs = from_iterator_supplier(Some(supplier), live_docs_bits, max_doc)?;

        let accept_bits = accept_docs.bits()?.expect("bits");
        assert_bits(&expected, &*accept_bits, max_doc, cost);
        assert_equals(&(expected.cardinality() as i64), &accept_docs.cost()?);

        // The iterator must agree with the bits.
        let mut iterator = accept_docs.iterator()?;
        for doc in 0..max_doc {
            if expected.get(doc as usize) {
                assert_equals(&doc, &iterator.next_doc()?);
            }
        }
        assert_equals(&NO_MORE_DOCS, &iterator.next_doc()?);
    }
    Ok(())
}
