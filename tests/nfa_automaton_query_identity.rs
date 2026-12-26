//! Two queries over different non-deterministic automata are two queries.
//!
//! `NFARunAutomaton` overrides neither `equals` nor `hashCode`, so
//! `CompiledAutomaton.equals` (`CompiledAutomaton.java:517-535`) tells two
//! automata compiled as NFAs apart by object identity. `BooleanQuery` drops a
//! repeated `FILTER` or `MUST_NOT` clause and `LRUQueryCache` keys its entries
//! by query: with a wider equality, both answer for the wrong query.
//!
//! Every expected document list is what Lucene 10.6.1 answered for the same
//! index and queries.

use std::sync::Arc;

use rucene::document::{Document, Store, StringField};
use rucene::error::Result;
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::{IndexReader, Term};
use rucene::search::{
    AutomatonQuery, BooleanQueryBuilder, IndexSearcher, LRUQueryCache, MatchAllDocsQuery, Occur,
    Query, QueryCache, QueryCachingPolicy,
};
use rucene::store::{ByteBuffersDirectory, Directory};
use rucene::util::automaton::Automaton;

/// The union of two terms of two letters: state 0 has one transition per term.
/// `ab|ac` and `ba|bc` have the same class boundaries, `a`, `b`, `c` and `d`.
fn union(first: &str, second: &str) -> Automaton {
    let mut automaton = Automaton::new();
    let start = automaton.create_state();
    let (left, right) = (automaton.create_state(), automaton.create_state());
    let end = automaton.create_state();
    automaton.set_accept(end, true);
    let (first, second) = (first.as_bytes(), second.as_bytes());
    automaton.add_transition(start, left, i32::from(first[0]));
    automaton.add_transition(start, right, i32::from(second[0]));
    automaton.add_transition(left, end, i32::from(first[1]));
    automaton.add_transition(right, end, i32::from(second[1]));
    automaton.finish_state();
    automaton
}

fn query(first: &str, second: &str) -> AutomatonQuery {
    let query = AutomatonQuery::new(Term::from_text("f", "t"), union(first, second)).unwrap();
    assert!(query.get_compiled().nfa_run_automaton.is_some());
    query
}

/// Documents 0 to 6, with the terms `ab`, `ac`, `ba`, `bc`, `ab bc`, `ac ba`
/// and `zz`.
fn searcher() -> IndexSearcher {
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let writer = IndexWriter::new(Arc::clone(&dir), IndexWriterConfig::new()).unwrap();
    for terms in ["ab", "ac", "ba", "bc", "ab bc", "ac ba", "zz"] {
        let mut document = Document::new();
        for term in terms.split(' ') {
            document.add(StringField::new("f", term.to_string(), Store::NO).unwrap());
        }
        writer.add_document(&document).unwrap();
    }
    writer.commit().unwrap();
    writer.close().unwrap();
    let reader = directory_reader::open(dir).unwrap();
    let mut searcher = IndexSearcher::new(reader as Arc<dyn IndexReader>).unwrap();
    searcher.set_query_cache(None);
    searcher
}

fn hits(searcher: &IndexSearcher, query: Arc<dyn Query>) -> Vec<i32> {
    let top_docs = searcher.search(query, 10).unwrap();
    let mut docs: Vec<i32> = top_docs.score_docs.iter().map(|hit| hit.doc).collect();
    docs.sort_unstable();
    docs
}

fn boolean(clauses: &[(&Arc<dyn Query>, Occur)]) -> Arc<dyn Query> {
    let mut builder = BooleanQueryBuilder::new();
    for (query, occur) in clauses {
        builder.add(Arc::clone(query), *occur).unwrap();
    }
    Arc::new(builder.build())
}

#[test]
fn nfa_queries_compare_by_identity() {
    let (first, second) = (query("ab", "ac"), query("ba", "bc"));
    let same_language = query("ab", "ac");
    assert!(first.query_eq(&first));
    assert!(!first.query_eq(&second));
    assert!(
        !first.query_eq(&same_language),
        "Java: two NFARunAutomaton objects are never equal"
    );

    // A clone stands for a second reference to the one Java object.
    let clone = first.clone();
    assert!(first.query_eq(&clone));
    assert_eq!(first.query_hash(), clone.query_hash());

    // The hash is one of identity too, as `Object.hashCode()`.
    assert_ne!(first.query_hash(), second.query_hash());
    assert_ne!(first.query_hash(), same_language.query_hash());
}

#[test]
fn a_boolean_query_keeps_both_nfa_clauses() {
    let searcher = searcher();
    let first: Arc<dyn Query> = Arc::new(query("ab", "ac"));
    let second: Arc<dyn Query> = Arc::new(query("ba", "bc"));
    let all: Arc<dyn Query> = Arc::new(MatchAllDocsQuery::instance());
    assert_eq!(hits(&searcher, Arc::clone(&first)), [0, 1, 4, 5]);
    assert_eq!(hits(&searcher, Arc::clone(&second)), [2, 3, 4, 5]);
    for (occur, expected) in [
        (Occur::MUST, vec![4, 5]),
        (Occur::FILTER, vec![4, 5]),
        (Occur::SHOULD, vec![0, 1, 2, 3, 4, 5, 6]),
        (Occur::MUST_NOT, vec![6]),
    ] {
        let query = boolean(&[(&all, Occur::MUST), (&first, occur), (&second, occur)]);
        assert_eq!(hits(&searcher, query), expected, "{occur:?}");
    }
    let filters = boolean(&[(&first, Occur::FILTER), (&second, Occur::FILTER)]);
    assert_eq!(hits(&searcher, filters), [4, 5]);
    // Java rewrites `+a -a` to no documents, and must not do so here.
    let excluded = boolean(&[(&first, Occur::FILTER), (&second, Occur::MUST_NOT)]);
    assert_eq!(hits(&searcher, excluded), [0, 1]);
}

#[derive(Debug)]
struct AlwaysCache;

impl QueryCachingPolicy for AlwaysCache {
    fn on_use(&self, _query: &dyn Query) {}

    fn should_cache(&self, _query: &dyn Query) -> Result<bool> {
        Ok(true)
    }
}

/// The documents and the cache statistics after each search are those Lucene
/// 10.6.1 gives for the same index, queries and cache. The first search caches
/// four queries: the automaton query, the disjunction of terms it rewrites to
/// and the two terms.
#[test]
fn the_query_cache_does_not_mix_nfa_queries() {
    let mut searcher = searcher();
    let cache =
        Arc::new(LRUQueryCache::with_predicate(100, 1 << 20, Arc::new(|_| true), 10.0).unwrap());
    searcher.set_query_cache(Some(Arc::clone(&cache) as Arc<dyn QueryCache>));
    searcher.set_query_caching_policy(Arc::new(AlwaysCache));
    let first: Arc<dyn Query> = Arc::new(query("ab", "ac"));
    let second: Arc<dyn Query> = Arc::new(query("ba", "bc"));
    let same_language: Arc<dyn Query> = Arc::new(query("ab", "ac"));
    for (query, documents, size, hit_count, total_count) in [
        (&first, [0, 1, 4, 5], 4, 0, 4),
        (&second, [2, 3, 4, 5], 8, 0, 8),
        // The query finds its own entry.
        (&first, [0, 1, 4, 5], 8, 1, 9),
        // Another object is another query, but it rewrites to an equal one.
        (&same_language, [0, 1, 4, 5], 9, 2, 11),
    ] {
        assert_eq!(
            hits(&searcher, boolean(&[(query, Occur::FILTER)])),
            documents
        );
        assert_eq!(
            (
                cache.get_cache_size(),
                cache.get_hit_count(),
                cache.get_total_count()
            ),
            (size, hit_count, total_count)
        );
    }
}
