//! Bidirectional index acceptance between Rucene and Apache Lucene Core
//! 10.6.1 (rmp task #270), and the reading of an index written by Lucene
//! 10.5.0 (rmp task #694).
//!
//! The same fixed corpus and operations are written by both sides into two
//! on-disk indexes: `R` by Rucene with its default codec, `L` by Lucene
//! (`IndexInteropFixture write`). The corpus is defined by the same integer
//! formulas here and in `IndexInteropFixture.java`; every field kind is
//! present: text with positions and offsets (stored, with norms), a token
//! stream field with positions, offsets and payloads in its postings and term
//! vectors, stored numbers, bytes and strings, the five doc-values types,
//! int/long/float/double and two-dimensional points, float and byte kNN
//! vectors. The operations delete by term and by query, update numeric and
//! binary doc values, commit five times, force-merge and force-merge deletes,
//! so the final commit holds several segments with deletions and doc-values
//! generations.
//!
//! * Direction 1: Lucene opens `R`, runs `CheckIndex` at `Level.MAX_VALUE`
//!   (checksums, integrity and slow checks) and runs the query set.
//! * Direction 2: Rucene opens `L`, runs its own `CheckIndex` at
//!   `Level::MAX_VALUE` and runs the query set.
//! * The query set (`IndexInteropFixture.query`, [`query_report`]) runs on
//!   both indexes from both sides. The four reports are compared line by
//!   line: the same reader over the same index must agree exactly (doc ids,
//!   score bits, values), and each side's report on its own index must agree
//!   with the other side's on its own index.
//! * The file listing of the latest commit of both indexes is compared and
//!   reported; it does not fail the test, as file bytes carry segment ids.
//! * Every segment of `R` records the version 10.6.1.
//! * An index Lucene 10.5.0 wrote from the same corpus is opened, checked and
//!   queried by Rucene as Lucene 10.5.0 does. The other direction does not
//!   exist: 10.5.0 refuses `segments_N` of version 11, which 10.6.1 writes.
//! * The compatibility matrix of rmp task #783, below the query set: indexes of
//!   every field kind and every index setting, written, read, updated and
//!   merged by both sides ([`index_ops`]), and Lucene's own
//!   back-compatibility indexes of 10.5.0, 10.5.1, 10.5.2 and 10.6.0.
//! * Positive control: one flipped byte in a copy of `R` makes Lucene's
//!   `CheckIndex` report the index as not clean.

#[path = "../index_ops/mod.rs"]
mod index_ops;
#[path = "../jvm_fixture/mod.rs"]
mod jvm_fixture;

use index_ops::{ScriptedTokenStream, Tok};
use jvm_fixture::{LuceneVersion, LUCENE_10_5_0, LUCENE_10_6_1};
use rucene::util::atomic_ref_cell::AtomicRefCell;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use rucene::analysis::TokenStream;
use rucene::codecs::{register_codec, Lucene104Codec};
use rucene::document::{
    BinaryDocValuesField, BinaryPoint, Document, DoubleDocValuesField, DoublePoint, Field,
    FieldType, FloatDocValuesField, FloatPoint, IntPoint, KnnByteVectorField, KnnFloatVectorField,
    LongPoint, NumericDocValuesField, NumericValue, SortedDocValuesField,
    SortedNumericDocValuesField, SortedSetDocValuesField, Store, StoredField, StringField,
    TextField,
};
use rucene::index::check_index::{CheckIndex, Level};
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::{IndexWriterConfig, OpenMode};
use rucene::index::merge_policy::{LogMergePolicy, TieredMergePolicy};
use rucene::index::merge_scheduler::SerialMergeScheduler;
use rucene::index::multi_bits::MultiBits;
use rucene::index::multi_doc_values::MultiDocValues;
use rucene::index::{
    sub_index_from_leaves, IndexOptions, IndexReader, LeafReaderContext, MultiTerms, SeekStatus,
    SegmentInfos, StoredFields, Term, VectorSimilarityFunction, POSTINGS_ENUM_ALL,
    POSTINGS_ENUM_NONE,
};
use rucene::search::{
    BooleanQueryBuilder, FieldDoc, FieldExistsQuery, IndexSearcher, KnnByteVectorQuery,
    KnnFloatVectorQuery, MatchAllDocsQuery, Occur, PhraseQuery, Query, ScoreDoc, Sort, SortField,
    SortFieldType, SortValue, TermQuery, TopFieldCollectorManager, TotalHits, TotalHitsRelation,
    NO_MORE_DOCS,
};
use rucene::store::{Directory, FSDirectory};
use rucene::util::{ByteArrayPrintStream, BytesRef, PrintStream, Version};
use rucene_test_framework::util::TestUtil;

// ---------------------------------------------------------------------------
// Corpus: the formulas of IndexInteropFixture
// ---------------------------------------------------------------------------

/// `IndexInteropFixture.BATCHES`.
const BATCHES: [(i32, i32); 4] = [(0, 120), (120, 240), (240, 320), (320, 360)];

fn id(i: i32) -> String {
    format!("id-{i:04}")
}

fn body(i: i32) -> String {
    (0..i % 7 + 1)
        .map(|j| format!("w{}", (i * 31 + j * 17) % 50))
        .collect::<Vec<_>>()
        .join(" ")
}

fn tv_tokens(i: i32) -> Vec<Tok> {
    (0..i % 4 + 1)
        .map(|k| Tok {
            term: format!("t{}", (i + k * 3) % 9),
            start: k * 4,
            end: k * 4 + 2,
            payload: if (i + k) % 3 == 0 {
                None
            } else {
                Some(vec![(i + k) as u8, k as u8])
            },
        })
        .collect()
}

fn float_vector(i: i32) -> [f32; 4] {
    [
        ((i * 3) % 17 - 8) as f32 / 2.0,
        ((i * 5) % 13 - 6) as f32 / 4.0,
        (i % 7) as f32 / 2.0,
        ((i * 11) % 19) as f32 / 8.0,
    ]
}

/// Java `byte`s are signed; the port's byte vectors carry the same bits.
fn byte_vector(i: i32) -> Vec<u8> {
    [(i * 3) % 50, (i * 7) % 60 - 30, i % 20, (i * 13) % 40 - 20]
        .iter()
        .map(|&v| v as i8 as u8)
        .collect()
}

/// `IndexInteropFixture.BODY_TYPE`.
fn body_type() -> FieldType {
    let t = FieldType::new();
    t.set_tokenized(true).unwrap();
    t.set_stored(true).unwrap();
    t.set_index_options(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS_AND_OFFSETS)
        .unwrap();
    t.freeze();
    t
}

/// `IndexInteropFixture.TV_TYPE`.
fn tv_type() -> FieldType {
    let t = FieldType::new();
    t.set_tokenized(true).unwrap();
    t.set_index_options(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS_AND_OFFSETS)
        .unwrap();
    t.set_store_term_vectors(true).unwrap();
    t.set_store_term_vector_positions(true).unwrap();
    t.set_store_term_vector_offsets(true).unwrap();
    t.set_store_term_vector_payloads(true).unwrap();
    t.freeze();
    t
}

fn bytes(text: &str) -> BytesRef {
    BytesRef::new(text.as_bytes().to_vec())
}

fn term(field: &str, text: &str) -> Term {
    Term::new(field.to_string(), bytes(text))
}

/// `IndexInteropFixture.doc(int)`.
fn doc(i: i32) -> Document {
    let mut d = Document::new();
    d.add(StringField::new("id", id(i), Store::YES).unwrap());
    d.add(Field::new("body", body(i), body_type()).unwrap());
    let stream: Arc<AtomicRefCell<dyn TokenStream>> =
        Arc::new(AtomicRefCell::new(ScriptedTokenStream::new(tv_tokens(i))));
    d.add(Field::new_with_token_stream("tv", stream, tv_type()).unwrap());
    d.add(StoredField::new_number("s_int", NumericValue::Int(i * 3 - 100)).unwrap());
    d.add(StoredField::new_number("s_long", NumericValue::Long(i as i64 * 1_000_000_007)).unwrap());
    d.add(StoredField::new_number("s_float", NumericValue::Float(i as f32 / 4.0)).unwrap());
    d.add(StoredField::new_number("s_double", NumericValue::Double(i as f64 / 8.0)).unwrap());
    d.add(
        StoredField::new_bytes("s_bytes", BytesRef::new(vec![i as u8, (i >> 8) as u8, 7])).unwrap(),
    );
    d.add(StoredField::new_string("s_str", format!("stored-{i}")).unwrap());
    if i % 11 != 0 {
        d.add(NumericDocValuesField::new(
            "dv_num",
            ((i * 37) % 101 - 50) as i64,
        ));
    }
    if i % 5 != 0 {
        d.add(BinaryDocValuesField::new(
            "dv_bin",
            bytes(&format!("bin-{}", i * 7 % 13)),
        ));
    }
    if i % 6 != 0 {
        d.add(SortedDocValuesField::new(
            "dv_sorted",
            bytes(&format!("s{}", i * 13 % 29)),
        ));
    }
    d.add(SortedNumericDocValuesField::new("dv_snum", (i % 10) as i64));
    d.add(SortedNumericDocValuesField::new(
        "dv_snum",
        ((i * 3) % 17) as i64,
    ));
    d.add(SortedSetDocValuesField::new(
        "dv_sset",
        bytes(&format!("a{}", i % 5)),
    ));
    d.add(SortedSetDocValuesField::new(
        "dv_sset",
        bytes(&format!("b{}", i % 3)),
    ));
    d.add(IntPoint::new("p_int", &[(i * 7) % 200]).unwrap());
    d.add(LongPoint::new("p_long", &[i as i64 * 100_000 - 5_000_000]).unwrap());
    d.add(FloatPoint::new("p_float", &[i as f32 * 0.5 - 40.0]).unwrap());
    d.add(DoublePoint::new("p_double", &[i as f64 * 0.25 - 10.0]).unwrap());
    d.add(IntPoint::new("p_2d", &[i % 20, i / 20]).unwrap());
    if i % 9 != 0 {
        d.add(
            KnnFloatVectorField::new("vf", float_vector(i), VectorSimilarityFunction::EUCLIDEAN)
                .unwrap(),
        );
    }
    d.add(
        KnnByteVectorField::new("vb", byte_vector(i), VectorSimilarityFunction::EUCLIDEAN).unwrap(),
    );
    d
}

fn add_batch(w: &IndexWriter, batch: usize) {
    let (from, to) = BATCHES[batch];
    for i in from..to {
        w.add_document(&doc(i)).unwrap();
    }
}

/// `IndexInteropFixture.write(Directory)`: the same operations, in order.
fn write_corpus(path: &Path) {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let dir: Arc<dyn Directory> = Arc::new(FSDirectory::open(path).unwrap());
    let config = IndexWriterConfig::new();
    config.set_open_mode(OpenMode::CREATE).unwrap();
    config
        .set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))
        .unwrap();
    let w = IndexWriter::new(dir, config).unwrap();
    add_batch(&w, 0);
    w.commit().unwrap();
    w.delete_documents_by_terms(vec![term("id", &id(3))])
        .unwrap();
    w.delete_documents_by_terms(vec![term("id", &id(17))])
        .unwrap();
    w.delete_documents_by_queries(vec![
        IntPoint::new_range_query("p_int", &[50], &[60]).unwrap()
    ])
    .unwrap();
    add_batch(&w, 1);
    w.update_numeric_doc_value(term("id", &id(5)), "dv_num", 777)
        .unwrap();
    w.update_binary_doc_value(term("id", &id(130)), "dv_bin", bytes("updated-130"))
        .unwrap();
    w.commit().unwrap();
    add_batch(&w, 2);
    w.commit().unwrap();
    w.force_merge(2).unwrap();
    add_batch(&w, 3);
    w.delete_documents_by_terms(vec![term("id", &id(250))])
        .unwrap();
    w.delete_documents_by_queries(vec![
        IntPoint::new_range_query("p_int", &[190], &[192]).unwrap()
    ])
    .unwrap();
    w.update_numeric_doc_value(term("id", &id(300)), "dv_num", -999)
        .unwrap();
    w.update_binary_doc_value(term("id", &id(10)), "dv_bin", bytes("updated-10"))
        .unwrap();
    w.commit().unwrap();
    // Documents 60-99 (p_2d second dimension 3 or 4): more than
    // forceMergeDeletesPctAllowed (10%) of the merged segment holding them,
    // and none of the documents the query set reports.
    w.delete_documents_by_queries(vec![
        IntPoint::new_range_query("p_2d", &[0, 3], &[19, 4]).unwrap()
    ])
    .unwrap();
    w.force_merge_deletes().unwrap();
    w.commit().unwrap();
    w.close().unwrap();
}

// ---------------------------------------------------------------------------
// Query set: the output of IndexInteropFixture.query, line for line
// ---------------------------------------------------------------------------

fn hex(slice: &[u8]) -> String {
    slice.iter().map(|b| format!("{b:02x}")).collect()
}

fn utf8(b: &BytesRef) -> String {
    String::from_utf8_lossy(b.slice()).into_owned()
}

fn stored_id(stored: &dyn StoredFields, doc: i32) -> String {
    let document = stored.document(doc).unwrap();
    document
        .get_field("id")
        .and_then(|f| f.string_value())
        .unwrap_or_else(|| "null".to_string())
}

fn relation(total: &TotalHits) -> &'static str {
    match total.relation() {
        TotalHitsRelation::EQUAL_TO => "EQUAL_TO",
        TotalHitsRelation::GREATER_THAN_OR_EQUAL_TO => "GREATER_THAN_OR_EQUAL_TO",
    }
}

fn print_top(
    out: &mut String,
    name: &str,
    total: &TotalHits,
    hits: &[(ScoreDoc, Option<String>)],
    stored: &dyn StoredFields,
) {
    writeln!(
        out,
        "query {name} total={} {}",
        total.value(),
        relation(total)
    )
    .unwrap();
    for (hit, sort) in hits {
        let mut line = format!("  hit doc={} score={:08x}", hit.doc, hit.score.to_bits());
        if let Some(sort) = sort {
            write!(line, " sort={sort}").unwrap();
        }
        write!(line, " id={}", stored_id(stored, hit.doc)).unwrap();
        writeln!(out, "{line}").unwrap();
    }
}

fn search(
    out: &mut String,
    searcher: &IndexSearcher,
    stored: &dyn StoredFields,
    name: &str,
    query: Arc<dyn Query>,
    n: i32,
) -> Vec<ScoreDoc> {
    let top = searcher.search(query, n).unwrap();
    let hits: Vec<_> = top.score_docs.iter().map(|h| (*h, None)).collect();
    print_top(out, name, &top.total_hits, &hits, stored);
    top.score_docs
}

fn sort_value(fd: &FieldDoc) -> String {
    match &fd.fields.as_ref().expect("sort values")[0] {
        SortValue::Null => "null".to_string(),
        SortValue::Bytes(b) => format!("bytes:{}", utf8(b)),
        SortValue::Int(v) => format!("Integer:{v}"),
        SortValue::Long(v) => format!("Long:{v}"),
        SortValue::Float(v) => format!("Float:{v}"),
        SortValue::Double(v) => format!("Double:{v}"),
    }
}

/// `IndexSearcher.search(Query, int, Sort)`: a `TopFieldCollectorManager`
/// with `TOTAL_HITS_THRESHOLD` (1000) and no scores.
fn search_sorted(
    out: &mut String,
    searcher: &IndexSearcher,
    stored: &dyn StoredFields,
    name: &str,
    sort: Sort,
    n: i32,
) {
    let manager = TopFieldCollectorManager::new(sort, n, None, 1000).unwrap();
    let top = searcher
        .search_with_manager(Arc::new(MatchAllDocsQuery::instance()), &manager)
        .unwrap();
    let hits: Vec<_> = top
        .score_docs
        .iter()
        .map(|fd| (fd.score_doc, Some(sort_value(fd))))
        .collect();
    print_top(out, name, &top.total_hits, &hits, stored);
}

fn print_stored(out: &mut String, stored: &dyn StoredFields, doc: i32) {
    let document = stored.document(doc).unwrap();
    for f in document.get_fields() {
        let value = if let Some(n) = f.numeric_value() {
            match n {
                NumericValue::Int(v) => format!("Integer:{v}"),
                NumericValue::Long(v) => format!("Long:{v}"),
                NumericValue::Float(v) => format!("Float:{:08x}", v.to_bits()),
                NumericValue::Double(v) => format!("Double:{:016x}", v.to_bits()),
            }
        } else if let Some(b) = f.binary_value() {
            format!("bytes:{}", hex(b.slice()))
        } else {
            format!("string:{}", f.string_value().unwrap_or_default())
        };
        writeln!(out, "  stored {} {value}", f.name()).unwrap();
    }
}

fn print_doc_values(out: &mut String, leaves: &[Arc<LeafReaderContext>], doc: i32) {
    let ctx = &leaves[sub_index_from_leaves(doc, leaves) as usize];
    let leaf = ctx.leaf_reader();
    let local = doc - ctx.doc_base();

    let mut num = "none".to_string();
    if let Some(mut v) = leaf.get_numeric_doc_values("dv_num").unwrap() {
        if v.advance_exact(local).unwrap() {
            num = v.long_value().unwrap().to_string();
        }
    }
    writeln!(out, "  dv dv_num {num}").unwrap();
    let mut bin = "none".to_string();
    if let Some(mut v) = leaf.get_binary_doc_values("dv_bin").unwrap() {
        if v.advance_exact(local).unwrap() {
            bin = utf8(&v.binary_value().unwrap());
        }
    }
    writeln!(out, "  dv dv_bin {bin}").unwrap();
    let mut sorted = "none".to_string();
    if let Some(mut v) = leaf.get_sorted_doc_values("dv_sorted").unwrap() {
        if v.advance_exact(local).unwrap() {
            let ord = v.ord_value().unwrap();
            sorted = format!("{ord}:{}", utf8(v.lookup_ord(ord).unwrap()));
        }
    }
    writeln!(out, "  dv dv_sorted {sorted}").unwrap();
    let mut line = "  dv dv_snum".to_string();
    let mut present = false;
    if let Some(mut v) = leaf.get_sorted_numeric_doc_values("dv_snum").unwrap() {
        if v.advance_exact(local).unwrap() {
            present = true;
            for _ in 0..v.doc_value_count().unwrap() {
                write!(line, " {}", v.next_value().unwrap()).unwrap();
            }
        }
    }
    if !present {
        line.push_str(" none");
    }
    writeln!(out, "{line}").unwrap();
    let mut line = "  dv dv_sset".to_string();
    let mut present = false;
    if let Some(mut v) = leaf.get_sorted_set_doc_values("dv_sset").unwrap() {
        if v.advance_exact(local).unwrap() {
            present = true;
            for _ in 0..v.doc_value_count().unwrap() {
                let ord = v.next_ord().unwrap();
                write!(line, " {ord}:{}", utf8(v.lookup_ord(ord).unwrap())).unwrap();
            }
        }
    }
    if !present {
        line.push_str(" none");
    }
    writeln!(out, "{line}").unwrap();
}

fn print_term_vectors(out: &mut String, reader: &Arc<dyn IndexReader>, doc: i32) {
    let Some(fields) = reader.term_vectors().unwrap().get(doc).unwrap() else {
        writeln!(out, "  tv none").unwrap();
        return;
    };
    let names: Vec<String> = fields.iterator().collect();
    for field in names {
        let terms = fields
            .terms(&field)
            .unwrap()
            .expect("terms of a listed field");
        writeln!(
            out,
            "  tv field {field} size={} positions={} offsets={} payloads={}",
            terms.size().unwrap(),
            terms.has_positions(),
            terms.has_offsets(),
            terms.has_payloads()
        )
        .unwrap();
        let mut te = terms.iterator().unwrap();
        while let Some(text) = te.next().unwrap() {
            let mut line = format!(
                "   term {} freq={}",
                utf8(text),
                te.total_term_freq().unwrap()
            );
            let mut pe = te.postings(None, POSTINGS_ENUM_ALL).unwrap().unwrap();
            pe.next_doc().unwrap();
            for _ in 0..pe.freq().unwrap() {
                let pos = pe.next_position().unwrap();
                let payload = match pe.get_payload().unwrap() {
                    Some(p) => hex(p),
                    None => "-".to_string(),
                };
                write!(
                    line,
                    " [{pos},{},{},{payload}]",
                    pe.start_offset(),
                    pe.end_offset()
                )
                .unwrap();
            }
            writeln!(out, "{line}").unwrap();
        }
    }
}

/// `IndexInteropFixture.POSTINGS_TERMS`.
const POSTINGS_TERMS: [(&str, &str); 4] =
    [("body", "w7"), ("body", "w22"), ("tv", "t1"), ("tv", "t4")];

/// `IndexInteropFixture.printPostings`: every leaf's postings of
/// `field:text` with `PostingsEnum.ALL`, deleted documents included.
fn print_postings(out: &mut String, leaves: &[Arc<LeafReaderContext>], field: &str, text: &str) {
    writeln!(out, "postings {field}:{text}").unwrap();
    for ctx in leaves {
        let Some(terms) = ctx.leaf_reader().terms(field).unwrap() else {
            continue;
        };
        let mut te = terms.iterator().unwrap();
        if !te.seek_exact(&bytes(text)).unwrap() {
            continue;
        }
        let mut pe = te.postings(None, POSTINGS_ENUM_ALL).unwrap().unwrap();
        let mut d = pe.next_doc().unwrap();
        while d != NO_MORE_DOCS {
            let freq = pe.freq().unwrap();
            let mut line = format!("  doc={} freq={freq}", ctx.doc_base() + d);
            for _ in 0..freq {
                let pos = pe.next_position().unwrap();
                let payload = match pe.get_payload().unwrap() {
                    Some(p) => hex(p),
                    None => "-".to_string(),
                };
                write!(
                    line,
                    " [{pos},{},{},{payload}]",
                    pe.start_offset(),
                    pe.end_offset()
                )
                .unwrap();
            }
            writeln!(out, "{line}").unwrap();
            d = pe.next_doc().unwrap();
        }
    }
}

/// Rucene's run of the query set over the index at `path`: the same lines
/// `IndexInteropFixture query` prints.
fn query_report(path: &Path) -> String {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let dir: Arc<dyn Directory> = Arc::new(FSDirectory::open(path).unwrap());
    let reader: Arc<dyn IndexReader> = directory_reader::open(dir).unwrap();
    let searcher = IndexSearcher::new(Arc::clone(&reader)).unwrap();
    let stored = searcher.stored_fields().unwrap();
    let stored = stored.as_ref();
    let leaves = Arc::clone(&reader).leaves().unwrap();
    let mut out = String::new();
    writeln!(
        out,
        "reader maxDoc={} numDocs={}",
        reader.max_doc(),
        reader.num_docs()
    )
    .unwrap();
    for ctx in &leaves {
        let leaf = ctx.leaf_reader();
        writeln!(
            out,
            "leaf ord={} docBase={} maxDoc={} numDocs={}",
            ctx.ord(),
            ctx.doc_base(),
            leaf.max_doc(),
            leaf.num_docs()
        )
        .unwrap();
    }

    let tq = |f: &str, t: &str| -> Arc<dyn Query> { Arc::new(TermQuery::new(term(f, t))) };

    let term_top = search(
        &mut out,
        &searcher,
        stored,
        "term body:w7",
        tq("body", "w7"),
        10,
    );

    let mut bool_q = BooleanQueryBuilder::new();
    bool_q.add(tq("body", "w3"), Occur::MUST).unwrap();
    bool_q.add(tq("body", "w10"), Occur::SHOULD).unwrap();
    bool_q.add(tq("body", "w20"), Occur::MUST_NOT).unwrap();
    search(
        &mut out,
        &searcher,
        stored,
        "bool +w3 w10 -w20",
        Arc::new(bool_q.build()),
        10,
    );
    let mut disj = BooleanQueryBuilder::new();
    disj.add(tq("body", "w1"), Occur::SHOULD).unwrap();
    disj.add(tq("body", "w2"), Occur::SHOULD).unwrap();
    disj.add(tq("body", "w4"), Occur::SHOULD).unwrap();
    search(
        &mut out,
        &searcher,
        stored,
        "bool w1 w2 w4",
        Arc::new(disj.build()),
        10,
    );

    let phrase =
        PhraseQuery::new(0, vec![term("body", "w5"), term("body", "w22")], vec![0, 1]).unwrap();
    search(
        &mut out,
        &searcher,
        stored,
        "phrase body:\"w5 w22\"",
        Arc::new(phrase),
        10,
    );

    search(
        &mut out,
        &searcher,
        stored,
        "point p_int [10,60]",
        IntPoint::new_range_query("p_int", &[10], &[60]).unwrap(),
        20,
    );
    search(
        &mut out,
        &searcher,
        stored,
        "point p_long [0,8000000]",
        LongPoint::new_range_query("p_long", &[0], &[8_000_000]).unwrap(),
        20,
    );
    search(
        &mut out,
        &searcher,
        stored,
        "point p_float [-10,25.5]",
        FloatPoint::new_range_query("p_float", &[-10.0], &[25.5]).unwrap(),
        20,
    );
    search(
        &mut out,
        &searcher,
        stored,
        "point p_double [0,40]",
        DoublePoint::new_range_query("p_double", &[0.0], &[40.0]).unwrap(),
        20,
    );
    search(
        &mut out,
        &searcher,
        stored,
        "point p_2d [3,2]-[10,10]",
        IntPoint::new_range_query("p_2d", &[3, 2], &[10, 10]).unwrap(),
        20,
    );

    search_sorted(
        &mut out,
        &searcher,
        stored,
        "sort dv_num LONG",
        Sort::new_fields(vec![SortField::new(
            Some("dv_num".to_string()),
            SortFieldType::Long,
        )
        .unwrap()])
        .unwrap(),
        20,
    );
    search_sorted(
        &mut out,
        &searcher,
        stored,
        "sort dv_sorted STRING",
        Sort::new_fields(vec![SortField::new(
            Some("dv_sorted".to_string()),
            SortFieldType::String,
        )
        .unwrap()])
        .unwrap(),
        20,
    );

    search(
        &mut out,
        &searcher,
        stored,
        "knn vf",
        Arc::new(KnnFloatVectorQuery::new("vf", vec![0.5, -0.25, 1.0, 1.125], 10).unwrap()),
        10,
    );
    search(
        &mut out,
        &searcher,
        stored,
        "knn vb",
        Arc::new(
            KnnByteVectorQuery::new("vb", [10i8, -5, 7, 3].map(|v| v as u8).to_vec(), 10).unwrap(),
        ),
        10,
    );

    for (field, text) in POSTINGS_TERMS {
        print_postings(&mut out, &leaves, field, text);
    }

    for hit in term_top.iter().take(3) {
        writeln!(out, "hitdoc {}", hit.doc).unwrap();
        print_stored(&mut out, stored, hit.doc);
        print_doc_values(&mut out, &leaves, hit.doc);
    }

    for target in [id(42), id(331), id(10), id(130), id(5), id(300)] {
        let found = searcher.search(tq("id", &target), 1).unwrap();
        let Some(first) = found.score_docs.first() else {
            writeln!(out, "doc {target} missing").unwrap();
            continue;
        };
        let doc = first.doc;
        writeln!(out, "doc {target} = {doc}").unwrap();
        print_stored(&mut out, stored, doc);
        print_doc_values(&mut out, &leaves, doc);
        print_term_vectors(&mut out, &reader, doc);
    }
    out
}

// ---------------------------------------------------------------------------
// Rucene CheckIndex
// ---------------------------------------------------------------------------

/// What a `CheckIndex` run reported, from either side.
#[derive(Debug, Default)]
struct CheckOutcome {
    /// The run completed and printed its status.
    completed: bool,
    clean: bool,
    num_bad_segments: i32,
    /// Each checked segment's name and error, `None` when it passed.
    segments: Vec<(String, Option<String>)>,
    report: String,
}

impl CheckOutcome {
    /// The error the check reported for `segment`, if any.
    fn segment_error(&self, segment: &str) -> Option<&str> {
        self.segments
            .iter()
            .find(|(name, _)| name == segment)
            .and_then(|(_, error)| error.as_deref())
    }
}

/// Rucene's `CheckIndex` at `Level::MAX_VALUE`.
fn rucene_check(path: &Path) -> CheckOutcome {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let dir: Arc<dyn Directory> = Arc::new(FSDirectory::open(path).unwrap());
    // `CheckIndex` reports to a `PrintStream`; Java's side of this test gives it
    // one over a byte buffer.
    let log = Arc::new(ByteArrayPrintStream::new());
    let mut checker = match CheckIndex::new(dir) {
        Ok(checker) => checker,
        Err(e) => {
            return CheckOutcome {
                report: format!("CheckIndex::new failed: {e:?}"),
                ..CheckOutcome::default()
            }
        }
    };
    checker.set_level(Level::MAX_VALUE).unwrap();
    checker.set_info_stream_verbose(Some(log.clone() as Arc<dyn PrintStream>), true);
    let result = checker.check_index();
    let _ = checker.close();
    let messages = log.to_string_utf8();
    match result {
        Ok(status) => {
            let mut report = format!(
                "clean={} numSegments={} numBadSegments={} totLoseDocCount={}\n",
                status.clean,
                status.num_segments,
                status.num_bad_segments,
                status.tot_lose_doc_count
            );
            let mut segments = Vec::new();
            for seg in &status.segment_infos {
                writeln!(
                    report,
                    "segment {} maxDoc={} error={:?}",
                    seg.name, seg.max_doc, seg.error
                )
                .unwrap();
                segments.push((
                    seg.name.clone(),
                    seg.error.as_ref().map(|e| format!("{e:?}")),
                ));
            }
            report.push_str(&messages);
            CheckOutcome {
                completed: true,
                clean: status.clean,
                num_bad_segments: status.num_bad_segments as i32,
                segments,
                report,
            }
        }
        Err(e) => CheckOutcome {
            report: format!("check_index failed: {e:?}\n{messages}"),
            ..CheckOutcome::default()
        },
    }
}

/// Parses the output of `IndexInteropFixture check`.
fn java_check(path: &Path) -> CheckOutcome {
    let (ok, out, err) = run_java(LUCENE_10_6_1, "check", path);
    let mut outcome = CheckOutcome {
        report: format!("{out}\n{}", java_errors(&err)),
        ..CheckOutcome::default()
    };
    let mut saw_clean = false;
    for line in out.lines() {
        if let Some(v) = line.strip_prefix("clean=") {
            saw_clean = true;
            outcome.clean = v == "true";
        } else if let Some(v) = line.strip_prefix("numBadSegments=") {
            outcome.num_bad_segments = v.parse().unwrap_or(-1);
        } else if let Some(rest) = line.strip_prefix("segment ") {
            let name = rest.split(' ').next().unwrap_or("").to_string();
            let error = rest
                .split_once(" error=")
                .map(|(_, e)| e)
                .filter(|e| *e != "none")
                .map(str::to_string);
            outcome.segments.push((name, error));
        }
    }
    outcome.completed = ok && saw_clean;
    outcome
}

// ---------------------------------------------------------------------------
// Java oracle
// ---------------------------------------------------------------------------

/// Runs `IndexInteropFixture <mode> <dir>` on `lucene`: `(success, stdout,
/// stderr)`.
fn run_java(lucene: LuceneVersion, mode: &str, dir: &Path) -> (bool, String, String) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join(
        "tests/fixtures/java-codec-harness/src/main/java/org/apache/lucene/rucene/codec/\
         IndexInteropFixture.java",
    );
    let output = jvm_fixture::launch(
        Command::new("java")
            .arg("-cp")
            .arg(jvm_fixture::jar(lucene, "lucene-core"))
            .arg(fixture)
            .arg(mode)
            .arg(dir),
    )
    .output()
    .expect("a JDK is required to run the Lucene oracle");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// The stderr lines of a Java run without the JVM's start-up warnings.
fn java_errors(stderr: &str) -> String {
    stderr
        .lines()
        .filter(|l| {
            !(l.starts_with("WARNING:")
                || l.contains("VectorizationProvider lookup")
                || l.trim().is_empty())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// Comparison
// ---------------------------------------------------------------------------

/// The first differing lines of two reports, or `None` when they agree.
fn diff(left_name: &str, left: &str, right_name: &str, right: &str) -> Option<String> {
    if left == right {
        return None;
    }
    let l: Vec<&str> = left.lines().collect();
    let r: Vec<&str> = right.lines().collect();
    let mut out = format!(
        "{left_name} ({} lines) differs from {right_name} ({} lines):\n",
        l.len(),
        r.len()
    );
    let mut shown = 0;
    let mut context = "";
    for k in 0..l.len().max(r.len()) {
        let a = l.get(k).copied().unwrap_or("<end>");
        let b = r.get(k).copied().unwrap_or("<end>");
        if a.starts_with("query ")
            || a.starts_with("doc ")
            || a.starts_with("hitdoc ")
            || a.starts_with("postings ")
        {
            context = a;
        }
        if a != b {
            writeln!(
                out,
                "  line {} [in {context}]\n    {left_name}: {a}\n    {right_name}: {b}",
                k + 1
            )
            .unwrap();
            shown += 1;
            if shown == 40 {
                out.push_str("  ...\n");
                break;
            }
        }
    }
    Some(out)
}

/// One `segment` header with its `file name size` lines, from
/// `IndexInteropFixture files`.
fn file_listing_report(r_path: &Path, r_files: &str, l_path: &Path, l_files: &str) -> String {
    let mut out = String::new();
    if let Some(d) = diff("files(R)", r_files, "files(L)", l_files) {
        out.push_str(&d);
    } else {
        out.push_str("file listings (names, sizes, segment metadata) are identical\n");
    }
    let names = |listing: &str| -> Vec<String> {
        listing
            .lines()
            .filter_map(|l| {
                let l = l.trim();
                l.strip_prefix("file ")
                    .or_else(|| l.strip_prefix("commit "))
                    .and_then(|rest| rest.split(' ').next())
                    .map(str::to_string)
            })
            .collect()
    };
    let (mut same, mut different) = (0, Vec::new());
    for name in names(r_files) {
        if !names(l_files).contains(&name) {
            continue;
        }
        let a = std::fs::read(r_path.join(&name)).unwrap();
        let b = std::fs::read(l_path.join(&name)).unwrap();
        if a == b {
            same += 1;
        } else {
            different.push(name);
        }
    }
    writeln!(
        out,
        "byte-identical common files: {same}; differing: {} {:?}",
        different.len(),
        different
    )
    .unwrap();
    out
}

fn fresh_dir(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Copies `from` into a fresh `to` and flips one byte in the middle of the
/// largest file of the latest commit other than `segments_N`. Returns a
/// description of the flip and the name of the segment owning the file.
fn corrupt_copy(from: &Path, to: &Path) -> (String, String) {
    let mut largest: Option<(u64, PathBuf)> = None;
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        std::fs::copy(entry.path(), to.join(&name)).unwrap();
        let len = entry.metadata().unwrap().len();
        if !name.starts_with("segments")
            && name != "write.lock"
            && largest.as_ref().is_none_or(|(l, _)| len > *l)
        {
            largest = Some((len, to.join(&name)));
        }
    }
    let (len, path) = largest.expect("an index file");
    let mut data = std::fs::read(&path).unwrap();
    let at = (len / 2) as usize;
    data[at] ^= 0x5a;
    std::fs::write(&path, data).unwrap();
    let file = path.file_name().unwrap().to_string_lossy().into_owned();
    let segment = format!(
        "_{}",
        file[1..]
            .split(['.', '_'])
            .next()
            .expect("a segment file name")
    );
    (format!("{} byte {at} of {len}", path.display()), segment)
}

/// `IndexInteropFixture.writeForcedDeletes(Directory)`: ten segments of 20
/// documents, 3 deleted in each even one, then `forceMergeDeletes()` under a
/// `TieredMergePolicy` with `targetSearchConcurrency` 2.
fn write_forced_deletes(path: &Path) {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let dir: Arc<dyn Directory> = Arc::new(FSDirectory::open(path).unwrap());
    let mut policy = TieredMergePolicy::new();
    policy.set_floor_segment_mb(0.001).unwrap();
    policy.set_segments_per_tier(50.0).unwrap();
    policy.set_target_search_concurrency(2).unwrap();
    let config = IndexWriterConfig::new();
    config.set_open_mode(OpenMode::CREATE).unwrap();
    config
        .set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))
        .unwrap();
    config.set_merge_policy(Some(Arc::new(policy))).unwrap();
    let w = IndexWriter::new(dir, config).unwrap();
    for s in 0..10 {
        for i in s * 20..s * 20 + 20 {
            w.add_document(&doc(i)).unwrap();
        }
        w.commit().unwrap();
    }
    for s in (0..10).step_by(2) {
        for k in 0..3 {
            w.delete_documents_by_terms(vec![term("id", &id(s * 20 + k * 7))])
                .unwrap();
        }
    }
    w.commit().unwrap();
    w.force_merge_deletes().unwrap();
    w.commit().unwrap();
    w.close().unwrap();
}

/// The `segment` lines of an `IndexInteropFixture files` listing: names,
/// document and deletion counts, generations, compound state and codec.
fn segment_lines(listing: &str) -> String {
    listing
        .lines()
        .filter(|l| l.starts_with("segment "))
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// The test
// ---------------------------------------------------------------------------

#[test]
fn rucene_and_lucene_accept_each_others_indexes() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("index_interop");
    let r = fresh_dir(&root, "rucene");
    let l = fresh_dir(&root, "lucene");
    let corrupt = fresh_dir(&root, "rucene-corrupt");
    let corrupt_l = fresh_dir(&root, "lucene-corrupt");
    let mut failures: Vec<String> = Vec::new();
    let mut report = String::new();

    // Both sides write the corpus.
    write_corpus(&r);
    let (ok, _, err) = run_java(LUCENE_10_6_1, "write", &l);
    assert!(ok, "Lucene failed to write the corpus:\n{err}");

    // Direction 1: Lucene's CheckIndex on the Rucene index.
    let check = java_check(&r);
    writeln!(
        report,
        "== Lucene CheckIndex on R\n{}",
        check
            .report
            .lines()
            .take_while(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    )
    .unwrap();
    if !check.completed || !check.clean {
        failures.push(format!(
            "Lucene CheckIndex rejects the Rucene index:\n{}",
            check.report
        ));
    }

    // Direction 2: Rucene's CheckIndex on the Lucene index.
    let check = rucene_check(&l);
    writeln!(
        report,
        "== Rucene CheckIndex on L\n{}",
        check.report.lines().next().unwrap_or("")
    )
    .unwrap();
    if !check.completed || !check.clean {
        failures.push(format!(
            "Rucene CheckIndex rejects the Lucene index:\n{}",
            check.report
        ));
    }

    // The query set, from both sides over both indexes.
    let mut java_query = |dir: &Path, name: &str| -> Option<String> {
        let (ok, out, err) = run_java(LUCENE_10_6_1, "query", dir);
        if ok {
            Some(out)
        } else {
            failures.push(format!("{name} failed:\n{out}\n{}", java_errors(&err)));
            None
        }
    };
    let lucene_on_r = java_query(&r, "Lucene query set on R");
    let lucene_on_l = java_query(&l, "Lucene query set on L");
    let rust_query = |dir: &Path| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| query_report(dir))).map_err(
            |panic| {
                panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_else(|| "panic".to_string())
            },
        )
    };
    let rucene_on_r = rust_query(&r);
    let rucene_on_l = rust_query(&l);
    let rucene_on_r = rucene_on_r
        .map_err(|e| failures.push(format!("Rucene query set on R panicked: {e}")))
        .ok();
    let rucene_on_l = rucene_on_l
        .map_err(|e| failures.push(format!("Rucene query set on L panicked: {e}")))
        .ok();

    // The oracle's own report must exercise every query: an empty result
    // would make the comparisons vacuous.
    if let Some(oracle) = &lucene_on_l {
        let mut query_lines = oracle.lines().peekable();
        while let Some(line) = query_lines.next() {
            if line.starts_with("query ") {
                let has_hit = query_lines
                    .peek()
                    .is_some_and(|next| next.starts_with("  hit "));
                assert!(has_hit, "the oracle query has no hits: {line}");
            }
        }
        assert!(
            oracle.contains("  tv field tv"),
            "no term vectors in the oracle report"
        );
        // The doc-values updates made before `forceMerge(2)` and carried
        // through it must be reported.
        for (target, value) in [
            (id(5), "  dv dv_num 777"),
            (id(10), "  dv dv_bin updated-10"),
        ] {
            let section: Vec<&str> = oracle
                .lines()
                .skip_while(|l| !l.starts_with(&format!("doc {target} = ")))
                .take_while(|l| !l.starts_with("doc ") || l.contains(&target))
                .collect();
            assert!(
                section.contains(&value),
                "the oracle report must show {target} with `{}`: {section:?}",
                value.trim()
            );
        }
        writeln!(
            report,
            "== oracle report ({} lines)",
            oracle.lines().count()
        )
        .unwrap();
    }

    // The index shape the corpus is built to have: several segments, one
    // with deletions.
    for (name, rep) in [
        ("Lucene on R", &lucene_on_r),
        ("Lucene on L", &lucene_on_l),
        ("Rucene on R", &rucene_on_r),
        ("Rucene on L", &rucene_on_l),
    ] {
        let Some(rep) = rep else { continue };
        let leaves: Vec<(i64, i64)> = rep
            .lines()
            .filter(|l| l.starts_with("leaf "))
            .map(|l| {
                let field = |key: &str| -> i64 {
                    l.split(' ')
                        .find_map(|t| t.strip_prefix(key))
                        .and_then(|v| v.parse().ok())
                        .expect("a leaf field")
                };
                (field("maxDoc="), field("numDocs="))
            })
            .collect();
        if leaves.len() < 2 || !leaves.iter().any(|(max, num)| num < max) {
            failures.push(format!(
                "{name}: the index must have at least 2 leaves and one with deletions, got (maxDoc, numDocs) {leaves:?}"
            ));
        }
    }

    let pairs = [
        ("Lucene on R", &lucene_on_r, "Rucene on R", &rucene_on_r),
        ("Lucene on L", &lucene_on_l, "Rucene on L", &rucene_on_l),
        ("Lucene on L", &lucene_on_l, "Lucene on R", &lucene_on_r),
        ("Rucene on L", &rucene_on_l, "Rucene on R", &rucene_on_r),
    ];
    for (a_name, a, b_name, b) in pairs {
        if let (Some(a), Some(b)) = (a, b) {
            if let Some(d) = diff(a_name, a, b_name, b) {
                failures.push(d);
            } else {
                writeln!(report, "== {a_name} == {b_name}").unwrap();
            }
        }
    }

    // File listings: reported, never failed on.
    let (ok_r, files_r, err_r) = run_java(LUCENE_10_6_1, "files", &r);
    let (ok_l, files_l, err_l) = run_java(LUCENE_10_6_1, "files", &l);
    if ok_r && ok_l {
        for (name, listing) in [("R", &files_r), ("L", &files_l)] {
            for line in listing.lines().filter(|l| l.starts_with("segment ")) {
                if !line.ends_with(" version=10.6.1") {
                    failures.push(format!(
                        "files({name}): a segment does not record 10.6.1: {line}"
                    ));
                }
            }
            let has_dv_gen = listing.lines().any(|l| {
                l.split(' ')
                    .find_map(|t| t.strip_prefix("dvGen="))
                    .and_then(|v| v.parse::<i64>().ok())
                    .is_some_and(|g| g > 0)
            });
            if !has_dv_gen {
                failures.push(format!(
                    "files({name}): no segment has doc-values updates (dvGen > 0):\n{listing}"
                ));
            }
        }
        writeln!(
            report,
            "== file listing R vs L\n{}",
            file_listing_report(&r, &files_r, &l, &files_l)
        )
        .unwrap();
    } else {
        failures.push(format!(
            "Lucene cannot list the files of a commit:\nR: {}\nL: {}",
            java_errors(&err_r),
            java_errors(&err_l)
        ));
    }

    // Positive control: a flipped byte in the Rucene index fails Lucene's
    // CheckIndex. The run must complete and blame the corrupted segment, so a
    // JVM that fails to run at all cannot pass.
    let (flipped, segment) = corrupt_copy(&r, &corrupt);
    let check = java_check(&corrupt);
    writeln!(
        report,
        "== positive control (Lucene CheckIndex): flipped {flipped}\n  completed={} clean={} numBadSegments={} {segment} error={:?}",
        check.completed,
        check.clean,
        check.num_bad_segments,
        check.segment_error(&segment)
    )
    .unwrap();
    assert!(
        check.completed
            && !check.clean
            && check.num_bad_segments >= 1
            && check.segment_error(&segment).is_some(),
        "Lucene CheckIndex must complete and report segment {segment} as bad ({flipped}):\n{}",
        check.report
    );

    // Positive control: a flipped byte in the Lucene index fails Rucene's
    // CheckIndex, which verifies every file's checksum at `Level::MAX_VALUE`
    // (`CheckIndex.java:4475, 4481`).
    let (flipped, segment) = corrupt_copy(&l, &corrupt_l);
    let check = rucene_check(&corrupt_l);
    writeln!(
        report,
        "== positive control (Rucene CheckIndex): flipped {flipped}\n  completed={} clean={} numBadSegments={} {segment} error={:?}",
        check.completed,
        check.clean,
        check.num_bad_segments,
        check.segment_error(&segment)
    )
    .unwrap();
    assert!(
        check.completed
            && !check.clean
            && check.num_bad_segments >= 1
            && check.segment_error(&segment).is_some(),
        "Rucene CheckIndex must complete and report segment {segment} as bad ({flipped}):\n{}",
        check.report
    );

    println!("{report}");
    assert!(
        failures.is_empty(),
        "{} interop failure(s):\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// Rucene opens an index whose segments record 10.5.0, finds it clean and
/// answers the query set as Lucene 10.5.0, its writer, does.
#[test]
fn rucene_reads_an_index_of_lucene_10_5_0() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("index_interop");
    let l = fresh_dir(&root, "lucene-10-5-0");
    let (ok, _, err) = run_java(LUCENE_10_5_0, "write", &l);
    assert!(ok, "Lucene 10.5.0 failed to write the corpus:\n{err}");
    let (ok, expected, err) = run_java(LUCENE_10_5_0, "query", &l);
    assert!(ok, "the query set failed:\n{}", java_errors(&err));
    assert!(
        expected.contains("  hit ") && expected.contains("  dv dv_num 777"),
        "the oracle report is not the one of the corpus:\n{expected}"
    );

    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let dir: Arc<dyn Directory> = Arc::new(FSDirectory::open(&l).unwrap());
    let infos = SegmentInfos::read_latest_commit(dir).unwrap();
    assert_eq!(infos.commit_lucene_version(), Version::LUCENE_10_5_0);
    let versions: Vec<Version> = infos.iter().map(|sci| sci.info.version()).collect();
    assert!(versions.len() >= 2, "{versions:?}");
    assert!(
        versions.iter().all(|v| *v == Version::LUCENE_10_5_0),
        "{versions:?}"
    );

    let check = rucene_check(&l);
    assert!(check.completed && check.clean, "{}", check.report);
    if let Some(d) = diff("Lucene 10.5.0", &expected, "Rucene", &query_report(&l)) {
        panic!("{d}");
    }
}

/// `IndexWriter.forceMergeDeletes()` under `TieredMergePolicy` selects the
/// merges Lucene selects (`TieredMergePolicy.java:966-1020`). Only the five
/// segments with deletions are eligible; `findForcedDeletesMerges` bounds each
/// merge by the live documents of the whole index divided by
/// `targetSearchConcurrency` (`getMaxAllowedDocs(infos.totalMaxDoc(),
/// totalDelCount)`), so the five merge into one. A budget computed over the
/// eligible segments alone would split them.
#[test]
fn force_merge_deletes_selects_the_merges_lucene_selects() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("index_interop");
    let r = fresh_dir(&root, "forced-deletes-rucene");
    let l = fresh_dir(&root, "forced-deletes-lucene");

    let (ok, java_listing, err) = run_java(LUCENE_10_6_1, "forced-deletes", &l);
    assert!(
        ok,
        "Lucene failed to write the forced-deletes corpus:\n{err}"
    );
    write_forced_deletes(&r);
    let (ok, rucene_listing, err) = run_java(LUCENE_10_6_1, "files", &r);
    assert!(
        ok,
        "Lucene cannot list the Rucene commit:\n{}",
        java_errors(&err)
    );

    let expected = segment_lines(&java_listing);
    assert!(
        expected.contains("maxDoc=85 delCount=0"),
        "the oracle merges the five segments with deletions into one: {expected}"
    );
    assert_eq!(
        segment_lines(&rucene_listing),
        expected,
        "the segments after forceMergeDeletes differ from Lucene's"
    );
}

// ---------------------------------------------------------------------------
// The compatibility matrix (rmp task #783)
// ---------------------------------------------------------------------------

/// The settings of the matrix's three indexes. Together they cover compound
/// and plain files, both stored-fields modes, an index sort, soft deletes, and
/// plain and scalar-quantized vectors.
const COMPOUND: &str = "cfs\ncodec speed\nmerges\nsoft __soft\n";
const SORTED: &str = "codec compression\nmerges\nsoft __soft\nsort n\n";
const VECTORS: &str = "codec speed\nmerges\n";

/// The fields of document `i`: each doc-values type dense, sparse and with a
/// skip index; text with term vectors; points; stored numbers. `n` is the sort
/// field, `u`, `b` and `s` are the updated ones.
fn matrix_fields(i: i32) -> String {
    let mut f = format!(
        "g{} n:N:{} u:N:{i} b:B:b{i} s:S:{},{} o:O:o{} t:T:x{},y{}",
        i % 7,
        (i * 37) % 101 - 50,
        i,
        i % 9,
        i % 13,
        i % 5,
        i % 3
    );
    if i % 6 == 0 {
        write!(
            f,
            " un:N:{} ub:B:v{i} us:S:{i},{i},-{i} uo:O:q{} ut:T:p{},q{}",
            i * 1000,
            i % 4,
            i % 4,
            i % 5
        )
        .unwrap();
    }
    write!(
        f,
        " kn:NK:{} ks:SK:{},{} ko:OK:k{} kt:TK:k{},m{}",
        i / 10,
        i / 5,
        i,
        i / 20,
        i % 6,
        i % 2
    )
    .unwrap();
    write!(
        f,
        " x:X:w{}_w{}_w{} xo:XO:v{}_v{}_v{}",
        i % 5,
        i % 11,
        i % 5,
        i % 3,
        i % 17,
        i % 3
    )
    .unwrap();
    write!(
        f,
        " p2:PI:{},{} pl:PL:{} pf:PF:{:?} pd:PD:{:?}",
        i % 20,
        i / 20,
        i64::from(i) * 5_000_000_000 - 9,
        i as f32 / 4.0 - 3.0,
        f64::from(i) / 8.0
    )
    .unwrap();
    write!(
        f,
        " hi:HI:{} hl:HL:{} hf:HF:{:?} hd:HD:{:?} hb:HB:raw{i}",
        i * 3 - 100,
        i64::from(i) * 1_000_000_007,
        i as f32 / 16.0,
        f64::from(i) / 32.0
    )
    .unwrap();
    f
}

/// The vectors of document `i`: float (sparse) and byte, each plain and
/// scalar-quantized. A segment of more than a thousand has a graph.
fn matrix_vectors(i: i32) -> String {
    let float: Vec<String> = (0..8)
        .map(|d| {
            format!(
                "{:?}",
                ((i * 31 + d * 17 + i * i % 89) % 97 - 48) as f32 / 8.0
            )
        })
        .collect();
    let byte: Vec<String> = (0..8)
        .map(|d| ((i * 13 + d * 29 + i * i % 83) % 255 - 127).to_string())
        .collect();
    let (float, byte) = (float.join(","), byte.join(","));
    let mut f = format!("g{} vb:VB:{byte} qb:VB:{byte}", i % 7);
    if i % 9 != 0 {
        write!(f, " vf:VF:{float} qf:VF:{float}").unwrap();
    }
    f
}

/// The operations of a matrix index of fields, up to two segments with
/// deletions, soft deletes and doc-values updates in the last commit. With
/// `overlays` the updates use what 10.6.1 added: overlays and sorted-numeric
/// updates.
fn matrix_field_ops(settings: &str, overlays: bool) -> String {
    let docs = |range: std::ops::Range<i32>| -> String {
        range
            .map(|i| format!("doc d{i} {}\n", matrix_fields(i)))
            .collect()
    };
    let mut ops = settings.to_string();
    if overlays {
        ops.push_str("overlays 3\n");
    }
    ops.push_str(&docs(0..90));
    ops.push_str("commit\n");
    ops.push_str(&docs(90..150));
    writeln!(
        ops,
        "del id:d7\nsoftupdate id:d9 __soft d9 {}\nun id:d11 u 9011\nub id:d12 b new12\ncommit",
        matrix_fields(9)
    )
    .unwrap();
    ops.push_str("un grp:g3 u 9100\nrn id:d20 u\nrb id:d21 b\ncommit\nmerge 1\ncommit\n");
    ops.push_str(&docs(150..180));
    ops.push_str("un id:d30 u 9200\nub id:d31 b new31\ndel id:d33\n");
    if overlays {
        ops.push_str("us id:d32 s 9300\nus id:d155 s 9301\n");
    }
    writeln!(
        ops,
        "softupdate id:d34 __soft d34 {}\ncommit\nun id:d35 u 9400\ncommit",
        matrix_fields(34)
    )
    .unwrap();
    ops
}

/// The operations of the matrix index of vectors: a segment with graphs, a
/// merge that drops deleted documents, and a small segment after it.
fn matrix_vector_ops() -> String {
    let docs = |range: std::ops::Range<i32>| -> String {
        range
            .map(|i| format!("doc d{i} {}\n", matrix_vectors(i)))
            .collect()
    };
    format!(
        "{VECTORS}{}commit\n{}del grp:g3\ncommit\nmerge 1\ncommit\n{}del id:d5\ncommit\n",
        docs(0..1200),
        docs(1200..1500),
        docs(1500..1520)
    )
}

/// What the second writer does to an existing matrix index.
fn matrix_update_ops(settings: &str, overlays: i32) -> String {
    format!(
        "{settings}overlays {overlays}\nun id:d40 u 7\nub id:d41 b again\nus id:d42 s 8\n\
         commit\nun id:d43 u 9\ndel id:d44\ndoc e1 {}\ncommit\nmerge 1\ncommit\n",
        matrix_fields(200)
    )
}

/// Runs `ops` in `case` with Lucene `version` and returns the index.
fn java_index(version: LuceneVersion, case: PathBuf, ops: &str) -> PathBuf {
    std::fs::create_dir_all(case.join("index")).unwrap();
    std::fs::write(case.join("ops"), ops).unwrap();
    index_ops::java(version, "write", std::slice::from_ref(&case));
    case.join("index")
}

/// Asserts that the dump holds what the matrix promises, so that no equality
/// is vacuous.
fn assert_covers(dump: &[String], needles: &[&str]) {
    assert_eq!(dump[0], "clean=true");
    for needle in needles {
        assert!(
            dump.iter().any(|line| line.starts_with(needle)),
            "no line {needle}"
        );
    }
}

/// The kinds of line of an index of [`matrix_fields`].
const FIELD_LINES: [&str; 12] = [
    "term 0 x ",
    "term 0 xo ",
    "norm 0 x ",
    "points 0 p2 ",
    "points 0 pd ",
    "skipper 0 kn ",
    "skipper 0 kt ",
    "next 0 u ",
    "next 0 ub ",
    "next 0 us ",
    "next 0 uo ",
    "next 0 ut ",
];

/// Row 1 and row 2 for every field kind but vectors: the same operations give
/// the same files in Rucene and in Lucene 10.6.1, each side finds both indexes
/// clean and reads the same documents, postings, doc values and points.
#[test]
fn matrix_fields_are_the_same_in_rucene_and_lucene_10_6_1() {
    let outcomes = index_ops::check(&[
        index_ops::Case::new("compound", matrix_field_ops(COMPOUND, true)),
        index_ops::Case::new("sorted", matrix_field_ops(SORTED, true)),
    ]);
    for (outcome, setting) in outcomes.iter().zip([" cfs=true ", " sort=<long: \"n\">! "]) {
        let last = outcome
            .report
            .iter()
            .rfind(|line| line.starts_with("commit "))
            .and_then(|line| line.split(' ').nth(1))
            .unwrap()
            .to_string();
        let of_last = |kind: &str| -> Vec<&String> {
            let prefix = format!("{kind} {last} ");
            outcome
                .report
                .iter()
                .filter(|line| line.starts_with(&prefix))
                .collect()
        };
        // Overlays on a numeric, a binary and a sorted-numeric field.
        assert!(of_last("overlay").len() >= 3, "{:?}", of_last("overlay"));
        assert!(of_last("si").iter().all(|line| line.contains(setting)));
        assert!(
            of_last("gens").iter().any(|line| line.ends_with("/1/1")),
            "one hard and one soft delete: {:?}",
            of_last("gens")
        );
        assert!(!outcome.report.iter().any(|l| l.starts_with("error ")));
        assert_covers(&outcome.dump, &FIELD_LINES);
        assert!(outcome.files > 100, "{} files compared", outcome.files);
    }
}

/// Row 1 and row 2 for vectors, float and byte, plain and scalar-quantized.
#[test]
fn matrix_vectors_are_the_same_in_rucene_and_lucene_10_6_1() {
    let outcome = &index_ops::check(&[index_ops::Case::new("vectors", matrix_vector_ops())])[0];
    assert_covers(
        &outcome.dump,
        &[
            "vectors 0 vf ",
            "vectors 0 vb ",
            "vectors 0 qf ",
            "vectors 0 qb ",
            "knn vf ",
            "knn vb ",
            "knn qf ",
            "knn qb ",
        ],
    );
}

/// The text of document `i`: `km` opens nearly every document, so the blocks
/// of its positions, offsets and payload lengths hold zeros and a few patched
/// values; the other terms are of every density.
fn postings_tokens(i: i32) -> Vec<String> {
    let mut tokens = Vec::new();
    if i % 61 == 0 {
        tokens.push(format!("n{}", i % 9));
    }
    if i % 1009 == 0 {
        tokens.extend((0..53).map(|k| format!("f{k}")));
    }
    tokens.push("km".to_string());
    tokens.push(format!("a{}", (i * 7 + i / 13) % 40));
    if i % 3 != 0 {
        tokens.push("of".to_string());
    }
    tokens.push(format!("r{}", (i * i % 97) % 6));
    if i % 17 == 0 {
        tokens.extend(["km", "of", "km"].map(String::from));
    }
    if (4000..4600).contains(&i) {
        tokens.push("run".to_string());
    }
    tokens
}

/// Document `i` with [`postings_tokens`] in a field with positions, one with
/// offsets and one with payloads.
fn postings_doc(i: i32) -> String {
    let tokens = postings_tokens(i);
    let payloads: Vec<String> = tokens
        .iter()
        .enumerate()
        .map(|(k, token)| match (token.as_str(), i % 83) {
            ("km", 0) => format!("{token}|first{i}"),
            ("km", _) => token.clone(),
            _ if (i + k as i32) % 4 == 0 => token.clone(),
            _ => format!("{token}|{}", "p".repeat((i as usize * 5 + k) % 11 + 1)),
        })
        .collect();
    let text = tokens.join("_");
    format!(
        "doc d{i} g{} x:X:{text} xo:XO:{text} xp:XP:{}\n",
        i % 7,
        payloads.join("_")
    )
}

/// Eleven flushed segments, one of the policy's merges with deletions in every
/// source, and a forced merge of what is left.
fn postings_ops(settings: &str) -> String {
    let mut ops = settings.to_string();
    for segment in 0..11 {
        for i in segment * 950..(segment + 1) * 950 {
            ops.push_str(&postings_doc(i));
        }
        writeln!(ops, "del id:d{}\ncommit", segment * 950 + 5).unwrap();
    }
    ops.push_str("del grp:g3\ncommit\n");
    for i in 10450..10600 {
        ops.push_str(&postings_doc(i));
    }
    ops.push_str("commit\nmerge 1\ncommit\n");
    ops
}

/// The merged postings, with positions, offsets and payloads, are Lucene's
/// byte for byte when the documents and the merges are the same: one indexing
/// thread, a `SerialMergeScheduler` and the same merge policy. The merged
/// segments are longer than the 8,192 documents of a level 1 skip entry.
#[test]
fn merged_postings_are_the_same_in_rucene_and_lucene_10_6_1() {
    let outcomes = index_ops::check(&[
        index_ops::Case::new("log merges", postings_ops("merges\n")),
        index_ops::Case::new("tiered merges", postings_ops("cfs\ntiered\n")),
    ]);
    for outcome in &outcomes {
        let merged = |forced: bool| {
            outcome.report.iter().any(|line| {
                line.starts_with("si ")
                    && line.contains("source=merge")
                    && line.contains("mergeMaxNumSegments=-1") != forced
            })
        };
        assert!(merged(false), "the policy merged: {:?}", outcome.report);
        assert!(merged(true), "forceMerge merged: {:?}", outcome.report);
        assert!(!outcome.report.iter().any(|l| l.starts_with("error ")));
        assert!(outcome.dump[1].starts_with("docs="), "{}", outcome.dump[1]);
        let docs: i32 = outcome.dump[1].rsplit('/').next().unwrap().parse().unwrap();
        assert!(docs > 8192, "{docs} documents in the merged segment");
        assert_covers(&outcome.dump, &["term 0 x ", "term 0 xo ", "term 0 xp "]);
    }
}

/// Row 3, live: Rucene and Lucene 10.6.1 read a matrix index of Lucene 10.5.0
/// as its writer does.
fn assert_reads_10_5_0(cases: &[(&str, String)]) {
    let tmp = tempfile::tempdir().unwrap();
    let indexes: Vec<PathBuf> = cases
        .iter()
        .map(|(name, ops)| java_index(LUCENE_10_5_0, tmp.path().join(name), ops))
        .collect();
    let expected = index_ops::java(LUCENE_10_5_0, "dump", &indexes);
    let by_10_6_1 = index_ops::java(LUCENE_10_6_1, "dump", &indexes);
    for (((name, _), index), (expected, by_10_6_1)) in cases
        .iter()
        .zip(&indexes)
        .zip(expected.iter().zip(&by_10_6_1))
    {
        assert_eq!(expected[0], "clean=true", "{name}");
        index_ops::assert_lines(&format!("lucene 10.6.1: {name}"), expected, by_10_6_1);
        index_ops::assert_lines(
            &format!("rucene: {name}"),
            expected,
            &index_ops::dump(index),
        );
    }
}

#[test]
fn rucene_reads_the_matrix_fields_of_lucene_10_5_0() {
    assert_reads_10_5_0(&[
        ("compound", matrix_field_ops(COMPOUND, false)),
        ("sorted", matrix_field_ops(SORTED, false)),
    ]);
}

#[test]
fn rucene_reads_the_matrix_vectors_of_lucene_10_5_0() {
    assert_reads_10_5_0(&[("vectors", matrix_vector_ops())]);
}

/// The settings a start index and its update share, and the start index.
fn updated_case(name: &str, settings: &str, overlays: i32, start: PathBuf) -> index_ops::Case {
    let mut case = index_ops::Case::new(name, matrix_update_ops(settings, overlays));
    case.start = Some(start);
    case
}

/// Row 4: Rucene updates, deletes from and force-merges a Lucene 10.5.0 index,
/// and writes the files Lucene 10.6.1 writes for it: one segment of 10.6.1
/// whose oldest documents are of 10.5.0, doc values with a `.dvp` file and
/// `segments_N` of version 11.
#[test]
fn rucene_rewrites_an_index_of_lucene_10_5_0_in_the_10_6_1_format() {
    let tmp = tempfile::tempdir().unwrap();
    let cases: Vec<index_ops::Case> = [("compound", COMPOUND, 0), ("sorted", SORTED, 2)]
        .into_iter()
        .map(|(name, settings, overlays)| {
            let ops = matrix_field_ops(settings, false);
            let start = java_index(LUCENE_10_5_0, tmp.path().join(name), &ops);
            updated_case(name, settings, overlays, start)
        })
        .collect();
    let outcomes = index_ops::check(&cases);
    for (case, outcome) in cases.iter().zip(&outcomes) {
        let merged: Vec<&String> = outcome
            .report
            .iter()
            .filter(|line| line.starts_with("si 2 "))
            .collect();
        assert_eq!(merged.len(), 1, "{}: {merged:?}", case.name);
        assert!(
            merged[0].contains(" version=10.6.1 min=10.5.0 "),
            "{merged:?}"
        );
        assert_covers(&outcome.dump, &FIELD_LINES);
        assert!(outcome.dump[1].starts_with("docs="), "{}", outcome.dump[1]);
    }
    assert!(
        outcomes[1]
            .report
            .iter()
            .any(|line| line.starts_with("si 2 ") && line.contains(".dvp")),
        "the plain segment has a .dvp file"
    );
}

/// Row 4 for vectors: the merge rewrites the graphs and the quantized values.
#[test]
fn rucene_rewrites_the_vectors_of_lucene_10_5_0_as_lucene_10_6_1_does() {
    let tmp = tempfile::tempdir().unwrap();
    let start = java_index(
        LUCENE_10_5_0,
        tmp.path().join("vectors"),
        &matrix_vector_ops(),
    );
    let mut case = index_ops::Case::new(
        "vectors",
        format!(
            "{VECTORS}del grp:g5\ndoc e1 {}\ncommit\nmerge 1\ncommit\n",
            matrix_vectors(1600)
        ),
    );
    case.start = Some(start);
    let outcome = &index_ops::check(&[case])[0];
    assert_covers(&outcome.dump, &["vectors 0 qf ", "knn qf ", "knn vf "]);
}

/// A Rucene index with overlays survives Lucene 10.6.1: Lucene opens it,
/// updates it and merges it, and Rucene reads the result as Lucene does.
/// Rucene, doing the same, writes the same files.
#[test]
fn lucene_updates_and_merges_a_rucene_index_with_overlays() {
    let tmp = tempfile::tempdir().unwrap();
    let cases: Vec<index_ops::Case> = [("compound", COMPOUND), ("sorted", SORTED)]
        .into_iter()
        .map(|(name, settings)| {
            let case = tmp.path().join(name);
            std::fs::create_dir_all(case.join("index")).unwrap();
            std::fs::write(case.join("ops"), matrix_field_ops(settings, true)).unwrap();
            index_ops::write(&case);
            let start = case.join("index");
            let dir: Arc<dyn Directory> = Arc::new(FSDirectory::open(&start).unwrap());
            let infos = SegmentInfos::read_latest_commit(dir).unwrap();
            assert!(infos.iter().any(|info| info.has_doc_values_overlays()));
            updated_case(name, settings, 2, start)
        })
        .collect();
    for outcome in index_ops::check(&cases) {
        assert_eq!(
            index_ops::overlays(&outcome, 2),
            Vec::<&str>::new(),
            "the merge folds the overlays"
        );
        let values = outcome
            .dump
            .iter()
            .find(|line| line.starts_with("next 0 u "))
            .unwrap();
        for value in ["=7", "=9", "=9200", "=9400"] {
            assert!(
                values.split(' ').any(|word| word.ends_with(value)),
                "{value}: {values}"
            );
        }
        assert_covers(&outcome.dump, &FIELD_LINES);
    }
}

// ---------------------------------------------------------------------------
// Lucene's back-compatibility indexes
// ---------------------------------------------------------------------------

/// The versions of the back-compatibility indexes since 10.5.0.
const BACKWARD_VERSIONS: [Version; 4] = [
    Version::LUCENE_10_5_0,
    Version::LUCENE_10_5_1,
    Version::LUCENE_10_5_2,
    Version::LUCENE_10_6_0,
];

/// `TestBasicBackwardsCompatibility.DOCS_COUNT`, `DELETED_ID`, `KNN_VECTOR_FIELD`
/// and `KNN_VECTOR`.
const DOCS_COUNT: i32 = 35;
const DELETED_ID: i32 = 7;
const KNN_VECTOR_FIELD: &str = "knn_field";
const KNN_VECTOR: [f32; 3] = [0.2, -0.1, 0.1];

/// The text of the fields `utf8` and `autf8`.
const UTF8_TEXT: &str = "Lu\u{1D11E}ce\u{1D160}ne \u{0} \u{2620} ab\u{55C17}cd";

/// `BackwardsCompatibilityTestBase.setUp`: extracts
/// `backward_index/<name>.zip`, copied from the test resources of
/// `lucene/backward-codecs` 10.6.1, into `root`.
fn unzip_index(root: &Path, name: &str) -> PathBuf {
    let zip = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/resources/org/apache/lucene/backward_index")
        .join(format!("{name}.zip"));
    let index = root.join(name);
    std::fs::create_dir_all(&index).unwrap();
    TestUtil::unzip(&std::fs::read(zip).unwrap(), &index).unwrap();
    index
}

fn open_dir(path: &Path) -> Arc<dyn Directory> {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    Arc::new(FSDirectory::open(path).unwrap())
}

/// `newDirectory(directory)`: a copy to change.
fn copy_of(index: &Path, to: &str) -> PathBuf {
    let copy = index.with_file_name(format!(
        "{}-{to}",
        index.file_name().unwrap().to_str().unwrap()
    ));
    index_ops::copy_dir(index, &copy);
    copy
}

/// The writer configuration of the Java tests, with the default
/// `StandardAnalyzer` for their `MockAnalyzer`: what is searched in the added
/// documents, `aaa`, is the same term in both.
fn backward_config() -> IndexWriterConfig {
    let config = IndexWriterConfig::new();
    config
        .set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))
        .unwrap();
    config
}

/// `TestBasicBackwardsCompatibility.addDoc`.
fn add_backward_doc(writer: &IndexWriter, id: i32) {
    let vectors = |positions: bool, options: IndexOptions| {
        let t = FieldType::new_from(TextField::type_stored());
        t.set_store_term_vectors(true).unwrap();
        t.set_store_term_vector_positions(positions).unwrap();
        t.set_store_term_vector_offsets(true).unwrap();
        t.set_index_options(options).unwrap();
        t.freeze();
        Arc::new(t)
    };
    let positions = IndexOptions::DOCS_AND_FREQS_AND_POSITIONS;
    let type_2 = vectors(true, positions);
    let field = |name: &'static str, value: &str, t: &Arc<FieldType>| {
        Field::new(name, value.to_string(), Arc::clone(t)).unwrap()
    };
    let mut doc = Document::new();
    doc.add(TextField::new("content", "aaa".to_string(), Store::NO).unwrap());
    doc.add(StringField::new("id", id.to_string(), Store::YES).unwrap());
    doc.add(field("autf8", UTF8_TEXT, &type_2));
    doc.add(field("utf8", UTF8_TEXT, &type_2));
    let text = "here is more content with aaa aaa aaa";
    doc.add(field("content2", text, &type_2));
    doc.add(field("fie\u{2C77}ld", "field with non-ascii name", &type_2));

    let id_bytes = || BytesRef::new(id.to_be_bytes().to_vec());
    let long = i64::from(id);
    doc.add(NumericDocValuesField::new("dvByte", i64::from(id as i8)));
    for name in [
        "dvBytesDerefFixed",
        "dvBytesDerefVar",
        "dvBytesStraightFixed",
        "dvBytesStraightVar",
    ] {
        doc.add(BinaryDocValuesField::new(name, id_bytes()));
    }
    for name in ["dvBytesSortedFixed", "dvBytesSortedVar"] {
        doc.add(SortedDocValuesField::new(name, id_bytes()));
    }
    doc.add(DoubleDocValuesField::new("dvDouble", f64::from(id)));
    doc.add(FloatDocValuesField::new("dvFloat", id as f32));
    for name in ["dvInt", "dvLong", "dvPacked"] {
        doc.add(NumericDocValuesField::new(name, long));
    }
    doc.add(NumericDocValuesField::new("dvShort", i64::from(id as i16)));
    doc.add(SortedSetDocValuesField::new("dvSortedSet", id_bytes()));
    doc.add(SortedNumericDocValuesField::new("dvSortedNumeric", long));

    doc.add(IntPoint::new("intPoint1d", &[id]).unwrap());
    doc.add(IntPoint::new("intPoint2d", &[id, 2 * id]).unwrap());
    doc.add(FloatPoint::new("floatPoint1d", &[id as f32]).unwrap());
    doc.add(FloatPoint::new("floatPoint2d", &[id as f32, 2.0 * id as f32]).unwrap());
    doc.add(LongPoint::new("longPoint1d", &[long]).unwrap());
    doc.add(LongPoint::new("longPoint2d", &[long, 2 * long]).unwrap());
    doc.add(DoublePoint::new("doublePoint1d", &[f64::from(id)]).unwrap());
    doc.add(DoublePoint::new("doublePoint2d", &[f64::from(id), 2.0 * f64::from(id)]).unwrap());
    doc.add(BinaryPoint::new("binaryPoint1d", &[id_bytes()]).unwrap());
    doc.add(BinaryPoint::new("binaryPoint2d", &[id_bytes(), id_bytes()]).unwrap());

    let offsets = IndexOptions::DOCS_AND_FREQS_AND_POSITIONS_AND_OFFSETS;
    doc.add(field("content5", text, &vectors(true, offsets)));
    doc.add(field(
        "content6",
        text,
        &vectors(false, IndexOptions::DOCS_AND_FREQS),
    ));
    doc.add(
        KnnFloatVectorField::new(
            KNN_VECTOR_FIELD,
            knn_vector(id),
            VectorSimilarityFunction::COSINE,
        )
        .unwrap(),
    );
    writer.add_document(&doc).unwrap();
}

/// The vector of document `id`.
fn knn_vector(id: i32) -> Vec<f32> {
    vec![
        KNN_VECTOR[0],
        KNN_VECTOR[1],
        KNN_VECTOR[2] + 0.1_f32 * id as f32,
    ]
}

/// A searcher over the latest commit, and what the Java test asks it.
struct Backward {
    reader: Arc<dyn IndexReader>,
    searcher: IndexSearcher,
}

impl Backward {
    fn open(path: &Path) -> Backward {
        let reader: Arc<dyn IndexReader> = directory_reader::open(open_dir(path)).unwrap();
        let searcher = IndexSearcher::new(Arc::clone(&reader)).unwrap();
        Backward { reader, searcher }
    }

    fn id(&self, doc: i32) -> String {
        stored_id(&*self.reader.stored_fields().unwrap(), doc)
    }

    fn hits(&self, query: Arc<dyn Query>) -> Vec<ScoreDoc> {
        self.searcher.search(query, 1000).unwrap().score_docs
    }

    fn term_hits(&self, field: &str, text: &str) -> Vec<ScoreDoc> {
        self.hits(Arc::new(TermQuery::new(term(field, text))))
    }

    /// `doTestHits`.
    fn test_hits(&self, hits: &[ScoreDoc], expected: usize) {
        assert_eq!(hits.len(), expected, "wrong number of hits");
        let stored = self.reader.stored_fields().unwrap();
        let vectors = self.reader.term_vectors().unwrap();
        for hit in hits {
            stored.document(hit.doc).unwrap();
            vectors.get(hit.doc).unwrap();
        }
    }

    /// `assertKNNSearch`.
    fn test_knn(&self, vector: Vec<f32>, k: i32, expected: usize, first: &str) -> Vec<ScoreDoc> {
        let query = Arc::new(KnnFloatVectorQuery::new(KNN_VECTOR_FIELD, vector, k).unwrap());
        let hits = self.searcher.search(query, k).unwrap().score_docs;
        assert_eq!(hits.len(), expected, "wrong number of hits");
        assert_eq!(self.id(hits[0].doc), first, "wrong first document");
        hits
    }

    /// The hits of `content:aaa`, whose first document is `0`.
    fn test_content(&self, expected: usize) {
        let hits = self.term_hits("content", "aaa");
        assert_eq!(self.id(hits[0].doc), "0", "wrong first document");
        self.test_hits(&hits, expected);
    }
}

/// `TestBasicBackwardsCompatibility.searchIndex`.
fn search_backward_index(path: &Path) {
    let check = rucene_check(path);
    assert!(check.completed && check.clean, "{}", check.report);
    let index = Backward::open(path);
    let reader = &index.reader;
    let live = MultiBits::get_live_docs(reader).unwrap().unwrap();
    let stored = reader.stored_fields().unwrap();
    let vectors = reader.term_vectors().unwrap();
    for i in 0..DOCS_COUNT {
        if !live.get(i as usize) {
            assert_eq!(i, DELETED_ID);
            continue;
        }
        let doc = stored.document(i).unwrap();
        if doc.get_field("content3").is_none() {
            assert_eq!(doc.get_fields().len(), 7);
            for (field, value) in [
                ("id", i.to_string().as_str()),
                ("utf8", UTF8_TEXT),
                ("autf8", UTF8_TEXT),
                ("content2", "here is more content with aaa aaa aaa"),
                ("fie\u{2C77}ld", "field with non-ascii name"),
            ] {
                assert_eq!(doc.get(field).as_deref(), Some(value), "{field} of {i}");
            }
        }
        let fields = vectors.get(i).unwrap().expect("term vectors");
        assert!(fields.terms("utf8").unwrap().is_some(), "docID={i}");
    }

    let numeric = |name| {
        MultiDocValues::get_numeric_values(reader, name)
            .unwrap()
            .unwrap()
    };
    type OfId = fn(i32) -> i64;
    let numbers: [(&str, OfId); 7] = [
        ("dvByte", i64::from),
        ("dvInt", i64::from),
        ("dvLong", i64::from),
        ("dvPacked", i64::from),
        ("dvShort", i64::from),
        ("dvDouble", |id| f64::from(id).to_bits() as i64),
        ("dvFloat", |id| i64::from((id as f32).to_bits() as i32)),
    ];
    for (name, expected) in numbers {
        let mut values = numeric(name);
        for id in 0..DOCS_COUNT {
            assert_eq!(values.next_doc().unwrap(), id, "{name}");
            assert_eq!(values.long_value().unwrap(), expected(id), "{name} of {id}");
        }
    }
    for name in [
        "dvBytesDerefFixed",
        "dvBytesDerefVar",
        "dvBytesStraightFixed",
        "dvBytesStraightVar",
    ] {
        let mut values = MultiDocValues::get_binary_values(reader, name)
            .unwrap()
            .unwrap();
        for id in 0..DOCS_COUNT {
            assert_eq!(values.next_doc().unwrap(), id, "{name}");
            assert_eq!(values.binary_value().unwrap().slice(), id.to_be_bytes());
        }
    }
    for name in ["dvBytesSortedFixed", "dvBytesSortedVar"] {
        let mut values = MultiDocValues::get_sorted_values(reader, name)
            .unwrap()
            .unwrap();
        for id in 0..DOCS_COUNT {
            assert_eq!(values.next_doc().unwrap(), id, "{name}");
            let ord = values.ord_value().unwrap();
            assert_eq!(values.lookup_ord(ord).unwrap().slice(), id.to_be_bytes());
        }
    }
    let mut sorted_set = MultiDocValues::get_sorted_set_values(reader, "dvSortedSet")
        .unwrap()
        .unwrap();
    let mut sorted_numeric = MultiDocValues::get_sorted_numeric_values(reader, "dvSortedNumeric")
        .unwrap()
        .unwrap();
    for id in 0..DOCS_COUNT {
        assert_eq!(sorted_set.next_doc().unwrap(), id);
        assert_eq!(sorted_set.doc_value_count().unwrap(), 1);
        let ord = sorted_set.next_ord().unwrap();
        assert_eq!(
            sorted_set.lookup_ord(ord).unwrap().slice(),
            id.to_be_bytes()
        );
        assert_eq!(sorted_numeric.next_doc().unwrap(), id);
        assert_eq!(sorted_numeric.doc_value_count().unwrap(), 1);
        assert_eq!(sorted_numeric.next_value().unwrap(), i64::from(id));
    }

    index.test_content(34);
    for (field, text) in [("content5", "aaa"), ("content6", "aaa")] {
        index.test_hits(&index.term_hits(field, text), 34);
    }
    for text in ["\u{0}", "lu\u{1D11E}ce\u{1D160}ne", "ab\u{55C17}cd"] {
        assert_eq!(index.term_hits("utf8", text).len(), 34, "{text:?}");
    }
    let raw = |value: i32| BytesRef::new(value.to_be_bytes().to_vec());
    for query in [
        IntPoint::new_range_query("intPoint1d", &[0], &[34]),
        IntPoint::new_range_query("intPoint2d", &[0, 0], &[34, 68]),
        FloatPoint::new_range_query("floatPoint1d", &[0.0], &[34.0]),
        FloatPoint::new_range_query("floatPoint2d", &[0.0, 0.0], &[34.0, 68.0]),
        LongPoint::new_range_query("longPoint1d", &[0], &[34]),
        LongPoint::new_range_query("longPoint2d", &[0, 0], &[34, 68]),
        DoublePoint::new_range_query("doublePoint1d", &[0.0], &[34.0]),
        DoublePoint::new_range_query("doublePoint2d", &[0.0, 0.0], &[34.0, 68.0]),
        BinaryPoint::new_range_query("binaryPoint1d", &[raw(0)], &[raw(34)]),
        BinaryPoint::new_range_query("binaryPoint2d", &[raw(0), raw(0)], &[raw(34), raw(68)]),
    ] {
        index.test_hits(&index.hits(query.unwrap()), 34);
    }

    let mut count = 0;
    for context in Arc::clone(reader).leaves().unwrap() {
        let leaf = context.leaf_reader();
        if let Some(values) = leaf.get_float_vector_values(KNN_VECTOR_FIELD).unwrap() {
            assert_eq!(values.dimension(), 3);
            let mut it = values.iterator().unwrap();
            while it.next_doc().unwrap() != NO_MORE_DOCS {
                assert_eq!(values.vector_value(it.index()).unwrap(), knn_vector(count));
                count += 1;
            }
        }
    }
    assert_eq!(count, DOCS_COUNT);
    let hits = index.test_knn(KNN_VECTOR.to_vec(), 10, 10, "0");
    for (i, hit) in (0..).zip(&hits) {
        let expected = if i < DELETED_ID { i } else { i + 1 };
        assert_eq!(index.id(hit.doc), expected.to_string());
    }
    index.reader.close().unwrap();
}

/// `TestBasicBackwardsCompatibility.testNextIntoWrongField`.
fn seek_backward_terms(path: &Path) {
    let reader: Arc<dyn IndexReader> = directory_reader::open(open_dir(path)).unwrap();
    let terms = MultiTerms::get_terms(&reader, "content").unwrap().unwrap();
    let mut te = terms.iterator().unwrap();
    assert_eq!(te.next().unwrap().unwrap().slice(), b"aaa");
    assert!(te.next().unwrap().is_none());
    for (target, status) in [
        ("aaa", SeekStatus::FOUND),
        ("bbb", SeekStatus::END),
        ("a", SeekStatus::NOT_FOUND),
        ("aaa", SeekStatus::FOUND),
    ] {
        assert_eq!(te.seek_ceil(&bytes(target)).unwrap(), status, "{target}");
        if status != SeekStatus::END {
            assert_eq!(te.term().unwrap().unwrap().slice(), b"aaa");
            let mut docs = te.postings(None, POSTINGS_ENUM_NONE).unwrap().unwrap();
            let mut count = 0;
            while docs.next_doc().unwrap() != NO_MORE_DOCS {
                count += 1;
            }
            assert_eq!(count, DOCS_COUNT);
        }
        assert!(te.next().unwrap().is_none());
    }
    reader.close().unwrap();
}

/// `changeIndexNoAdds`.
fn merge_backward_index(path: &Path) {
    let index = Backward::open(path);
    index.test_content(34);
    index.test_knn(KNN_VECTOR.to_vec(), 1000, 34, "0");
    index.test_knn(KNN_VECTOR.to_vec(), 10, 10, "0");
    index.reader.close().unwrap();
    force_merge_index(path, false);
    let index = Backward::open(path);
    index.test_hits(&index.term_hits("content", "aaa"), 34);
    index.test_knn(KNN_VECTOR.to_vec(), 1000, 34, "0");
    index.test_knn(KNN_VECTOR.to_vec(), 10, 10, "0");
    index.reader.close().unwrap();
}

/// Merges into one segment, with `LogMergePolicy`, which keeps the order of
/// the documents, or the default policy.
fn force_merge_index(path: &Path, in_order: bool) {
    let config = backward_config();
    if in_order {
        config
            .set_merge_policy(Some(Arc::new(LogMergePolicy::by_doc_count())))
            .unwrap();
    }
    config.set_open_mode(OpenMode::APPEND).unwrap();
    let writer = IndexWriter::new(open_dir(path), config).unwrap();
    writer.force_merge(1).unwrap();
    writer.close().unwrap();
}

/// `changeIndexWithAdds`.
fn add_to_backward_index(path: &Path, version: Version) {
    let infos = SegmentInfos::read_latest_commit(open_dir(path)).unwrap();
    assert_eq!(infos.commit_lucene_version(), version);
    assert_eq!(infos.min_segment_lucene_version(), Some(version));

    let config = backward_config();
    config.set_open_mode(OpenMode::APPEND).unwrap();
    config
        .set_merge_policy(Some(Arc::new(LogMergePolicy::by_doc_count())))
        .unwrap();
    let writer = IndexWriter::new(open_dir(path), config).unwrap();
    for i in 0..10 {
        add_backward_doc(&writer, DOCS_COUNT + i);
    }
    assert_eq!(writer.get_doc_stats().unwrap().num_docs, 45);
    writer.close().unwrap();

    let search = || {
        let index = Backward::open(path);
        index.test_content(44);
        index.test_knn(KNN_VECTOR.to_vec(), 1000, 44, "0");
        index.test_knn(knn_vector(44), 10, 10, "44");
        index.reader.close().unwrap();
    };
    search();
    force_merge_index(path, true);
    search();
}

/// `testFullyMergeOldIndex`, `testIndexCreatedVersion` and
/// `testSegmentCommitInfoId`.
fn versions_of_merged_backward_index(path: &Path, version: Version) {
    let old = SegmentInfos::read_latest_commit(open_dir(path)).unwrap();
    assert_eq!(old.index_created_version_major(), i32::from(version.major));
    assert!(old.iter().all(|sci| sci.info.version() == version));
    assert!(old.iter().all(|sci| sci.id() != [0; 16]));
    let merged = copy_of(path, "merged");
    force_merge_index(&merged, false);
    let new = SegmentInfos::read_latest_commit(open_dir(&merged)).unwrap();
    assert_eq!(new.size(), 1);
    assert_eq!(
        new.index_created_version_major(),
        old.index_created_version_major()
    );
    assert_eq!(new.info(0).info.version(), Version::LATEST);
    assert_eq!(
        new.info(0).info.min_version(),
        old.info(0).info.min_version()
    );
}

/// `testAddOldIndexes`, `testAddOldIndexesReader` and
/// `testOpenModeAndCreatedVersion`.
fn add_backward_index_to_a_new_one(path: &Path) {
    let by_directory = copy_of(path, "added");
    std::fs::remove_dir_all(&by_directory).unwrap();
    let writer = IndexWriter::new(open_dir(&by_directory), backward_config()).unwrap();
    writer.add_indexes_dirs(&[open_dir(path)]).unwrap();
    writer.close().unwrap();
    Backward::open(&by_directory).test_content(34);

    let by_reader = copy_of(path, "added-reader");
    std::fs::remove_dir_all(&by_reader).unwrap();
    let writer = IndexWriter::new(open_dir(&by_reader), backward_config()).unwrap();
    let reader = directory_reader::open(open_dir(path)).unwrap();
    TestUtil::add_indexes_slowly(&writer, &[Arc::clone(&reader)]).unwrap();
    writer.close().unwrap();
    reader.close().unwrap();
    Backward::open(&by_reader).test_content(34);

    for mode in [
        OpenMode::CREATE,
        OpenMode::APPEND,
        OpenMode::CREATE_OR_APPEND,
    ] {
        let opened = copy_of(path, &format!("{mode:?}"));
        let config = backward_config();
        config.set_open_mode(mode).unwrap();
        let writer = IndexWriter::new(open_dir(&opened), config).unwrap();
        writer.commit().unwrap();
        writer.close().unwrap();
        let infos = SegmentInfos::read_latest_commit(open_dir(&opened)).unwrap();
        assert_eq!(infos.index_created_version_major(), 10, "{mode:?}");
    }
}

/// Rucene reads each index as Lucene 10.6.1 does, and updates, deletes from
/// and force-merges it into the files Lucene 10.6.1 writes.
fn assert_rewrites_as_lucene(names: &[String], indexes: &[PathBuf], ops: &str) {
    let expected = index_ops::java(LUCENE_10_6_1, "dump", indexes);
    let mut cases = Vec::new();
    for ((name, index), expected) in names.iter().zip(indexes).zip(&expected) {
        assert_eq!(expected[0], "clean=true", "{name}");
        index_ops::assert_lines(name, expected, &index_ops::dump(index));
        let mut case = index_ops::Case::new(name.clone(), ops);
        case.start = Some(index.clone());
        cases.push(case);
    }
    for (name, outcome) in names.iter().zip(index_ops::check(&cases)) {
        assert!(
            !outcome.report.iter().any(|l| l.starts_with("error ")),
            "{name}: {:?}",
            outcome.report
        );
        assert_covers(&outcome.dump, &["term 0 "]);
    }
}

/// The eight `index.<version>-(cfs|nocfs).zip`: the methods of
/// `TestBasicBackwardsCompatibility`.
#[test]
fn lucenes_backward_indexes_open_verify_update_and_merge() {
    let tmp = tempfile::tempdir().unwrap();
    for version in BACKWARD_VERSIONS {
        for suffix in ["cfs", "nocfs"] {
            let index = unzip_index(tmp.path(), &format!("index.{version}-{suffix}"));
            println!("{}", index.display());
            search_backward_index(&index);
            seek_backward_terms(&index);
            merge_backward_index(&copy_of(&index, "no-adds"));
            add_to_backward_index(&copy_of(&index, "adds"), version);
            versions_of_merged_backward_index(&index, version);
            add_backward_index_to_a_new_one(&index);
        }
    }
}

/// The same eight indexes, compared with Lucene 10.6.1. One field is updated
/// per commit: `FrozenBufferedUpdates` walks the fields in the order of a
/// `Map.copyOf`, which differs from one JVM to the next, and the order gives
/// `dvInt` and `dvBytesDerefVar` their doc-values generations.
#[test]
fn lucenes_backward_indexes_are_rewritten_as_lucene_does() {
    let tmp = tempfile::tempdir().unwrap();
    for (suffix, cfs) in [("cfs", "cfs\n"), ("nocfs", "")] {
        let names: Vec<String> = BACKWARD_VERSIONS
            .iter()
            .map(|version| format!("index.{version}-{suffix}"))
            .collect();
        let indexes: Vec<PathBuf> = names.iter().map(|n| unzip_index(tmp.path(), n)).collect();
        let ops = format!(
            "{cfs}codec speed\nmerges\noverlays 2\nun id:3 dvInt 300\ncommit\nub id:4 dvBytesDerefVar z\n\
             commit\nus id:5 dvSortedNumeric 500\ndel id:6\ncommit\ndoc 90 g dvInt:N:90\ncommit\n\
             merge 1\ncommit\n"
        );
        assert_rewrites_as_lucene(&names, &indexes, &ops);
    }
}

/// `TestIndexSortBackwardsCompatibility.searchExampleIndex`.
fn search_sorted_index(path: &Path) {
    let index = Backward::open(path);
    let sorted = |query: Arc<dyn Query>, n: i32, field: &str, kind: SortFieldType| {
        let sort = SortField::new(Some(field.to_string()), kind).unwrap();
        let sort = Sort::new_fields(vec![sort]).unwrap();
        index
            .searcher
            .search_with_manager(
                query,
                &TopFieldCollectorManager::new(sort, n, None, 1000).unwrap(),
            )
            .unwrap()
    };
    for field in ["titleTokenized", "titleDV"] {
        let query = Arc::new(FieldExistsQuery::new(field));
        let top = index.searcher.search(query, 10).unwrap();
        assert_eq!(top.total_hits.value(), 50, "{field}");
    }
    let top = sorted(
        IntPoint::new_range_query("docid_int", &[42], &[44]).unwrap(),
        10,
        "docid_intDV",
        SortFieldType::Int,
    );
    assert_eq!(top.total_hits.value(), 3);
    let values: Vec<String> = top.score_docs.iter().map(sort_value).collect();
    assert_eq!(values, ["Integer:42", "Integer:43", "Integer:44"]);
    let top = index
        .searcher
        .search(Arc::new(TermQuery::new(term("body", "the"))), 5)
        .unwrap();
    assert!(top.total_hits.value() > 0);
    let top = sorted(
        Arc::new(MatchAllDocsQuery::instance()),
        5,
        "dateDV",
        SortFieldType::Long,
    );
    assert_eq!(top.total_hits.value(), 50);
    let dates: Vec<i64> = top
        .score_docs
        .iter()
        .map(|d| {
            sort_value(d)
                .strip_prefix("Long:")
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect();
    assert_eq!(dates.len(), 5);
    assert!(dates[0] <= dates[4], "{dates:?}");
    index.reader.close().unwrap();
}

/// `testSortedIndexAddDocBlocks`.
fn add_blocks_to_sorted_index(path: &Path, merge: bool) {
    let infos = SegmentInfos::read_latest_commit(open_dir(path)).unwrap();
    let config = backward_config();
    config.set_open_mode(OpenMode::APPEND).unwrap();
    config
        .set_index_sort(infos.info(0).info.index_sort().unwrap().clone())
        .unwrap();
    config
        .set_merge_policy(Some(Arc::new(LogMergePolicy::by_doc_count())))
        .unwrap();
    config.set_parent_field(Some("___parent".to_string()));
    let writer = IndexWriter::new(open_dir(path), config).unwrap();
    for i in 0..10 {
        let doc = |relation: &str| {
            let mut doc = Document::new();
            doc.add(StringField::new("relation", relation.to_string(), Store::NO).unwrap());
            doc.add(StringField::new("bid", i.to_string(), Store::NO).unwrap());
            doc
        };
        let mut parent = doc("parent");
        parent.add(NumericDocValuesField::new("dateDV", i));
        writer
            .add_documents(&vec![doc("child"), doc("child"), parent])
            .unwrap();
        if i % 3 == 0 {
            writer.flush().unwrap();
        }
    }
    if merge {
        writer.force_merge(1).unwrap();
    }
    writer.commit().unwrap();
    let index = Backward::open(path);
    for i in 0..10 {
        let find = |relation: &str| -> Vec<i32> {
            let mut query = BooleanQueryBuilder::new();
            for (field, text) in [("relation", relation), ("bid", &i.to_string())] {
                query
                    .add(Arc::new(TermQuery::new(term(field, text))), Occur::MUST)
                    .unwrap();
            }
            let top = index.searcher.search(Arc::new(query.build()), 3).unwrap();
            top.score_docs.iter().map(|d| d.doc).collect()
        };
        let (children, parents) = (find("child"), find("parent"));
        assert_eq!(children, [parents[0] - 2, parents[0] - 1]);
        assert_eq!(parents.len(), 1);
    }
    index.reader.close().unwrap();
    writer.close().unwrap();
    // This confirms that the documents are sorted.
    let check = rucene_check(path);
    assert!(check.completed && check.clean, "{}", check.report);
}

/// The four `sorted.<version>.zip`: the methods of
/// `TestIndexSortBackwardsCompatibility`, and the comparison with Lucene
/// 10.6.1.
#[test]
fn lucenes_sorted_backward_indexes_open_verify_update_and_merge() {
    let tmp = tempfile::tempdir().unwrap();
    let names: Vec<String> = BACKWARD_VERSIONS
        .iter()
        .map(|version| format!("sorted.{version}"))
        .collect();
    let indexes: Vec<PathBuf> = names.iter().map(|n| unzip_index(tmp.path(), n)).collect();
    for index in &indexes {
        println!("{}", index.display());
        let infos = SegmentInfos::read_latest_commit(open_dir(index)).unwrap();
        assert_eq!(infos.size(), 1);
        assert_eq!(
            infos.info(0).info.index_sort().unwrap().to_string(),
            "<long: \"dateDV\">!"
        );
        let check = rucene_check(index);
        assert!(check.completed && check.clean, "{}", check.report);
        search_sorted_index(index);
        for merge in [false, true] {
            add_blocks_to_sorted_index(&copy_of(index, &format!("blocks-{merge}")), merge);
        }
    }
    assert_rewrites_as_lucene(
        &names,
        &indexes,
        "cfs\ncodec speed\nmerges\nsort dateDV\nparent ___parent\noverlays 2\n\
         un docid:3 docid_intDV 300\ndel docid:6\ncommit\ndoc z g dateDV:N:5\ncommit\n\
         merge 1\ncommit\n",
    );
}
