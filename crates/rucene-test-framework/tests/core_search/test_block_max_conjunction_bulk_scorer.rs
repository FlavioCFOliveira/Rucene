//! Port of `lucene/core/src/test/org/apache/lucene/search/TestBlockMaxConjunctionBulkScorer.java`.

use std::any::Any;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::document::{Document, Store, TextField};
use rucene::error::{LuceneError, Result};
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::IndexReader;
use rucene::search::block_max_conjunction_bulk_scorer::BlockMaxConjunctionBulkScorer;
use rucene::search::boolean_weight::BooleanWeight;
use rucene::search::index_searcher::IndexSearcher;
use rucene::search::scorable::Scorable;
use rucene::search::scorer::Scorer;
use rucene::search::two_phase_iterator::TwoPhaseIterator;
use rucene::search::{
    BooleanQueryBuilder, BulkScorer, CollectionResult, DocIdSetIterator, LeafCollector, Occur,
    Query, ScoreMode, NO_MORE_DOCS,
};
use rucene_test_framework::util::lucene_test_case::TestDirectory;
use rucene_test_framework::util::LuceneTestCase;

use crate::core_search::support::tq;
use crate::core_support::{assert_equals, class, test};

/// `TestBlockMaxConjunctionBulkScorer`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.search.TestBlockMaxConjunctionBulkScorer",
        vec![test(
            "testDoesNotIterateWindowsBeyondMaxDoc",
            test_does_not_iterate_windows_beyond_max_doc,
        )],
    )
}

/// The case of this port that Java's class does not cover.
pub fn port_class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.search.TestBlockMaxConjunctionBulkScorerPort",
        vec![test(
            "testTermScorersDoNotIterateWindowsBeyondMaxDoc",
            test_term_scorers_do_not_iterate_windows_beyond_max_doc,
        )],
    )
}

const NUM_DOCS: i32 = 70_000;
const LONG_TAIL: &str = " w w w w w w w w w w w w w w w w w w w w";

/// The most `advanceShallow` calls the test accepts. Every window calls
/// advanceShallow on each clause; there are at most a few windows per postings
/// block, nowhere near the ~32K windows needed to reach Integer.MAX_VALUE.
const MAX_ADVANCE_SHALLOW_CALLS: i64 = 10_000;

/// Indexes the document `fields(i)` for each `i`, in one segment.
fn index(dir: &TestDirectory, fields: impl Fn(i32) -> Vec<(&'static str, String)>) -> Result<()> {
    // impacts-based max scores and doc order are needed to reproduce, so use the default codec
    // and merge policy rather than random ones
    let w = IndexWriter::new(dir.as_directory(), IndexWriterConfig::new())?;
    for i in 0..NUM_DOCS {
        let mut doc = Document::new();
        for (name, value) in fields(i) {
            doc.add(TextField::new(name, value, Store::NO)?);
        }
        w.add_document(&doc)?;
    }
    w.force_merge(1)?;
    w.close()
}

/// Scores the conjunction `a AND b` over the whole segment of `dir` with
/// counting scorers, and checks where it stopped.
fn check_windows(dir: &TestDirectory, a: Arc<dyn Query>, b: Arc<dyn Query>) -> Result<()> {
    let reader = directory_reader::open(dir.as_directory())?;
    let searcher = IndexSearcher::new(Arc::clone(&reader) as Arc<dyn IndexReader>)?;
    let query: Arc<dyn Query> = Arc::new(
        BooleanQueryBuilder::new()
            .add(a, Occur::MUST)?
            .add(b, Occur::MUST)?
            .build(),
    );
    let weight = searcher.create_weight(searcher.rewrite(query)?, ScoreMode::TOP_SCORES, 1.0)?;
    let boolean_weight = weight
        .as_any()
        .and_then(|any| any.downcast_ref::<BooleanWeight>())
        .unwrap_or_else(|| panic!("java.lang.ClassCastException"));
    let ctx = (Arc::clone(&reader) as Arc<dyn IndexReader>).leaves()?[0].clone();
    let advance_shallow_calls = Arc::new(AtomicI64::new(0));
    let mut scorers: Vec<Box<dyn Scorer>> = Vec::new();
    for clause in boolean_weight.weighted_clauses() {
        let mut supplier = clause
            .weight
            .scorer_supplier(&ctx)?
            .unwrap_or_else(|| panic!("java.lang.NullPointerException"));
        scorers.push(Box::new(CountingScorer {
            r#in: supplier.get(i64::MAX)?,
            advance_shallow_calls: Arc::clone(&advance_shallow_calls),
        }));
    }
    let mut bulk_scorer = BlockMaxConjunctionBulkScorer::new(ctx.leaf_reader().max_doc(), scorers)?;

    let mut collector = TopKLeafCollector::new(10);
    let next = bulk_scorer
        .score(&mut collector, None, 0, NO_MORE_DOCS)
        .map_err(|e| e.into_lucene_error())?;

    assert_equals(&NO_MORE_DOCS, &next);
    assert_equals(&10, &collector.top_k.len());
    let calls = advance_shallow_calls.load(Ordering::SeqCst);
    Assert::assert_true_msg("no window computed score bounds", calls > 0);
    Assert::assert_true_msg(
        &format!("too many advanceShallow calls: {calls}"),
        calls < MAX_ADVANCE_SHALLOW_CALLS,
    );
    drop(bulk_scorer);
    drop(searcher);
    reader.close()
}

/// When the windows at the end of a segment are not competitive, the lead is
/// not advanced, and scoring must still stop at maxDoc rather than iterating
/// windows up to the provided max (NO_MORE_DOCS for whole-segment partitions).
///
/// Port of `TestBlockMaxConjunctionBulkScorer.testDoesNotIterateWindowsBeyondMaxDoc`.
fn test_does_not_iterate_windows_beyond_max_doc() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    index(&dir, |i| {
        // f1 is a short field: these docs fill the top-k with high scores
        let f1 = if i < 1000 { "a b" } else { "x" };
        let f2 = if i < 1000 {
            "z".to_string()
        } else if i < 3000 {
            // makes the "b" clause costlier, so the "a" clause leads
            format!("b{LONG_TAIL}")
        } else if i == NUM_DOCS - 1 {
            // last match, only through the low-scoring f2 field
            format!("a b{LONG_TAIL}")
        } else {
            // frequent in f2, never both
            format!("{}{LONG_TAIL}", if i % 2 == 0 { "a" } else { "b" })
        };
        vec![("f1", f1.to_string()), ("f2", f2)]
    })?;
    check_windows(&dir, field_disjunction("a")?, field_disjunction("b")?)?;
    dir.close()
}

/// The same segment shape over a single field, so that both clauses are plain
/// term scorers: Rucene runs those through a loop of its own until dynamic
/// pruning starts.
fn test_term_scorers_do_not_iterate_windows_beyond_max_doc() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    index(&dir, |i| {
        let f = if i < 1000 {
            "a b".to_string()
        } else if i < 3000 {
            format!("b{LONG_TAIL}")
        } else if i == NUM_DOCS - 1 {
            format!("a b{LONG_TAIL}")
        } else {
            format!("{}{LONG_TAIL}", if i % 2 == 0 { "a" } else { "b" })
        };
        vec![("f", f)]
    })?;
    check_windows(&dir, tq("f", "a"), tq("f", "b"))?;
    dir.close()
}

/// `private static Query fieldDisjunction(String term)`.
fn field_disjunction(term: &str) -> Result<Arc<dyn Query>> {
    Ok(Arc::new(
        BooleanQueryBuilder::new()
            .add(tq("f1", term), Occur::SHOULD)?
            .add(tq("f2", term), Occur::SHOULD)?
            .build(),
    ))
}

/// Keeps the top-k scores and sets the min competitive score like
/// TopScoreDocCollector.
struct TopKLeafCollector {
    k: usize,
    top_k: Vec<f32>,
}

impl TopKLeafCollector {
    fn new(k: usize) -> Self {
        TopKLeafCollector {
            k,
            top_k: Vec::with_capacity(k),
        }
    }
}

impl LeafCollector for TopKLeafCollector {
    fn set_scorer(&mut self, _scorer: &mut dyn Scorable) -> Result<()> {
        Ok(())
    }

    fn collect(&mut self, _doc: i32, scorer: &mut dyn Scorable) -> CollectionResult<()> {
        let score = scorer.score()?;
        if self.top_k.len() < self.k {
            self.top_k.push(score);
        } else if score > self.top_k[0] {
            self.top_k[0] = score;
        } else {
            return Ok(());
        }
        if self.top_k.len() == self.k {
            self.top_k.sort_by(f32::total_cmp);
            scorer.set_min_competitive_score(self.top_k[0].next_up())?;
        }
        Ok(())
    }
}

/// `private static class CountingScorer extends Scorer`.
///
/// Java checks the number of calls once scoring ended; this scorer also fails
/// as soon as the limit is passed, so that a scorer that iterates windows
/// beyond maxDoc ends the test at once.
struct CountingScorer {
    r#in: Box<dyn Scorer>,
    advance_shallow_calls: Arc<AtomicI64>,
}

impl Scorable for CountingScorer {
    fn score(&mut self) -> Result<f32> {
        self.r#in.score()
    }

    fn set_min_competitive_score(&mut self, min_score: f32) -> Result<()> {
        self.r#in.set_min_competitive_score(min_score)
    }
}

impl Scorer for CountingScorer {
    /// The wrapped scorer, so that the loop over concrete term scorers is the
    /// one that runs when both clauses are terms.
    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        self.r#in.as_any_mut()
    }

    fn doc_id(&self) -> i32 {
        self.r#in.doc_id()
    }

    fn iterator(&mut self) -> &mut dyn DocIdSetIterator {
        self.r#in.iterator()
    }

    fn two_phase_iterator(&mut self) -> Option<&mut dyn TwoPhaseIterator> {
        self.r#in.two_phase_iterator()
    }

    fn advance_shallow(&mut self, target: i32) -> Result<i32> {
        let calls = self.advance_shallow_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if calls >= MAX_ADVANCE_SHALLOW_CALLS {
            return Err(LuceneError::illegal_state(format!(
                "too many advanceShallow calls: {calls}, the last one for doc {target}"
            )));
        }
        self.r#in.advance_shallow(target)
    }

    fn get_max_score(&mut self, up_to: i32) -> Result<f32> {
        self.r#in.get_max_score(up_to)
    }
}
