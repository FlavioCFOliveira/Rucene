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

//! kNN queries against Lucene 10.6.1 (rmp #731, #732, #733).
//!
//! Rucene writes one index; Rucene and a JVM on the Lucene 10.6.1 jars run
//! the same searches on it and print one report each, compared line for line:
//!
//! * the `Explicit` kind of `FloatVectorSimilarityQuery` and
//!   `ByteVectorSimilarityQuery`: text, hits, score bits, equality and hash
//!   relations, and the refusal of a traversal similarity above the result
//!   similarity;
//! * the explanation of every document for a kNN query, with and without a
//!   filter: a match, a score below the cutoff, a tie-break, a document
//!   without a vector, a document the filter excludes, a segment without
//!   vectors, and a document of another reader;
//! * the texts of `PatienceKnnVectorQuery` and `SeededKnnVectorQuery`, and
//!   the equality of a patience query over a seeded one once it is rewritten;
//! * the texts of a query with an empty target or a negative byte, and the
//!   equality of queries whose floats differ in the sign of zero or in the
//!   payload of `NaN`.

#![allow(deprecated)] // the `Explicit` kind is deprecated, as in Java

#[path = "../../rucene-queries/tests/query_oracle/mod.rs"]
mod query_oracle;

use std::fmt::Write as _;
use std::process::Command;
use std::sync::Arc;

use query_oracle::jvm_fixture::{self, LUCENE_10_6_1};
use query_oracle::WorkDir;
use rucene::codecs::{register_codec, Lucene104Codec};
use rucene::document::{
    Document, DoubleRangeDocValuesField, FloatRangeDocValuesField, KnnByteVectorField,
    KnnFloatVectorField, Store, StringField,
};
use rucene::error::Result;
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::NoMergePolicy;
use rucene::index::{IndexReader, Term, VectorSimilarityFunction};
use rucene::search::double_values_source::DoubleValuesSource;
use rucene::search::full_precision_float_vector_similarity_values_source::FullPrecisionFloatVectorSimilarityValuesSource;
use rucene::search::late_interaction_float_values_source::LateInteractionFloatValuesSource;
use rucene::search::similarities::ExplanationValue;
use rucene::search::{
    query_to_string, AbstractKnnVectorQueryImpl, BlendedTermQueryBuilder, BooleanQueryBuilder,
    ByteVectorSimilarityQueryAdaptive, ByteVectorSimilarityQueryExplicit,
    FloatVectorSimilarityQueryAdaptive, FloatVectorSimilarityQueryExplicit, IndexSearcher,
    KnnByteVectorQuery, KnnFloatVectorQuery, LogOddsFusionQuery, MatchAllDocsQuery, Occur,
    PatienceKnnVectorQuery, Query, ScoreMode, SeededKnnVectorQuery, TermQuery, TotalHitsRelation,
};
use rucene::store::{Directory, FSDirectory};
use rucene::util::java_fmt::float_to_string;
use rucene_test_framework::util::java_exceptions::expect_throws;

const IAE: &str = "java.lang.IllegalArgumentException";
const AIOOBE: &str = "java.lang.ArrayIndexOutOfBoundsException";

/// The Java side: `KnnQueriesOracle <index directory>`.
const ORACLE: &str = r#"
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import org.apache.lucene.document.*;
import org.apache.lucene.index.*;
import org.apache.lucene.search.*;
import org.apache.lucene.store.FSDirectory;

public class KnnQueriesOracle {
  static final int DIM = 8;
  static final StringBuilder OUT = new StringBuilder();

  static void line(String s) {
    OUT.append(s).append('\n');
  }

  static float[] fvec(int i) {
    float[] v = new float[DIM];
    for (int j = 0; j < DIM; j++) {
      v[j] = ((i * i * 7 + i * 13 + j * j * 5 + i * j * 3) % 251 - 125) / 4f;
    }
    return v;
  }

  static byte[] bvec(int i) {
    byte[] v = new byte[DIM];
    for (int j = 0; j < DIM; j++) {
      v[j] = (byte) ((i * i * 3 + j * 11 + i * j * 7) % 256 - 128);
    }
    return v;
  }

  static Query tag(int t) {
    return new TermQuery(new Term("tag", "t" + t));
  }

  static Query[] filters() {
    BooleanQuery.Builder broad = new BooleanQuery.Builder();
    for (int t = 1; t <= 8; t++) {
      broad.add(tag(t), BooleanClause.Occur.SHOULD);
    }
    return new Query[] {null, tag(3), broad.build()};
  }

  interface Body {
    Object run() throws Exception;
  }

  static void thrown(String name, Body body) throws Exception {
    try {
      body.run();
      line(name + " nothing");
    } catch (RuntimeException e) {
      line(name + " " + e.getClass().getName() + ": " + e.getMessage());
    }
  }

  static void hits(IndexSearcher s, Query q) throws Exception {
    line("query " + q + " count=" + s.count(q));
    TopDocs td = s.search(q, 1000);
    line("total " + td.totalHits.value() + " " + td.totalHits.relation());
    for (ScoreDoc sd : td.scoreDocs) {
      line(sd.doc + " " + Integer.toHexString(Float.floatToRawIntBits(sd.score)));
    }
  }

  static void relation(String name, Object a, Object b) {
    line(name + " " + a.equals(b) + " " + (a.hashCode() == b.hashCode()));
  }

  static void explicit(IndexSearcher s) throws Exception {
    float inf = Float.POSITIVE_INFINITY;
    float[][] f = {
      {0.0002f, 0.0005f}, {0.0005f, 0.0005f}, {0.00001f, 0.0003f}, {-inf, -inf}, {-inf, 0.0004f}, {inf, inf}
    };
    float[][] b = {{0.5f, 0.52f}, {0.52f, 0.52f}, {0.3f, 0.6f}, {-inf, -inf}, {-inf, 0.5f}, {inf, inf}};
    for (int c = 0; c < f.length; c++) {
      for (Query filter : filters()) {
        hits(s, new FloatVectorSimilarityQuery.Explicit("fvec", fvec(17), f[c][0], f[c][1], filter));
        hits(s, new ByteVectorSimilarityQuery.Explicit("bvec", bvec(17), b[c][0], b[c][1], filter));
      }
    }
    Query fe = new FloatVectorSimilarityQuery.Explicit("fvec", fvec(17), 0.3f, 0.5f);
    relation("float copy", fe, new FloatVectorSimilarityQuery.Explicit("fvec", fvec(17), 0.3f, 0.5f));
    relation("float traversal", fe, new FloatVectorSimilarityQuery.Explicit("fvec", fvec(17), 0.2f, 0.5f));
    Query fa = new FloatVectorSimilarityQuery.Adaptive("fvec", fvec(17), 0.5f);
    line("float kind " + fa.equals(fe) + " " + fe.equals(fa) + " " + fa);
    Query be = new ByteVectorSimilarityQuery.Explicit("bvec", bvec(17), 0.3f, 0.5f);
    relation("byte copy", be, new ByteVectorSimilarityQuery.Explicit("bvec", bvec(17), 0.3f, 0.5f));
    relation("byte traversal", be, new ByteVectorSimilarityQuery.Explicit("bvec", bvec(17), 0.2f, 0.5f));
    Query ba = new ByteVectorSimilarityQuery.Adaptive("bvec", bvec(17), 0.5f);
    line("byte kind " + ba.equals(be) + " " + be.equals(ba) + " " + ba);
    line(new FloatVectorSimilarityQuery.Explicit("fvec", fvec(17), 0.5f).toString());
    line(new ByteVectorSimilarityQuery.Explicit("bvec", bvec(17), 0.5f, tag(3)).toString());
    thrown("float order", () -> new FloatVectorSimilarityQuery.Explicit("f", new float[] {1}, 0.6f, 0.5f));
    thrown("byte order", () -> new ByteVectorSimilarityQuery.Explicit("f", new byte[] {1}, 0.6f, 0.5f));
  }

  static void explain(IndexSearcher s, IndexReader other) throws Exception {
    for (Query filter : filters()) {
      for (int target : new int[] {17, 831}) {
        Query[] queries = {
          new KnnFloatVectorQuery("fvec", fvec(target), 9, filter),
          new KnnByteVectorQuery("bvec", bvec(target), 9, filter)
        };
        for (Query q : queries) {
          Query rewritten = s.rewrite(q);
          line("explain " + q + " -> " + rewritten);
          Weight w = s.createWeight(rewritten, ScoreMode.COMPLETE, 1f);
          for (LeafReaderContext leaf : s.getIndexReader().leaves()) {
            for (int doc = 0; doc < leaf.reader().maxDoc(); doc++) {
              Explanation e = w.explain(leaf, doc);
              line((leaf.docBase + doc) + " " + e.isMatch() + " " + e.getValue() + " "
                  + e.getDescription() + " " + e.getDetails().length);
            }
          }
          line("other " + w.explain(other.leaves().get(0), 1).getDescription());
        }
      }
    }
    line("absent " + s.rewrite(new KnnFloatVectorQuery("absent", new float[] {1}, 3)));
  }

  static void patience(IndexSearcher s) throws Exception {
    KnnFloatVectorQuery f = new KnnFloatVectorQuery("fvec", fvec(17), 40);
    KnnByteVectorQuery b = new KnnByteVectorQuery("bvec", bvec(17), 5, tag(3));
    line(PatienceKnnVectorQuery.fromFloatQuery(f).toString());
    line(PatienceKnnVectorQuery.fromByteQuery(b, 1.0, 7).toString());
    line(PatienceKnnVectorQuery.fromByteQuery(b, 1e-5, 7).toString());
    Query plain = PatienceKnnVectorQuery.fromFloatQuery(f);
    s.rewrite(plain);
    relation("patience over float", plain, PatienceKnnVectorQuery.fromFloatQuery(f));
    SeededKnnVectorQuery seeded = SeededKnnVectorQuery.fromFloatQuery(f, tag(3));
    line(seeded.toString());
    Query a = PatienceKnnVectorQuery.fromSeededQuery(seeded);
    Query c = PatienceKnnVectorQuery.fromSeededQuery(seeded);
    line(a.toString());
    relation("patience over seeded", a, c);
    hits(s, a);
    line("patience rewritten " + a.equals(c) + " " + a.toString().contains("seedWeight=null"));
  }

  static void values() throws Exception {
    line(new KnnByteVectorQuery("b", new byte[] {-128, 1}, 3).toString());
    line(new ByteVectorSimilarityQuery.Adaptive("b", new byte[] {-128, 1}, 0.5f).toString());
    line(new ByteVectorSimilarityQuery.Explicit("b", new byte[] {-1, 1}, 0.5f).toString());
    thrown("empty KnnFloat", () -> new KnnFloatVectorQuery("f", new float[0], 3).toString());
    thrown("empty KnnByte", () -> new KnnByteVectorQuery("f", new byte[0], 3).toString());
    thrown("empty FloatAdaptive", () -> new FloatVectorSimilarityQuery.Adaptive("f", new float[0], 0.5f).toString());
    thrown("empty FloatExplicit", () -> new FloatVectorSimilarityQuery.Explicit("f", new float[0], 0.5f).toString());
    thrown("empty ByteAdaptive", () -> new ByteVectorSimilarityQuery.Adaptive("f", new byte[0], 0.5f).toString());
    thrown("empty ByteExplicit", () -> new ByteVectorSimilarityQuery.Explicit("f", new byte[0], 0.5f).toString());

    float n1 = Float.intBitsToFloat(0x7fc00001), n2 = Float.intBitsToFloat(0xffc00002);
    float[][] pairs = {{0f, -0f}, {0f, 0f}, {n1, n2}};
    for (float[] p : pairs) {
      float x = p[0], y = p[1];
      if (Float.isNaN(x) == false) {
        relation("KnnFloat", new KnnFloatVectorQuery("f", new float[] {x}, 3), new KnnFloatVectorQuery("f", new float[] {y}, 3));
        relation("FloatAdaptive", new FloatVectorSimilarityQuery.Adaptive("f", new float[] {x}, 0.5f), new FloatVectorSimilarityQuery.Adaptive("f", new float[] {y}, 0.5f));
        relation("FloatExplicit", new FloatVectorSimilarityQuery.Explicit("f", new float[] {x}, 0.5f), new FloatVectorSimilarityQuery.Explicit("f", new float[] {y}, 0.5f));
        List<Query> clauses = List.of(MatchAllDocsQuery.INSTANCE, tag(1));
        relation("LogOdds", new LogOddsFusionQuery(clauses, 0.5f, new float[] {x, 1f}), new LogOddsFusionQuery(clauses, 0.5f, new float[] {y, 1f}));
      }
      relation("Blended", new BlendedTermQuery.Builder().add(new Term("f", "a"), x).build(), new BlendedTermQuery.Builder().add(new Term("f", "a"), y).build());
      relation("FullPrecision", new FullPrecisionFloatVectorSimilarityValuesSource(new float[] {x}, "f"), new FullPrecisionFloatVectorSimilarityValuesSource(new float[] {y}, "f"));
      relation("LateInteraction", new LateInteractionFloatValuesSource("f", new float[][] {{x}}), new LateInteractionFloatValuesSource("f", new float[][] {{y}}));
      if (Float.isNaN(x) == false) {
        line("FloatRange " + FloatRangeDocValuesField.newSlowIntersectsQuery("f", new float[] {x}, new float[] {1f}).equals(FloatRangeDocValuesField.newSlowIntersectsQuery("f", new float[] {y}, new float[] {1f})));
        line("DoubleRange " + DoubleRangeDocValuesField.newSlowIntersectsQuery("f", new double[] {x}, new double[] {1}).equals(DoubleRangeDocValuesField.newSlowIntersectsQuery("f", new double[] {y}, new double[] {1})));
      }
    }
  }

  public static void main(String[] args) throws Exception {
    try (FSDirectory dir = FSDirectory.open(Path.of(args[0]));
        IndexReader reader = DirectoryReader.open(dir);
        IndexReader other = DirectoryReader.open(dir)) {
      IndexSearcher s = new IndexSearcher(reader);
      explicit(s);
      explain(s, other);
      patience(s);
      values();
    }
    System.out.print(OUT);
  }
}
"#;

const DIM: i32 = 8;

fn fvec(i: i32) -> Vec<f32> {
    (0..DIM)
        .map(|j| ((i * i * 7 + i * 13 + j * j * 5 + i * j * 3) % 251 - 125) as f32 / 4.0)
        .collect()
}

fn bvec(i: i32) -> Vec<u8> {
    (0..DIM)
        .map(|j| ((i * i * 3 + j * 11 + i * j * 7) % 256 - 128) as i8 as u8)
        .collect()
}

/// Four segments: two of 400 documents with an HNSW graph, one without any
/// vector, one of 60 documents that share five vectors, so scores tie.
fn write_index(dir: Arc<dyn Directory>) -> Result<()> {
    let config = IndexWriterConfig::new();
    config.set_merge_policy(Some(NoMergePolicy::instance()))?;
    let w = IndexWriter::new(dir, config)?;
    for (from, to) in [(0, 400), (400, 800), (800, 830), (830, 890)] {
        for i in from..to {
            let mut d = Document::new();
            d.add(StringField::new("id", i.to_string(), Store::NO)?);
            d.add(StringField::new("tag", format!("t{}", i % 10), Store::NO)?);
            let source = if i < 830 { i } else { 831 + i % 5 };
            let vectors = !(800..830).contains(&i);
            if vectors && i % 11 != 9 {
                d.add(KnnFloatVectorField::new(
                    "fvec",
                    fvec(source),
                    VectorSimilarityFunction::EUCLIDEAN,
                )?);
            }
            if vectors && i % 7 != 6 {
                d.add(KnnByteVectorField::new(
                    "bvec",
                    bvec(source),
                    VectorSimilarityFunction::DOT_PRODUCT,
                )?);
            }
            w.add_document(&d)?;
        }
        w.commit()?;
    }
    w.delete_documents_by_terms(vec![
        Term::from_text("id".to_string(), "5"),
        Term::from_text("id".to_string(), "405"),
    ])?;
    w.close()
}

fn tag(t: i32) -> Arc<dyn Query> {
    Arc::new(TermQuery::new(Term::from_text(
        "tag".to_string(),
        &format!("t{t}"),
    )))
}

fn filters() -> Result<[Option<Arc<dyn Query>>; 3]> {
    let mut broad = BooleanQueryBuilder::new();
    for t in 1..=8 {
        broad.add(tag(t), Occur::SHOULD)?;
    }
    Ok([None, Some(tag(3)), Some(Arc::new(broad.build()))])
}

/// The report of this port.
#[derive(Default)]
struct Report(String);

impl Report {
    fn line(&mut self, s: impl AsRef<str>) {
        self.0.push_str(s.as_ref());
        self.0.push('\n');
    }

    fn hits(&mut self, s: &IndexSearcher, q: Arc<dyn Query>) -> Result<()> {
        // Rewriting a patience query over a seeded one changes its text.
        let text = query_to_string(&*q);
        let count = s.count(Arc::clone(&q))?;
        self.line(format!("query {text} count={count}"));
        let td = s.search(q, 1000)?;
        let relation = match td.total_hits.relation() {
            TotalHitsRelation::EQUAL_TO => "EQUAL_TO",
            TotalHitsRelation::GREATER_THAN_OR_EQUAL_TO => "GREATER_THAN_OR_EQUAL_TO",
        };
        self.line(format!("total {} {relation}", td.total_hits.value()));
        for sd in &td.score_docs {
            self.line(format!("{} {:x}", sd.doc, sd.score.to_bits()));
        }
        Ok(())
    }

    fn relation(&mut self, name: &str, a: &dyn Query, b: &dyn Query) {
        self.line(format!(
            "{name} {} {}",
            a.query_eq(b),
            a.query_hash() == b.query_hash()
        ));
    }

    fn source_relation(
        &mut self,
        name: &str,
        a: &dyn DoubleValuesSource,
        b: &dyn DoubleValuesSource,
    ) {
        self.line(format!(
            "{name} {} {}",
            a.source_eq(b),
            a.source_hash() == b.source_hash()
        ));
    }

    fn thrown<T>(&mut self, name: &str, class: &str, body: impl FnOnce() -> Result<T>) {
        let thrown = expect_throws(class, body);
        self.line(format!(
            "{name} {class}: {}",
            thrown.message().unwrap_or("null")
        ));
    }

    fn explicit(&mut self, s: &IndexSearcher) -> Result<()> {
        const INF: f32 = f32::INFINITY;
        let f = [
            (0.0002, 0.0005),
            (0.0005, 0.0005),
            (0.00001, 0.0003),
            (-INF, -INF),
            (-INF, 0.0004),
            (INF, INF),
        ];
        let b = [
            (0.5, 0.52),
            (0.52, 0.52),
            (0.3, 0.6),
            (-INF, -INF),
            (-INF, 0.5),
            (INF, INF),
        ];
        let float = |traversal, result, filter| {
            FloatVectorSimilarityQueryExplicit::with_traversal_similarity_and_filter(
                "fvec",
                fvec(17),
                traversal,
                result,
                filter,
            )
        };
        let byte = |traversal, result, filter| {
            ByteVectorSimilarityQueryExplicit::with_traversal_similarity_and_filter(
                "bvec",
                bvec(17),
                traversal,
                result,
                filter,
            )
        };
        for c in 0..f.len() {
            for filter in filters()? {
                self.hits(s, Arc::new(float(f[c].0, f[c].1, filter.clone())?))?;
                self.hits(s, Arc::new(byte(b[c].0, b[c].1, filter)?))?;
            }
        }
        let fe = float(0.3, 0.5, None)?;
        self.relation("float copy", &fe, &float(0.3, 0.5, None)?);
        self.relation("float traversal", &fe, &float(0.2, 0.5, None)?);
        let fa = FloatVectorSimilarityQueryAdaptive::new("fvec", fvec(17), 0.5)?;
        self.line(format!(
            "float kind {} {} {}",
            fa.query_eq(&fe),
            fe.query_eq(&fa),
            query_to_string(&fa)
        ));
        let be = byte(0.3, 0.5, None)?;
        self.relation("byte copy", &be, &byte(0.3, 0.5, None)?);
        self.relation("byte traversal", &be, &byte(0.2, 0.5, None)?);
        let ba = ByteVectorSimilarityQueryAdaptive::new("bvec", bvec(17), 0.5)?;
        self.line(format!(
            "byte kind {} {} {}",
            ba.query_eq(&be),
            be.query_eq(&ba),
            query_to_string(&ba)
        ));
        self.line(query_to_string(&FloatVectorSimilarityQueryExplicit::new(
            "fvec",
            fvec(17),
            0.5,
        )?));
        self.line(query_to_string(
            &ByteVectorSimilarityQueryExplicit::with_filter("bvec", bvec(17), 0.5, Some(tag(3)))?,
        ));
        self.thrown("float order", IAE, || float(0.6, 0.5, None));
        self.thrown("byte order", IAE, || byte(0.6, 0.5, None));
        Ok(())
    }

    fn explain(&mut self, s: &IndexSearcher, other: &Arc<dyn IndexReader>) -> Result<()> {
        for filter in filters()? {
            for target in [17, 831] {
                let queries: [Arc<dyn Query>; 2] = [
                    Arc::new(KnnFloatVectorQuery::with_filter(
                        "fvec",
                        fvec(target),
                        9,
                        filter.clone(),
                    )?),
                    Arc::new(KnnByteVectorQuery::with_filter(
                        "bvec",
                        bvec(target),
                        9,
                        filter.clone(),
                    )?),
                ];
                for q in queries {
                    let rewritten = s.rewrite(Arc::clone(&q))?;
                    self.line(format!(
                        "explain {} -> {}",
                        query_to_string(&*q),
                        query_to_string(&*rewritten)
                    ));
                    let w = s.create_weight(rewritten, ScoreMode::COMPLETE, 1.0)?;
                    for leaf in s.get_leaf_contexts() {
                        for doc in 0..leaf.leaf_reader().max_doc() {
                            let e = w.explain(leaf, doc)?;
                            let value = match e.value() {
                                ExplanationValue::Float(v) => float_to_string(v),
                                other => format!("{other:?}"),
                            };
                            self.line(format!(
                                "{} {} {value} {} {}",
                                leaf.doc_base() + doc,
                                e.is_match(),
                                e.description(),
                                e.details().len()
                            ));
                        }
                    }
                    let other_leaf = &Arc::clone(other).leaves()?[0];
                    let e = w.explain(other_leaf, 1)?;
                    self.line(format!("other {}", e.description()));
                }
            }
        }
        let absent = KnnFloatVectorQuery::new("absent", vec![1.0], 3)?;
        let rewritten = s.rewrite(Arc::new(absent))?;
        self.line(format!("absent {}", query_to_string(&*rewritten)));
        Ok(())
    }

    fn patience(&mut self, s: &IndexSearcher) -> Result<()> {
        let f: Arc<dyn AbstractKnnVectorQueryImpl> =
            Arc::new(KnnFloatVectorQuery::new("fvec", fvec(17), 40)?);
        let b: Arc<dyn AbstractKnnVectorQueryImpl> = Arc::new(KnnByteVectorQuery::with_filter(
            "bvec",
            bvec(17),
            5,
            Some(tag(3)),
        )?);
        let from_f = || PatienceKnnVectorQuery::from_query(Arc::clone(&f));
        self.line(query_to_string(&from_f()?));
        for threshold in [1.0, 1e-5] {
            self.line(query_to_string(&PatienceKnnVectorQuery::from_byte_query(
                Arc::clone(&b),
                threshold,
                7,
            )?));
        }
        let plain = Arc::new(from_f()?);
        s.rewrite(Arc::clone(&plain) as Arc<dyn Query>)?;
        self.relation("patience over float", &*plain, &from_f()?);
        let seeded: Arc<dyn AbstractKnnVectorQueryImpl> =
            Arc::new(SeededKnnVectorQuery::from_float_query(f, tag(3))?);
        self.line(query_to_string(&*seeded as &dyn Query));
        let a = Arc::new(PatienceKnnVectorQuery::from_query(Arc::clone(&seeded))?);
        let c = PatienceKnnVectorQuery::from_query(seeded)?;
        self.line(query_to_string(&*a));
        self.relation("patience over seeded", &*a, &c);
        self.hits_of_seeded(s, &a)?;
        self.line(format!(
            "patience rewritten {} {}",
            a.query_eq(&c),
            query_to_string(&*a).contains("seedWeight=null")
        ));
        Ok(())
    }

    fn hits_of_seeded(&mut self, s: &IndexSearcher, a: &Arc<PatienceKnnVectorQuery>) -> Result<()> {
        self.hits(s, Arc::clone(a) as Arc<dyn Query>)
    }

    fn values(&mut self) -> Result<()> {
        let knn_float = |v: Vec<f32>| KnnFloatVectorQuery::new("f", v, 3);
        let float_adaptive = |v: Vec<f32>| FloatVectorSimilarityQueryAdaptive::new("f", v, 0.5);
        let float_explicit = |v: Vec<f32>| FloatVectorSimilarityQueryExplicit::new("f", v, 0.5);
        self.line(query_to_string(&KnnByteVectorQuery::new(
            "b",
            vec![0x80, 1],
            3,
        )?));
        self.line(query_to_string(&ByteVectorSimilarityQueryAdaptive::new(
            "b",
            vec![0x80, 1],
            0.5,
        )?));
        self.line(query_to_string(&ByteVectorSimilarityQueryExplicit::new(
            "b",
            vec![0xff, 1],
            0.5,
        )?));
        self.thrown("empty KnnFloat", AIOOBE, || {
            Ok(query_to_string(&knn_float(vec![])?))
        });
        self.thrown("empty KnnByte", AIOOBE, || {
            Ok(query_to_string(&KnnByteVectorQuery::new("f", vec![], 3)?))
        });
        self.thrown("empty FloatAdaptive", AIOOBE, || {
            Ok(query_to_string(&float_adaptive(vec![])?))
        });
        self.thrown("empty FloatExplicit", AIOOBE, || {
            Ok(query_to_string(&float_explicit(vec![])?))
        });
        self.thrown("empty ByteAdaptive", AIOOBE, || {
            let q = ByteVectorSimilarityQueryAdaptive::new("f", vec![], 0.5)?;
            Ok(query_to_string(&q))
        });
        self.thrown("empty ByteExplicit", AIOOBE, || {
            let q = ByteVectorSimilarityQueryExplicit::new("f", vec![], 0.5)?;
            Ok(query_to_string(&q))
        });

        let (n1, n2) = (f32::from_bits(0x7fc0_0001), f32::from_bits(0xffc0_0002));
        for (x, y) in [(0.0f32, -0.0f32), (0.0, 0.0), (n1, n2)] {
            if !x.is_nan() {
                self.relation("KnnFloat", &knn_float(vec![x])?, &knn_float(vec![y])?);
                self.relation(
                    "FloatAdaptive",
                    &float_adaptive(vec![x])?,
                    &float_adaptive(vec![y])?,
                );
                self.relation(
                    "FloatExplicit",
                    &float_explicit(vec![x])?,
                    &float_explicit(vec![y])?,
                );
                let log_odds = |w: f32| {
                    let clauses: Vec<Arc<dyn Query>> =
                        vec![Arc::new(MatchAllDocsQuery::instance()), tag(1)];
                    LogOddsFusionQuery::new(clauses, 0.5, Some(vec![w, 1.0]), None, None)
                };
                self.relation("LogOdds", &log_odds(x)?, &log_odds(y)?);
            }
            let blended = |boost: f32| -> Result<_> {
                let mut builder = BlendedTermQueryBuilder::new();
                builder.add_boosted(Term::from_text("f".to_string(), "a"), boost)?;
                Ok(builder.build())
            };
            self.relation("Blended", &blended(x)?, &blended(y)?);
            let full = |v: f32| {
                FullPrecisionFloatVectorSimilarityValuesSource::with_field_similarity(vec![v], "f")
            };
            self.source_relation("FullPrecision", &full(x), &full(y));
            let late =
                |v: f32| LateInteractionFloatValuesSource::new("f", Some(vec![Some(vec![v])]));
            self.source_relation("LateInteraction", &late(x)?, &late(y)?);
            // `verifyAndEncode` refuses a `NaN` bound. The typed range queries
            // are not `Query` values here and have no hash code.
            if !x.is_nan() {
                let float_range =
                    |v: f32| FloatRangeDocValuesField::new_slow_intersects_query("f", &[v], &[1.0]);
                self.line(format!("FloatRange {}", float_range(x)? == float_range(y)?));
                let double_range = |v: f32| {
                    DoubleRangeDocValuesField::new_slow_intersects_query("f", &[v.into()], &[1.0])
                };
                self.line(format!(
                    "DoubleRange {}",
                    double_range(x)? == double_range(y)?
                ));
            }
        }
        Ok(())
    }
}

/// The report Lucene 10.6.1 prints for the index at `index`.
fn java_report(work: &WorkDir, index: &std::path::Path) -> String {
    let file = work.path().join("KnnQueriesOracle.java");
    std::fs::write(&file, ORACLE).expect("write the Java source");
    let output = jvm_fixture::launch(
        Command::new("java")
            .current_dir(work.path())
            .arg("-Dlucene.useScalarFMA=false")
            .arg("-Xmx512m")
            .arg("-cp")
            .arg(jvm_fixture::jar(LUCENE_10_6_1, "lucene-core"))
            .arg(&file)
            .arg(index),
    )
    .output()
    .expect("a JDK 25 is required");
    assert!(
        output.status.success(),
        "KnnQueriesOracle.java failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("the JVM prints UTF-8")
}

#[test]
fn knn_queries_match_lucene_10_6_1() {
    // Before any vector computation reads it; nextest runs this test alone in
    // its process, and it is the only test of its binary.
    std::env::set_var("lucene.useScalarFMA", "false");
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let work = WorkDir::new("knn-queries-10-6-1");
    let path = work.path().join("index");
    std::fs::create_dir_all(&path).unwrap();
    let dir: Arc<dyn Directory> = Arc::new(FSDirectory::open(&path).unwrap());
    write_index(Arc::clone(&dir)).unwrap();

    let reader = directory_reader::open(Arc::clone(&dir)).unwrap();
    let other = directory_reader::open(dir).unwrap();
    let mut report = Report::default();
    {
        let s = IndexSearcher::new(Arc::clone(&reader) as Arc<dyn IndexReader>).unwrap();
        report.explicit(&s).unwrap();
        report
            .explain(&s, &(Arc::clone(&other) as Arc<dyn IndexReader>))
            .unwrap();
        report.patience(&s).unwrap();
        report.values().unwrap();
    }
    reader.close().unwrap();
    other.close().unwrap();

    let java = java_report(&work, &path);
    // Every kind of explanation is present in Java's report, so its comparison
    // is not vacuous.
    for text in [
        " Within top 9 doc(s) ",
        " < minimum top-K score ",
        " (tie-break or approximate-search miss) ",
        "no vector value in field \"fvec\"",
        "excluded by filter",
        " Not in top 9 doc(s) 0\n",
        "patience rewritten false false",
    ] {
        assert!(java.contains(text), "Lucene's report misses {text:?}");
    }
    if java != report.0 {
        let mut diff = String::new();
        for (n, (j, r)) in java
            .lines()
            .zip(report.0.lines())
            .enumerate()
            .filter(|(_, (j, r))| j != r)
            .take(20)
        {
            writeln!(diff, "{}:\n  java   {j}\n  rucene {r}", n + 1).unwrap();
        }
        panic!(
            "the reports differ ({} and {} lines):\n{diff}",
            java.lines().count(),
            report.0.lines().count()
        );
    }
}
