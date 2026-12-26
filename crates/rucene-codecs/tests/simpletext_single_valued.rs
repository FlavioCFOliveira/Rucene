//! Single-valued views of the SimpleText doc values
//! (`SimpleTextDocValuesReader.isSingleValued`, Lucene 10.6.1): a column whose
//! documents hold at most one value reads as a singleton.

use std::sync::{Arc, Once};

use rucene::document::{Document, SortedNumericDocValuesField, SortedSetDocValuesField};
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::{DocValues, LeafReader};
use rucene::search::NO_MORE_DOCS;
use rucene::store::{ByteBuffersDirectory, Directory, DEFAULT_IO_CONTEXT};
use rucene::util::BytesRef;
use rucene_codecs::simpletext::{util, SimpleTextCodec};

const DOCS: i64 = 20;

/// The value the document `doc` holds in a sparse column.
fn sparse(doc: i64) -> Option<i64> {
    (doc % 3 != 1).then_some(doc * 7 % 5)
}

fn term(value: i64) -> BytesRef {
    BytesRef::new(format!("term{value}").into_bytes())
}

/// One segment with, for each type, a dense, a sparse and a two-valued column.
fn index() -> Arc<dyn Directory> {
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    // The registry is the process's, which the tests of this file share.
    static REGISTER: Once = Once::new();
    REGISTER.call_once(|| {
        rucene::codecs::register_codec("SimpleText", SimpleTextCodec::new()).unwrap();
    });
    let config = IndexWriterConfig::new();
    config.set_codec(Arc::new(SimpleTextCodec::new())).unwrap();
    config.set_use_compound_file(false).unwrap();
    let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
    for i in 0..DOCS {
        let mut doc = Document::new();
        let mut add = |field: &str, value: i64| {
            doc.add(SortedNumericDocValuesField::new(
                format!("n_{field}"),
                value,
            ));
            doc.add(SortedSetDocValuesField::new(
                format!("s_{field}"),
                term(value),
            ));
        };
        add("dense", i % 5);
        if let Some(value) = sparse(i) {
            add("sparse", value);
        }
        add("two", 0);
        if i == 9 {
            add("two", 4);
        }
        writer.add_document(&doc).unwrap();
    }
    writer.commit().unwrap();
    writer.close().unwrap();
    dir
}

fn with_leaf(dir: &Arc<dyn Directory>, body: impl Fn(&Arc<dyn LeafReader>)) {
    let reader = directory_reader::open(Arc::clone(dir)).unwrap();
    let leaves = Arc::clone(&reader).leaves().unwrap();
    assert_eq!(leaves.len(), 1);
    body(&leaves[0].leaf_reader());
    reader.close().unwrap();
}

/// The documents and values of `field` as they were written.
fn written(field: &str) -> Vec<(i32, i64)> {
    (0..DOCS)
        .filter_map(|i| {
            let value = if field == "dense" {
                Some(i % 5)
            } else {
                sparse(i)
            };
            value.map(|value| (i as i32, value))
        })
        .collect()
}

/// Checks the unwrapped `$open` values by `next_doc`, `advance` and
/// `advance_exact`; `$value` reads the current one.
macro_rules! assert_values {
    ($field:expr, $open:expr, $value:expr) => {{
        let written = written($field);
        let mut dv = $open;
        let mut seen = Vec::new();
        while dv.next_doc().unwrap() != NO_MORE_DOCS {
            seen.push((dv.doc_id(), $value(&mut dv)));
        }
        assert_eq!(seen, written, "{} next_doc", $field);
        for target in 0..=DOCS as i32 {
            let expected = written.iter().find(|(doc, _)| *doc >= target);
            let mut dv = $open;
            let doc = dv.advance(target).unwrap();
            assert_eq!(doc, expected.map_or(NO_MORE_DOCS, |e| e.0), "{}", $field);
            if let Some((_, value)) = expected {
                assert_eq!($value(&mut dv), *value, "{} advance {target}", $field);
            }
        }
        let mut dv = $open;
        for target in 0..DOCS as i32 {
            let expected = written.iter().find(|(doc, _)| *doc == target);
            assert_eq!(dv.advance_exact(target).unwrap(), expected.is_some());
            if let Some((_, value)) = expected {
                assert_eq!($value(&mut dv), *value, "{} exact {target}", $field);
            }
        }
    }};
}

#[test]
fn columns_with_at_most_one_value_unwrap() {
    with_leaf(&index(), |leaf| {
        for field in ["dense", "sparse"] {
            let numeric = || {
                let dv = leaf.get_sorted_numeric_doc_values(&format!("n_{field}"));
                let dv = dv.unwrap().unwrap();
                assert!(dv.is_singleton(), "n_{field}");
                DocValues::unwrap_singleton_numeric(dv).unwrap().unwrap()
            };
            assert_values!(field, numeric(), |dv: &mut Box<
                dyn rucene::index::NumericDocValues,
            >| dv.long_value().unwrap());
            let sorted = || {
                let dv = leaf.get_sorted_set_doc_values(&format!("s_{field}"));
                let dv = dv.unwrap().unwrap();
                assert!(dv.is_singleton(), "s_{field}");
                DocValues::unwrap_singleton_sorted(dv).unwrap().unwrap()
            };
            // The terms are term0 to term4, so an ordinal is its value.
            assert_values!(field, sorted(), |dv: &mut Box<
                dyn rucene::index::SortedDocValues,
            >| {
                let ord = dv.ord_value().unwrap();
                assert_eq!(*dv.lookup_ord(ord).unwrap(), term(i64::from(ord)));
                i64::from(ord)
            });
        }
    });
}

#[test]
fn a_document_with_two_values_keeps_the_column_multi_valued() {
    with_leaf(&index(), |leaf| {
        let mut numeric = leaf
            .get_sorted_numeric_doc_values("n_two")
            .unwrap()
            .unwrap();
        assert!(!numeric.is_singleton());
        assert!(numeric.advance_exact(9).unwrap());
        assert_eq!(numeric.doc_value_count().unwrap(), 2);
        let mut set = leaf.get_sorted_set_doc_values("s_two").unwrap().unwrap();
        assert!(!set.is_singleton());
        assert!(set.advance_exact(9).unwrap());
        assert_eq!(set.doc_value_count().unwrap(), 2);
    });
}

/// A segment written before the maximum was recorded has no `maxvaluecount`
/// line; the reader takes -1 for it and exposes the multi-valued object.
#[test]
fn a_column_without_a_recorded_maximum_is_multi_valued() {
    let dir = index();
    let mut input = dir.open_input("_0.dat", &*DEFAULT_IO_CONTEXT).unwrap();
    let mut bytes = vec![0u8; input.length() as usize];
    let length = bytes.len();
    input.read_bytes(Some(&mut bytes), 0, length).unwrap();
    input.close().unwrap();
    let text = String::from_utf8(bytes).unwrap();
    let kept: String = text
        .lines()
        .filter(|line| !line.starts_with("  maxvaluecount ") && !line.starts_with("checksum "))
        .map(|line| format!("{line}\n"))
        .collect();
    assert!(kept.len() < text.len());
    dir.delete_file("_0.dat").unwrap();
    let mut out = dir.create_output("_0.dat", &*DEFAULT_IO_CONTEXT).unwrap();
    out.write_bytes(kept.as_bytes(), 0, kept.len()).unwrap();
    util::write_checksum(out.as_mut()).unwrap();
    out.close().unwrap();

    with_leaf(&dir, |leaf| {
        let mut numeric = leaf
            .get_sorted_numeric_doc_values("n_dense")
            .unwrap()
            .unwrap();
        assert!(!numeric.is_singleton());
        assert!(numeric.advance_exact(7).unwrap());
        assert_eq!(numeric.next_value().unwrap(), 2);
        let mut set = leaf.get_sorted_set_doc_values("s_dense").unwrap().unwrap();
        assert!(!set.is_singleton());
        assert!(set.advance_exact(7).unwrap());
        assert_eq!(set.next_ord().unwrap(), 2);
    });
}
