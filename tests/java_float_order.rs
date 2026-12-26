/*
 * Licensed to the Apache Software Foundation (ASF) under one or more
 * contributor license agreements.  See the NOTICE file distributed with
 * this work for additional information regarding copyright ownership.
 * The ASF licenses this file to You under the Apache License, Version 2.0
 * (the "License"); you may not use this file except in compliance with
 * the License.  You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! Every `float` and `double` that Lucene reads through `Float.compare`,
//! `Float.floatToIntBits` or their `double` counterparts orders, hashes and is
//! stored as in Lucene 10.6.1, whatever the bits of a NaN (rmp #846), and a merge
//! of an index sorted by such a field orders the negative ones too (rmp #867).
//! The later tests cover the comparisons of the search package, and the files of
//! quantized vectors, that a NaN reaches in Lucene, and the callers of `Math.min`
//! and `Math.max`, which keep a NaN and put `-0.0` below `0.0`. The last one covers
//! expressions that mix `float` and `double` operands.
//!
//! `FloatOrderOracle.java` and `MinMaxOracle.java` in
//! `tests/fixtures/sprint25-oracle` print the same lines. The arithmetic of x86-64 produces NaNs with the sign bit set, which
//! compare below every number as raw bits and above every number in Java.

mod jvm_fixture;

use std::any::Any;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fmt::Write;
use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use rucene::codecs::codec_util;
use rucene::codecs::knn_vectors::KnnVectorsFormat;
use rucene::codecs::per_field::PerFieldKnnVectorsFormat;
use rucene::codecs::{
    register_codec, Codec, CompoundFormat, DocValuesFormat, FieldInfosFormat, LiveDocsFormat,
    Lucene104Codec, NormsFormat, PointsFormat, PostingsFormat, SegmentInfoFormat,
    StoredFieldsFormat, TermVectorsFormat,
};
use rucene::document::{
    Document, DoubleDocValuesField, FloatDocValuesField, KnnFloatVectorField, LatLonDocValuesField,
    NumericValue, SortedNumericDocValuesField, Store, StoredField, StringField, XYDocValuesField,
};
use rucene::error::Result;
use rucene::geo::{
    Component2D, LatLonGeometry, Line, Polygon, Rectangle, XYGeometry, XYLine, XYPolygon,
    XYRectangle,
};
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::{NoMergePolicy, TieredMergePolicy};
use rucene::index::merge_scheduler::SerialMergeScheduler;
use rucene::index::postings_enum::{
    FreqAndNormBuffer, Impacts, ImpactsRef, ImpactsSource, PostingsEnum,
};
use rucene::index::{
    directory_reader, ImpactsEnum, IndexReader, LeafReaderContext, SeekStatus, Term, TermState,
    Terms, TermsEnum, VectorSimilarityFunction,
};
use rucene::search::bayesian_score_query::BayesianScoreQuery;
use rucene::search::boost_attribute::set_boost;
use rucene::search::combined_field_query;
use rucene::search::constant_score_scorer::ConstantScoreScorer;
use rucene::search::constant_score_weight::{ConstantScoreWeight, ConstantScoreWeightImpl};
use rucene::search::max_score_cache::MaxScoreCache;
use rucene::search::multi_term_query::{
    multi_term_query_eq, multi_term_query_hash, multi_term_rewrite, MultiTermQuery, RewriteMethod,
    TopTermsBlendedFreqScoringRewrite, TopTermsScoringBooleanQueryRewrite,
};
use rucene::search::query_visitor::term_collector;
use rucene::search::similarities::{
    CollectionStatistics, Explanation, SimScorer, Similarity, TermStatistics,
};
use rucene::search::sorted_numeric_selector::SortedNumericSelectorType;
use rucene::search::sorted_numeric_sort_field::SortedNumericSortField;
use rucene::search::two_phase_iterator::TwoPhaseIterator;
use rucene::search::{
    doc_id_set_iterator, BooleanQueryBuilder, CollectionResult, DefaultScorerSupplier,
    DisjunctionMaxQuery, DocIdSetIterator, FieldDoc, IndexSearcher, LeafCollector,
    MatchAllDocsQuery, MissingValue, Occur, Query, QueryVisitor, RangeDocIdSetIterator, Scorable,
    ScoreMode, Scorer, ScorerSupplier, SegmentCacheable, Sort, SortField, SortFieldType, SortValue,
    TopFieldDocs, Weight,
};
use rucene::store::mmap::MMapDirectory;
use rucene::store::{ByteBuffersDirectory, Directory, READONCE_IO_CONTEXT};
use rucene::util::attribute::AttributeSource;
use rucene::util::java_fmt::{double_to_string, float_to_string};
use rucene::util::mutable::{MutableValue, MutableValueDouble, MutableValueFloat};
use rucene::util::quantization::{OptimizedScalarQuantizer, QuantizationResult};
use rucene::util::{BytesRef, NumericUtils};
use rucene_test_framework::util::java_exceptions::java_throwable;

/// `FloatOrderOracle.FLOATS`.
const FLOATS: [u32; 12] = [
    0x0000_0000,
    0x8000_0000,
    0x3f80_0000,
    0xbf80_0000,
    0x4000_0000,
    0xc000_0000,
    0x7f80_0000,
    0xff80_0000,
    0x7fc0_0000,
    0xffc0_0000,
    0x7fc0_0001,
    0xffc1_2345,
];

/// `FloatOrderOracle.DOUBLES`.
const DOUBLES: [u64; 12] = [
    0x0000_0000_0000_0000,
    0x8000_0000_0000_0000,
    0x3ff0_0000_0000_0000,
    0xbff0_0000_0000_0000,
    0x4000_0000_0000_0000,
    0xc000_0000_0000_0000,
    0x7ff0_0000_0000_0000,
    0xfff0_0000_0000_0000,
    0x7ff8_0000_0000_0000,
    0xfff8_0000_0000_0000,
    0x7ff8_0000_0000_0001,
    0xfff8_0000_1234_5678,
];

/// The lines `FloatOrderOracle.java` prints with `args`.
fn oracle(args: &[&OsStr]) -> String {
    java_lines("FloatOrderOracle.java", args)
}

fn java_lines(program: &str, args: &[&OsStr]) -> String {
    let output = jvm_fixture::launch(
        Command::new("java")
            // `debug_assertions` stands for `-ea`.
            .arg(if cfg!(debug_assertions) { "-ea" } else { "-da" })
            .arg("-cp")
            .arg(jvm_fixture::jar(jvm_fixture::LUCENE_10_6_1, "lucene-core"))
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/sprint25-oracle")
                    .join(program),
            )
            .args(args),
    )
    .output()
    .expect("a JDK 25 is required to run the oracle");
    assert!(
        output.status.success(),
        "{program} {args:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("UTF-8")
}

/// Compares line by line, so that a failure names the first difference.
fn assert_same_lines(rust: &str, java: &str) {
    for (number, (rust, java)) in rust.lines().zip(java.lines()).enumerate() {
        assert_eq!(rust, java, "line {}", number + 1);
    }
    assert_eq!(rust.lines().count(), java.lines().count());
}

#[test]
fn mutable_values_compare_and_hash_as_java() {
    let float = |bits| {
        let mut value = MutableValueFloat::new();
        value.value = f32::from_bits(bits);
        value
    };
    let double = |bits| {
        let mut value = MutableValueDouble::new();
        value.value = f64::from_bits(bits);
        value
    };
    let mut rust = String::new();
    for a in FLOATS {
        writeln!(rust, "float {a:08x} hash {}", float(a).hash_code()).unwrap();
        for b in FLOATS {
            let order = float(a).compare_same_type(&float(b));
            writeln!(rust, "float {a:08x} {b:08x} {order}").unwrap();
        }
    }
    for a in DOUBLES {
        writeln!(rust, "double {a:016x} hash {}", double(a).hash_code()).unwrap();
        for b in DOUBLES {
            let order = double(a).compare_same_type(&double(b));
            writeln!(rust, "double {a:016x} {b:016x} {order}").unwrap();
        }
    }
    assert_same_lines(&rust, &oracle(&["mutable".as_ref()]));
}

/// The index order of a flushed segment (`segments 1`) and of three merged
/// ones, the bits the stored fields keep, and the verdict of Java's `CheckIndex`
/// on each index Rucene wrote.
///
/// Java accepts every index whose NaNs all have the bits of `Float.NaN` or
/// `Double.NaN`. It rejects some of the others, its own as well as Rucene's: a
/// merge reads the raw bits (`IndexSorter.java:363, 427`), so it puts a NaN with
/// the sign bit before every number, and `Float.compare` puts it after them.
#[test]
fn index_sorts_and_stored_fields_read_floats_as_java() {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let folder = tempfile::tempdir().unwrap();
    let mut indexes = Vec::new();
    for field in ["f", "d", "sf", "sd"] {
        let is_float = field.ends_with('f');
        let field_type = if is_float {
            SortFieldType::Float
        } else {
            SortFieldType::Double
        };
        for reverse in [false, true] {
            for missing in 0..3 {
                let missing_value = match (missing, is_float) {
                    (0, _) => None,
                    (1, true) => Some(MissingValue::Float(f32::from_bits(0xffc0_0000))),
                    (1, false) => Some(MissingValue::Double(f64::from_bits(0xfff8_0000_0000_0000))),
                    (_, true) => Some(MissingValue::Float(-1.5)),
                    (_, false) => Some(MissingValue::Double(-1.5)),
                };
                let sort_field = if field.starts_with('s') {
                    SortedNumericSortField::with_missing_value(
                        field,
                        field_type,
                        reverse,
                        SortedNumericSelectorType::MIN,
                        missing_value,
                    )
                    .unwrap()
                    .into_sort_field()
                } else {
                    SortField::new_with_missing(
                        Some(field.to_string()),
                        field_type,
                        reverse,
                        missing_value,
                    )
                    .unwrap()
                };
                for segments in [1, 3] {
                    for any_nan in [false, true] {
                        let mut lines = format!(
                            "sort {field} reverse {reverse} missing {missing} segments \
                             {segments} any NaN {any_nan}\n"
                        );
                        let path = folder.path().join(format!("{:03}", indexes.len()));
                        index(&mut lines, &path, sort_field.clone(), segments, any_nan);
                        indexes.push((lines, any_nan));
                    }
                }
            }
        }
    }
    let verdicts = oracle(&["check".as_ref(), folder.path().as_os_str()]);
    assert_eq!(verdicts.lines().count(), indexes.len());
    let mut rust = String::new();
    for ((lines, any_nan), verdict) in indexes.iter().zip(verdicts.lines()) {
        if !any_nan {
            assert_eq!(verdict, "check segments 1 clean true sort ok", "{lines}");
        }
        writeln!(rust, "{lines}{verdict}").unwrap();
    }
    assert_same_lines(&rust, &oracle(&["index".as_ref()]));
}

/// `FloatOrderOracle.index(Sort, int, boolean)`, in the folder `path`.
fn index(lines: &mut String, path: &Path, sort_field: SortField, segments: usize, any_nan: bool) {
    let dir: Arc<dyn Directory> = Arc::new(MMapDirectory::open(path).unwrap());
    let config = IndexWriterConfig::new();
    config
        .set_index_sort(Sort::new_fields(vec![sort_field]).unwrap())
        .unwrap();
    let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
    let docs = 30;
    for i in 0..docs {
        let mut f = f32::from_bits(FLOATS[i % FLOATS.len()]);
        let mut d = f64::from_bits(DOUBLES[i % DOUBLES.len()]);
        if !any_nan {
            // The bits of Java's `Float.NaN` and `Double.NaN`.
            if f.is_nan() {
                f = f32::from_bits(0x7fc0_0000);
            }
            if d.is_nan() {
                d = f64::from_bits(0x7ff8_0000_0000_0000);
            }
        }
        let mut doc = Document::new();
        for (name, value) in [
            ("id", NumericValue::Int(i as i32)),
            ("f", NumericValue::Float(f)),
            ("d", NumericValue::Double(d)),
        ] {
            doc.add(StoredField::new_number(name, value).unwrap());
        }
        if i % 5 != 4 {
            doc.add(FloatDocValuesField::new("f", f));
            doc.add(DoubleDocValuesField::new("d", d));
            doc.add(SortedNumericDocValuesField::new(
                "sf",
                i64::from(NumericUtils::float_to_sortable_int(f)),
            ));
            doc.add(SortedNumericDocValuesField::new(
                "sd",
                NumericUtils::double_to_sortable_long(d),
            ));
        }
        writer.add_document(&doc).unwrap();
        if (i + 1) % (docs / segments) == 0 {
            writer.commit().unwrap();
        }
    }
    writer.force_merge(1).unwrap();
    writer.close().unwrap();

    let reader = directory_reader::open(dir).unwrap();
    let leaf = Arc::clone(&reader).leaves().unwrap()[0].leaf_reader();
    let stored = leaf.stored_fields().unwrap();
    for doc in 0..leaf.max_doc() {
        let document = stored.document(doc).unwrap();
        let value = |name| {
            document
                .get_field(name)
                .and_then(|field| field.numeric_value())
        };
        let (
            Some(NumericValue::Int(id)),
            Some(NumericValue::Float(f)),
            Some(NumericValue::Double(d)),
        ) = (value("id"), value("f"), value("d"))
        else {
            panic!("document {doc} misses a stored field");
        };
        writeln!(lines, "{id} {:08x} {:016x}", f.to_bits(), d.to_bits()).unwrap();
    }
}

/// `FloatOrderOracle.NANS`.
const NANS: [u32; 2] = [0x7fc0_0000, 0xffc0_0000];

/// `FloatOrderOracle.index(Directory, Iterable)`: a searcher of one segment.
fn searcher(docs: impl IntoIterator<Item = Document>) -> IndexSearcher {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let writer = IndexWriter::new(Arc::clone(&dir), IndexWriterConfig::new()).unwrap();
    for doc in docs {
        writer.add_document(&doc).unwrap();
    }
    writer.force_merge(1).unwrap();
    writer.close().unwrap();
    let reader = directory_reader::open(dir).unwrap();
    IndexSearcher::new(reader as Arc<dyn IndexReader>).unwrap()
}

fn hits(top: &TopFieldDocs) -> String {
    let mut line = String::new();
    for hit in &top.score_docs {
        write!(line, " {}", hit.score_doc.doc).unwrap();
        for value in hit.fields.as_ref().unwrap() {
            let SortValue::Double(value) = value else {
                panic!("a distance is a double, not {value:?}");
            };
            write!(line, "={}", double_to_string(*value)).unwrap();
        }
    }
    line
}

/// `XYPointSortField` does not check its origin, so the distances can be NaN;
/// `searchAfter` takes any `Double` for the value of the last hit.
#[test]
fn distance_sorts_put_nan_after_the_missing_documents() {
    let searcher = searcher((0..6).map(|i| {
        let mut doc = Document::new();
        if i % 3 != 1 {
            doc.add(XYDocValuesField::new("xy", i as f32, -i as f32).unwrap());
            doc.add(LatLonDocValuesField::new("geo", f64::from(i), f64::from(-i)).unwrap());
        }
        doc
    }));
    let all = || -> Arc<dyn Query> { Arc::new(MatchAllDocsQuery::instance()) };
    let mut rust = String::new();
    for bits in NANS {
        let nan = f32::from_bits(bits);
        for n in [2, 6] {
            let field = XYDocValuesField::new_distance_sort("xy", nan, 1.0).unwrap();
            let sort = Sort::new_fields(vec![field.sort_field().clone()]).unwrap();
            let top = searcher.search_with_sort(all(), n, &sort).unwrap();
            writeln!(rust, "xy origin {bits:08x} top {n}{}", hits(&top)).unwrap();
        }
        let fields: [(&str, SortField); 2] = [
            (
                "xy",
                XYDocValuesField::new_distance_sort("xy", 1.0, 1.0)
                    .unwrap()
                    .sort_field()
                    .clone(),
            ),
            (
                "geo",
                LatLonDocValuesField::new_distance_sort("geo", 1.0, 1.0)
                    .unwrap()
                    .sort_field()
                    .clone(),
            ),
        ];
        for (name, field) in fields {
            let mut after = FieldDoc::new(-1, f32::NAN);
            after.fields = Some(vec![SortValue::Double(f64::from(nan))]);
            let sort = Sort::new_fields(vec![field]).unwrap();
            let top = searcher
                .search_after_with_sort(Some(after), all(), 6, &sort)
                .unwrap();
            writeln!(rust, "{name} after {bits:08x}{}", hits(&top)).unwrap();
        }
    }
    assert_same_lines(&rust, &oracle(&["distances".as_ref()]));
}

/// The `FilteredTermsEnum` of `FloatOrderOracle.BoostedTerms`, which accepts
/// every term and sets the boost of each.
struct BoostedTermsEnum {
    inner: Box<dyn TermsEnum>,
    boosts: [f32; 4],
}

impl std::fmt::Display for BoostedTermsEnum {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BoostedTermsEnum")
    }
}

impl TermsEnum for BoostedTermsEnum {
    fn attributes(&mut self) -> &mut AttributeSource {
        self.inner.attributes()
    }

    fn seek_ceil(&mut self, text: &BytesRef) -> Result<SeekStatus> {
        self.inner.seek_ceil(text)
    }

    fn seek_ord(&mut self, ord: i64) -> Result<()> {
        self.inner.seek_ord(ord)
    }

    fn seek_term_state(&mut self, text: &BytesRef, state: &dyn TermState) -> Result<()> {
        self.inner.seek_term_state(text, state)
    }

    fn term(&self) -> Result<Option<&BytesRef>> {
        self.inner.term()
    }

    fn ord(&self) -> Result<i64> {
        self.inner.ord()
    }

    fn doc_freq(&mut self) -> Result<i32> {
        self.inner.doc_freq()
    }

    fn total_term_freq(&mut self) -> Result<i64> {
        self.inner.total_term_freq()
    }

    fn postings(
        &mut self,
        reuse: Option<Box<dyn PostingsEnum>>,
        flags: i32,
    ) -> Result<Option<Box<dyn PostingsEnum>>> {
        self.inner.postings(reuse, flags)
    }

    fn impacts(&mut self, flags: i32) -> Result<Box<dyn ImpactsEnum>> {
        self.inner.impacts(flags)
    }

    fn term_state(&mut self) -> Result<Box<dyn TermState>> {
        self.inner.term_state()
    }

    fn next(&mut self) -> Result<Option<&BytesRef>> {
        let Some(term) = self.inner.next()? else {
            return Ok(None);
        };
        let boost = self.boosts[usize::from(term.slice()[0] - b'a')];
        set_boost(self.inner.attributes(), boost);
        self.inner.term()
    }
}

/// `FloatOrderOracle.BoostedTerms`.
#[derive(Debug, Clone)]
struct BoostedTerms {
    boosts: [f32; 4],
    method: Arc<dyn RewriteMethod>,
}

impl MultiTermQuery for BoostedTerms {
    fn get_field(&self) -> &str {
        "f"
    }

    fn get_rewrite_method(&self) -> Arc<dyn RewriteMethod> {
        Arc::clone(&self.method)
    }

    fn get_terms_enum_with_atts(
        &self,
        terms: &Arc<dyn Terms>,
        _atts: &mut AttributeSource,
    ) -> Result<Box<dyn TermsEnum>> {
        Ok(Box::new(BoostedTermsEnum {
            inner: terms.iterator()?,
            boosts: self.boosts,
        }))
    }

    fn to_multi_term_query_arc(&self) -> Arc<dyn MultiTermQuery> {
        Arc::new(self.clone())
    }

    fn to_query_arc(&self) -> Arc<dyn Query> {
        Arc::new(self.clone())
    }
}

impl Query for BoostedTerms {
    fn is_multi_term_query(&self) -> bool {
        true
    }

    fn to_query_string(&self, _field: &str) -> String {
        "BoostedTerms".to_string()
    }

    fn visit(&self, _visitor: &mut dyn QueryVisitor) {}

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn rewrite(&self, index_searcher: &IndexSearcher) -> Result<Option<Arc<dyn Query>>> {
        multi_term_rewrite(self, index_searcher)
    }

    fn query_eq(&self, obj: &dyn Query) -> bool {
        obj.as_any()
            .downcast_ref::<BoostedTerms>()
            .is_some_and(|that| multi_term_query_eq(self, that))
    }

    fn query_hash(&self) -> i32 {
        multi_term_query_hash(self)
    }
}

/// `TopTermsRewrite` keeps the terms with the highest boosts, where NaN is the
/// highest; `BoostQuery`, where the rewrite builds one, then refuses it.
#[test]
fn top_terms_rewrites_keep_a_nan_boost() {
    let searcher = searcher(["a", "b", "c", "d"].map(|term| {
        let mut doc = Document::new();
        doc.add(StringField::new("f", term.to_string(), Store::NO).unwrap());
        doc
    }));
    let mut rust = String::new();
    for bits in NANS {
        for at in 0..4 {
            let mut boosts = [1.0, 3.0, 2.0, 4.0];
            boosts[at] = f32::from_bits(bits);
            let methods: [Arc<dyn RewriteMethod>; 2] = [
                Arc::new(TopTermsBlendedFreqScoringRewrite::new(2)),
                Arc::new(TopTermsScoringBooleanQueryRewrite::new(2)),
            ];
            for method in methods {
                let query = Arc::new(BoostedTerms {
                    boosts,
                    method: Arc::clone(&method),
                });
                let result = match method.rewrite(&searcher, query) {
                    Ok(query) => {
                        let mut terms = BTreeSet::new();
                        query.visit(&mut term_collector(&mut terms));
                        let terms: Vec<String> =
                            terms.iter().map(|term: &Term| term.to_string()).collect();
                        format!("[{}]", terms.join(", "))
                    }
                    Err(error) => java_throwable(&error).to_string(),
                };
                writeln!(rust, "{bits:08x} at {at} {result}").unwrap();
            }
        }
    }
    assert_same_lines(&rust, &oracle(&["rewrites".as_ref()]));
}

/// `Math.max(0, boost)` of `TopTermsRewrite` turns the boost `-0.0` into `0.0`.
#[test]
fn top_terms_rewrites_give_a_negative_zero_boost_as_java() {
    let searcher = searcher(["a", "b", "c", "d"].map(|term| {
        let mut doc = Document::new();
        doc.add(StringField::new("f", term.to_string(), Store::NO).unwrap());
        doc
    }));
    let methods: [Arc<dyn RewriteMethod>; 2] = [
        Arc::new(TopTermsBlendedFreqScoringRewrite::new(4)),
        Arc::new(TopTermsScoringBooleanQueryRewrite::new(4)),
    ];
    let mut rust = String::new();
    for method in methods {
        let query = Arc::new(BoostedTerms {
            boosts: [1.0, -0.0, 0.0, -2.0],
            method: Arc::clone(&method),
        });
        let query = method.rewrite(&searcher, query).unwrap();
        writeln!(rust, "{}", query.to_query_string("")).unwrap();
    }
    assert_same_lines(&rust, &oracle(&["zero-boosts".as_ref()]));
}

type Log = Arc<Mutex<Vec<String>>>;

/// `FloatOrderOracle.Clause`: a constant-score query of the documents below
/// `max`, which logs the calls of its two-phase iterator, or, without a match
/// cost, of its scorer.
#[derive(Debug, Clone)]
struct Clause {
    name: char,
    max: i32,
    match_cost: Option<f32>,
    max_score: f32,
    log: Log,
}

impl Query for Clause {
    fn create_weight(
        &self,
        _searcher: &IndexSearcher,
        score_mode: ScoreMode,
        boost: f32,
    ) -> Result<Arc<dyn Weight>> {
        Ok(Arc::new(ConstantScoreWeight::new(
            Arc::new(self.clone()),
            boost,
            ClauseWeight {
                clause: self.clone(),
                score_mode,
            },
        )))
    }

    fn to_query_string(&self, _field: &str) -> String {
        self.name.to_string()
    }

    fn visit(&self, _visitor: &mut dyn QueryVisitor) {}

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn query_eq(&self, other: &dyn Query) -> bool {
        other
            .as_any()
            .downcast_ref::<Clause>()
            .is_some_and(|other| self.name == other.name)
    }

    fn query_hash(&self) -> i32 {
        self.name as i32
    }
}

#[derive(Debug)]
struct ClauseWeight {
    clause: Clause,
    score_mode: ScoreMode,
}

impl ConstantScoreWeightImpl for ClauseWeight {
    fn scorer_supplier(
        &self,
        _context: &LeafReaderContext,
        score: f32,
    ) -> Result<Option<Box<dyn ScorerSupplier>>> {
        let clause = self.clause.clone();
        let docs = doc_id_set_iterator::range(0, clause.max)?;
        let scorer: Box<dyn Scorer> = match clause.match_cost {
            Some(match_cost) => Box::new(ConstantScoreScorer::from_two_phase(
                score,
                self.score_mode,
                Box::new(LoggedMatches {
                    clause,
                    match_cost,
                    docs,
                }),
            )),
            None => Box::new(LoggedScorer {
                clause,
                inner: ConstantScoreScorer::from_iterator(score, self.score_mode, Box::new(docs)),
            }),
        };
        Ok(Some(Box::new(DefaultScorerSupplier::new(scorer))))
    }

    fn is_cacheable(&self, _ctx: &LeafReaderContext) -> bool {
        false
    }
}

struct LoggedMatches {
    clause: Clause,
    match_cost: f32,
    docs: RangeDocIdSetIterator,
}

impl TwoPhaseIterator for LoggedMatches {
    fn approximation(&mut self) -> &mut dyn DocIdSetIterator {
        &mut self.docs
    }

    fn approximation_ref(&self) -> &dyn DocIdSetIterator {
        &self.docs
    }

    fn matches(&mut self) -> Result<bool> {
        self.clause
            .log(format!("{} {}", self.clause.name, self.docs.doc_id()));
        Ok(true)
    }

    fn match_cost(&self) -> f32 {
        self.match_cost
    }
}

impl Clause {
    fn log(&self, line: String) {
        self.log.lock().unwrap().push(line);
    }
}

/// The anonymous `FilterScorer` of `FloatOrderOracle.Clause`.
#[derive(Debug)]
struct LoggedScorer {
    clause: Clause,
    inner: ConstantScoreScorer,
}

impl Scorable for LoggedScorer {
    fn score(&mut self) -> Result<f32> {
        self.clause
            .log(format!("{} {}", self.clause.name, self.inner.doc_id()));
        self.inner.score()
    }

    fn set_min_competitive_score(&mut self, min_score: f32) -> Result<()> {
        let min_score = float_to_string(min_score);
        self.clause
            .log(format!("minimum {} {min_score}", self.clause.name));
        Ok(())
    }
}

impl Scorer for LoggedScorer {
    fn doc_id(&self) -> i32 {
        self.inner.doc_id()
    }

    fn iterator(&mut self) -> &mut dyn DocIdSetIterator {
        self.inner.iterator()
    }

    fn advance_shallow(&mut self, target: i32) -> Result<i32> {
        self.clause
            .log(format!("shallow {} {target}", self.clause.name));
        // `FilterScorer` does not forward the call.
        Ok(doc_id_set_iterator::NO_MORE_DOCS)
    }

    fn get_max_score(&mut self, _up_to: i32) -> Result<f32> {
        Ok(self.clause.max_score)
    }
}

/// `FloatOrderOracle.LogCollector`.
struct LogCollector(Log);

impl LeafCollector for LogCollector {
    fn set_scorer(&mut self, _scorer: &mut dyn Scorable) -> Result<()> {
        Ok(())
    }

    fn collect(&mut self, doc: i32, _scorer: &mut dyn Scorable) -> CollectionResult<()> {
        self.0.lock().unwrap().push(format!("collect {doc}"));
        Ok(())
    }
}

/// `FloatOrderOracle.clauses(int, boolean, float, List)`.
fn clauses(max: i32, two_phase: bool, nan: f32, log: &Log) -> Vec<Arc<dyn Query>> {
    [('a', nan), ('b', 2.0), ('c', nan), ('d', 1.0)]
        .map(|(name, value)| -> Arc<dyn Query> {
            Arc::new(Clause {
                name,
                max,
                match_cost: two_phase.then_some(value),
                max_score: if two_phase { 1.0 } else { value },
                log: Arc::clone(log),
            })
        })
        .to_vec()
}

fn bool_query(clauses: Vec<Arc<dyn Query>>, occur: Occur) -> Arc<dyn Query> {
    let mut builder = BooleanQueryBuilder::new();
    for clause in clauses {
        builder.add(clause, occur).unwrap();
    }
    Arc::new(builder.build())
}

/// A match cost and a maximum score that are NaN come after every number, so
/// the clauses that hold them are checked last, or first where the highest
/// score leads.
#[test]
fn scorers_order_clauses_with_nan_costs_and_scores_as_java() {
    let mut searcher = searcher((0..4100).map(|_| Document::new()));
    searcher.set_query_cache(None);
    let leaves = Arc::clone(searcher.get_index_reader()).leaves().unwrap();
    let mut rust = String::new();
    for bits in NANS {
        let nan = f32::from_bits(bits);
        for mode in ["sparse", "dense", "must", "should", "max"] {
            let log = Log::default();
            let score_mode = if matches!(mode, "sparse" | "dense") {
                ScoreMode::COMPLETE_NO_SCORES
            } else {
                ScoreMode::TOP_SCORES
            };
            let query: Arc<dyn Query> = match mode {
                "sparse" => bool_query(clauses(4, true, nan, &log), Occur::FILTER),
                "dense" => bool_query(clauses(200, true, nan, &log), Occur::FILTER),
                "must" => bool_query(clauses(4, true, nan, &log), Occur::MUST),
                "should" => bool_query(clauses(4, false, nan, &log), Occur::SHOULD),
                _ => Arc::new(DisjunctionMaxQuery::new(clauses(4, false, nan, &log), 0.0).unwrap()),
            };
            let weight = searcher.create_weight(query, score_mode, 1.0).unwrap();
            if mode == "max" {
                let mut scorer = weight.scorer(&leaves[0]).unwrap().unwrap();
                scorer.advance_shallow(0).unwrap();
            } else {
                let mut scorer = weight.bulk_scorer(&leaves[0]).unwrap().unwrap();
                scorer
                    .score(&mut LogCollector(Arc::clone(&log)), None, 0, 4)
                    .unwrap();
            }
            let log = log.lock().unwrap().join(", ");
            writeln!(rust, "{bits:08x} {mode}: {log}").unwrap();
        }
    }
    assert_same_lines(&rust, &oracle(&["clauses".as_ref()]));
}

/// A collector that sets a minimum score from the first document on.
struct MinimumScoreCollector(Log);

impl LeafCollector for MinimumScoreCollector {
    fn set_scorer(&mut self, _scorer: &mut dyn Scorable) -> Result<()> {
        Ok(())
    }

    fn collect(&mut self, doc: i32, scorer: &mut dyn Scorable) -> CollectionResult<()> {
        self.0.lock().unwrap().push(format!("collect {doc}"));
        scorer.set_min_competitive_score(1.5)?;
        Ok(())
    }
}

/// A clause whose maximum score is NaN keeps a disjunction from skipping
/// documents, and `BayesianScoreQuery` gives its query the minimum score `0.0`,
/// never `-0.0`.
#[test]
fn minimum_scores_follow_java_math_max() {
    let mut searcher = searcher((0..4100).map(|_| Document::new()));
    searcher.set_query_cache(None);
    let leaves = Arc::clone(searcher.get_index_reader()).leaves().unwrap();
    let clause = |name, max, max_score, log: &Log| -> Arc<dyn Query> {
        Arc::new(Clause {
            name,
            max,
            match_cost: None,
            max_score,
            log: Arc::clone(log),
        })
    };
    let mut rust = String::new();
    for bits in NANS {
        let nan = f32::from_bits(bits);
        for third in [nan, 3.0] {
            let log = Log::default();
            let clauses = vec![
                clause('a', 4100, 1.0, &log),
                clause('b', 3, 2.0, &log),
                clause('c', 3, third, &log),
            ];
            let query = bool_query(clauses, Occur::SHOULD);
            let weight = searcher
                .create_weight(query, ScoreMode::TOP_SCORES, 1.0)
                .unwrap();
            let mut scorer = weight.bulk_scorer(&leaves[0]).unwrap().unwrap();
            scorer
                .score(&mut MinimumScoreCollector(Arc::clone(&log)), None, 0, 4100)
                .unwrap();
            let log = log.lock().unwrap();
            let last = log[log.len() - 12..].join(", ");
            writeln!(rust, "{bits:08x} {}: {last}", float_to_string(third)).unwrap();
        }
    }
    for beta in [-0.0, 0.0, 1.0] {
        for alpha in [f32::MAX, 1.0] {
            let log = Log::default();
            let query =
                BayesianScoreQuery::new(clause('a', 9, 1.0, &log), alpha, beta, 0.0).unwrap();
            let weight = searcher
                .create_weight(Arc::new(query), ScoreMode::TOP_SCORES, 1.0)
                .unwrap();
            let mut supplier = weight.scorer_supplier(&leaves[0]).unwrap().unwrap();
            let mut scorer = supplier.get(1).unwrap();
            // The largest alpha turns the inner minimum score of this value into
            // -0.0.
            let low = if alpha == 1.0 { 0.25 } else { 0.49999997 };
            for min_score in [low, 0.75, 0.0, 1.0, f32::NAN] {
                scorer.set_min_competitive_score(min_score).unwrap();
            }
            let log = log.lock().unwrap().join(", ");
            let (alpha, beta) = (float_to_string(alpha), float_to_string(beta));
            writeln!(rust, "bayesian {alpha} {beta}: {log}").unwrap();
        }
    }
    assert_same_lines(&rust, &oracle(&["minimum-scores".as_ref()]));
}

fn doubles(values: [f64; 4]) -> String {
    values.map(double_to_string).join(" ")
}

fn component_box(component: &dyn Component2D) -> String {
    doubles([
        component.get_min_x(),
        component.get_max_x(),
        component.get_min_y(),
        component.get_max_y(),
    ])
}

/// The bounding boxes of geometries whose sides are zeros of both signs, and the
/// box around a point for a radius that is NaN.
#[test]
fn bounding_boxes_order_zeros_and_refuse_nan_as_java() {
    let mut rust = String::new();
    for signs in 0..16 {
        let zeros = [0, 1, 2, 3].map(|i| if signs >> i & 1 == 0 { 0.0 } else { -0.0 });
        for side in [-5.0, 5.0] {
            let a = vec![zeros[0], side, side, zeros[1], zeros[0]];
            let b = vec![zeros[2], zeros[3], side, side, zeros[2]];
            let floats = |values: &[f64]| values.iter().map(|v| *v as f32).collect::<Vec<_>>();
            let (fa, fb) = (floats(&a), floats(&b));
            let name = format!("{signs} {}", double_to_string(side));
            let line = Line::new(a.clone(), b.clone()).unwrap();
            let bounds = [
                line.min_lat(),
                line.max_lat(),
                line.min_lon(),
                line.max_lon(),
            ];
            writeln!(rust, "{name} line {}", doubles(bounds)).unwrap();
            let polygon = Polygon::new(a, b, Vec::new()).unwrap();
            let bounds = [
                polygon.min_lat(),
                polygon.max_lat(),
                polygon.min_lon(),
                polygon.max_lon(),
            ];
            writeln!(rust, "{name} polygon {}", doubles(bounds)).unwrap();
            let line = XYLine::new(fa.clone(), fb.clone()).unwrap();
            let bounds = [line.min_x(), line.max_x(), line.min_y(), line.max_y()].map(f64::from);
            writeln!(rust, "{name} xy line {}", doubles(bounds)).unwrap();
            let polygon = XYPolygon::new(fa, fb, Vec::new()).unwrap();
            let bounds = [
                polygon.min_x(),
                polygon.max_x(),
                polygon.min_y(),
                polygon.max_y(),
            ]
            .map(f64::from);
            writeln!(rust, "{name} xy polygon {}", doubles(bounds)).unwrap();

            let low = f64::min(side, 0.0);
            let high = f64::max(side, 0.0);
            let (flow, fhigh) = (low as f32, high as f32);
            let mut boxes = Vec::new();
            let mut xy_boxes = Vec::new();
            let mut polygons = Vec::new();
            for i in 0..2 {
                let (x, y) = (zeros[2 * i], zeros[2 * i + 1]);
                let (fx, fy) = (x as f32, y as f32);
                let wide = i as f64;
                if side < 0.0 {
                    boxes.push(Rectangle::new(low, y, low - wide, x).unwrap());
                    xy_boxes.push(XYRectangle::new(flow - i as f32, fx, flow, fy).unwrap());
                } else {
                    boxes.push(Rectangle::new(y, high, x, high + wide).unwrap());
                    xy_boxes.push(XYRectangle::new(fx, fhigh + i as f32, fy, fhigh).unwrap());
                }
                let polygon = Polygon::new(vec![y, side, side, y], vec![x, x, side, x], Vec::new());
                polygons.push(polygon.unwrap());
            }
            let union = Rectangle::from_polygon(&polygons).unwrap();
            let bounds = [
                union.min_lat(),
                union.max_lat(),
                union.min_lon(),
                union.max_lon(),
            ];
            writeln!(rust, "{name} union {}", doubles(bounds)).unwrap();
            let tree = <dyn LatLonGeometry>::create(&[&boxes[0], &boxes[1]]).unwrap();
            writeln!(rust, "{name} tree {}", component_box(&*tree)).unwrap();
            let tree = <dyn XYGeometry>::create(&[&xy_boxes[0], &xy_boxes[1]]).unwrap();
            writeln!(rust, "{name} xy tree {}", component_box(&*tree)).unwrap();
        }
    }
    for radius in [f64::NAN, 1000.0, 2e7, f64::INFINITY] {
        let result = match Rectangle::from_point_distance(10.0, 20.0, radius) {
            Ok(bounds) => doubles([
                bounds.min_lat(),
                bounds.max_lat(),
                bounds.min_lon(),
                bounds.max_lon(),
            ]),
            Err(error) => java_throwable(&error).to_string(),
        };
        writeln!(rust, "radius {} {result}", double_to_string(radius)).unwrap();
    }
    assert_same_lines(
        &rust,
        &java_lines("MinMaxOracle.java", &["geometries".as_ref()]),
    );
}

/// `TieredMergePolicy` accepts a NaN for its segments per tier, which gives the
/// merge factor 0 and merges every segment.
#[test]
fn tiered_merges_with_nan_segments_per_tier_as_java() {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let mut rust = String::new();
    for segments_per_tier in [f64::NAN, 2.0, 10.0] {
        for concurrency in [1, 50] {
            let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
            let config = IndexWriterConfig::new();
            config
                .set_merge_policy(Some(NoMergePolicy::instance()))
                .unwrap();
            let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
            for i in 0..20 {
                for _ in 0..=i % 3 {
                    let mut doc = Document::new();
                    doc.add(StringField::new("f", format!("v{i}"), Store::NO).unwrap());
                    writer.add_document(&doc).unwrap();
                }
                writer.commit().unwrap();
            }
            writer.close().unwrap();

            let mut policy = TieredMergePolicy::new();
            policy.set_segments_per_tier(segments_per_tier).unwrap();
            policy.set_target_search_concurrency(concurrency).unwrap();
            policy.set_floor_segment_mb(100.0).unwrap();
            policy.set_max_merged_segment_mb(100.0).unwrap();
            let config = IndexWriterConfig::new();
            config.set_merge_policy(Some(Arc::new(policy))).unwrap();
            config
                .set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))
                .unwrap();
            let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
            writer.maybe_merge().unwrap();
            writer.commit().unwrap();
            writer.close().unwrap();
            let leaves = directory_reader::open(dir).unwrap().leaves().unwrap();
            let sizes: Vec<String> = leaves
                .iter()
                .map(|leaf| leaf.leaf_reader().max_doc().to_string())
                .collect();
            writeln!(
                rust,
                "tier {} {concurrency} segments {}",
                double_to_string(segments_per_tier),
                sizes.join(" ")
            )
            .unwrap();
        }
    }
    assert_same_lines(
        &rust,
        &java_lines("MinMaxOracle.java", &["merges".as_ref()]),
    );
}

/// One block of impacts, which ends at the document 100.
struct Block(FreqAndNormBuffer);

impl Impacts for &mut Block {
    fn num_levels(&self) -> i32 {
        1
    }

    fn doc_id_up_to(&self, _level: i32) -> i32 {
        100
    }

    fn get_impacts(&mut self, _level: i32) -> &FreqAndNormBuffer {
        &self.0
    }
}

impl ImpactsSource for Block {
    fn advance_shallow(&mut self, _target: i32) -> Result<()> {
        Ok(())
    }

    fn get_impacts(&mut self) -> Result<ImpactsRef<'_>> {
        Ok(ImpactsRef::Owned(Box::new(self)))
    }
}

/// `MinMaxOracle.impacts`: a similarity with a score per frequency.
struct Scores([f32; 6]);

impl SimScorer for Scores {
    fn score(&self, freq: f32, _norm: i64) -> f32 {
        // `MaxScoreCache` asks for the score of the largest frequency.
        self.0.get(freq as usize - 1).copied().unwrap_or(9.0)
    }
}

/// The maximum score of a block of impacts is NaN when one of its scores is.
#[test]
fn max_score_cache_keeps_a_nan_score() {
    for bits in NANS {
        let scores = [1.0, 5.0, f32::from_bits(bits), 3.0, 0.0, -0.0];
        let mut rust = String::new();
        for count in 1..=scores.len() {
            for first in 0..=scores.len() - count {
                let mut block = FreqAndNormBuffer::new();
                for i in first..first + count {
                    block.add(i as i32 + 1, i as i64 + 1);
                }
                let mut source = Block(block);
                let mut cache = MaxScoreCache::new(Box::new(Scores(scores)));
                cache.advance_shallow(&mut source, 0).unwrap();
                let score = cache.get_max_score(&mut source, 100).unwrap();
                let score = float_to_string(score);
                writeln!(rust, "impacts {first} {count} {score}").unwrap();
            }
        }
        assert_same_lines(
            &rust,
            &java_lines("MinMaxOracle.java", &["impacts".as_ref()]),
        );
    }
}

/// The queries and sorts that hold a `float` compare it with `Float.compare` or
/// `Float.equals`: every NaN is equal, and `0.0` is not `-0.0`.
#[test]
fn queries_and_sorts_compare_their_floats_as_java() {
    let all = || -> Arc<dyn Query> { Arc::new(MatchAllDocsQuery::instance()) };
    let bayesian = |base_rate| BayesianScoreQuery::new(all(), 1.0, 0.0, base_rate).unwrap();
    let combined = |weight| {
        let mut builder = combined_field_query::Builder::new("t");
        builder.add_field_with_weight("f", weight).unwrap();
        builder.build().unwrap()
    };
    let sort = |field_type, missing| {
        SortField::new_with_missing(Some("f".to_string()), field_type, false, Some(missing))
            .unwrap()
    };
    let float = |value| sort(SortFieldType::Float, MissingValue::Float(value));
    let double = |value| {
        sort(
            SortFieldType::Double,
            MissingValue::Double(f64::from(value)),
        )
    };
    // `equals`, and one hash for equal sorts.
    let hasher = BuildHasherDefault::<DefaultHasher>::default();
    let same = |a: SortField, b: SortField| a == b && hasher.hash_one(&a) == hasher.hash_one(&b);
    let values: [u32; 6] = [
        0x0000_0000,
        0x8000_0000,
        0x7fc0_0000,
        0xffc0_0000,
        0x7fc0_0001,
        0x3f00_0000,
    ];
    let mut rust = String::new();
    for a in values {
        for b in values {
            let (left, right) = (f32::from_bits(a), f32::from_bits(b));
            writeln!(
                rust,
                "{a:08x} {b:08x} bayesian {} float {} double {}",
                bayesian(left).query_eq(&bayesian(right)),
                same(float(left), float(right)),
                same(double(left), double(right)),
            )
            .unwrap();
            if left.is_nan() && right.is_nan() {
                let equal = combined(left).query_eq(&combined(right));
                writeln!(rust, "{a:08x} {b:08x} combined {equal}").unwrap();
            }
        }
    }
    assert_same_lines(&rust, &oracle(&["equality".as_ref()]));
}

/// The `Lucene104Codec` of `FloatOrderOracle.vectors()`.
#[derive(Debug)]
struct QuantizedCodec {
    inner: Lucene104Codec,
    knn: PerFieldKnnVectorsFormat,
}

impl Codec for QuantizedCodec {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn postings_format(&self) -> &dyn PostingsFormat {
        self.inner.postings_format()
    }
    fn doc_values_format(&self) -> &dyn DocValuesFormat {
        self.inner.doc_values_format()
    }
    fn stored_fields_format(&self) -> &dyn StoredFieldsFormat {
        self.inner.stored_fields_format()
    }
    fn term_vectors_format(&self) -> &dyn TermVectorsFormat {
        self.inner.term_vectors_format()
    }
    fn field_infos_format(&self) -> &dyn FieldInfosFormat {
        self.inner.field_infos_format()
    }
    fn segment_info_format(&self) -> &dyn SegmentInfoFormat {
        self.inner.segment_info_format()
    }
    fn norms_format(&self) -> &dyn NormsFormat {
        self.inner.norms_format()
    }
    fn live_docs_format(&self) -> &dyn LiveDocsFormat {
        self.inner.live_docs_format()
    }
    fn compound_format(&self) -> &dyn CompoundFormat {
        self.inner.compound_format()
    }
    fn points_format(&self) -> &dyn PointsFormat {
        self.inner.points_format()
    }
    fn knn_vectors_format(&self) -> &dyn KnnVectorsFormat {
        &self.knn
    }
}

/// The corrections of quantized vectors, and the product of their centroid with
/// itself, are written with the bits of `Float.NaN`.
#[test]
fn quantized_vectors_write_nan_corrections_as_java() {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    // `FloatOrderOracle.VECTORS`.
    let vectors: [&[&[f32]]; 3] = [
        &[&[3e38, 3e38], &[-3e38, -3e38], &[60.0, -60.0]],
        &[
            &[3e38, 3e38, 1.0],
            &[-3e38, -3e38, 1.0],
            &[60.0, -90.0, 1.0],
            &[-30.0, 60.0, 1.0],
        ],
        &[&[1e30, 1e30], &[1e30, -2e30]],
    ];
    let lists = if cfg!(debug_assertions) { 2 } else { 3 };
    let mut rust = String::new();
    for (i, list) in vectors[..lists].iter().enumerate() {
        for (name, function) in [
            ("DOT_PRODUCT", VectorSimilarityFunction::DOT_PRODUCT),
            (
                "MAXIMUM_INNER_PRODUCT",
                VectorSimilarityFunction::MAXIMUM_INNER_PRODUCT,
            ),
            ("EUCLIDEAN", VectorSimilarityFunction::EUCLIDEAN),
        ] {
            let format =
                rucene::codecs::knn_vectors_for_name("Lucene104ScalarQuantizedVectorsFormat")
                    .unwrap();
            let config = IndexWriterConfig::new();
            config.set_use_compound_file(false).unwrap();
            config
                .set_codec(Arc::new(QuantizedCodec {
                    inner: Lucene104Codec::new(),
                    knn: PerFieldKnnVectorsFormat::from_map(Default::default(), format),
                }))
                .unwrap();
            let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
            let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
            for vector in *list {
                let mut doc = Document::new();
                doc.add(KnnFloatVectorField::new("v", vector.to_vec(), function).unwrap());
                writer.add_document(&doc).unwrap();
            }
            writer.close().unwrap();
            for file in dir.list_all().unwrap() {
                let Some((_, extension @ ("veq" | "vemq"))) = file.rsplit_once('.') else {
                    continue;
                };
                let mut input = dir.open_input(&file, &*READONCE_IO_CONTEXT).unwrap();
                // The header and the footer hold the identifier of the segment.
                codec_util::read_index_header(&mut *input).unwrap();
                let end = input.length() - i64::from(codec_util::footer_length());
                let mut bytes = vec![0; (end - input.file_pointer().unwrap()) as usize];
                let length = bytes.len();
                input.read_bytes(Some(&mut bytes), 0, length).unwrap();
                write!(rust, "{i} {name} .{extension} ").unwrap();
                for byte in bytes {
                    write!(rust, "{byte:02x}").unwrap();
                }
                rust.push('\n');
            }
        }
    }
    assert_same_lines(&rust, &oracle(&["vectors".as_ref()]));
}

/// `FloatOrderOracle.Explained`: a query whose explanation has an `Integer` for
/// its value.
#[derive(Debug, Clone)]
struct Explained(i32);

impl Query for Explained {
    fn create_weight(
        &self,
        _searcher: &IndexSearcher,
        _score_mode: ScoreMode,
        _boost: f32,
    ) -> Result<Arc<dyn Weight>> {
        Ok(Arc::new(self.clone()))
    }

    fn to_query_string(&self, _field: &str) -> String {
        format!("explained {}", self.0)
    }

    fn visit(&self, _visitor: &mut dyn QueryVisitor) {}

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn query_eq(&self, other: &dyn Query) -> bool {
        other
            .as_any()
            .downcast_ref::<Explained>()
            .is_some_and(|other| self.0 == other.0)
    }

    fn query_hash(&self) -> i32 {
        self.0
    }
}

impl SegmentCacheable for Explained {
    fn is_cacheable(&self, _ctx: &LeafReaderContext) -> bool {
        false
    }
}

impl Weight for Explained {
    fn get_query(&self) -> Arc<dyn Query> {
        Arc::new(self.clone())
    }

    fn explain(&self, _context: &LeafReaderContext, _doc: i32) -> Result<Explanation> {
        Ok(Explanation::matched(self.0, "explained", Vec::new()))
    }

    fn scorer_supplier(
        &self,
        _context: &LeafReaderContext,
    ) -> Result<Option<Box<dyn ScorerSupplier>>> {
        Ok(None)
    }
}

/// `FloatOrderOracle.PrintingSimilarity`: logs the statistics it receives.
#[derive(Debug)]
struct LoggingSimilarity(Log);

impl Similarity for LoggingSimilarity {
    fn java_class_name(&self) -> &'static str {
        "FloatOrderOracle$PrintingSimilarity"
    }

    fn scorer<'a>(
        &'a self,
        _boost: f32,
        _collection_stats: &CollectionStatistics,
        _term_stats: &[TermStatistics],
    ) -> Box<dyn SimScorer + 'a> {
        Box::new(OneScorer)
    }

    fn scorer_owned(
        self: Arc<Self>,
        _boost: f32,
        collection_stats: &CollectionStatistics,
        term_stats: &[TermStatistics],
    ) -> Box<dyn SimScorer + Send + Sync + 'static> {
        self.0.lock().unwrap().push(format!(
            "statistics {} {}",
            collection_stats.sum_total_term_freq(),
            term_stats[0].total_term_freq()
        ));
        Box::new(OneScorer)
    }
}

struct OneScorer;

impl SimScorer for OneScorer {
    fn score(&self, _freq: f32, _norm: i64) -> f32 {
        1.0
    }
}

/// `FloatOrderOracle.TINY_VECTORS`.
const TINY_VECTORS: [&[u32]; 6] = [
    &[
        0xb22c_0831,
        0x3243_9581,
        0x32ec_8b44,
        0xb2f3_3333,
        0xb20f_5c29,
    ],
    &[0x32e3_126f, 0x32d0_20c5, 0x32ee_147b, 0x30ac_0831],
    &[0x3225_6042, 0xb0d9_1687, 0xb26d_0e56, 0xb023_d70a],
    &[
        0x3203_126f,
        0xb2b3_3333,
        0x32ed_d2f2,
        0xb283_d70a,
        0xb09f_be77,
    ],
    &[0x32aa_c083, 0xb1a3_d70a, 0xb288_3127],
    &[
        0x318b_4396,
        0xb097_8d50,
        0x3265_e354,
        0xb2f2_f1aa,
        0x3238_51ec,
    ],
];

/// Where a Java expression has `float` and `double` operands, each operation is
/// computed in the type its own operands have: the minimum score of
/// `BayesianScoreQuery`, the explanation of `DisjunctionMaxQuery`, the statistics
/// of `CombinedFieldQuery`, and the two directions of `OptimizedScalarQuantizer`.
#[test]
fn mixed_float_and_double_operands_compute_as_java() {
    let mut doc = Document::new();
    for field in ["f", "g"] {
        doc.add(StringField::new(field, "t".to_string(), Store::NO).unwrap());
    }
    let mut searcher = searcher([doc]);
    searcher.set_query_cache(None);
    let statistics = Log::default();
    searcher.set_similarity(Arc::new(LoggingSimilarity(Arc::clone(&statistics))));
    let leaves = Arc::clone(searcher.get_index_reader()).leaves().unwrap();
    let mut rust = String::new();
    for alpha in [1.0, 0.3] {
        for beta in [0.0, 0.25] {
            for i in 1..100 {
                let log = Log::default();
                let clause = Arc::new(Clause {
                    name: 'a',
                    max: 1,
                    match_cost: None,
                    max_score: 1.0,
                    log: Arc::clone(&log),
                });
                let query = BayesianScoreQuery::new(clause, alpha, beta, 0.0).unwrap();
                let weight = searcher
                    .create_weight(Arc::new(query), ScoreMode::TOP_SCORES, 1.0)
                    .unwrap();
                let mut supplier = weight.scorer_supplier(&leaves[0]).unwrap().unwrap();
                let mut scorer = supplier.get(1).unwrap();
                scorer.set_min_competitive_score(i as f32 / 100.0).unwrap();
                let log = log.lock().unwrap().join(", ");
                let (alpha, beta) = (float_to_string(alpha), float_to_string(beta));
                writeln!(rust, "bayesian {alpha} {beta} {i} [{log}]").unwrap();
            }
        }
    }
    for values in [[16_777_217, 2], [3, 16_777_219], [3, 5]] {
        let queries = values.map(|value| -> Arc<dyn Query> { Arc::new(Explained(value)) });
        let query = DisjunctionMaxQuery::new(queries.to_vec(), 0.5).unwrap();
        let weight = searcher
            .create_weight(Arc::new(query), ScoreMode::COMPLETE, 1.0)
            .unwrap();
        let explanation = weight.explain(&leaves[0], 0).unwrap();
        writeln!(rust, "explanation {}", explanation.value()).unwrap();
    }
    // `FloatOrderOracle.FIELD_WEIGHTS`.
    let two_to_the_30 = (1 << 30) as f32;
    for (f, g) in [
        (1.5, 1.5),
        (1.3, 2.7),
        (two_to_the_30, 1.999_999_9),
        (1.999_999_9, two_to_the_30),
        (9e18, 9e18),
    ] {
        let mut builder = combined_field_query::Builder::new("t");
        builder.add_field_with_weight("f", f).unwrap();
        builder.add_field_with_weight("g", g).unwrap();
        let query = Arc::new(builder.build().unwrap());
        searcher
            .create_weight(query, ScoreMode::COMPLETE, 1.0)
            .unwrap();
    }
    for line in statistics.lock().unwrap().iter() {
        writeln!(rust, "{line}").unwrap();
    }
    for bits in 1..=8u8 {
        // `FloatOrderOracle.INTERVALS`.
        for (lower_interval, upper_interval) in [
            (-0.3, 0.7),
            (-0.012345, 0.045678),
            (-1.5, 2.25),
            (100.1, 100.3),
        ] {
            let quantized: Vec<u8> = (0..64)
                .map(|i| ((i * 37 + 11) & ((1 << bits) - 1)) as u8)
                .collect();
            let centroid: Vec<f32> = (0..64).map(|i| (i - 31) as f32 * 0.0173).collect();
            let result = QuantizationResult {
                lower_interval,
                upper_interval,
                additional_correction: 0.0,
                quantized_component_sum: 0,
            };
            write!(rust, "dequantized {bits}").unwrap();
            for value in OptimizedScalarQuantizer::de_quantize(&quantized, bits, &result, &centroid)
            {
                write!(rust, " {:08x}", value.to_bits()).unwrap();
            }
            rust.push('\n');
        }
    }
    let quantizer = OptimizedScalarQuantizer::new(VectorSimilarityFunction::DOT_PRODUCT);
    for components in TINY_VECTORS {
        let mut vector: Vec<f32> = components
            .iter()
            .map(|&bits| f32::from_bits(bits))
            .collect();
        let mut quantized = vec![0; vector.len()];
        let centroid = vec![0.0; vector.len()];
        let result = quantizer
            .scalar_quantize(&mut vector, &mut quantized, 1, &centroid)
            .unwrap();
        write!(
            rust,
            "quantized {:08x} {:08x} {:08x} {} ",
            result.lower_interval.to_bits(),
            result.upper_interval.to_bits(),
            result.additional_correction.to_bits(),
            result.quantized_component_sum
        )
        .unwrap();
        for byte in quantized {
            write!(rust, "{byte:02x}").unwrap();
        }
        rust.push('\n');
    }
    assert_same_lines(&rust, &oracle(&["operands".as_ref()]));
}
