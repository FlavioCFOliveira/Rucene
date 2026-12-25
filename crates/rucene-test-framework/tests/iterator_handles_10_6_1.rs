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

//! The bulk methods of the iterators a scorer hands out, against Lucene
//! 10.6.1.
//!
//! Java's `Scorer.iterator()` returns the very object that iterates, so a
//! caller of `intoBitSet`, `intoArray` or `docIDRunEnd` reaches the override of
//! its class. Rucene lends or wraps the iterator (`SharedPostings`,
//! `IteratorWithImpacts`, `BoxedImpactsEnum`, `ScorerAsIterator`,
//! `ScorerAsTwoPhaseIterator`, the vector scorers' handles and the views of
//! `SortedNumericSelector`), and each of those must forward the call.
//!
//! Rucene writes one index; Rucene and a JVM on the Lucene 10.6.1 jars call the
//! three methods at the same positions of the same iterators and print one
//! report each, compared line for line. `docIDRunEnd` is the discriminating
//! one: a handle that falls back to the default answers `doc + 1` inside a run.

#[path = "../../rucene-queries/tests/query_oracle/mod.rs"]
mod query_oracle;

use std::fmt::Write as _;
use std::process::Command;
use std::sync::Arc;

use query_oracle::jvm_fixture::{self, LUCENE_10_6_1};
use query_oracle::WorkDir;
use rucene::codecs::{register_codec, Lucene104Codec};
use rucene::document::{
    BinaryDocValuesField, Document, KnnByteVectorField, KnnFloatVectorField, NumericDocValuesField,
    SortedDocValuesField, SortedNumericDocValuesField, SortedSetDocValuesField, Store, TextField,
};
use rucene::error::{LuceneErrorKind, Result};
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::NoMergePolicy;
use rucene::index::{IndexReader, LeafReaderContext, Term, VectorSimilarityFunction};
use rucene::search::doc_id_set_iterator::{self, DocIdSetIterator, NO_MORE_DOCS};
use rucene::search::scorer::{ScorerAsIterator, ScorerAsTwoPhaseIterator};
use rucene::search::synonym_query::Builder as SynonymQueryBuilder;
use rucene::search::two_phase_iterator::TwoPhaseIterator;
use rucene::search::{
    BooleanQueryBuilder, CombinedFieldQueryBuilder, ConstantScoreBulkScorer, ConstantScoreQuery,
    DisjunctionMaxQuery, IndexSearcher, LogOddsFusionQuery, MatchAllDocsQuery, Occur, PhraseQuery,
    Query, ScoreMode, Scorer, SortFieldType, SortedNumericSelector, SortedNumericSelectorType,
    TermQuery, Weight,
};
use rucene::store::{Directory, FSDirectory};
use rucene::util::{BytesRef, FixedBitSet};

/// The Java side.
const ORACLE: &str = r#"
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import org.apache.lucene.index.DirectoryReader;
import org.apache.lucene.index.LeafReader;
import org.apache.lucene.index.LeafReaderContext;
import org.apache.lucene.index.Term;
import org.apache.lucene.search.*;
import org.apache.lucene.store.FSDirectory;
import org.apache.lucene.util.FixedBitSet;

public class IteratorHandlesOracle {
  interface Source {
    DocIdSetIterator get() throws Exception;
  }

  static final int[] STARTS = {0, 1, 63, 130, 499, 500, 1100, 2047};
  static final int[] LENGTHS = {1, 200, 5000};

  static String docs(List<Integer> docs) {
    int hash = 1;
    for (int d : docs) {
      hash = 31 * hash + d;
    }
    return docs.isEmpty()
        ? "0"
        : docs.size() + "[" + docs.get(0) + ".." + docs.get(docs.size() - 1) + "]#" + hash;
  }

  static String after(DocIdSetIterator it) throws Exception {
    int doc = it.docID();
    return "doc=" + doc + (doc == DocIdSetIterator.NO_MORE_DOCS ? "" : " next=" + it.nextDoc());
  }

  static void ops(String name, Source source) throws Exception {
    for (int start : STARTS) {
      DocIdSetIterator it = source.get();
      if (it == null) {
        System.out.println(name + " null");
        return;
      }
      int doc = it.advance(start);
      if (doc != DocIdSetIterator.NO_MORE_DOCS) {
        int end = it.docIDRunEnd();
        System.out.println(name + " start=" + start + " doc=" + doc + " run=" + (end - doc));
      }
      for (int length : LENGTHS) {
        int upTo = start + length;
        it = source.get();
        it.advance(start);
        FixedBitSet bits = new FixedBitSet(length);
        it.intoBitSet(upTo, bits, start);
        List<Integer> set = new ArrayList<>();
        for (int b = 0; b < length; b++) {
          if (bits.get(b)) {
            set.add(start + b);
          }
        }
        System.out.println(name + " bits " + start + ".." + upTo + " " + docs(set) + " " + after(it));
        it = source.get();
        it.advance(start);
        int[] array = new int[64];
        int n = it.intoArray(upTo, array);
        set.clear();
        for (int i = 0; i < n; i++) {
          set.add(array[i]);
        }
        System.out.println(name + " array " + start + ".." + upTo + " " + docs(set) + " " + after(it));
      }
    }
  }

  static Query term(String text) {
    return new TermQuery(new Term("body", text));
  }

  static Query bool(Object... clauses) {
    BooleanQuery.Builder b = new BooleanQuery.Builder();
    for (int i = 0; i < clauses.length; i += 2) {
      b.add((Query) clauses[i + 1], (BooleanClause.Occur) clauses[i]);
    }
    return b.build();
  }

  static Map<String, Query> queries() {
    BooleanClause.Occur must = BooleanClause.Occur.MUST;
    BooleanClause.Occur should = BooleanClause.Occur.SHOULD;
    BooleanClause.Occur not = BooleanClause.Occur.MUST_NOT;
    BooleanClause.Occur filter = BooleanClause.Occur.FILTER;
    Query phrase = new PhraseQuery("body", "x", "y");
    Query sloppy = new PhraseQuery(2, "body", "y", "x");
    Map<String, Query> q = new LinkedHashMap<>();
    q.put("all", MatchAllDocsQuery.INSTANCE);
    q.put("term every", term("every"));
    q.put("term run", term("run"));
    q.put("term odd", term("odd"));
    q.put("term rare", term("rare"));
    q.put("constant run", new ConstantScoreQuery(term("run")));
    q.put(
        "synonym",
        new SynonymQuery.Builder("body")
            .addTerm(new Term("body", "run"))
            .addTerm(new Term("body", "rare"))
            .build());
    q.put("combined", new CombinedFieldQuery.Builder("run").addField("body").build());
    q.put("phrase", phrase);
    q.put("sloppy phrase", sloppy);
    q.put("must run every", bool(must, term("run"), must, term("every")));
    q.put("filter run every", bool(filter, term("run"), filter, term("every")));
    q.put("must run phrase", bool(must, term("run"), must, phrase));
    q.put("should run rare", bool(should, term("run"), should, term("rare")));
    q.put("should run phrase", bool(should, term("run"), should, phrase));
    q.put("must run should odd", bool(must, term("run"), should, term("odd")));
    q.put("must phrase should odd", bool(must, phrase, should, term("odd")));
    q.put("must every not rare", bool(must, term("every"), not, term("rare")));
    q.put("must every not phrase", bool(must, term("every"), not, phrase));
    q.put("must phrase not rare", bool(must, phrase, not, term("rare")));
    q.put("dismax", new DisjunctionMaxQuery(List.of(term("run"), term("rare")), 0.1f));
    q.put("dismax phrase", new DisjunctionMaxQuery(List.of(term("run"), phrase), 0.1f));
    q.put("fusion", new LogOddsFusionQuery(List.of(term("run"), term("rare"))));
    q.put("fusion phrase", new LogOddsFusionQuery(List.of(term("run"), phrase)));
    return q;
  }

  static void scorers(IndexSearcher searcher, LeafReaderContext ctx) throws Exception {
    for (Map.Entry<String, Query> q : queries().entrySet()) {
      for (ScoreMode mode :
          new ScoreMode[] {
            ScoreMode.COMPLETE, ScoreMode.COMPLETE_NO_SCORES, ScoreMode.TOP_SCORES
          }) {
        Weight weight = searcher.createWeight(searcher.rewrite(q.getValue()), mode, 1f);
        String name = "leaf " + ctx.ord + " " + q.getKey() + " " + mode;
        Scorer scorer = weight.scorer(ctx);
        if (scorer == null) {
          System.out.println(name + " no scorer");
          continue;
        }
        boolean twoPhase = scorer.twoPhaseIterator() != null;
        System.out.println(
            name
                + " twoPhase="
                + twoPhase
                + " wraps="
                + (TwoPhaseIterator.unwrap(scorer.iterator()) != null));
        ops(name + " iterator", () -> weight.scorer(ctx).iterator());
        if (twoPhase) {
          ops(
              name + " approximation",
              () -> weight.scorer(ctx).twoPhaseIterator().approximation());
        }
      }
    }
  }

  static DocIdSetIterator iterator(VectorScorer scorer) {
    return scorer == null ? null : scorer.iterator();
  }

  static void values(LeafReaderContext ctx) throws Exception {
    LeafReader leaf = ctx.reader();
    String name = "leaf " + ctx.ord + " ";
    ops(
        name + "float vectors",
        () -> {
          var values = leaf.getFloatVectorValues("fvec");
          return values == null ? null : iterator(values.scorer(new float[] {1, 2, 3, 4}));
        });
    ops(
        name + "byte vectors",
        () -> {
          var values = leaf.getByteVectorValues("bvec");
          return values == null ? null : iterator(values.scorer(new byte[] {1, 2, 3, 4}));
        });
    for (String suffix : new String[] {"", " gaps"}) {
      ops(name + "numeric" + suffix, () -> leaf.getNumericDocValues("numeric" + suffix));
      ops(name + "binary" + suffix, () -> leaf.getBinaryDocValues("binary" + suffix));
      ops(name + "sorted" + suffix, () -> leaf.getSortedDocValues("sorted" + suffix));
      ops(name + "set" + suffix, () -> leaf.getSortedSetDocValues("set" + suffix));
    }
    for (String field : new String[] {"multi", "gaps"}) {
      ops(name + "sorted numeric " + field, () -> leaf.getSortedNumericDocValues(field));
      for (int length : new int[] {0, 1, 200}) {
        var values = leaf.getSortedNumericDocValues(field);
        if (values != null) {
          int doc = values.advance(130);
          long before = values.nextValue();
          values.intoBitSet(doc + length, new FixedBitSet(length + 1), doc);
          System.out.println(
              name + "reread " + field + " " + length + " doc=" + doc + " " + before + " then doc="
                  + values.docID() + " " + values.nextValue());
        }
      }
    }
    for (String field : new String[] {"single", "multi", "gaps"}) {
      for (SortedNumericSelector.Type type : SortedNumericSelector.Type.values()) {
        for (SortField.Type numeric :
            new SortField.Type[] {
              SortField.Type.LONG, SortField.Type.FLOAT, SortField.Type.DOUBLE
            }) {
          ops(
              name + "selector " + field + " " + type + " " + numeric,
              () -> {
                var values = leaf.getSortedNumericDocValues(field);
                return values == null ? null : SortedNumericSelector.wrap(values, type, numeric);
              });
        }
      }
    }
  }

  public static void main(String[] args) throws Exception {
    boolean scorers = args[1].equals("scorers");
    if (scorers) {
      ops("empty", DocIdSetIterator::empty);
      ops("matchall", () -> DocIdSetIterator.all(700));
      ops("range", () -> DocIdSetIterator.range(100, 600));
    }
    try (FSDirectory dir = FSDirectory.open(Paths.get(args[0]));
        DirectoryReader reader = DirectoryReader.open(dir)) {
      IndexSearcher searcher = new IndexSearcher(reader);
      for (LeafReaderContext ctx : reader.leaves()) {
        if (scorers) {
          scorers(searcher, ctx);
        } else {
          values(ctx);
        }
      }
    }
  }
}
"#;

/// Three segments: every field dense, every field but the postings sparse, and
/// one with the postings alone. The first is long enough for the `gaps` fields
/// to have dense blocks in their `IndexedDISI`.
const SEGMENTS: [i32; 3] = [6000, 1300, 300];

/// Every document holds `every`; `run` comes in runs of 500 out of 700, `odd`
/// in every second document, `rare` in every 97th, and the phrase `x y` in the
/// documents of runs of four.
fn body(i: i32) -> String {
    let mut body = String::from("every");
    if i % 700 < 500 {
        body.push_str(" run");
    }
    if i % 2 == 1 {
        body.push_str(" odd");
    }
    if i % 97 == 0 {
        body.push_str(" rare");
    }
    body.push_str(if i % 5 == 0 { " y x" } else { " x y" });
    body
}

fn write_index(dir: Arc<dyn Directory>) -> Result<()> {
    let config = IndexWriterConfig::new();
    config.set_merge_policy(Some(NoMergePolicy::instance()))?;
    let w = IndexWriter::new(dir, config)?;
    for (segment, max_doc) in SEGMENTS.into_iter().enumerate() {
        for i in 0..max_doc {
            let mut d = Document::new();
            d.add(TextField::new("body", body(i), Store::NO)?);
            if segment == 0 || (segment == 1 && i % 11 != 9) {
                let v = (i % 50) as f32;
                d.add(KnnFloatVectorField::new(
                    "fvec",
                    vec![v, 1.0, 2.0, 3.0],
                    VectorSimilarityFunction::EUCLIDEAN,
                )?);
                d.add(KnnByteVectorField::new(
                    "bvec",
                    vec![(i % 50) as u8, 1, 2, 3],
                    VectorSimilarityFunction::EUCLIDEAN,
                )?);
                d.add(SortedNumericDocValuesField::new("single", i64::from(i)));
                d.add(SortedNumericDocValuesField::new("multi", i64::from(i)));
                d.add(SortedNumericDocValuesField::new("multi", i64::from(-i)));
            }
            let value = i % 40;
            let bytes = || BytesRef::new(format!("v{value}").into_bytes());
            let mut add = |suffix: &str| -> Result<()> {
                d.add(NumericDocValuesField::new(
                    format!("numeric{suffix}"),
                    i64::from(value),
                ));
                d.add(BinaryDocValuesField::new(
                    format!("binary{suffix}"),
                    bytes(),
                ));
                d.add(SortedDocValuesField::new(
                    format!("sorted{suffix}"),
                    bytes(),
                ));
                d.add(SortedSetDocValuesField::new(
                    format!("set{suffix}"),
                    bytes(),
                ));
                d.add(SortedSetDocValuesField::new(
                    format!("set{suffix}"),
                    BytesRef::new(b"w".to_vec()),
                ));
                Ok(())
            };
            if segment < 2 {
                add("")?;
            }
            if segment < 2 && i % 300 < 250 {
                add(" gaps")?;
                d.add(SortedNumericDocValuesField::new("gaps", i64::from(i)));
                d.add(SortedNumericDocValuesField::new("gaps", 7));
            }
            w.add_document(&d)?;
        }
        w.commit()?;
    }
    w.close()
}

/// Calls its argument with a fresh iterator, or answers `false` when there is
/// none.
type Source<'a> =
    &'a dyn Fn(&mut dyn FnMut(&mut dyn DocIdSetIterator) -> Result<()>) -> Result<bool>;

const STARTS: [i32; 8] = [0, 1, 63, 130, 499, 500, 1100, 2047];
const LENGTHS: [i32; 3] = [1, 200, 5000];

fn docs(docs: &[i32]) -> String {
    let hash = docs
        .iter()
        .fold(1i32, |h, d| h.wrapping_mul(31).wrapping_add(*d));
    match docs {
        [] => "0".to_string(),
        [first, .., last] => format!("{}[{first}..{last}]#{hash}", docs.len()),
        [only] => format!("1[{only}..{only}]#{hash}"),
    }
}

fn after(it: &mut dyn DocIdSetIterator) -> Result<String> {
    let doc = it.doc_id();
    Ok(if doc == NO_MORE_DOCS {
        format!("doc={doc}")
    } else {
        format!("doc={doc} next={}", it.next_doc()?)
    })
}

fn ops(out: &mut String, name: &str, source: Source<'_>) -> Result<()> {
    for start in STARTS {
        let found = source(&mut |it| {
            let doc = it.advance(start)?;
            if doc != NO_MORE_DOCS {
                let run = it.doc_id_run_end()? - doc;
                writeln!(out, "{name} start={start} doc={doc} run={run}").unwrap();
            }
            Ok(())
        })?;
        if !found {
            writeln!(out, "{name} null").unwrap();
            return Ok(());
        }
        for length in LENGTHS {
            let up_to = start + length;
            source(&mut |it| {
                it.advance(start)?;
                let mut bits = FixedBitSet::new(length as usize);
                it.into_bit_set(up_to, &mut bits, start)?;
                let set: Vec<i32> = (0..length)
                    .filter(|b| bits.get(*b as usize))
                    .map(|b| start + b)
                    .collect();
                let (set, after) = (docs(&set), after(it)?);
                writeln!(out, "{name} bits {start}..{up_to} {set} {after}").unwrap();
                Ok(())
            })?;
            source(&mut |it| {
                it.advance(start)?;
                let mut array = [0; 64];
                let n = it.into_array(up_to, &mut array)?;
                let (set, after) = (docs(&array[..n]), after(it)?);
                writeln!(out, "{name} array {start}..{up_to} {set} {after}").unwrap();
                Ok(())
            })?;
        }
    }
    Ok(())
}

fn body_term(text: &str) -> Term {
    Term::from_text("body".to_string(), text)
}

fn term(text: &str) -> Arc<dyn Query> {
    Arc::new(TermQuery::new(body_term(text)))
}

fn bool_query(clauses: &[(Occur, &Arc<dyn Query>)]) -> Result<Arc<dyn Query>> {
    let mut b = BooleanQueryBuilder::new();
    for (occur, query) in clauses {
        b.add(Arc::clone(query), *occur)?;
    }
    Ok(Arc::new(b.build()))
}

fn queries() -> Result<Vec<(&'static str, Arc<dyn Query>)>> {
    use Occur::{FILTER, MUST, MUST_NOT, SHOULD};
    let (every, run) = (term("every"), term("run"));
    let (odd, rare) = (term("odd"), term("rare"));
    let phrase: Arc<dyn Query> = Arc::new(PhraseQuery::with_slop(0, "body", &["x", "y"])?);
    let sloppy: Arc<dyn Query> = Arc::new(PhraseQuery::with_slop(2, "body", &["y", "x"])?);
    let mut synonym = SynonymQueryBuilder::new(Some("body"));
    synonym.add_term(&body_term("run"))?;
    synonym.add_term(&body_term("rare"))?;
    let two = |other: &Arc<dyn Query>| vec![Arc::clone(&run), Arc::clone(other)];
    Ok(vec![
        ("all", Arc::new(MatchAllDocsQuery)),
        ("term every", Arc::clone(&every)),
        ("term run", Arc::clone(&run)),
        ("term odd", Arc::clone(&odd)),
        ("term rare", Arc::clone(&rare)),
        (
            "constant run",
            Arc::new(ConstantScoreQuery::new(Arc::clone(&run))),
        ),
        ("synonym", Arc::new(synonym.build())),
        (
            "combined",
            Arc::new(
                CombinedFieldQueryBuilder::new("run")
                    .add_field("body")?
                    .build()?,
            ),
        ),
        ("phrase", Arc::clone(&phrase)),
        ("sloppy phrase", sloppy),
        (
            "must run every",
            bool_query(&[(MUST, &run), (MUST, &every)])?,
        ),
        (
            "filter run every",
            bool_query(&[(FILTER, &run), (FILTER, &every)])?,
        ),
        (
            "must run phrase",
            bool_query(&[(MUST, &run), (MUST, &phrase)])?,
        ),
        (
            "should run rare",
            bool_query(&[(SHOULD, &run), (SHOULD, &rare)])?,
        ),
        (
            "should run phrase",
            bool_query(&[(SHOULD, &run), (SHOULD, &phrase)])?,
        ),
        (
            "must run should odd",
            bool_query(&[(MUST, &run), (SHOULD, &odd)])?,
        ),
        (
            "must phrase should odd",
            bool_query(&[(MUST, &phrase), (SHOULD, &odd)])?,
        ),
        (
            "must every not rare",
            bool_query(&[(MUST, &every), (MUST_NOT, &rare)])?,
        ),
        (
            "must every not phrase",
            bool_query(&[(MUST, &every), (MUST_NOT, &phrase)])?,
        ),
        (
            "must phrase not rare",
            bool_query(&[(MUST, &phrase), (MUST_NOT, &rare)])?,
        ),
        (
            "dismax",
            Arc::new(DisjunctionMaxQuery::new(two(&rare), 0.1)?),
        ),
        (
            "dismax phrase",
            Arc::new(DisjunctionMaxQuery::new(two(&phrase), 0.1)?),
        ),
        (
            "fusion",
            Arc::new(LogOddsFusionQuery::with_clauses(two(&rare))?),
        ),
        (
            "fusion phrase",
            Arc::new(LogOddsFusionQuery::with_clauses(two(&phrase))?),
        ),
    ])
}

fn scorer(weight: &Arc<dyn Weight>, ctx: &LeafReaderContext) -> Result<Box<dyn Scorer>> {
    Ok(weight.scorer(ctx)?.expect("a scorer, as the first time"))
}

/// Each scorer's own iterator, and the same one behind `ScorerAsIterator`; for
/// a two-phase scorer, its approximation, and the same one behind
/// `ScorerAsTwoPhaseIterator`.
fn scorers(out: &mut String, searcher: &IndexSearcher, ctx: &LeafReaderContext) -> Result<()> {
    for (query_name, query) in queries()? {
        for (mode_name, mode) in [
            ("COMPLETE", ScoreMode::COMPLETE),
            ("COMPLETE_NO_SCORES", ScoreMode::COMPLETE_NO_SCORES),
            ("TOP_SCORES", ScoreMode::TOP_SCORES),
        ] {
            let weight =
                searcher.create_weight(searcher.rewrite(Arc::clone(&query))?, mode, 1.0)?;
            let name = format!("leaf {} {query_name} {mode_name}", ctx.ord());
            let Some(mut first) = weight.scorer(ctx)? else {
                writeln!(out, "{name} no scorer").unwrap();
                continue;
            };
            let two_phase = first.two_phase_iterator().is_some();
            let wraps = first.iterator().wraps_two_phase_iterator();
            writeln!(out, "{name} twoPhase={two_phase} wraps={wraps}").unwrap();
            constant_score_accepts(first, wraps, &name);

            let own = format!("{name} iterator");
            let mut lent = String::new();
            ops(&mut lent, &own, &|f| {
                f(scorer(&weight, ctx)?.iterator())?;
                Ok(true)
            })?;
            let mut adapted = String::new();
            ops(&mut adapted, &own, &|f| {
                f(&mut ScorerAsIterator::new(scorer(&weight, ctx)?))?;
                Ok(true)
            })?;
            assert_same("the scorer", &lent, "ScorerAsIterator", &adapted);
            out.push_str(&lent);

            if two_phase {
                let own = format!("{name} approximation");
                let mut lent = String::new();
                ops(&mut lent, &own, &|f| {
                    let mut scorer = scorer(&weight, ctx)?;
                    let two_phase = scorer.two_phase_iterator().expect("a two-phase view");
                    f(two_phase.approximation())?;
                    Ok(true)
                })?;
                let mut adapted = String::new();
                ops(&mut adapted, &own, &|f| {
                    f(ScorerAsTwoPhaseIterator::new(scorer(&weight, ctx)?).approximation())?;
                    Ok(true)
                })?;
                assert_same("the scorer", &lent, "ScorerAsTwoPhaseIterator", &adapted);
                out.push_str(&lent);
            }
        }
    }
    Ok(())
}

/// `ConstantScoreBulkScorer(float, ScoreMode, DocIdSetIterator)` refuses the
/// view of a two-phase iterator (`ConstantScoreBulkScorer.java`), and nothing
/// else. The class is package-private in Java, so its condition,
/// `TwoPhaseIterator.unwrap(iterator) != null`, is what the report compares.
fn constant_score_accepts(scorer: Box<dyn Scorer>, wraps: bool, name: &str) {
    let built = ConstantScoreBulkScorer::from_iterator(
        1.0,
        ScoreMode::COMPLETE_NO_SCORES,
        Box::new(ScorerAsIterator::new(scorer)),
    );
    match built.err() {
        None => assert!(!wraps, "{name}: a two-phase view was accepted"),
        Some(e) => {
            assert!(wraps, "{name}: refused with {e}");
            assert!(
                matches!(e.kind(), LuceneErrorKind::IllegalArgument { .. }),
                "{name}: {e}"
            );
            assert!(
                e.to_string()
                    .contains("Iterator must not wrap a TwoPhaseIterator"),
                "{name}: {e}"
            );
        }
    }
}

fn values(out: &mut String, ctx: &LeafReaderContext) -> Result<()> {
    let leaf = ctx.leaf_reader();
    let name = format!("leaf {} ", ctx.ord());
    ops(out, &format!("{name}float vectors"), &|f| {
        let Some(values) = leaf.get_float_vector_values("fvec")? else {
            return Ok(false);
        };
        let Some(mut scorer) = values.scorer(&[1.0, 2.0, 3.0, 4.0])? else {
            return Ok(false);
        };
        f(scorer.iterator())?;
        Ok(true)
    })?;
    ops(out, &format!("{name}byte vectors"), &|f| {
        let Some(values) = leaf.get_byte_vector_values("bvec")? else {
            return Ok(false);
        };
        let Some(mut scorer) = values.scorer(&[1, 2, 3, 4])? else {
            return Ok(false);
        };
        f(scorer.iterator())?;
        Ok(true)
    })?;
    for suffix in ["", " gaps"] {
        ops(out, &format!("{name}numeric{suffix}"), &|f| {
            let values = leaf.get_numeric_doc_values(&format!("numeric{suffix}"))?;
            values.map_or(Ok(false), |mut v| f(&mut *v).map(|()| true))
        })?;
        ops(out, &format!("{name}binary{suffix}"), &|f| {
            let values = leaf.get_binary_doc_values(&format!("binary{suffix}"))?;
            values.map_or(Ok(false), |mut v| f(&mut *v).map(|()| true))
        })?;
        ops(out, &format!("{name}sorted{suffix}"), &|f| {
            let values = leaf.get_sorted_doc_values(&format!("sorted{suffix}"))?;
            values.map_or(Ok(false), |mut v| f(&mut *v).map(|()| true))
        })?;
        ops(out, &format!("{name}set{suffix}"), &|f| {
            let values = leaf.get_sorted_set_doc_values(&format!("set{suffix}"))?;
            values.map_or(Ok(false), |mut v| f(&mut *v).map(|()| true))
        })?;
    }
    for field in ["multi", "gaps"] {
        ops(out, &format!("{name}sorted numeric {field}"), &|f| {
            let values = leaf.get_sorted_numeric_doc_values(field)?;
            values.map_or(Ok(false), |mut v| f(&mut *v).map(|()| true))
        })?;
        // The values of the document `into_bit_set` stops on, which a sparse
        // field reads again from the first even when it does not move.
        for length in [0, 1, 200] {
            if let Some(mut values) = leaf.get_sorted_numeric_doc_values(field)? {
                let doc = values.advance(130)?;
                let before = values.next_value()?;
                let mut bits = FixedBitSet::new(length as usize + 1);
                values.into_bit_set(doc + length, &mut bits, doc)?;
                let (then, after) = (values.doc_id(), values.next_value()?);
                writeln!(
                    out,
                    "{name}reread {field} {length} doc={doc} {before} then doc={then} {after}"
                )
                .unwrap();
            }
        }
    }
    for field in ["single", "multi", "gaps"] {
        for selector in [
            SortedNumericSelectorType::MIN,
            SortedNumericSelectorType::MAX,
        ] {
            for (numeric_name, numeric) in [
                ("LONG", SortFieldType::Long),
                ("FLOAT", SortFieldType::Float),
                ("DOUBLE", SortFieldType::Double),
            ] {
                let name = format!("{name}selector {field} {selector} {numeric_name}");
                ops(out, &name, &|f| {
                    let Some(values) = leaf.get_sorted_numeric_doc_values(field)? else {
                        return Ok(false);
                    };
                    let mut view = SortedNumericSelector::wrap(values, selector, numeric)?;
                    f(&mut *view)?;
                    Ok(true)
                })?;
            }
        }
    }
    Ok(())
}

/// One test's part of the report.
#[derive(Clone, Copy)]
enum Part {
    Scorers,
    Values,
}

fn values_report(dir: Arc<dyn Directory>) -> Result<String> {
    let mut out = String::new();
    let reader = directory_reader::open(dir)?;
    for ctx in (Arc::clone(&reader) as Arc<dyn IndexReader>).leaves()? {
        values(&mut out, &ctx)?;
    }
    reader.close()?;
    Ok(out)
}

fn scorers_report(dir: Arc<dyn Directory>) -> Result<String> {
    let mut out = String::new();
    ops(&mut out, "empty", &|f| {
        f(&mut doc_id_set_iterator::empty())?;
        Ok(true)
    })?;
    ops(&mut out, "matchall", &|f| {
        f(&mut doc_id_set_iterator::all(700)?)?;
        Ok(true)
    })?;
    ops(&mut out, "range", &|f| {
        f(&mut doc_id_set_iterator::range(100, 600)?)?;
        Ok(true)
    })?;
    let reader = directory_reader::open(dir)?;
    let index_reader = Arc::clone(&reader) as Arc<dyn IndexReader>;
    let searcher = IndexSearcher::new(Arc::clone(&index_reader))?;
    for ctx in index_reader.leaves()? {
        scorers(&mut out, &searcher, &ctx)?;
    }
    drop(searcher);
    reader.close()?;
    Ok(out)
}

fn java_report(work: &WorkDir, index: &std::path::Path, part: Part) -> String {
    let file = work.path().join("IteratorHandlesOracle.java");
    std::fs::write(&file, ORACLE).expect("write the Java source");
    let output = jvm_fixture::launch(
        Command::new("java")
            .current_dir(work.path())
            // Lucene's own `assert`s vouch that every call of the report is
            // legal.
            .arg("-ea")
            .arg("-Xmx512m")
            .arg("-cp")
            .arg(jvm_fixture::jar(LUCENE_10_6_1, "lucene-core"))
            .arg(&file)
            .arg(index)
            .arg(match part {
                Part::Scorers => "scorers",
                Part::Values => "values",
            }),
    )
    .output()
    .expect("a JDK 25 is required");
    assert!(
        output.status.success(),
        "IteratorHandlesOracle.java failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("the JVM prints UTF-8")
}

/// Panics with the first differing lines, and the number of them.
fn assert_same(left_name: &str, left: &str, right_name: &str, right: &str) {
    if left == right {
        return;
    }
    let differing: Vec<_> = left
        .lines()
        .zip(right.lines())
        .filter(|(l, r)| l != r)
        .collect();
    let mut diff = String::new();
    for (l, r) in differing.iter().take(40) {
        writeln!(diff, "  {left_name}: {l}\n  {right_name}: {r}").unwrap();
    }
    panic!(
        "{} lines differ ({left_name} {}, {right_name} {}):\n{diff}",
        differing.len(),
        left.lines().count(),
        right.lines().count()
    );
}

/// Compares `part` of both reports; `markers` are lines Java's must hold, so
/// that its comparison is not vacuous.
fn check(part: Part, markers: &[&str]) {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let work = WorkDir::new("iterator-handles-10-6-1");
    let path = work.path().join("index");
    std::fs::create_dir_all(&path).unwrap();
    let dir: Arc<dyn Directory> = Arc::new(FSDirectory::open(&path).unwrap());
    write_index(Arc::clone(&dir)).unwrap();
    let rust = match part {
        Part::Scorers => scorers_report(dir),
        Part::Values => values_report(dir),
    }
    .unwrap();
    let java = java_report(&work, &path, part);
    for text in markers {
        assert!(java.contains(text), "Lucene's report misses {text:?}");
    }
    assert_same("java", &java, "rucene", &rust);
}

#[test]
fn iterators_of_scorers_match_lucene_10_6_1() {
    check(
        Part::Scorers,
        &[
            "leaf 0 term every COMPLETE iterator start=0 doc=0 run=2",
            "leaf 0 synonym COMPLETE iterator start=0 doc=0 run=256\n",
            "leaf 0 phrase COMPLETE twoPhase=true wraps=true",
            "leaf 0 term run COMPLETE twoPhase=false wraps=false",
        ],
    );
}

#[test]
fn iterators_of_values_match_lucene_10_6_1() {
    check(
        Part::Values,
        &[
            "leaf 0 float vectors start=0 doc=0 run=1\n",
            "leaf 0 selector single MIN LONG start=0 doc=0 run=6000\n",
            "leaf 0 numeric start=0 doc=0 run=6000\n",
            "leaf 0 numeric gaps start=0 doc=0 run=64\n",
            "leaf 0 set gaps start=0 doc=0 run=64\n",
            "leaf 0 selector single MIN DOUBLE start=0 doc=0 run=1\n",
            "leaf 2 float vectors null",
        ],
    );
}
