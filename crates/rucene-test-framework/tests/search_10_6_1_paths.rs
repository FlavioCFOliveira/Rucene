//! Properties of the 10.6.1 search paths that no Java test states: which path
//! is taken, and that every path finds the same documents (rmp #710, #761,
//! #766, #773 and the order of clauses in nested conjunctions).

use std::sync::{Arc, Mutex};

use randomizedtesting::jdk::random::{JdkRandom, Random};
use rucene::document::geo_fields::{
    LatLonDocValuesField, LatLonPoint, XYDocValuesField, XYPointField,
};
use rucene::document::{
    Document, IntRangeDocValuesField, NumericDocValuesField, SortedDocValuesField,
    SortedNumericDocValuesField, SortedSetDocValuesField, Store, StringField, TextField,
};
use rucene::error::Result;
use rucene::index::directory_reader;
use rucene::index::doc_values::{BinaryDocValues, DocValuesIterator};
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::NoMergePolicy;
use rucene::index::{IndexReader, Term};
use rucene::search::boolean_scorer_supplier::BooleanScorerSupplier;
use rucene::search::conjunction_disi::{add_iterator, ConjunctionParts};
use rucene::search::doc_id_set_iterator as disi;
use rucene::search::field_comparator::{SlotComparator, TermValComparator};
use rucene::search::multi_term_query::constant_score_blended_rewrite;
use rucene::search::phrase_query::PhraseQuery;
use rucene::search::query_visitor::QueryVisitor;
use rucene::search::regexp_query::{DefaultProvider, RegexpQuery};
use rucene::search::scorable::{Scorable, SimpleScorable};
use rucene::search::{
    create_conjunction, BooleanQueryBuilder, CollectionResult, ConjunctionMember,
    ConstantScoreBulkScorer, ConstantScoreQuery, ConstantScoreScorerSupplier, DocIdSetIterator,
    IndexSearcher, LeafCollector, Occur, Query, ScoreMode, SingleIteratorSupplier, TermQuery,
    NO_MORE_DOCS,
};
use rucene::store::{ByteBuffersDirectory, Directory};
use rucene::util::automaton::{ByteRunAutomaton, ByteRunnable, NFARunAutomaton, RegExp};
use rucene::util::bit_set::{bit_set_of, BitSet, BitSetIterator, DocBaseBitSetIterator};
use rucene::util::doc_id_set::IntArrayDocIdSetIterator;
use rucene::util::{Accountable, Bits, BytesRef, FixedBitSet, SparseFixedBitSet};

fn bytes(text: &str) -> BytesRef {
    BytesRef::from_char_sequence(text)
}

fn term_query(field: &'static str, text: &str) -> Arc<dyn Query> {
    Arc::new(TermQuery::new(Term::new(field, bytes(text))))
}

/// A one-segment index of `docs`, with the documents `deleted` accepts
/// deleted.
fn index(docs: &[Document], deleted: impl Fn(usize) -> bool) -> Arc<dyn IndexReader> {
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let config = IndexWriterConfig::new();
    config
        .set_merge_policy(Some(NoMergePolicy::instance()))
        .unwrap();
    let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
    for doc in docs {
        writer.add_document(doc).unwrap();
    }
    let terms: Vec<Term> = (0..docs.len())
        .filter(|&i| deleted(i))
        .map(|i| Term::new("id", bytes(&i.to_string())))
        .collect();
    if !terms.is_empty() {
        writer.commit().unwrap();
        writer.delete_documents_by_terms(terms).unwrap();
    }
    writer.commit().unwrap();
    writer.close().unwrap();
    let reader = directory_reader::open(dir).unwrap() as Arc<dyn IndexReader>;
    assert_eq!(Arc::clone(&reader).leaves().unwrap().len(), 1);
    reader
}

fn uncached(reader: &Arc<dyn IndexReader>) -> IndexSearcher {
    let mut searcher = IndexSearcher::new(Arc::clone(reader)).unwrap();
    searcher.set_query_cache(None);
    searcher
}

/// Every document collected, with its score in the modes that have scores.
#[derive(Default)]
struct Hits {
    docs: Vec<i32>,
    scores: Vec<f32>,
    with_scores: bool,
}

impl LeafCollector for Hits {
    fn set_scorer(&mut self, _scorer: &mut dyn Scorable) -> Result<()> {
        Ok(())
    }

    fn collect(&mut self, doc: i32, scorer: &mut dyn Scorable) -> CollectionResult<()> {
        self.docs.push(doc);
        if self.with_scores {
            self.scores.push(scorer.score()?);
        }
        Ok(())
    }
}

/// The documents the bulk scorer of the only segment collects.
fn bulk_hits(searcher: &IndexSearcher, query: &Arc<dyn Query>, mode: ScoreMode) -> Hits {
    let rewritten = searcher.rewrite(Arc::clone(query)).unwrap();
    let weight = searcher.create_weight(rewritten, mode, 2.0).unwrap();
    let context = Arc::clone(searcher.get_index_reader())
        .leaves()
        .unwrap()
        .remove(0);
    let mut hits = Hits {
        with_scores: mode.needs_scores(),
        ..Hits::default()
    };
    if let Some(mut scorer) = weight.bulk_scorer(&context).unwrap() {
        let live_docs = context.leaf_reader().get_live_docs();
        scorer
            .score(&mut hits, live_docs.as_deref(), 0, NO_MORE_DOCS)
            .map_err(|e| e.into_lucene_error())
            .unwrap();
    }
    hits
}

// ---------------------------------------------------------------------------
// #710
// ---------------------------------------------------------------------------

/// Conjunctions of two or three filters (a range, an ordinal set with gaps, a
/// term) over segments whose size is around the skip interval, against an
/// evaluation of each document. A wrong `docIDRunEnd` shows here as documents
/// that a filter does not match.
#[test]
fn conjunctions_of_filters_match_document_by_document() {
    for (seed, max_doc) in [4095usize, 4096, 4097, 8193].into_iter().enumerate() {
        let random = JdkRandom::new(0x710 + seed as i64);
        // Long runs of one value leave whole skip blocks inside a range.
        let mut numbers = Vec::with_capacity(max_doc);
        let mut ordinals = Vec::with_capacity(max_doc);
        let mut tags = Vec::with_capacity(max_doc);
        while numbers.len() < max_doc {
            let run = 1 + random.next_int_bound(if random.next_boolean() { 6 } else { 3000 });
            let (number, ordinal, tag) = (
                random.next_int_bound(10),
                random.next_int_bound(10),
                random.next_int_bound(4) != 0,
            );
            for _ in 0..run {
                if numbers.len() == max_doc {
                    break;
                }
                numbers.push(number);
                ordinals.push(ordinal);
                tags.push(tag);
            }
        }
        // The first and the last document break runs that reach the end.
        numbers[max_doc - 1] = 9;
        ordinals[0] = 4;
        let docs: Vec<Document> = (0..max_doc)
            .map(|i| {
                let mut doc = Document::new();
                doc.add(NumericDocValuesField::indexed_field(
                    "n",
                    i64::from(numbers[i]),
                ));
                doc.add(SortedDocValuesField::indexed_field(
                    "s",
                    bytes(&format!("v{}", ordinals[i])),
                ));
                if tags[i] {
                    doc.add(StringField::new("tag", "x".to_string(), Store::NO).unwrap());
                }
                doc
            })
            .collect();
        let searcher = uncached(&index(&docs, |_| false));

        for round in 0..60 {
            let min = random.next_int_bound(8);
            let max = min + random.next_int_bound(10 - min);
            let set: Vec<i32> = (0..10).filter(|_| random.next_int_bound(3) != 0).collect();
            let with_range = random.next_int_bound(4) != 0;
            let with_term = !with_range || random.next_boolean();
            let mut builder = BooleanQueryBuilder::new();
            if with_range {
                builder
                    .add(
                        NumericDocValuesField::new_slow_range_query(
                            "n",
                            i64::from(min),
                            i64::from(max),
                        ),
                        Occur::FILTER,
                    )
                    .unwrap();
            }
            builder
                .add(
                    SortedDocValuesField::new_slow_set_query(
                        "s",
                        set.iter().map(|o| bytes(&format!("v{o}"))).collect(),
                    )
                    .unwrap(),
                    Occur::FILTER,
                )
                .unwrap();
            if with_term {
                builder.add(term_query("tag", "x"), Occur::FILTER).unwrap();
            }
            let query: Arc<dyn Query> = Arc::new(builder.build());
            let expected: Vec<i32> = (0..max_doc)
                .filter(|&i| {
                    (!with_range || (min..=max).contains(&numbers[i]))
                        && set.contains(&ordinals[i])
                        && (!with_term || tags[i])
                })
                .map(|i| i as i32)
                .collect();
            let case = format!(
                "{max_doc} documents, round {round}: n {min}..={max} ({with_range}), {set:?}, \
                 tag {with_term}"
            );
            assert_eq!(
                searcher.count(Arc::clone(&query)).unwrap() as usize,
                expected.len(),
                "{case}"
            );
            for mode in [ScoreMode::COMPLETE_NO_SCORES, ScoreMode::COMPLETE] {
                assert!(
                    bulk_hits(&searcher, &query, mode).docs == expected,
                    "{case}: {mode:?}"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// #761
// ---------------------------------------------------------------------------

/// The five doc-values queries of GITHUB#16294 score through a
/// `ConstantScoreScorerSupplier`.
#[test]
fn doc_values_queries_use_the_constant_score_supplier() {
    let mut others = Vec::new();
    for_each_doc_values_query(|case, searcher, query, _| {
        let context = Arc::clone(searcher.get_index_reader())
            .leaves()
            .unwrap()
            .remove(0);
        for mode in SCORE_MODES {
            let weight = searcher
                .create_weight(searcher.rewrite(Arc::clone(query)).unwrap(), mode, 2.0)
                .unwrap();
            let mut supplier = weight.scorer_supplier(&context).unwrap().unwrap();
            if !supplier
                .as_any_mut()
                .is_some_and(|any| any.is::<ConstantScoreScorerSupplier<SingleIteratorSupplier>>())
            {
                others.push(format!("{case}, {mode:?}"));
            }
        }
    });
    assert!(others.is_empty(), "other suppliers: {others:#?}");
}

/// Hits, scores, `count` and `explain` of the same queries, against an
/// evaluation of each document or the points of the same values. The expected
/// values do not depend on the supplier: the test also passes with the
/// `DefaultScorerSupplier` that the spatial queries had in Lucene 10.5.0.
#[test]
fn doc_values_queries_find_the_same_documents_in_every_score_mode() {
    for_each_doc_values_query(|case, searcher, query, expected| {
        for mode in SCORE_MODES {
            let hits = bulk_hits(searcher, query, mode);
            assert!(hits.docs == expected, "{case}: {mode:?}");
            let scores = if mode.needs_scores() {
                expected.len()
            } else {
                0
            };
            assert_eq!(hits.scores, vec![2.0; scores], "{case}: {mode:?}");
        }
        assert_eq!(
            searcher.count(Arc::clone(query)).unwrap() as usize,
            expected.len(),
            "{case}"
        );
        let text = query.to_query_string("");
        let leaves = Arc::clone(searcher.get_index_reader()).leaves().unwrap();
        let live_docs = leaves[0].leaf_reader().get_live_docs();
        for doc in 0..200 {
            let explanation = searcher.explain(Arc::clone(query), doc).unwrap();
            let expected = if expected.contains(&doc) {
                format!("1.0 = {text}\n")
            } else if live_docs
                .as_ref()
                .is_some_and(|bits| !bits.get(doc as usize))
            {
                format!("0.0 = Document {doc} is deleted\n")
            } else {
                format!("0.0 = {text} doesn't match id {doc}\n")
            };
            assert_eq!(explanation.to_string(), expected, "{case}: document {doc}");
        }
    });
}

const SCORE_MODES: [ScoreMode; 3] = [
    ScoreMode::COMPLETE,
    ScoreMode::COMPLETE_NO_SCORES,
    ScoreMode::TOP_SCORES,
];

/// Calls `check` with a name, the searcher, the query and its documents, for
/// each of the five doc-values queries of #761 over a random index, with and
/// without deletions.
fn for_each_doc_values_query(mut check: impl FnMut(&str, &IndexSearcher, &Arc<dyn Query>, &[i32])) {
    let random = JdkRandom::new(0x761);
    let max_doc = 3000;
    let mut ranges = Vec::new();
    let mut numbers = Vec::new();
    let docs: Vec<Document> = (0..max_doc)
        .map(|i| {
            let mut doc = Document::new();
            doc.add(StringField::new("id", i.to_string(), Store::NO).unwrap());
            let min = random.next_int_bound(100);
            let range = (min, min + random.next_int_bound(20));
            doc.add(IntRangeDocValuesField::new("range", &[range.0], &[range.1]).unwrap());
            ranges.push(range);
            let values: Vec<i64> = (0..random.next_int_bound(4))
                .map(|_| i64::from(random.next_int_bound(30)))
                .collect();
            for &value in &values {
                doc.add(SortedNumericDocValuesField::new("ns", value));
            }
            numbers.push(values);
            for _ in 0..random.next_int_bound(3) {
                let lat = f64::from(random.next_int_bound(1000)) * 0.1 - 50.0;
                let lon = f64::from(random.next_int_bound(1000)) * 0.1 - 50.0;
                doc.add(LatLonPoint::new("ll", lat, lon).unwrap());
                doc.add(LatLonDocValuesField::new("ll", lat, lon).unwrap());
                let (x, y) = (
                    random.next_int_bound(1000) as f32,
                    random.next_int_bound(1000) as f32,
                );
                doc.add(XYPointField::new("xy", x, y).unwrap());
                doc.add(XYDocValuesField::new("xy", x, y).unwrap());
            }
            doc
        })
        .collect();

    for with_deletions in [false, true] {
        let deleted = |i: usize| with_deletions && (i.is_multiple_of(7) || (500..900).contains(&i));
        let reader = index(&docs, deleted);
        let searcher = uncached(&reader);
        let evaluated = |matches: &dyn Fn(usize) -> bool| -> Vec<i32> {
            (0..max_doc)
                .filter(|&i| !deleted(i) && matches(i))
                .map(|i| i as i32)
                .collect()
        };
        let points = |query: Arc<dyn Query>| {
            bulk_hits(&searcher, &query, ScoreMode::COMPLETE_NO_SCORES).docs
        };
        let cases: Vec<(&str, Arc<dyn Query>, Vec<i32>)> = vec![
            (
                "BinaryRangeFieldRangeQuery",
                Arc::new(
                    IntRangeDocValuesField::new_slow_intersects_query("range", &[40], &[55])
                        .unwrap()
                        .as_binary_range_field_range_query()
                        .clone(),
                ),
                evaluated(&|i| ranges[i].0 <= 55 && ranges[i].1 >= 40),
            ),
            (
                "SortedNumericDocValuesSetQuery",
                SortedNumericDocValuesField::new_slow_set_query("ns", &[3, 9, 27]),
                evaluated(&|i| numbers[i].iter().any(|n| [3, 9, 27].contains(n))),
            ),
            (
                "LatLonDocValuesBoxQuery",
                LatLonDocValuesField::new_slow_box_query(Some("ll"), -20.05, 30.05, -10.05, 40.05)
                    .unwrap(),
                points(
                    LatLonPoint::new_box_query(Some("ll"), -20.05, 30.05, -10.05, 40.05).unwrap(),
                ),
            ),
            (
                "LatLonDocValuesQuery",
                LatLonDocValuesField::new_slow_distance_query(Some("ll"), 5.0, 5.0, 2_000_000.0)
                    .unwrap(),
                points(LatLonPoint::new_distance_query(Some("ll"), 5.0, 5.0, 2_000_000.0).unwrap()),
            ),
            (
                "XYDocValuesPointInGeometryQuery",
                XYDocValuesField::new_slow_distance_query(Some("xy"), 400.0, 500.0, 250.0).unwrap(),
                points(XYPointField::new_distance_query(Some("xy"), 400.0, 500.0, 250.0).unwrap()),
            ),
        ];
        for (name, query, expected) in cases {
            let case = format!("{name}, deletions {with_deletions}");
            assert!(
                expected.len() > 100 && expected.len() < max_doc - 100,
                "{case}: {} matches",
                expected.len()
            );
            check(&case, &searcher, &query, &expected);
        }
    }
}

// ---------------------------------------------------------------------------
// #766
// ---------------------------------------------------------------------------

/// Below or at `3 * maxDoc / 1000` required matches the exclusion runs per
/// document; one match more and it runs in bulk. Both find the same documents.
#[test]
fn the_bulk_exclusion_starts_above_three_per_thousand() {
    let max_doc = 10_000usize;
    let docs: Vec<Document> = (0..max_doc)
        .map(|i| {
            let mut doc = Document::new();
            if i % 300 == 0 && i / 300 < 30 {
                doc.add(StringField::new("f", "thirty".to_string(), Store::NO).unwrap());
            }
            if i % 300 == 0 && i / 300 < 31 {
                doc.add(StringField::new("f", "thirtyone".to_string(), Store::NO).unwrap());
            }
            if i % 600 == 0 {
                doc.add(StringField::new("f", "excluded".to_string(), Store::NO).unwrap());
            }
            doc
        })
        .collect();
    let reader = index(&docs, |_| false);
    let searcher = uncached(&reader);
    let context = Arc::clone(&reader).leaves().unwrap().remove(0);
    for (required, cost, in_bulk) in [("thirty", 30, false), ("thirtyone", 31, true)] {
        let mut builder = BooleanQueryBuilder::new();
        builder.add(term_query("f", required), Occur::MUST).unwrap();
        builder
            .add(term_query("f", "excluded"), Occur::MUST_NOT)
            .unwrap();
        let query: Arc<dyn Query> = Arc::new(builder.build());
        for mode in [ScoreMode::COMPLETE, ScoreMode::COMPLETE_NO_SCORES] {
            let weight = searcher
                .create_weight(searcher.rewrite(Arc::clone(&query)).unwrap(), mode, 1.0)
                .unwrap();
            let mut supplier = weight.scorer_supplier(&context).unwrap().unwrap();
            assert_eq!(supplier.cost(), cost);
            let supplier = supplier
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<BooleanScorerSupplier>())
                .expect("a BooleanScorerSupplier");
            assert_eq!(
                supplier.boolean_scorer().unwrap().is_some(),
                in_bulk,
                "{required}: {mode:?}"
            );
            let expected: Vec<i32> = (0..cost as i32)
                .map(|i| i * 300)
                .filter(|doc| doc % 600 != 0)
                .collect();
            assert_eq!(bulk_hits(&searcher, &query, mode).docs, expected);
        }
    }
}

// ---------------------------------------------------------------------------
// #773
// ---------------------------------------------------------------------------

/// `FixedBitSet.or(DocIdSetIterator)` and `BitSet.of`, its other caller, load
/// the same bits as `nextDoc`, whichever `intoBitSet` the iterator has, and
/// refuse an iterator that has moved.
#[test]
fn or_of_an_iterator_loads_what_next_doc_returns() {
    let random = JdkRandom::new(0x773);
    let max_doc = 5_000;
    let docs: Vec<Document> = (0..max_doc)
        .map(|_| {
            let mut doc = Document::new();
            if random.next_int_bound(10) != 0 {
                doc.add(StringField::new("f", "dense".to_string(), Store::NO).unwrap());
            }
            if random.next_int_bound(200) == 0 {
                doc.add(StringField::new("f", "sparse".to_string(), Store::NO).unwrap());
                doc.add(SortedNumericDocValuesField::new("ns", 1));
            }
            if random.next_boolean() {
                doc.add(NumericDocValuesField::new("n", 1));
            }
            doc
        })
        .collect();
    let reader = index(&docs, |_| false);
    let leaf = Arc::clone(&reader)
        .leaves()
        .unwrap()
        .remove(0)
        .leaf_reader();
    let mut set = FixedBitSet::new(max_doc);
    let mut sparse = SparseFixedBitSet::new(max_doc).unwrap();
    for _ in 0..700 {
        let doc = random.next_int_bound(max_doc as i32) as usize;
        set.set(doc);
        sparse.set(doc);
    }
    let set = Arc::new(set);
    let sparse = Arc::new(sparse);
    let mut based = FixedBitSet::new(max_doc - 640);
    based.set(3);
    based.set(4_000);
    let based = Arc::new(based);
    let postings = |text: &str| -> Box<dyn DocIdSetIterator> {
        let terms = leaf.terms("f").unwrap().unwrap();
        let mut terms_enum = terms.iterator().unwrap();
        assert!(terms_enum.seek_exact(&bytes(text)).unwrap());
        terms_enum.postings(None, 0).unwrap().unwrap()
    };
    let scorer = |query: Arc<dyn Query>| -> Box<dyn DocIdSetIterator> {
        let searcher = uncached(&reader);
        let weight = searcher
            .create_weight(query, ScoreMode::COMPLETE_NO_SCORES, 1.0)
            .unwrap();
        let context = Arc::clone(&reader).leaves().unwrap().remove(0);
        Box::new(rucene::search::scorer::ScorerAsIterator::new(
            weight.scorer(&context).unwrap().unwrap(),
        ))
    };
    let disjunction = || -> Arc<dyn Query> {
        let mut builder = BooleanQueryBuilder::new();
        builder
            .add(term_query("f", "sparse"), Occur::SHOULD)
            .unwrap();
        builder
            .add(
                NumericDocValuesField::new_slow_range_query("n", 1, 1),
                Occur::SHOULD,
            )
            .unwrap();
        Arc::new(builder.build())
    };
    type Make<'a> = Box<dyn Fn() -> Box<dyn DocIdSetIterator> + 'a>;
    let kinds: Vec<(&str, Make<'_>)> = vec![
        ("empty", Box::new(|| Box::new(disi::empty()))),
        (
            "all",
            Box::new(|| Box::new(disi::all(max_doc as i32).unwrap())),
        ),
        (
            "range",
            Box::new(|| Box::new(disi::range(63, 4_097).unwrap())),
        ),
        (
            "fixed bit set",
            Box::new(|| Box::new(BitSetIterator::new(Arc::clone(&set) as _, 700).unwrap())),
        ),
        (
            "sparse bit set",
            Box::new(|| Box::new(BitSetIterator::new(Arc::clone(&sparse) as _, 700).unwrap())),
        ),
        (
            "bit set with a doc base",
            Box::new(|| Box::new(DocBaseBitSetIterator::new(Arc::clone(&based), 2, 640).unwrap())),
        ),
        (
            "int array",
            Box::new(|| {
                Box::new(IntArrayDocIdSetIterator::new(
                    Arc::new(vec![0, 63, 64, 4_999, NO_MORE_DOCS]),
                    4,
                ))
            }),
        ),
        ("dense postings", Box::new(|| postings("dense"))),
        ("sparse postings", Box::new(|| postings("sparse"))),
        (
            "numeric values",
            Box::new(|| leaf.get_numeric_doc_values("n").unwrap().unwrap()),
        ),
        (
            "sorted numeric values",
            Box::new(|| leaf.get_sorted_numeric_doc_values("ns").unwrap().unwrap()),
        ),
        ("disjunction", Box::new(|| scorer(disjunction()))),
    ];
    for (name, make) in kinds {
        let mut expected = Vec::new();
        let mut iterator = make();
        while iterator.next_doc().unwrap() != NO_MORE_DOCS {
            expected.push(iterator.doc_id());
        }
        let docs_of = |bits: &dyn Bits| -> Vec<i32> {
            (0..bits.length())
                .filter(|&bit| bits.get(bit))
                .map(|bit| bit as i32)
                .collect()
        };

        // Bits that were set before the call stay set.
        let mut bits = FixedBitSet::new(max_doc);
        bits.set(1);
        let mut iterator = make();
        BitSet::or(&mut bits, &mut *iterator).unwrap();
        let mut with_one = expected.clone();
        if !with_one.contains(&1) {
            with_one.push(1);
            with_one.sort_unstable();
        }
        assert_eq!(docs_of(&bits), with_one, "{name}");
        assert_eq!(iterator.doc_id(), NO_MORE_DOCS, "{name}");
        // An exhausted iterator has nothing left to load (#771).
        let loaded = iterator.into_array(NO_MORE_DOCS, &mut [0; 8]).unwrap();
        assert_eq!(loaded, 0, "{name}: intoArray when exhausted");

        let of = bit_set_of(&mut *make(), max_doc as i32).unwrap();
        assert_eq!(docs_of(&*of), expected, "{name}: BitSet.of");

        let mut moved = make();
        moved.next_doc().unwrap();
        assert!(BitSet::or(&mut bits, &mut *moved).is_err(), "{name}");
    }
}

// ---------------------------------------------------------------------------
// Conjunctions (rmp #181 to #183)
// ---------------------------------------------------------------------------

/// Every document, at a given cost, with a log of the calls.
struct Logged {
    name: char,
    cost: i64,
    max_doc: i32,
    doc: i32,
    log: Arc<Mutex<String>>,
}

impl DocIdSetIterator for Logged {
    fn doc_id(&self) -> i32 {
        self.doc
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.advance(self.doc + 1)
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.log.lock().unwrap().push(self.name);
        self.doc = if target < self.max_doc {
            target
        } else {
            NO_MORE_DOCS
        };
        Ok(self.doc)
    }

    fn cost(&self) -> i64 {
        self.cost
    }
}

/// `ConjunctionUtils.createConjunction` takes its members as they are, while
/// `addIterator` takes the members of a conjunction in its place.
#[test]
fn only_added_iterators_are_flattened() {
    let nested =
        |log: &Arc<Mutex<String>>| -> (Box<dyn DocIdSetIterator>, Box<dyn DocIdSetIterator>) {
            let leaf = |name, cost| -> Box<dyn DocIdSetIterator> {
                Box::new(Logged {
                    name,
                    cost,
                    max_doc: 3,
                    doc: -1,
                    log: Arc::clone(log),
                })
            };
            let inner = create_conjunction(vec![
                ConjunctionMember::from_iterator(leaf('a', 100)),
                ConjunctionMember::from_iterator(leaf('b', 10)),
            ])
            .unwrap();
            (inner.into_doc_id_set_iterator(), leaf('c', 50))
        };
    let first_step = |members: Vec<ConjunctionMember>, log: &Arc<Mutex<String>>| {
        let mut conjunction = create_conjunction(members)
            .unwrap()
            .into_doc_id_set_iterator();
        assert_eq!(conjunction.next_doc().unwrap(), 0);
        log.lock().unwrap().clone()
    };

    let log = Arc::new(Mutex::new(String::new()));
    let (inner, c) = nested(&log);
    let raw = vec![
        ConjunctionMember::from_iterator(inner),
        ConjunctionMember::from_iterator(c),
    ];
    assert_eq!(first_step(raw, &log), "bac");

    let log = Arc::new(Mutex::new(String::new()));
    let (inner, c) = nested(&log);
    let mut added = Vec::new();
    add_iterator(inner, &mut added);
    add_iterator(c, &mut added);
    assert_eq!(first_step(added, &log), "bca");
}

fn phrase_index() -> Arc<dyn IndexReader> {
    let docs: Vec<Document> = (0..300)
        .map(|i| {
            let mut doc = Document::new();
            let text = if i % 3 == 0 { "a b c" } else { "b a" };
            doc.add(TextField::new("t", text.to_string(), Store::NO).unwrap());
            doc
        })
        .collect();
    index(&docs, |_| false)
}

/// A phrase without scores gives a conjunction one clause for the postings of
/// each term and one two-phase iterator (`PhraseScorer`, `ExactPhraseMatcher`).
#[test]
fn a_phrase_joins_a_conjunction_with_the_postings_of_each_term() {
    let reader = phrase_index();
    let searcher = uncached(&reader);
    let context = Arc::clone(&reader).leaves().unwrap().remove(0);
    let phrase: Arc<dyn Query> = Arc::new(PhraseQuery::with_slop(0, "t", &["a", "b"]).unwrap());
    let weight = searcher
        .create_weight(phrase, ScoreMode::COMPLETE_NO_SCORES, 1.0)
        .unwrap();
    let mut scorer = weight.scorer(&context).unwrap().unwrap();
    let parts = ConjunctionParts::of_scorer_iterator(&mut *scorer);
    assert_eq!(parts.iterators.len(), 2);
    assert_eq!(parts.two_phases.len(), 1);
}

/// A `ConstantScoreBulkScorer` built from the iterator of a phrase scorer
/// would confirm nothing, so its constructor refuses it.
#[test]
fn the_iterator_of_a_phrase_scorer_is_not_a_plain_iterator() {
    let reader = phrase_index();
    let searcher = uncached(&reader);
    let context = Arc::clone(&reader).leaves().unwrap().remove(0);
    let iterator = |query: Arc<dyn Query>| -> Box<dyn DocIdSetIterator> {
        let weight = searcher
            .create_weight(query, ScoreMode::COMPLETE_NO_SCORES, 1.0)
            .unwrap();
        Box::new(rucene::search::scorer::ScorerAsIterator::new(
            weight.scorer(&context).unwrap().unwrap(),
        ))
    };
    let phrase = iterator(Arc::new(
        PhraseQuery::with_slop(0, "t", &["a", "b"]).unwrap(),
    ));
    let error = ConstantScoreBulkScorer::from_iterator(1.0, ScoreMode::COMPLETE_NO_SCORES, phrase)
        .expect_err("the iterator is refused");
    assert!(
        error
            .to_string()
            .contains("Iterator must not wrap a TwoPhaseIterator"),
        "{error}"
    );
    let term = iterator(term_query("t", "a"));
    assert!(
        ConstantScoreBulkScorer::from_iterator(1.0, ScoreMode::COMPLETE_NO_SCORES, term).is_ok()
    );
}

// ---------------------------------------------------------------------------
// Comparators and automata
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct Values {
    values: Vec<Option<&'static str>>,
    doc: i32,
}

impl DocIdSetIterator for Values {
    fn doc_id(&self) -> i32 {
        self.doc
    }

    fn next_doc(&mut self) -> Result<i32> {
        unreachable!("a comparator only calls advanceExact")
    }

    fn advance(&mut self, _target: i32) -> Result<i32> {
        unreachable!("a comparator only calls advanceExact")
    }

    fn cost(&self) -> i64 {
        self.values.len() as i64
    }
}

impl DocValuesIterator for Values {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.doc = target;
        Ok(self.values[target as usize].is_some())
    }
}

impl BinaryDocValues for Values {
    fn binary_value(&self) -> Result<BytesRef> {
        Ok(bytes(self.values[self.doc as usize].unwrap()))
    }
}

/// `bottom = values[slot]` is the `BytesRef` of the slot's buffer
/// (`FieldComparator.TermValComparator`), so a later copy into the slot shows
/// through `bottom`, and a missing value, which only clears `values[slot]`,
/// does not.
#[test]
fn the_bottom_of_a_term_comparator_follows_the_buffer_of_its_slot() {
    let mut comparator = TermValComparator::new(1, "f", false);
    let mut leaf: Box<dyn BinaryDocValues> = Box::new(Values {
        values: vec![Some("b"), Some("d"), None, Some("c")],
        doc: -1,
    });
    let scorer = &mut SimpleScorable::new();
    comparator.copy(&mut leaf, 0, 0, scorer).unwrap();
    comparator.set_bottom(&mut leaf, 0).unwrap();
    assert!(comparator.compare_bottom(&mut leaf, 3, scorer).unwrap() < 0);
    comparator.copy(&mut leaf, 0, 1, scorer).unwrap();
    assert!(comparator.compare_bottom(&mut leaf, 3, scorer).unwrap() > 0);
    comparator.copy(&mut leaf, 0, 2, scorer).unwrap();
    assert!(comparator.compare_bottom(&mut leaf, 3, scorer).unwrap() > 0);
}

/// What `consumeTermsMatching` receives.
#[derive(Default)]
struct Automata(Vec<Option<Arc<ByteRunAutomaton>>>);

impl QueryVisitor for Automata {
    fn consume_terms_matching(
        &mut self,
        _query: &dyn Query,
        _field: &str,
        automaton: &dyn Fn() -> Option<Arc<ByteRunAutomaton>>,
    ) {
        self.0.push(automaton());
    }
}

/// A visitor receives the very `runAutomaton` of the query, and `null` for a
/// query that runs an NFA (`CompiledAutomaton.visit`).
#[test]
fn a_visitor_receives_the_automaton_of_the_query() {
    let term = || Term::new("f", bytes("(a|b)*abb"));
    let query = RegexpQuery::new(term()).unwrap();
    let mut visitor = Automata::default();
    query.visit(&mut visitor);
    let run_automaton = query
        .automaton_query()
        .get_compiled()
        .run_automaton
        .as_ref()
        .expect("a deterministic automaton");
    assert_eq!(visitor.0.len(), 1);
    assert!(Arc::ptr_eq(visitor.0[0].as_ref().unwrap(), run_automaton));

    let nfa = RegexpQuery::with_everything(
        term(),
        RegExp::ALL,
        0,
        &DefaultProvider,
        0,
        constant_score_blended_rewrite(),
        false,
    )
    .unwrap();
    let mut visitor = Automata::default();
    nfa.visit(&mut visitor);
    assert_eq!(visitor.0.len(), 1);
    assert!(visitor.0[0].is_none());
}

/// `getSize()` and `ramBytesUsed()` of a fresh `NFARunAutomaton`, then after
/// each of three strings: what Lucene 10.6.1 prints for the same regular
/// expressions and strings.
#[test]
fn an_nfa_run_automaton_reports_the_sizes_of_java() {
    let cases = [
        (
            "(a|b)*abb",
            [(10, 1785), (10, 2433), (10, 2433), (10, 2465)],
        ),
        (
            "(a|b)*a(a|b)(a|b)(a|b)(a|b)",
            [(10, 1833), (10, 3161), (10, 3161), (18, 5625)],
        ),
    ];
    for (regexp, expected) in cases {
        let automaton = RegExp::with_flags(regexp, RegExp::ALL)
            .unwrap()
            .to_automaton()
            .unwrap();
        let run = NFARunAutomaton::from_automaton(automaton);
        let sizes = || (run.size(), run.ram_bytes_used());
        assert_eq!(sizes(), expected[0], "{regexp}: fresh");
        for (text, expected) in ["abababb", "w3", "aabbabaabbbaababab"]
            .into_iter()
            .zip(&expected[1..])
        {
            let mut state = 0;
            for c in text.chars() {
                if state != -1 {
                    state = run.step(state, c as i32);
                }
            }
            assert_eq!(sizes(), *expected, "{regexp}: after {text}");
        }
    }
}

/// `ConstantScoreQuery` keeps the text of the automaton query it wraps, which
/// is that of `Object.toString()` for the automaton.
#[test]
fn an_automaton_query_prints_the_identity_of_its_automaton() {
    let automaton = RegExp::new("a[bc]").unwrap().to_automaton().unwrap();
    let query = rucene::search::AutomatonQuery::new(Term::new("f", bytes("")), automaton).unwrap();
    let text = ConstantScoreQuery::new(Arc::new(query)).to_query_string("f");
    let hash = text
        .strip_prefix("ConstantScore(AutomatonQuery {\norg.apache.lucene.util.automaton.Automaton@")
        .and_then(|rest| rest.strip_suffix("})"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(u64::from_str_radix(hash, 16).is_ok(), "{text}");
}

/// `SortedSetDocValuesRangeQuery` looks its ordinals up when the iterator is
/// asked for: a leaf without a matching term still has a scorer supplier, which
/// costs what the values cost.
#[test]
fn a_sorted_set_range_without_a_match_still_has_a_supplier() {
    let docs: Vec<Document> = (0..100)
        .map(|i| {
            let mut doc = Document::new();
            for value in ["b", "d"].iter().take(i % 3) {
                doc.add(SortedSetDocValuesField::new("ss", bytes(value)));
            }
            doc
        })
        .collect();
    let reader = index(&docs, |_| false);
    let searcher = uncached(&reader);
    let context = Arc::clone(&reader).leaves().unwrap().remove(0);
    let query = SortedSetDocValuesField::new_slow_range_query(
        "ss",
        Some(bytes("b")),
        Some(bytes("d")),
        false,
        false,
    );
    let weight = searcher
        .create_weight(
            searcher.rewrite(query).unwrap(),
            ScoreMode::COMPLETE_NO_SCORES,
            1.0,
        )
        .unwrap();
    let mut supplier = weight
        .scorer_supplier(&context)
        .unwrap()
        .expect("a supplier");
    let values = context
        .leaf_reader()
        .get_sorted_set_doc_values("ss")
        .unwrap()
        .unwrap();
    assert_eq!(supplier.cost(), values.cost());
    assert!(supplier.cost() > 0);
    let mut scorer = supplier.get(i64::MAX).unwrap();
    assert_eq!(scorer.iterator().next_doc().unwrap(), NO_MORE_DOCS);
}

/// Texts Java builds from a `float` and from `DocValuesLongHashSet.toString()`.
#[test]
fn explanations_and_set_queries_print_as_java_does() {
    let mut doc = Document::new();
    doc.add(TextField::new("body", "x y x".to_string(), Store::NO).unwrap());
    let reader = index(&[doc], |_| false);
    let searcher = uncached(&reader);

    let mut synonym = rucene::search::SynonymQueryBuilder::new(Some("body"));
    synonym
        .add_term(&Term::new("body", bytes("x")))
        .unwrap()
        .add_term(&Term::new("body", bytes("y")))
        .unwrap();
    let mut combined = rucene::search::combined_field_query::Builder::new("x");
    combined.add_field("body").unwrap();
    let queries: [(Arc<dyn Query>, &str); 2] = [
        (Arc::new(synonym.build()), "3.0 = termFreq=3.0\n"),
        (Arc::new(combined.build().unwrap()), "2.0 = termFreq=2.0\n"),
    ];
    for (query, expected) in queries {
        let text = searcher.explain(query, 0).unwrap().to_string();
        assert!(text.contains(expected), "{text}");
    }

    let set = SortedNumericDocValuesField::new_slow_set_query("ns", &[1, 7, 48]);
    assert_eq!(set.to_query_string(""), "ns: [48, 1, 7]");
}
