//! Port of
//! `lucene/core/src/test/org/apache/lucene/index/TestOverlayBinaryDocValues.java`
//! (Lucene 10.6.1).

use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::error::Result;
use rucene::index::doc_values::{BinaryDocValues, DocValuesIterator};
use rucene::index::overlay_binary_doc_values::OverlayBinaryDocValues;
use rucene::search::{DocIdSetIterator, NO_MORE_DOCS};
use rucene::util::BytesRef;

use crate::core_support::{assert_equals, assert_equals_msg, class, test};

/// `TestOverlayBinaryDocValues`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.index.TestOverlayBinaryDocValues",
        vec![
            test("testAdvanceExactNewestWins", test_advance_exact_newest_wins),
            test("testNextDocUnionMerge", test_next_doc_union_merge),
        ],
    )
}

/// The anonymous `BinaryDocValues` of `sparse(int[], String[])`.
struct Sparse {
    docs: Vec<i32>,
    values: Vec<&'static str>,
    i: i32,
    doc: i32,
}

/// `sparse(docs, values)`.
fn sparse(docs: &[i32], values: &[&'static str]) -> Box<dyn BinaryDocValues> {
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

impl BinaryDocValues for Sparse {
    fn binary_value(&self) -> Result<BytesRef> {
        Ok(BytesRef::from_char_sequence(self.values[self.i as usize]))
    }
}

/// Port of `testAdvanceExactNewestWins`.
fn test_advance_exact_newest_wins() -> Result<()> {
    let base = sparse(&[0, 1, 2, 3], &["a0", "a1", "a2", "a3"]);
    let d1 = sparse(&[1, 2], &["b1", "b2"]);
    let d2 = sparse(&[2], &["c2"]);
    let expected = ["a0", "b1", "c2", "a3"];

    let mut overlay = OverlayBinaryDocValues::new(vec![d2, d1, base]);
    for doc in 0..4 {
        let message = format!("doc {doc}");
        Assert::assert_true_msg(&message, overlay.advance_exact(doc)?);
        assert_equals_msg(
            Some(&message),
            &BytesRef::from_char_sequence(expected[doc as usize]),
            &overlay.binary_value()?,
        );
    }
    Ok(())
}

/// Port of `testNextDocUnionMerge`.
fn test_next_doc_union_merge() -> Result<()> {
    let base = sparse(&[0, 4], &["a0", "a4"]);
    let d1 = sparse(&[4, 6], &["b4", "b6"]); // newest wins on doc 4
    let mut overlay = OverlayBinaryDocValues::new(vec![d1, base]);

    let mut seen = Vec::new();
    let mut vals = Vec::new();
    loop {
        let doc = overlay.next_doc()?;
        if doc == NO_MORE_DOCS {
            break;
        }
        seen.push(doc);
        vals.push(overlay.binary_value()?.utf8_to_string()?);
    }
    assert_equals(&vec![0, 4, 6], &seen);
    assert_equals(
        &vec!["a0".to_string(), "b4".to_string(), "b6".to_string()],
        &vals,
    );
    Ok(())
}
