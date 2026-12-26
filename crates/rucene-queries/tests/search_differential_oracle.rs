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

//! Randomised differential runs of the search core against Lucene 10.6.1 (rmp
//! #710, #711, #712, #764, #765, #766, #771, #772, #773 and #774).
//!
//! Rucene writes an index; Lucene and Rucene open it and run the same queries,
//! given as S-expressions ([`Parser`] and its Java twin). For each query both
//! sides print one line per way of running it (see [`run`]):
//!
//! * `count`, the top ten hits with their scores, and two explanations;
//! * the bulk scorer of every leaf in the three score modes, over the whole
//!   leaf and over random windows: every `collect`, `collectRange` and
//!   `collect(DocIdStream)` call, with the bits of every score;
//! * the scorer of every leaf, moved by a random sequence of `nextDoc`,
//!   `advance`, `docIDRunEnd`, `intoBitSet`, `intoArray` and `applyMask`, both
//!   as an iterator and through its two-phase view;
//! * the batches of `nextDocsAndScores`;
//! * the same with every clause cached.
//!
//! `trk` clauses log every call to their iterators, so a conjunction must also
//! move and confirm its clauses in Lucene's order.
//!
//! A line holds the number of events, their hash and the first twelve. To see
//! every event of query `n` of a test, set `RUCENE_DIFFERENTIAL_FULL=n`.

mod query_oracle;

use std::any::Any;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use query_oracle::jvm_fixture::{self, LUCENE_10_6_1};
use query_oracle::{java_errors, lucene_jars_on, pin_hash_seed, WorkDir};
use randomizedtesting::jdk::random::{JdkRandom, Random};
use rucene::codecs::{register_codec, Lucene104Codec};
use rucene::document::{
    BinaryDocValuesField, Document, KnnByteVectorField, KnnFloatVectorField, LongField, LongPoint,
    NumericDocValuesField, SortedDocValuesField, SortedNumericDocValuesField,
    SortedSetDocValuesField, Store, StringField, TextField,
};
use rucene::error::{LuceneError, Result};
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::NoMergePolicy;
use rucene::index::postings_enum::DocAndFloatFeatureBuffer;
use rucene::index::{IndexReader, LeafReaderContext, Term};
use rucene::search::disjunction_max_query::DisjunctionMaxQuery;
use rucene::search::doc_id_stream::DocIdStream;
use rucene::search::field_exists_query::FieldExistsQuery;
use rucene::search::index_or_doc_values_query::IndexOrDocValuesQuery;
use rucene::search::index_searcher::IndexSearcher;
use rucene::search::index_sort_sorted_numeric_doc_values_range_query::IndexSortSortedNumericDocValuesRangeQuery;
use rucene::search::log_odds_fusion_query::LogOddsFusionQuery;
use rucene::search::lru_query_cache::LRUQueryCache;
use rucene::search::match_all_docs_query::MatchAllDocsQuery;
use rucene::search::multi_term_query::constant_score_blended_rewrite;
use rucene::search::phrase_query::PhraseQuery;
use rucene::search::prefix_query::PrefixQuery;
use rucene::search::query_cache::QueryCachingPolicy;
use rucene::search::query_visitor::QueryVisitor;
use rucene::search::regexp_query::{DefaultProvider, RegexpQuery};
use rucene::search::scorable::Scorable;
use rucene::search::scorer::Scorer;
use rucene::search::scorer_supplier::ScorerSupplier;
use rucene::search::segment_cacheable::SegmentCacheable;
use rucene::search::similarities::Explanation;
use rucene::search::term_in_set_query::TermInSetQuery;
use rucene::search::total_hits::TotalHitsRelation;
use rucene::search::weight::Weight;
use rucene::search::SynonymQueryBuilder;
use rucene::search::{
    double_values_source, BooleanQueryBuilder, BoostQuery, CollectionResult, ConstantScoreQuery,
    ConstantScoreScorer, DocIdSetIterator, LeafCollector, MatchNoDocsQuery, Occur, Query,
    ScoreMode, Sort, SortField, SortFieldType, TermQuery, TwoPhaseIterator, NO_MORE_DOCS,
};
use rucene::store::{Directory, FSDirectory};
use rucene::util::automaton::RegExp;
use rucene::util::{BytesRef, FixedBitSet};
use rucene_queries::function::function_score_query::FunctionScoreQuery;
use rucene_queries::spans::span_near_query::SpanNearQuery;
use rucene_queries::spans::span_query::SpanQuery;
use rucene_queries::spans::span_term_query::SpanTermQuery;

// ---------------------------------------------------------------------------
// Logs
// ---------------------------------------------------------------------------

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x100_0000_01b3;

/// The events of one run: their count, their hash and the first ones.
struct Events {
    full: bool,
    hash: u64,
    count: u64,
    head: String,
}

/// The log the collector and the tracked iterators of a run share.
#[derive(Clone)]
struct Log(Arc<Mutex<Events>>);

impl std::fmt::Debug for Log {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Log")
    }
}

impl Log {
    fn new() -> Log {
        Log(Arc::new(Mutex::new(Events {
            full: false,
            hash: FNV_OFFSET,
            count: 0,
            head: String::new(),
        })))
    }

    fn events(&self) -> MutexGuard<'_, Events> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn reset(&self, full: bool) {
        *self.events() = Events {
            full,
            hash: FNV_OFFSET,
            count: 0,
            head: String::new(),
        };
    }

    fn add(&self, event: &str) {
        const HEAD: u64 = 12;
        let mut events = self.events();
        for unit in event
            .encode_utf16()
            .chain(std::iter::once(u16::from(b'\n')))
        {
            events.hash = (events.hash ^ u64::from(unit)).wrapping_mul(FNV_PRIME);
        }
        if events.count < HEAD || events.full {
            events.head.push(' ');
            events.head.push_str(event);
        }
        events.count += 1;
    }

    fn text(&self) -> String {
        let events = self.events();
        format!("{} #{:x}{}", events.count, events.hash, events.head)
    }
}

fn digest(docs: &[i32]) -> u64 {
    docs.iter().fold(FNV_OFFSET, |hash, &doc| {
        (hash ^ i64::from(doc) as u64).wrapping_mul(FNV_PRIME)
    })
}

fn digest_bits(bits: &FixedBitSet, offset: i32) -> String {
    let docs: Vec<i32> = (0..bits.length())
        .filter(|&bit| bits.get(bit))
        .map(|bit| offset + bit as i32)
        .collect();
    format!("{}:{:x}", docs.len(), digest(&docs))
}

// ---------------------------------------------------------------------------
// The runs
// ---------------------------------------------------------------------------

/// Caches every query but the `BooleanQuery`s.
#[derive(Debug)]
struct CacheClauses;

impl QueryCachingPolicy for CacheClauses {
    fn on_use(&self, _query: &dyn Query) {}

    fn should_cache(&self, query: &dyn Query) -> Result<bool> {
        Ok(query.java_class_name() != "org.apache.lucene.search.BooleanQuery")
    }
}

/// `Math.min(maxDoc, min + 1 + random.nextInt(bound))`.
fn window_end(random: &JdkRandom, max_doc: i32, min: i32, bound: i32) -> i32 {
    max_doc.min(min + 1 + random.next_int_bound(bound))
}

fn run(
    reader: &Arc<dyn IndexReader>,
    n: usize,
    text: &str,
    seed: i64,
    full: bool,
    log: &Log,
    out: &mut String,
) -> Result<()> {
    let query = Parser::new(text, log).query()?;
    writeln!(out, "Q{n} {text}").expect("write to a String");
    let mut line = |name: String| writeln!(out, "{name} {}", log.text()).expect("write");

    let mut plain = IndexSearcher::new(Arc::clone(reader))?;
    plain.set_query_cache(None);
    log.reset(full);
    let count = plain.count(Arc::clone(&query))?;
    line(format!("count {count}"));
    log.reset(full);
    let top = plain.search(Arc::clone(&query), 10)?;
    for hit in &top.score_docs {
        log.add(&format!("h{}:{:x}", hit.doc, hit.score.to_bits()));
    }
    let relation = match top.total_hits.relation() {
        TotalHitsRelation::EQUAL_TO => "EQUAL_TO",
        TotalHitsRelation::GREATER_THAN_OR_EQUAL_TO => "GREATER_THAN_OR_EQUAL_TO",
    };
    line(format!("top {relation} {}", top.total_hits.value()));

    for (mode, name) in [
        (ScoreMode::COMPLETE, "COMPLETE"),
        (ScoreMode::COMPLETE_NO_SCORES, "COMPLETE_NO_SCORES"),
        (ScoreMode::TOP_SCORES, "TOP_SCORES"),
    ] {
        let weight = weight(&plain, &query, mode)?;
        log.reset(full);
        bulk(reader, &weight, mode, None, log)?;
        line(format!("bulk {name}"));
        log.reset(full);
        bulk(reader, &weight, mode, Some(JdkRandom::new(seed)), log)?;
        line(format!("windows {name}"));
        log.reset(full);
        scorers(reader, &weight, &JdkRandom::new(seed), log)?;
        line(format!("scorer {name}"));
        if mode != ScoreMode::COMPLETE_NO_SCORES {
            log.reset(full);
            batches(reader, &weight, &JdkRandom::new(seed), log)?;
            line(format!("batches {name}"));
        }
    }

    let mut cached = IndexSearcher::new(Arc::clone(reader))?;
    cached.set_query_cache(Some(Arc::new(LRUQueryCache::with_predicate(
        1000,
        1 << 28,
        Arc::new(|_context: &LeafReaderContext| true),
        f32::INFINITY,
    )?)));
    cached.set_query_caching_policy(Arc::new(CacheClauses));
    for pass in 0..2 {
        let weight = weight(&cached, &query, ScoreMode::COMPLETE_NO_SCORES)?;
        log.reset(full);
        bulk(reader, &weight, ScoreMode::COMPLETE_NO_SCORES, None, log)?;
        line(format!("cached {pass}"));
        log.reset(full);
        scorers(reader, &weight, &JdkRandom::new(seed), log)?;
        line(format!("cachedscorer {pass}"));
    }

    let random = JdkRandom::new(seed);
    for _ in 0..2 {
        let doc = random.next_int_bound(reader.max_doc());
        log.reset(full);
        let explanation = plain.explain(Arc::clone(&query), doc)?;
        log.add(&explanation_text(
            &explanation,
            0,
            text.rfind("(b ").is_some_and(|at| at > 0),
        ));
        line(format!("explain {doc}"));
    }
    Ok(())
}

/// The text of an explanation, with '|' for the line ends. `sorted` orders the
/// details of each node: rewriting a boolean query may add its clauses in the
/// order of a hash set, and the hash of a nested boolean query is made of
/// identity hashes, which no two JVM runs have to share.
fn explanation_text(explanation: &Explanation, depth: usize, sorted: bool) -> String {
    let mut details: Vec<String> = explanation
        .details()
        .iter()
        .map(|detail| explanation_text(detail, depth + 1, sorted))
        .collect();
    if sorted {
        details.sort();
    }
    format!(
        "{}{} = {}|{}",
        "  ".repeat(depth),
        explanation.value(),
        explanation.description(),
        details.concat()
    )
}

fn weight(
    searcher: &IndexSearcher,
    query: &Arc<dyn Query>,
    mode: ScoreMode,
) -> Result<Arc<dyn Weight>> {
    let query = Arc::clone(query);
    let rewritten = if mode.needs_scores() {
        searcher.rewrite(query)?
    } else {
        searcher.rewrite(Arc::new(ConstantScoreQuery::new(query)))?
    };
    searcher.create_weight(rewritten, mode, 1.0)
}

/// Logs every call it receives, with the scores when the score mode has them.
struct LoggingCollector {
    log: Log,
    mode: ScoreMode,
    collected: i32,
    min_competitive: f32,
}

impl LeafCollector for LoggingCollector {
    fn set_scorer(&mut self, scorer: &mut dyn Scorable) -> Result<()> {
        if self.mode == ScoreMode::TOP_SCORES && self.min_competitive > 0.0 {
            scorer.set_min_competitive_score(self.min_competitive)?;
        }
        Ok(())
    }

    fn collect(&mut self, doc: i32, scorer: &mut dyn Scorable) -> CollectionResult<()> {
        if !self.mode.needs_scores() {
            self.log.add(&format!("c{doc}"));
            return Ok(());
        }
        let score = scorer.score()?;
        self.log.add(&format!("c{doc}:{:x}", score.to_bits()));
        if self.mode == ScoreMode::TOP_SCORES {
            self.collected += 1;
            if self.collected % 16 == 0 && score > self.min_competitive {
                self.min_competitive = score;
                scorer.set_min_competitive_score(score)?;
            }
        }
        Ok(())
    }

    fn collect_range(
        &mut self,
        min: i32,
        max: i32,
        _scorer: &mut dyn Scorable,
    ) -> CollectionResult<()> {
        self.log.add(&format!("r{min}-{max}"));
        Ok(())
    }

    fn collect_stream(
        &mut self,
        stream: &mut dyn DocIdStream,
        _scorer: &mut dyn Scorable,
    ) -> CollectionResult<()> {
        let mut docs = Vec::new();
        let mut buffer = [0; 64];
        let mut size = stream.into_array(&mut buffer);
        while size != 0 {
            docs.extend_from_slice(&buffer[..size]);
            size = stream.into_array(&mut buffer);
        }
        self.log
            .add(&format!("s{}:{:x}", docs.len(), digest(&docs)));
        Ok(())
    }
}

/// The bulk scorer of each leaf, over the whole leaf or over random windows.
fn bulk(
    reader: &Arc<dyn IndexReader>,
    weight: &Arc<dyn Weight>,
    mode: ScoreMode,
    random: Option<JdkRandom>,
    log: &Log,
) -> Result<()> {
    for context in Arc::clone(reader).leaves()? {
        let Some(mut scorer) = weight.bulk_scorer(&context)? else {
            log.add("null");
            continue;
        };
        log.add(&format!("cost{}", scorer.cost()));
        let mut collector = LoggingCollector {
            log: log.clone(),
            mode,
            collected: 0,
            min_competitive: 0.0,
        };
        let live_docs = context.leaf_reader().get_live_docs();
        let max_doc = context.leaf_reader().max_doc();
        let mut min = 0;
        while min < max_doc {
            let max = random
                .as_ref()
                .map_or(max_doc, |random| window_end(random, max_doc, min, 6000));
            let next = scorer
                .score(&mut collector, live_docs.as_deref(), min, max)
                .map_err(|e| e.into_lucene_error())?;
            log.add(&format!("n{next}"));
            min = max;
        }
    }
    Ok(())
}

/// The scorer of each leaf, moved by a random sequence of calls.
fn scorers(
    reader: &Arc<dyn IndexReader>,
    weight: &Arc<dyn Weight>,
    random: &JdkRandom,
    log: &Log,
) -> Result<()> {
    for context in Arc::clone(reader).leaves()? {
        let max_doc = context.leaf_reader().max_doc();
        for approximation in [false, true] {
            let Some(mut scorer) = weight.scorer(&context)? else {
                log.add("null");
                continue;
            };
            log.add(&format!("cost{}", scorer.iterator().cost()));
            if !approximation {
                walk(scorer.iterator(), max_doc, random, log)?;
            } else if let Some(two_phase) = scorer.two_phase_iterator() {
                log.add(&format!("match{:x}", two_phase.match_cost().to_bits()));
                log.add(&format!("cost{}", two_phase.approximation().cost()));
                walk_two_phase(two_phase, max_doc, random, log)?;
            }
        }
    }
    Ok(())
}

fn advance_randomly(
    iterator: &mut dyn DocIdSetIterator,
    random: &JdkRandom,
    log: &Log,
) -> Result<()> {
    let doc = match random.next_int_bound(4) {
        0 => iterator.advance(iterator.doc_id() + 1 + random.next_int_bound(300))?,
        1 => iterator.advance(iterator.doc_id() + 1 + random.next_int_bound(3000))?,
        _ => iterator.next_doc()?,
    };
    log.add(&format!("d{doc}"));
    Ok(())
}

/// The end of the window of the next bulk call from `doc`.
fn random_up_to(random: &JdkRandom, max_doc: i32, doc: i32) -> i32 {
    let bound = if random.next_boolean() { 100 } else { 6000 };
    window_end(random, max_doc, doc, bound)
}

fn walk(
    iterator: &mut dyn DocIdSetIterator,
    max_doc: i32,
    random: &JdkRandom,
    log: &Log,
) -> Result<()> {
    advance_randomly(iterator, random, log)?;
    for _ in 0..300 {
        let doc = iterator.doc_id();
        if doc == NO_MORE_DOCS {
            break;
        }
        let up_to = random_up_to(random, max_doc, doc);
        match random.next_int_bound(8) {
            0 => {
                let mut bits = FixedBitSet::new((up_to - doc) as usize);
                iterator.into_bit_set(up_to, &mut bits, doc)?;
                log.add(&format!(
                    "b{}>{}",
                    digest_bits(&bits, doc),
                    iterator.doc_id()
                ));
            }
            1 => {
                let mut docs = vec![0; 1 + random.next_int_bound(600) as usize];
                let size = iterator.into_array(up_to, &mut docs)?;
                log.add(&format!(
                    "a{size}:{:x}>{}",
                    digest(&docs[..size]),
                    iterator.doc_id()
                ));
            }
            2 | 3 => log.add(&format!("e{}", iterator.doc_id_run_end()?)),
            _ => advance_randomly(iterator, random, log)?,
        }
    }
    Ok(())
}

fn walk_two_phase(
    two_phase: &mut dyn TwoPhaseIterator,
    max_doc: i32,
    random: &JdkRandom,
    log: &Log,
) -> Result<()> {
    advance_randomly(two_phase.approximation(), random, log)?;
    for _ in 0..300 {
        let doc = two_phase.approximation().doc_id();
        if doc == NO_MORE_DOCS {
            break;
        }
        let up_to = random_up_to(random, max_doc, doc);
        match random.next_int_bound(6) {
            0 => {
                let mut bits = FixedBitSet::new((up_to - doc) as usize);
                two_phase.into_bit_set(up_to, &mut bits, doc)?;
                log.add(&format!(
                    "b{}>{}",
                    digest_bits(&bits, doc),
                    two_phase.approximation().doc_id()
                ));
            }
            1 => {
                let mut bits = FixedBitSet::new((up_to - doc) as usize);
                for bit in 0..bits.length() {
                    if random.next_int_bound(3) != 0 {
                        bits.set(bit);
                    }
                }
                two_phase.apply_mask(up_to, &mut bits, doc)?;
                log.add(&format!(
                    "m{}>{}",
                    digest_bits(&bits, doc),
                    two_phase.approximation().doc_id()
                ));
            }
            _ => {
                let matches = two_phase.matches()?;
                log.add(&format!("?{matches}"));
                if matches {
                    log.add(&format!("e{}", two_phase.doc_id_run_end()?));
                }
                let approximation = two_phase.approximation();
                log.add(&format!("e{}", approximation.doc_id_run_end()?));
                advance_randomly(approximation, random, log)?;
            }
        }
    }
    Ok(())
}

/// The batches of `Scorer#nextDocsAndScores`.
fn batches(
    reader: &Arc<dyn IndexReader>,
    weight: &Arc<dyn Weight>,
    random: &JdkRandom,
    log: &Log,
) -> Result<()> {
    for context in Arc::clone(reader).leaves()? {
        let Some(mut scorer) = weight.scorer(&context)? else {
            log.add("null");
            continue;
        };
        let max_doc = context.leaf_reader().max_doc();
        let live_docs = context.leaf_reader().get_live_docs();
        let mut buffer = DocAndFloatFeatureBuffer::new();
        scorer.iterator().next_doc()?;
        while scorer.doc_id() != NO_MORE_DOCS {
            let up_to = window_end(random, max_doc, scorer.doc_id(), 6000);
            scorer.next_docs_and_scores(up_to, live_docs.as_deref(), &mut buffer)?;
            let scores = buffer.features[..buffer.size]
                .iter()
                .fold(0i64, |hash, feature| {
                    hash.wrapping_mul(31)
                        .wrapping_add(i64::from(feature.to_bits() as i32))
                });
            log.add(&format!(
                "n{}:{:x}:{scores:x}>{}",
                buffer.size,
                digest(&buffer.docs[..buffer.size]),
                scorer.doc_id()
            ));
        }
    }
    Ok(())
}

/// The iterators of the index: postings, impacts, doc values, norms and
/// vectors.
fn handles(reader: &Arc<dyn IndexReader>, seed: i64, log: &Log, out: &mut String) -> Result<()> {
    for context in Arc::clone(reader).leaves()? {
        let leaf = context.leaf_reader();
        for (field, term) in [
            ("tag", "t0"),
            ("tag", "t1"),
            ("tag", "t2"),
            ("body", "w0"),
            ("body", "w5"),
        ] {
            for flags in [
                rucene::index::POSTINGS_ENUM_NONE,
                rucene::index::POSTINGS_ENUM_FREQS,
                rucene::index::POSTINGS_ENUM_POSITIONS,
            ] {
                for impacts in [false, true] {
                    if impacts && flags == rucene::index::POSTINGS_ENUM_NONE && field == "body" {
                        // Lucene's impacts cannot move without frequencies.
                        continue;
                    }
                    log.reset(false);
                    let mut terms_enum = match leaf.terms(field)? {
                        Some(terms) => Some(terms.iterator()?),
                        None => None,
                    };
                    let mut iterator: Option<Box<dyn DocIdSetIterator>> = None;
                    if let Some(terms_enum) = terms_enum.as_mut() {
                        if terms_enum.seek_exact(&bytes(term))? {
                            iterator = Some(if impacts {
                                terms_enum.impacts(flags)?
                            } else {
                                terms_enum.postings(None, flags)?.expect("postings")
                            });
                        }
                    }
                    log_handle(iterator, leaf.max_doc(), seed, log)?;
                    writeln!(
                        out,
                        "postings {field} {term} {flags} {impacts} {}",
                        log.text()
                    )
                    .expect("write");
                }
            }
        }
        let mut handle = |name: &str, iterator: Option<Box<dyn DocIdSetIterator>>| -> Result<()> {
            log.reset(false);
            log_handle(iterator, leaf.max_doc(), seed, log)?;
            writeln!(out, "values {name} {}", log.text()).expect("write");
            Ok(())
        };
        handle("n", leaf.get_numeric_doc_values("n")?.map(|v| v as _))?;
        handle("nu", leaf.get_numeric_doc_values("nu")?.map(|v| v as _))?;
        handle(
            "ns",
            leaf.get_sorted_numeric_doc_values("ns")?.map(|v| v as _),
        )?;
        handle("s", leaf.get_sorted_doc_values("s")?.map(|v| v as _))?;
        handle("ss", leaf.get_sorted_set_doc_values("ss")?.map(|v| v as _))?;
        handle("bin", leaf.get_binary_doc_values("bin")?.map(|v| v as _))?;
        handle("body", leaf.get_norm_values("body")?.map(|v| v as _))?;
        for field in ["v", "vd"] {
            let iterator = match leaf.get_float_vector_values(field)? {
                Some(values) => Some(values.iterator()? as Box<dyn DocIdSetIterator>),
                None => None,
            };
            handle(field, iterator)?;
        }
        let iterator = match leaf.get_byte_vector_values("bv")? {
            Some(values) => Some(values.iterator()? as Box<dyn DocIdSetIterator>),
            None => None,
        };
        handle("bv", iterator)?;
    }
    Ok(())
}

fn log_handle(
    iterator: Option<Box<dyn DocIdSetIterator>>,
    max_doc: i32,
    seed: i64,
    log: &Log,
) -> Result<()> {
    match iterator {
        None => log.add("null"),
        Some(mut iterator) => {
            log.add(&format!("cost{}", iterator.cost()));
            walk(&mut *iterator, max_doc, &JdkRandom::new(seed), log)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Queries
// ---------------------------------------------------------------------------

fn bytes(text: &str) -> BytesRef {
    BytesRef::from_char_sequence(text)
}

fn term(field: &str, text: &str) -> Term {
    Term::new(field.to_string(), bytes(text))
}

/// Builds a query from its S-expression; see `Parser` of
/// `SearchDifferentialOracle.java`.
struct Parser {
    tokens: Vec<String>,
    next: usize,
    log: Log,
}

impl Parser {
    fn new(text: &str, log: &Log) -> Parser {
        Parser {
            tokens: text
                .replace('(', " ( ")
                .replace(')', " ) ")
                .split_whitespace()
                .map(str::to_string)
                .collect(),
            next: 0,
            log: log.clone(),
        }
    }

    fn token(&mut self) -> String {
        self.next += 1;
        self.tokens[self.next - 1].clone()
    }

    fn number(&mut self) -> i64 {
        self.token().parse().expect("a number")
    }

    fn more(&self) -> bool {
        self.tokens[self.next] != ")"
    }

    fn bound(&mut self) -> Option<BytesRef> {
        let text = self.token();
        (text != "*").then(|| bytes(&text))
    }

    fn values(&mut self) -> Vec<BytesRef> {
        let mut values = Vec::new();
        while self.more() {
            values.push(bytes(&self.token()));
        }
        values
    }

    fn numbers(&mut self) -> Vec<i64> {
        let mut values = Vec::new();
        while self.more() {
            values.push(self.number());
        }
        values
    }

    fn queries(&mut self) -> Result<Vec<Arc<dyn Query>>> {
        let mut queries = Vec::new();
        while self.more() {
            queries.push(self.query()?);
        }
        Ok(queries)
    }

    fn expect(&mut self, token: &str) {
        assert_eq!(self.token(), token, "before token {}", self.next);
    }

    fn query(&mut self) -> Result<Arc<dyn Query>> {
        self.expect("(");
        let head = self.token();
        let query = self.body(&head)?;
        self.expect(")");
        Ok(query)
    }

    fn body(&mut self, head: &str) -> Result<Arc<dyn Query>> {
        Ok(match head {
            "all" => Arc::new(MatchAllDocsQuery::instance()),
            "none" => Arc::new(MatchNoDocsQuery::new("none")),
            "t" => {
                let (field, text) = (self.token(), self.token());
                Arc::new(TermQuery::new(term(&field, &text)))
            }
            "pt" => {
                let (field, min, max) = (self.token(), self.number(), self.number());
                LongPoint::new_range_query(&field, &[min], &[max])?
            }
            "pt2" => {
                let field = self.token();
                let lower = [self.number(), self.number()];
                let upper = [self.number(), self.number()];
                LongPoint::new_range_query(&field, &lower, &upper)?
            }
            "lf" => {
                let (field, min, max) = (self.token(), self.number(), self.number());
                LongField::new_range_query(&field, min, max)?
            }
            "dv" => {
                let (field, min, max) = (self.token(), self.number(), self.number());
                NumericDocValuesField::new_slow_range_query(&field, min, max)
            }
            "dvs" => {
                let field = self.token();
                NumericDocValuesField::new_slow_set_query(&field, &self.numbers())
            }
            "mdv" => {
                let (field, min, max) = (self.token(), self.number(), self.number());
                SortedNumericDocValuesField::new_slow_range_query(&field, min, max)
            }
            "mdvs" => {
                let field = self.token();
                SortedNumericDocValuesField::new_slow_set_query(&field, &self.numbers())
            }
            "sr" | "ssr" => {
                let (field, lower, upper) = (self.token(), self.bound(), self.bound());
                let (from, to) = (self.number() == 1, self.number() == 1);
                if head == "sr" {
                    SortedDocValuesField::new_slow_range_query(&field, lower, upper, from, to)
                } else {
                    SortedSetDocValuesField::new_slow_range_query(&field, lower, upper, from, to)
                }
            }
            "sq" => {
                let field = self.token();
                SortedDocValuesField::new_slow_set_query(&field, self.values())?
            }
            "ssq" => {
                let field = self.token();
                SortedSetDocValuesField::new_slow_set_query(&field, self.values())?
            }
            "iodv" => {
                let (field, min, max) = (self.token(), self.number(), self.number());
                Arc::new(IndexOrDocValuesQuery::new(
                    LongPoint::new_range_query(&field, &[min], &[max])?,
                    SortedNumericDocValuesField::new_slow_range_query(&field, min, max),
                ))
            }
            "issn" => {
                let (field, min, max) = (self.token(), self.number(), self.number());
                Arc::new(IndexSortSortedNumericDocValuesRangeQuery::new(
                    &field,
                    min,
                    max,
                    SortedNumericDocValuesField::new_slow_range_query(&field, min, max),
                ))
            }
            "ph" => {
                let slop = self.number() as i32;
                let (field, first, second) = (self.token(), self.token(), self.token());
                Arc::new(PhraseQuery::with_slop(slop, &field, &[&first, &second])?)
            }
            "syn" => {
                let (field, first, second) = (self.token(), self.token(), self.token());
                let mut builder = SynonymQueryBuilder::new(Some(&field));
                builder.add_term(&term(&field, &first))?;
                builder.add_term(&term(&field, &second))?;
                Arc::new(builder.build())
            }
            "pre" => {
                let (field, text) = (self.token(), self.token());
                Arc::new(PrefixQuery::new(term(&field, &text))?)
            }
            "re" => {
                let (field, text) = (self.token(), self.token());
                Arc::new(RegexpQuery::new(term(&field, &text))?)
            }
            "nfa" => {
                let (field, text) = (self.token(), self.token());
                Arc::new(RegexpQuery::with_everything(
                    term(&field, &text),
                    RegExp::ALL,
                    0,
                    &DefaultProvider,
                    0,
                    constant_score_blended_rewrite(),
                    false,
                )?)
            }
            "tis" => {
                let field = self.token();
                Arc::new(TermInSetQuery::new(field, self.values())?)
            }
            "ex" => Arc::new(FieldExistsQuery::new(&self.token())),
            "cs" => Arc::new(ConstantScoreQuery::new(self.query()?)),
            "bo" => {
                let query = self.query()?;
                Arc::new(BoostQuery::new(query, self.number() as f32 / 4.0)?)
            }
            "dm" => Arc::new(DisjunctionMaxQuery::new(self.queries()?, 0.25)?),
            "lo" => Arc::new(LogOddsFusionQuery::new(
                self.queries()?,
                0.5,
                None,
                None,
                None,
            )?),
            "fs" => Arc::new(FunctionScoreQuery::new(
                self.query()?,
                double_values_source::from_long_field("n"),
            )),
            "sn" => Arc::new(self.span_near()?),
            "trk" => Arc::new(Tracked {
                id: self.token(),
                modulus: self.number() as i32,
                rest: self.number() as i32,
                cost: self.number(),
                two_phase_mod: self.number() as i32,
                match_cost: self.number() as f32,
                log: self.log.clone(),
            }),
            "b" => {
                let mut builder = BooleanQueryBuilder::new();
                builder.set_minimum_number_should_match(self.number() as i32);
                while self.more() {
                    let occur = match self.token().as_str() {
                        "M" => Occur::MUST,
                        "F" => Occur::FILTER,
                        "S" => Occur::SHOULD,
                        "N" => Occur::MUST_NOT,
                        other => panic!("not an occur: {other}"),
                    };
                    builder.add(self.query()?, occur)?;
                }
                Arc::new(builder.build())
            }
            other => panic!("no query {other}"),
        })
    }

    /// The rest of `(sn slop inOrder span...)`; a span is a term of the field
    /// `body` or a nested `sn`.
    fn span_near(&mut self) -> Result<SpanNearQuery> {
        let slop = self.number() as i32;
        let in_order = self.number() == 1;
        let mut clauses: Vec<Arc<dyn SpanQuery>> = Vec::new();
        while self.more() {
            let token = self.token();
            if token == "(" {
                self.expect("sn");
                clauses.push(Arc::new(self.span_near()?));
                self.expect(")");
            } else {
                clauses.push(Arc::new(SpanTermQuery::new(term("body", &token))));
            }
        }
        SpanNearQuery::new(clauses, slop, in_order)
    }
}

/// Matches the documents whose ID modulo `modulus` is `rest`, and logs every
/// call to its iterator. With a `two_phase_mod`, a two-phase iterator confirms
/// the multiples of it.
#[derive(Debug, Clone)]
struct Tracked {
    id: String,
    modulus: i32,
    rest: i32,
    cost: i64,
    two_phase_mod: i32,
    match_cost: f32,
    log: Log,
}

impl Query for Tracked {
    fn to_query_string(&self, _field: &str) -> String {
        format!("tracked {}", self.id)
    }

    fn create_weight(
        &self,
        _searcher: &IndexSearcher,
        score_mode: ScoreMode,
        boost: f32,
    ) -> Result<Arc<dyn Weight>> {
        Ok(Arc::new(TrackedWeight {
            query: self.clone(),
            score_mode,
            score: boost,
        }))
    }

    fn visit(&self, visitor: &mut dyn QueryVisitor) {
        visitor.visit_leaf(self);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn query_eq(&self, other: &dyn Query) -> bool {
        other
            .as_any()
            .downcast_ref::<Tracked>()
            .is_some_and(|other| other.id == self.id)
    }

    fn query_hash(&self) -> i32 {
        rucene::util::java_collections::java_string_hash_code(&self.id)
    }
}

/// The anonymous `ConstantScoreWeight` of `Tracked.createWeight`.
#[derive(Debug)]
struct TrackedWeight {
    query: Tracked,
    score_mode: ScoreMode,
    score: f32,
}

impl SegmentCacheable for TrackedWeight {
    fn is_cacheable(&self, _ctx: &LeafReaderContext) -> bool {
        false
    }
}

impl Weight for TrackedWeight {
    fn get_query(&self) -> Arc<dyn Query> {
        Arc::new(self.query.clone())
    }

    /// `ConstantScoreWeight.explain`.
    fn explain(&self, context: &LeafReaderContext, doc: i32) -> Result<Explanation> {
        let mut supplier = self.scorer_supplier(context)?.expect("a supplier");
        let mut scorer = supplier.get(1)?;
        let exists = match scorer.two_phase_iterator() {
            Some(two_phase) => {
                two_phase.approximation().advance(doc)? == doc && two_phase.matches()?
            }
            None => scorer.iterator().advance(doc)? == doc,
        };
        let query = self.query.to_query_string("");
        Ok(if exists {
            assert_eq!(self.score, 1.0, "the runs explain at boost 1");
            Explanation::matched(self.score, query, Vec::new())
        } else {
            Explanation::no_match(format!("{query} doesn't match id {doc}"), Vec::new())
        })
    }

    fn scorer_supplier(
        &self,
        context: &LeafReaderContext,
    ) -> Result<Option<Box<dyn ScorerSupplier>>> {
        Ok(Some(Box::new(TrackedSupplier {
            query: self.query.clone(),
            score_mode: self.score_mode,
            score: self.score,
            max_doc: context.leaf_reader().max_doc(),
        })))
    }
}

struct TrackedSupplier {
    query: Tracked,
    score_mode: ScoreMode,
    score: f32,
    max_doc: i32,
}

impl ScorerSupplier for TrackedSupplier {
    fn get(&mut self, _lead_cost: i64) -> Result<Box<dyn Scorer>> {
        let iterator = TrackedIterator {
            query: self.query.clone(),
            max_doc: self.max_doc,
            doc: -1,
        };
        Ok(Box::new(if self.query.two_phase_mod == 0 {
            ConstantScoreScorer::from_iterator(self.score, self.score_mode, Box::new(iterator))
        } else {
            ConstantScoreScorer::from_two_phase(
                self.score,
                self.score_mode,
                Box::new(TrackedTwoPhase(iterator)),
            )
        }))
    }

    fn cost(&self) -> i64 {
        self.query.cost
    }
}

struct TrackedIterator {
    query: Tracked,
    max_doc: i32,
    doc: i32,
}

impl TrackedIterator {
    fn move_to(&mut self, target: i32) -> i32 {
        self.doc = if target >= self.max_doc {
            NO_MORE_DOCS
        } else {
            let doc = target + (self.query.rest - target).rem_euclid(self.query.modulus);
            if doc >= self.max_doc {
                NO_MORE_DOCS
            } else {
                doc
            }
        };
        self.doc
    }
}

impl DocIdSetIterator for TrackedIterator {
    fn doc_id(&self) -> i32 {
        self.doc
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.query.log.add(&format!("{}+", self.query.id));
        Ok(self.move_to(self.doc + 1))
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.query.log.add(&format!("{}>{target}", self.query.id));
        Ok(self.move_to(target))
    }

    fn cost(&self) -> i64 {
        self.query.cost
    }
}

struct TrackedTwoPhase(TrackedIterator);

impl TwoPhaseIterator for TrackedTwoPhase {
    fn approximation(&mut self) -> &mut dyn DocIdSetIterator {
        &mut self.0
    }

    fn approximation_ref(&self) -> &dyn DocIdSetIterator {
        &self.0
    }

    fn matches(&mut self) -> Result<bool> {
        let query = &self.0.query;
        query.log.add(&format!("{}?{}", query.id, self.0.doc));
        Ok(self.0.doc % query.two_phase_mod == 0)
    }

    fn match_cost(&self) -> f32 {
        self.0.query.match_cost
    }
}

// ---------------------------------------------------------------------------
// The indexes
// ---------------------------------------------------------------------------

/// How the index of a test is made.
struct Spec {
    seed: i64,
    docs: i32,
    segments: i32,
    /// The percentage of the documents that have each optional field.
    presence: i32,
    /// `Some(reverse)` sorts the index by the field `c`.
    index_sort: Option<bool>,
    /// Deletes about one document in this many.
    delete_one_in: Option<i32>,
}

fn write_index(spec: &Spec) -> Result<WorkDir> {
    pin_hash_seed();
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let work = WorkDir::new("search-differential");
    let dir: Arc<dyn Directory> = Arc::new(FSDirectory::open(work.path())?);
    let config = IndexWriterConfig::new();
    config.set_merge_policy(Some(NoMergePolicy::instance()))?;
    if let Some(reverse) = spec.index_sort {
        config.set_index_sort(Sort::new_fields(vec![SortField::new_reverse(
            Some("c".to_string()),
            SortFieldType::Long,
            reverse,
        )?])?)?;
    }
    let writer = IndexWriter::new(dir, config)?;
    let random = JdkRandom::new(spec.seed);
    let segment = spec.docs / spec.segments;
    for i in 0..spec.docs {
        writer.add_document(&document(spec, &random, i)?)?;
        if (i + 1) % segment == 0 {
            writer.commit()?;
        }
    }
    if let Some(one_in) = spec.delete_one_in {
        let mut terms: Vec<Term> = (0..spec.docs / one_in)
            .map(|_| term("id", &format!("d{}", random.next_int_bound(spec.docs))))
            .collect();
        // A run of deleted documents longer than a window.
        terms.extend((0..spec.docs.min(5000)).map(|i| term("id", &format!("d{}", i + 100))));
        writer.delete_documents_by_terms(terms)?;
    }
    writer.commit()?;
    writer.close()?;
    Ok(work)
}

fn document(spec: &Spec, random: &JdkRandom, i: i32) -> Result<Document> {
    let present = || random.next_int_bound(100) < spec.presence;
    let mut doc = Document::new();
    doc.add(StringField::new("id", format!("d{i}"), Store::NO)?);
    let words: Vec<String> = (0..1 + random.next_int_bound(12))
        .map(|_| {
            format!(
                "w{}",
                random.next_int_bound(10).min(random.next_int_bound(10))
            )
        })
        .collect();
    doc.add(TextField::new("body", words.join(" "), Store::NO)?);
    for (tag, per_mille) in [("t0", 990), ("t1", 500), ("t2", 50), ("t3", 3)] {
        if random.next_int_bound(1000) < per_mille {
            doc.add(StringField::new("tag", tag.to_string(), Store::NO)?);
        }
    }
    let n = i64::from(random.next_int_bound(100));
    doc.add(NumericDocValuesField::indexed_field("n", n));
    doc.add(LongPoint::new("p", &[n])?);
    doc.add(LongPoint::new(
        "p2",
        &[n, i64::from(random.next_int_bound(100))],
    )?);
    if present() {
        doc.add(NumericDocValuesField::new(
            "nu",
            i64::from(random.next_int_bound(1000)) * 10,
        ));
    }
    if present() {
        for _ in 0..1 + random.next_int_bound(3) {
            let value = i64::from(random.next_int_bound(50));
            doc.add(SortedNumericDocValuesField::indexed_field("ns", value));
            doc.add(LongPoint::new("ns", &[value])?);
        }
    }
    doc.add(LongField::new(
        "lf",
        i64::from(i / 10 + random.next_int_bound(20)),
        Store::NO,
    ));
    doc.add(NumericDocValuesField::indexed_field(
        "c",
        i64::from(i / 4 % 1500 + random.next_int_bound(3)),
    ));
    if present() {
        doc.add(SortedDocValuesField::indexed_field(
            "s",
            bytes(&format!("s{}", 10 + random.next_int_bound(40))),
        ));
    }
    if present() {
        for _ in 0..1 + random.next_int_bound(3) {
            let value = bytes(&format!("s{}", 10 + random.next_int_bound(40)));
            doc.add(SortedSetDocValuesField::indexed_field("ss", value.clone()));
            doc.add(SortedSetDocValuesField::new("su", value));
        }
    }
    if present() {
        doc.add(BinaryDocValuesField::new("bin", bytes("bytes")));
        doc.add(KnnFloatVectorField::with_euclidean(
            "v",
            vec![n as f32, 1.0],
        )?);
        doc.add(KnnByteVectorField::with_euclidean("bv", vec![n as u8, 1])?);
    }
    doc.add(KnnFloatVectorField::with_euclidean(
        "vd",
        vec![n as f32, 1.0],
    )?);
    Ok(doc)
}

// ---------------------------------------------------------------------------
// The queries
// ---------------------------------------------------------------------------

/// Queries chosen for one path each.
const FIXED: &[&str] = &[
    // Ranges, by way of answering them (#710 to #712, #774).
    "(dv n 10 20)",
    "(dv n -5 200)",
    "(dv n 200 300)",
    "(dv nu 500 4000)",
    "(dv missing 0 10)",
    "(dvs n 1 5 9 80)",
    "(dv c 100 900)",
    "(dv c 5 5)",
    "(mdv c 100 900)",
    "(mdv ns 10 20)",
    "(mdv ns 0 49)",
    "(mdvs ns 1 7 48)",
    "(mdv lf 100 400)",
    "(lf lf 100 400)",
    "(lf lf -10 100000)",
    "(issn c 100 900)",
    "(issn c -5 100000)",
    "(issn ns 10 20)",
    "(issn lf 100 400)",
    "(iodv ns 10 20)",
    "(iodv ns 0 49)",
    "(pt p 10 20)",
    "(pt p 5 5)",
    "(pt p 0 99)",
    "(pt2 p2 10 10 50 50)",
    "(pt2 p2 0 0 99 99)",
    "(sr s s15 s30 1 0)",
    "(sr s * s30 1 1)",
    "(sr s * * 1 1)",
    "(ssr ss s15 s30 0 1)",
    "(ssr ss s20 * 1 1)",
    "(ssr su s15 s30 1 1)",
    "(sq s s12 s13 s14)",
    "(sq s s12 s20 s45)",
    "(ssq ss s11 s12 s30)",
    "(ssq ss s11 s12 s13)",
    "(ssq su s11 s49 zzz)",
    "(ex n)",
    "(ex nu)",
    "(ex ns)",
    "(ex body)",
    // Other single clauses.
    "(all)",
    "(none)",
    "(t tag t0)",
    "(t body w3)",
    "(ph 0 body w1 w2)",
    "(ph 3 body w4 w1)",
    "(syn body w2 w5)",
    "(pre body w)",
    "(re body w[2-4])",
    "(nfa body w[2-4])",
    "(tis tag t1 t3)",
    "(cs (ph 0 body w1 w2))",
    "(sn 2 1 w1 w2)",
    "(sn 4 0 w1 (sn 1 1 w2 w0))",
    // Conjunctions with filters (#710, #764, #765, #772).
    "(b 0 F (dv n 10 60) F (ssq ss s11 s12 s30))",
    "(b 0 F (dv n 10 60) F (t tag t1))",
    "(b 0 F (dv n 10 60) F (ssr ss s15 s40 1 1) F (t tag t0))",
    "(b 0 F (dv c 100 900) F (sq s s12 s20 s45))",
    "(b 0 F (dv c 100 900) F (dv nu 500 9000) F (mdv ns 5 40))",
    "(b 0 F (t tag t0) F (t tag t1))",
    "(b 0 F (t tag t0) F (t tag t1) F (ph 1 body w0 w1))",
    "(b 0 M (t body w1) F (t tag t1) F (dv n 10 60))",
    "(b 0 M (t body w1) M (t body w2) F (all))",
    "(b 0 F (all) F (dv n 10 60) M (ph 2 body w0 w2))",
    "(b 1 F (t tag t0) S (t body w3) S (t body w4))",
    "(b 1 F (t tag t0) S (ph 0 body w3 w1) S (ph 0 body w4 w0))",
    "(b 2 F (t tag t1) S (t body w1) S (t body w2) S (t body w3))",
    "(b 1 F (dv n 0 90) S (dv n 10 60) S (t tag t2))",
    // Exclusions, on both sides of the threshold (#766).
    "(b 0 M (t body w1) N (t tag t1))",
    "(b 0 M (t body w1) N (t tag t2) N (t tag t3))",
    "(b 0 M (t body w1) N (ph 0 body w1 w2))",
    "(b 0 M (all) N (t tag t0))",
    "(b 0 M (all) N (t tag t3))",
    "(b 0 M (all) N (dv c 100 900))",
    "(b 0 M (t tag t3) N (t tag t1))",
    "(b 0 F (dv n 10 60) N (ssq ss s11 s12 s30))",
    "(b 0 S (t body w1) S (t body w2) N (t tag t1))",
    "(b 0 S (t tag t0) S (dv n 10 60) N (dv n 20 30))",
    // Disjunctions (#771).
    "(b 0 S (t tag t1) S (t tag t2) S (t tag t3))",
    "(cs (b 0 S (t tag t1) S (t tag t2) S (dv n 10 20)))",
    "(b 0 S (t body w1) S (t body w5) S (t body w9))",
    "(b 2 S (t body w1) S (t body w5) S (t body w9))",
    "(dm (t body w1) (t body w5) (t tag t2))",
    "(lo (t body w1) (t body w5) (t body w7))",
    "(b 0 M (t body w1) S (t body w5))",
    "(b 0 M (dm (t body w1) (t body w5)) F (t tag t1))",
    "(b 0 M (lo (t body w1) (t body w5)) F (t tag t1))",
    "(b 0 M (syn body w2 w5) F (t tag t1))",
    // Nested conjunctions: the order in which clauses move and are confirmed.
    "(b 0 M (trk a 2 0 5000 0 0) M (trk b 3 0 3000 0 0) M (trk c 5 0 2000 0 0))",
    "(b 0 M (b 0 M (trk a 2 0 5000 0 0) M (trk b 3 0 3000 0 0)) M (trk c 5 0 2000 0 0))",
    "(b 0 M (b 0 M (trk a 2 0 5000 0 0) M (trk b 3 0 900 0 0)) M (trk c 5 0 2000 0 0))",
    "(b 0 M (b 0 M (trk a 2 0 50 0 0) M (b 0 M (trk d 7 0 10 0 0) M (trk b 3 0 900 0 0))) M (trk c 1 0 20 0 0))",
    "(b 0 M (b 0 M (trk a 2 0 5000 4 90) M (trk b 3 0 3000 0 0)) M (trk c 5 0 2000 9 10))",
    "(b 0 M (b 0 M (trk a 2 0 5000 4 10) M (trk b 3 0 3000 0 0)) M (trk c 5 0 2000 9 90))",
    "(b 0 F (b 0 F (trk a 2 0 5000 4 10) F (trk b 3 0 3000 6 50)) F (trk c 5 0 2000 9 30))",
    "(b 0 M (b 0 M (ph 0 body w0 w1) M (t tag t1)) M (t body w2))",
    "(b 0 F (b 0 F (ph 0 body w0 w1) F (t tag t1)) F (t body w2))",
    "(b 0 M (b 0 M (dv n 10 60) M (trk b 3 0 3000 0 0)) M (trk c 5 0 2000 0 0))",
    "(b 0 M (b 0 M (t tag t0) M (trk b 3 0 3000 0 0)) M (trk c 5 0 2000 9 7))",
    "(b 0 M (fs (b 0 M (trk a 2 0 5000 4 90) M (trk b 3 0 3000 0 0))) M (trk c 5 0 2000 9 10))",
    "(fs (b 0 M (t body w1) F (dv n 10 60)))",
    "(b 0 M (sn 4 0 w1 (sn 1 1 w2 w0)) M (trk c 5 0 2000 9 10))",
    "(b 0 M (cs (b 0 M (trk a 2 0 50 3 9) M (trk b 3 0 900 0 0))) N (trk c 5 0 20 0 0))",
    "(b 0 M (trk a 2 0 5000 0 0) N (trk b 3 0 9000 4 2))",
    "(b 0 M (trk a 2 0 5000 4 9) S (trk b 3 0 9000 0 0))",
    "(b 0 S (trk a 2 0 5000 4 9) S (trk b 3 0 9000 0 0))",
    "(b 0 S (trk a 7 0 1000 0 0) S (trk b 9 0 900 0 0) S (trk c 11 0 800 5 4))",
];

fn random_leaf(random: &JdkRandom) -> String {
    let number = |bound: i32| random.next_int_bound(bound);
    let range = |bound: i32| {
        let min = number(bound);
        (min, min + 1 + number(bound / 2))
    };
    match number(18) {
        0 | 1 => format!("(t tag t{})", number(4)),
        2..=4 => format!("(t body w{})", number(10)),
        5 => {
            let (min, max) = range(100);
            format!("(dv n {min} {max})")
        }
        6 => {
            let (min, max) = range(1500);
            format!("(dv c {min} {max})")
        }
        7 => {
            let (min, max) = range(10_000);
            format!("(dv nu {min} {max})")
        }
        8 => {
            let (min, max) = range(50);
            format!("(mdv ns {min} {max})")
        }
        9 => {
            let (min, max) = range(1000);
            format!("(lf lf {min} {max})")
        }
        10 => {
            let (min, max) = range(100);
            format!("(pt p {min} {max})")
        }
        11 => {
            let (min, max) = range(40);
            format!(
                "(ssr ss s{} s{} {} {})",
                10 + min,
                10 + max,
                number(2),
                number(2)
            )
        }
        12 => format!(
            "(ssq ss s{} s{} s{})",
            10 + number(40),
            10 + number(40),
            10 + number(40)
        ),
        13 => format!("(sq s s{} s{})", 10 + number(40), 10 + number(40)),
        14 => {
            let (min, max) = range(50);
            format!("(iodv ns {min} {max})")
        }
        15 => format!("(ph {} body w{} w{})", number(3), number(6), number(6)),
        16 => "(all)".to_string(),
        _ => {
            let (min, max) = range(1500);
            format!("(issn c {min} {max})")
        }
    }
}

/// A random `BooleanQuery` of at most `depth` levels.
fn random_boolean(random: &JdkRandom, depth: i32) -> String {
    let mut required = 0;
    let mut optional = 0;
    let mut clauses = String::new();
    for i in 0..2 + random.next_int_bound(3) {
        let occur = match random.next_int_bound(7) {
            0 | 1 => "M",
            2 | 3 => "F",
            4 | 5 => "S",
            // A query of `MUST_NOT` clauses only matches nothing.
            _ if i > 0 => "N",
            _ => "F",
        };
        match occur {
            "S" => optional += 1,
            "N" => {}
            _ => required += 1,
        }
        let clause = if depth > 1 && random.next_int_bound(3) == 0 {
            random_boolean(random, depth - 1)
        } else {
            random_leaf(random)
        };
        write!(clauses, " {occur} {clause}").expect("write to a String");
    }
    let least = if optional > 0 && (required == 0 || random.next_boolean()) {
        1 + random.next_int_bound(optional)
    } else {
        0
    };
    format!("(b {least}{clauses})")
}

/// Compares [`FIXED`] and 60 random queries over the index of `spec`.
fn compare(spec: Spec) {
    let index = write_index(&spec).expect("write the index");
    let random = JdkRandom::new(spec.seed ^ 0x5eed);
    let mut queries: Vec<String> = FIXED.iter().map(ToString::to_string).collect();
    let mut seen: HashSet<String> = queries.iter().cloned().collect();
    while queries.len() < FIXED.len() + 60 {
        let query = random_boolean(&random, 3);
        if seen.insert(query.clone()) {
            queries.push(query);
        }
    }
    let only: Option<usize> = std::env::var("RUCENE_DIFFERENTIAL_FULL")
        .ok()
        .map(|n| n.parse().expect("the number of a query"));

    let java = java_lines(index.path(), &queries, spec.seed, only);
    let rust = rust_lines(index.path(), &queries, spec.seed, only).expect("run the queries");

    // Every query that differs, with its first different line.
    let mut query = "the handles";
    let mut reported = "";
    let mut different = Vec::new();
    let mut lines = 0;
    for (java, rust) in java.lines().zip(rust.lines()) {
        lines += 1;
        if java.starts_with('Q') {
            query = java;
        }
        if java != rust && reported != query {
            reported = query;
            different.push(format!("{query}\n  java {java}\n  rust {rust}"));
        }
    }
    assert!(
        different.is_empty(),
        "{} queries differ:\n{}",
        different.len(),
        different.join("\n")
    );
    assert_eq!(java.lines().count(), lines, "Rucene printed fewer lines");
    assert_eq!(rust.lines().count(), lines, "Lucene printed fewer lines");
    assert!(lines > queries.len(), "the runs printed nothing");
}

fn rust_lines(index: &Path, queries: &[String], seed: i64, only: Option<usize>) -> Result<String> {
    let dir: Arc<dyn Directory> = Arc::new(FSDirectory::open(index)?);
    let reader = directory_reader::open(dir)?;
    let index_reader = Arc::clone(&reader) as Arc<dyn IndexReader>;
    let log = Log::new();
    let mut out = String::new();
    if only.is_none() {
        handles(&index_reader, seed, &log, &mut out)?;
    }
    for (n, query) in queries.iter().enumerate() {
        if only.is_some_and(|only| only != n) {
            continue;
        }
        run(
            &index_reader,
            n,
            query,
            seed + n as i64,
            only.is_some(),
            &log,
            &mut out,
        )
        .map_err(|e| LuceneError::illegal_state(format!("{query}: {e}")))?;
    }
    reader.close()?;
    Ok(out)
}

fn java_lines(index: &Path, queries: &[String], seed: i64, only: Option<usize>) -> String {
    let work = WorkDir::new("search-differential-jvm");
    let spec = work.path().join("queries.txt");
    std::fs::write(&spec, queries.join("\n")).expect("write the queries");
    let mut command = Command::new("java");
    command
        .current_dir(work.path())
        .arg(format!("-Djava.io.tmpdir={}", work.path().display()))
        .args(["-Xmx1g", "-ea", "-esa"])
        .arg(format!("-Dtests.seed={}", pin_hash_seed()))
        .arg("-cp")
        .arg(std::env::join_paths(lucene_jars_on(LUCENE_10_6_1)).expect("a class path"))
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/SearchDifferentialOracle.java"),
        )
        .arg(index)
        .arg(&spec)
        .arg(seed.to_string())
        .args(only.map(|n| n.to_string()));
    let output = jvm_fixture::launch(&command)
        .output()
        .expect("a JDK is required to run the Lucene oracle");
    assert!(
        output.status.success(),
        "SearchDifferentialOracle.java failed:\n{}",
        java_errors(&String::from_utf8_lossy(&output.stderr))
    );
    String::from_utf8(output.stdout).expect("the oracle prints UTF-8")
}

// ---------------------------------------------------------------------------
// The tests
// ---------------------------------------------------------------------------

#[test]
fn dense_single_segment() {
    compare(Spec {
        seed: 0x0710_0001,
        docs: 12_289,
        segments: 1,
        presence: 100,
        index_sort: None,
        delete_one_in: None,
    });
}

#[test]
fn sparse_fields() {
    compare(Spec {
        seed: 0x0710_0002,
        docs: 9_000,
        segments: 1,
        presence: 8,
        index_sort: None,
        delete_one_in: None,
    });
}

#[test]
fn deleted_documents() {
    compare(Spec {
        seed: 0x0710_0003,
        docs: 14_000,
        segments: 2,
        presence: 70,
        index_sort: None,
        delete_one_in: Some(6),
    });
}

#[test]
fn several_segments() {
    compare(Spec {
        seed: 0x0710_0004,
        docs: 5 * 2_500,
        segments: 5,
        presence: 60,
        index_sort: None,
        delete_one_in: None,
    });
}

#[test]
fn ascending_index_sort() {
    compare(Spec {
        seed: 0x0710_0005,
        docs: 2 * 6_000,
        segments: 2,
        presence: 100,
        index_sort: Some(false),
        delete_one_in: None,
    });
}

#[test]
fn descending_index_sort_with_deletions() {
    compare(Spec {
        seed: 0x0710_0006,
        docs: 2 * 6_000,
        segments: 2,
        presence: 50,
        index_sort: Some(true),
        delete_one_in: Some(20),
    });
}
