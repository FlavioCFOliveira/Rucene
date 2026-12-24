//! Port of `lucene/core/src/test/org/apache/lucene/search/TestConstantScoreQuery.java`.

use std::any::Any;
use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::document::{Document, Store};
use rucene::error::Result;
use rucene::index::multi_reader::MultiReader;
use rucene::search::bit_set_doc_id_stream::BitSetDocIdStream;
use rucene::search::constant_score_query::ConstantBulkScorer;
use rucene::search::doc_id_stream::DocIdStream;
use rucene::search::scorable::{Scorable, SimpleScorable};
use rucene::util::{Bits, FixedBitSet};

use rucene::search::index_searcher::IndexSearcher;
use rucene::search::phrase_query::PhraseQuery;
use rucene::search::query_visitor::QueryVisitor;
use rucene::search::term_range_query::TermRangeQuery;
use rucene::search::{
    BooleanQueryBuilder, BulkScorer, CollectionResult, ConstantScoreQuery, LeafCollector,
    MatchNoDocsQuery, Occur, Query, ScoreMode, Weight, NO_MORE_DOCS,
};
use rucene_test_framework::index::random_index_writer::RandomIndexWriter;
use rucene_test_framework::search::query_utils::QueryUtils;
use rucene_test_framework::util::LuceneTestCase;

use crate::core_search::support::tq;
use crate::core_search::test_boost_query::assert_query_equals;
use crate::core_support::{
    assert_array_equals, assert_equals, assert_not_null, class, random, test,
};

/// `TestConstantScoreQuery`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.search.TestConstantScoreQuery",
        vec![
            test("testCSQ", test_csq),
            test(
                "testConstantScoreQueryAndFilter",
                test_constant_score_query_and_filter,
            ),
            test(
                "testPropagatesApproximations",
                test_propagates_approximations,
            ),
            test(
                "testRewriteBubblesUpMatchNoDocsQuery",
                test_rewrite_bubbles_up_match_no_docs_query,
            ),
            test(
                "testConstantBulkScorerForwardsDocIdStream",
                test_constant_bulk_scorer_forwards_doc_id_stream,
            ),
            test(
                "testConstantBulkScorerForwardsCollectRange",
                test_constant_bulk_scorer_forwards_collect_range,
            ),
        ],
    )
}

fn test_csq() -> Result<()> {
    let q1: Arc<dyn Query> = Arc::new(ConstantScoreQuery::new(tq("a", "b")));
    let q2: Arc<dyn Query> = Arc::new(ConstantScoreQuery::new(tq("a", "c")));
    let q3: Arc<dyn Query> = Arc::new(ConstantScoreQuery::new(Arc::new(
        TermRangeQuery::new_string_range("a", Some("b"), Some("c"), true, true)?,
    )));
    QueryUtils::check(&*q1);
    QueryUtils::check(&*q2);
    QueryUtils::check_equal(&*q1, &*q1);
    QueryUtils::check_equal(&*q2, &*q2);
    QueryUtils::check_equal(&*q3, &*q3);
    QueryUtils::check_unequal(&*q1, &*q2);
    QueryUtils::check_unequal(&*q2, &*q3);
    QueryUtils::check_unequal(&*q1, &*q3);
    QueryUtils::check_unequal(&*q1, &*tq("a", "b"));
    Ok(())
}

/// The test's private `QueryWrapper extends Query`.
#[derive(Debug)]
struct QueryWrapper {
    in_: Arc<dyn Query>,
}

impl Query for QueryWrapper {
    fn to_query_string(&self, _field: &str) -> String {
        "MockQuery".to_string()
    }

    fn create_weight(
        &self,
        searcher: &IndexSearcher,
        score_mode: ScoreMode,
        boost: f32,
    ) -> Result<Arc<dyn Weight>> {
        self.in_.create_weight(searcher, score_mode, boost)
    }

    fn visit(&self, visitor: &mut dyn QueryVisitor) {
        self.in_.visit(visitor);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn query_eq(&self, other: &dyn Query) -> bool {
        self.same_class_as(other)
            && other
                .as_any()
                .downcast_ref::<QueryWrapper>()
                .is_some_and(|o| self.in_.query_eq(&*o.in_))
    }

    fn query_hash(&self) -> i32 {
        31i32
            .wrapping_mul(self.class_hash())
            .wrapping_add(self.in_.query_hash())
    }
}

fn test_constant_score_query_and_filter() -> Result<()> {
    let d = LuceneTestCase::new_directory();
    let w = RandomIndexWriter::new_with_mock_analyzer(&*random(), d.as_directory())?;
    let mut doc = Document::new();
    doc.add(LuceneTestCase::new_string_field("field", "a", Store::NO));
    w.add_document(&doc)?;
    let mut doc = Document::new();
    doc.add(LuceneTestCase::new_string_field("field", "b", Store::NO));
    w.add_document(&doc)?;
    let r = w.get_reader()?;
    w.close()?;

    let filter_b: Arc<dyn Query> = Arc::new(QueryWrapper {
        in_: tq("field", "b"),
    });
    let query: Arc<dyn Query> = Arc::new(ConstantScoreQuery::new(Arc::clone(&filter_b)));

    let s = LuceneTestCase::new_searcher(Arc::clone(&r));
    let mut filtered = BooleanQueryBuilder::new();
    filtered.add(query, Occur::MUST)?;
    filtered.add(Arc::clone(&filter_b), Occur::FILTER)?;
    assert_equals(&1, &s.count(Arc::new(filtered.build()))?); // Query for field:b, Filter field:b

    let filter_a: Arc<dyn Query> = Arc::new(QueryWrapper {
        in_: tq("field", "a"),
    });
    let query: Arc<dyn Query> = Arc::new(ConstantScoreQuery::new(filter_a));

    let mut filtered = BooleanQueryBuilder::new();
    filtered.add(query, Occur::MUST)?;
    filtered.add(filter_b, Occur::FILTER)?;
    assert_equals(&0, &s.count(Arc::new(filtered.build()))?); // Query field:b, Filter field:a

    drop(s);
    r.close()?;
    d.close()?;
    Ok(())
}

// LUCENE-5307
// don't reuse the scorer of filters since they have been created with bulkScorer=false
fn test_propagates_approximations() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let w = RandomIndexWriter::new_with_mock_analyzer(&*random(), dir.as_directory())?;
    let mut doc = Document::new();
    let f = LuceneTestCase::new_text_field("field", "a b", Store::NO);
    doc.add(f);
    w.add_document(&doc)?;
    w.commit()?;

    let reader = w.get_reader()?;
    let mut searcher = LuceneTestCase::new_searcher(Arc::clone(&reader));
    searcher.set_query_cache(None); // to still have approximations

    let pq: Arc<dyn Query> = Arc::new(PhraseQuery::with_slop(0, "field", &["a", "b"])?);

    let q = searcher.rewrite(Arc::new(ConstantScoreQuery::new(pq)))?;

    let weight = searcher.create_weight(q, ScoreMode::COMPLETE, 1.0)?;
    let leaves = Arc::clone(searcher.get_index_reader()).leaves()?;
    let mut scorer = weight.scorer(&leaves[0])?.expect("matches");
    assert_not_null(&scorer.two_phase_iterator().map(|_| ()));

    drop((scorer, weight, searcher));
    reader.close()?;
    w.close()?;
    dir.close()?;
    Ok(())
}

fn test_rewrite_bubbles_up_match_no_docs_query() -> Result<()> {
    let searcher = LuceneTestCase::new_searcher(Arc::new(MultiReader::new(Vec::new(), true)?));

    let query: Arc<dyn Query> = Arc::new(ConstantScoreQuery::new(Arc::new(
        MatchNoDocsQuery::instance(),
    )));
    assert_query_equals(
        &(Arc::new(MatchNoDocsQuery::instance()) as Arc<dyn Query>),
        &searcher.rewrite(query)?,
    );
    Ok(())
}

/// `scorable()`.
fn scorable() -> SimpleScorable {
    let mut scorable = SimpleScorable::new();
    scorable.set_score(1.0);
    scorable
}

/// The anonymous `BulkScorer`s: they push a stream of documents, or a range.
enum PushingBulkScorer {
    Stream(FixedBitSet),
    Range(i32, i32),
}

impl BulkScorer for PushingBulkScorer {
    fn score(
        &mut self,
        collector: &mut dyn LeafCollector,
        _accept_docs: Option<&dyn Bits>,
        _min: i32,
        _max: i32,
    ) -> CollectionResult<i32> {
        let mut scorer = scorable();
        collector.set_scorer(&mut scorer)?;
        match self {
            Self::Stream(docs) => {
                collector.collect_stream(&mut BitSetDocIdStream::new(docs, 0), &mut scorer)?;
            }
            Self::Range(min, max) => collector.collect_range(*min, *max, &mut scorer)?,
        }
        Ok(NO_MORE_DOCS)
    }

    fn cost(&self) -> i64 {
        2
    }
}

/// The anonymous `LeafCollector`s: what they received, by method.
#[derive(Default)]
struct BulkOnlyCollector {
    collected: Vec<i32>,
    ranges: Vec<(i32, i32)>,
}

impl LeafCollector for BulkOnlyCollector {
    fn set_scorer(&mut self, scorer: &mut dyn Scorable) -> Result<()> {
        assert_equals(&2.0f32, &scorer.score()?);
        Ok(())
    }

    fn collect(&mut self, _doc: i32, _scorer: &mut dyn Scorable) -> CollectionResult<()> {
        Assert::fail("ConstantBulkScorer should preserve bulk collection")
    }

    fn collect_stream(
        &mut self,
        stream: &mut dyn DocIdStream,
        scorer: &mut dyn Scorable,
    ) -> CollectionResult<()> {
        assert_equals(&2.0f32, &scorer.score()?);
        let mut buffer = [0; 2];
        let mut size = stream.into_array(&mut buffer);
        while size != 0 {
            self.collected.extend_from_slice(&buffer[..size]);
            size = stream.into_array(&mut buffer);
        }
        Ok(())
    }

    fn collect_range(
        &mut self,
        min: i32,
        max: i32,
        scorer: &mut dyn Scorable,
    ) -> CollectionResult<()> {
        assert_equals(&2.0f32, &scorer.score()?);
        self.ranges.push((min, max));
        Ok(())
    }
}

fn push(source: PushingBulkScorer) -> Result<BulkOnlyCollector> {
    let mut collector = BulkOnlyCollector::default();
    let mut scorer = ConstantBulkScorer::new(Box::new(source), 2.0);
    assert_equals(
        &NO_MORE_DOCS,
        &scorer
            .score(&mut collector, None, 0, 8)
            .map_err(|e| e.into_lucene_error())?,
    );
    Ok(collector)
}

fn test_constant_bulk_scorer_forwards_doc_id_stream() -> Result<()> {
    let mut docs = FixedBitSet::new(8);
    docs.set(1);
    docs.set(3);
    let collector = push(PushingBulkScorer::Stream(docs))?;
    assert_array_equals(&[1, 3], &collector.collected);
    assert_equals(&0, &collector.ranges.len());
    Ok(())
}

fn test_constant_bulk_scorer_forwards_collect_range() -> Result<()> {
    let collector = push(PushingBulkScorer::Range(2, 5))?;
    assert_equals(&vec![(2, 5)], &collector.ranges);
    assert_equals(&0, &collector.collected.len());
    Ok(())
}
