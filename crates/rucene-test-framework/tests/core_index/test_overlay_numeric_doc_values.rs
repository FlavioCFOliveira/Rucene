//! Port of
//! `lucene/core/src/test/org/apache/lucene/index/TestOverlayNumericDocValues.java`
//! (Lucene 10.6.1).

use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::error::Result;
use rucene::index::doc_values::{DocValuesIterator, NumericDocValues};
use rucene::index::overlay_numeric_doc_values::OverlayNumericDocValues;
use rucene::search::{DocIdSetIterator, NO_MORE_DOCS};

use crate::core_support::{assert_equals, assert_equals_msg, class, test};

/// `TestOverlayNumericDocValues`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.index.TestOverlayNumericDocValues",
        vec![
            test("testAdvanceExactNewestWins", test_advance_exact_newest_wins),
            test("testNextDocUnionMerge", test_next_doc_union_merge),
            test(
                "testSparseBaseNextDocAndAdvanceExact",
                test_sparse_base_next_doc_and_advance_exact,
            ),
            test("testAdvanceSkips", test_advance_skips),
        ],
    )
}

/// The anonymous `NumericDocValues` of `sparse(int[], long[])`: array-backed
/// over ascending docs; used in one access mode per instance.
struct Sparse {
    docs: Vec<i32>,
    values: Vec<i64>,
    i: i32,
    doc: i32,
}

/// `sparse(docs, values)`.
fn sparse(docs: &[i32], values: &[i64]) -> Box<dyn NumericDocValues> {
    Box::new(Sparse {
        docs: docs.to_vec(),
        values: values.to_vec(),
        i: -1,
        doc: -1,
    })
}

impl DocIdSetIterator for Sparse {
    fn doc_id(&self) -> i32 {
        self.doc
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.advance(self.doc + 1)
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.i += 1;
        while (self.i as usize) < self.docs.len() && self.docs[self.i as usize] < target {
            self.i += 1;
        }
        self.doc = self
            .docs
            .get(self.i as usize)
            .copied()
            .unwrap_or(NO_MORE_DOCS);
        Ok(self.doc)
    }

    fn cost(&self) -> i64 {
        self.docs.len() as i64
    }
}

impl DocValuesIterator for Sparse {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        let mut j = self.i.max(0);
        while (j as usize) < self.docs.len() && self.docs[j as usize] < target {
            j += 1;
        }
        self.i = j;
        self.doc = target;
        Ok(self.docs.get(j as usize) == Some(&target))
    }
}

impl NumericDocValues for Sparse {
    fn long_value(&self) -> Result<i64> {
        Ok(self.values[self.i as usize])
    }
}

/// Base dense 0..9 with the values 100..109.
fn dense_base() -> Box<dyn NumericDocValues> {
    sparse(
        &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
        &[100, 101, 102, 103, 104, 105, 106, 107, 108, 109],
    )
}

/// An older delta on {2,5} and a newest delta on {5,7} over the dense base.
fn three_layers() -> OverlayNumericDocValues {
    OverlayNumericDocValues::new(vec![
        sparse(&[5, 7], &[305, 307]),
        sparse(&[2, 5], &[201, 205]),
        dense_base(),
    ])
}

const EXPECTED: [i64; 10] = [100, 101, 201, 103, 104, 305, 106, 307, 108, 109];

/// Newest wins on doc 5.
///
/// Port of `testAdvanceExactNewestWins`.
fn test_advance_exact_newest_wins() -> Result<()> {
    let mut overlay = three_layers();
    for doc in 0..10 {
        let message = format!("doc {doc}");
        Assert::assert_true_msg(&message, overlay.advance_exact(doc)?);
        assert_equals_msg(
            Some(&message),
            &EXPECTED[doc as usize],
            &overlay.long_value()?,
        );
    }
    Ok(())
}

/// Port of `testNextDocUnionMerge`.
fn test_next_doc_union_merge() -> Result<()> {
    let mut overlay = three_layers();
    let mut seen = Vec::new();
    loop {
        let doc = overlay.next_doc()?;
        if doc == NO_MORE_DOCS {
            break;
        }
        seen.push(doc);
        assert_equals_msg(
            Some(&format!("doc {doc}")),
            &EXPECTED[doc as usize],
            &overlay.long_value()?,
        );
    }
    assert_equals(&vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9], &seen);
    Ok(())
}

/// Sparse base: docs not covered by any layer have no value; the union still
/// merges correctly.
///
/// Port of `testSparseBaseNextDocAndAdvanceExact`.
fn test_sparse_base_next_doc_and_advance_exact() -> Result<()> {
    let layers = || {
        OverlayNumericDocValues::new(vec![
            sparse(&[4, 6], &[204, 206]), // newest wins on doc 4
            sparse(&[0, 4], &[100, 104]),
        ])
    };
    let mut overlay = layers();
    let mut seen = Vec::new();
    loop {
        let doc = overlay.next_doc()?;
        if doc == NO_MORE_DOCS {
            break;
        }
        seen.push(doc);
    }
    assert_equals(&vec![0, 4, 6], &seen);

    let mut ra = layers();
    Assert::assert_true(ra.advance_exact(0)?);
    assert_equals(&100, &ra.long_value()?);
    Assert::assert_false_msg("doc 1 has no value", ra.advance_exact(1)?);
    Assert::assert_true(ra.advance_exact(4)?);
    assert_equals(&204, &ra.long_value()?); // newest layer wins
    Assert::assert_false_msg("doc 5 has no value", ra.advance_exact(5)?);
    Assert::assert_true(ra.advance_exact(6)?);
    assert_equals(&206, &ra.long_value()?);
    Ok(())
}

/// Port of `testAdvanceSkips`.
fn test_advance_skips() -> Result<()> {
    let mut overlay = OverlayNumericDocValues::new(vec![sparse(&[5], &[205]), dense_base()]);
    assert_equals(&5, &overlay.advance(5)?);
    assert_equals(&205, &overlay.long_value()?);
    assert_equals(&6, &overlay.next_doc()?);
    assert_equals(&106, &overlay.long_value()?);
    assert_equals(&9, &overlay.advance(9)?);
    assert_equals(&109, &overlay.long_value()?);
    assert_equals(&NO_MORE_DOCS, &overlay.next_doc()?);
    Ok(())
}
