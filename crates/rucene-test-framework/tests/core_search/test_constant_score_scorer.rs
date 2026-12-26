//! Port of `lucene/core/src/test/org/apache/lucene/search/TestConstantScoreScorer.java`.

use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::analysis::Analyzer;
use rucene::document::{Document, Store};
use rucene::error::{LuceneErrorKind, Result};
use rucene::index::directory_reader::{self, DirectoryReader};
use rucene::index::index_writer::IndexWriter;
use rucene::index::postings_enum::DocAndFloatFeatureBuffer;
use rucene::search::disi_wrapper::DisiWrapper;
use rucene::search::disjunction_disi_approximation::DisjunctionDISIApproximation;
use rucene::search::phrase_query::PhraseQuery;
use rucene::search::scorable::Scorable;
use rucene::search::scorer::{into_scorer_iterator, Scorer};
use rucene::search::top_score_doc_collector_manager::TopScoreDocCollectorManager;
use rucene::search::total_hits::TotalHitsRelation;
use rucene::search::{
    all, range, BooleanQueryBuilder, ConstantScoreQuery, ConstantScoreScorer, DocIdSetIterator,
    Occur, Query, ScoreMode, ScorerIterator, TwoPhaseIterator, NO_MORE_DOCS,
};
use rucene::util::bit_set::{BitSet, BitSetIterator};
use rucene::util::{Bits, FixedBitSet};
use rucene_test_framework::analysis::MockAnalyzer;
use rucene_test_framework::index::random_index_writer::RandomIndexWriter;
use rucene_test_framework::search::asserting_scorer::AssertingScorer;
use rucene_test_framework::util::lucene_test_case::TestDirectory;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use crate::core_search::support::{close_dir, close_reader, tq};
use crate::core_support::{assert_array_equals, assert_equals, class, random, test};

const FIELD: &str = "f";
const VALUES: [&str; 7] = [
    "foo",
    "bar",
    "foo bar",
    "bar foo",
    "foo not bar",
    "bar foo bar",
    "azerty",
];

/// `TERM_QUERY`.
fn term_query() -> Result<Arc<dyn Query>> {
    let mut b = BooleanQueryBuilder::new();
    b.add(tq(FIELD, "foo"), Occur::MUST)?;
    b.add(tq(FIELD, "bar"), Occur::MUST)?;
    Ok(Arc::new(b.build()))
}

/// `PHRASE_QUERY`.
fn phrase_query() -> Result<Arc<dyn Query>> {
    Ok(Arc::new(PhraseQuery::with_slop(0, FIELD, &["foo", "bar"])?))
}

/// `TestConstantScoreScorer`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.search.TestConstantScoreScorer",
        vec![
            test("testMatching_ScoreMode_COMPLETE", || {
                test_matching(ScoreMode::COMPLETE)
            }),
            test("testMatching_ScoreMode_COMPLETE_NO_SCORES", || {
                test_matching(ScoreMode::COMPLETE_NO_SCORES)
            }),
            test(
                "testMatching_ScoreMode_TOP_SCORES",
                test_matching_top_scores,
            ),
            test("testTwoPhaseMatching_ScoreMode_COMPLETE", || {
                test_two_phase_matching(ScoreMode::COMPLETE)
            }),
            test("testTwoPhaseMatching_ScoreMode_COMPLETE_NO_SCORES", || {
                test_two_phase_matching(ScoreMode::COMPLETE_NO_SCORES)
            }),
            test(
                "testTwoPhaseMatching_ScoreMode_TOP_SCORES",
                test_two_phase_matching_top_scores,
            ),
            test("testEarlyTermination", test_early_termination),
            test(
                "testNextDocsAndScoresSkipsFullyDeletedBatches",
                test_next_docs_and_scores_skips_fully_deleted_batches,
            ),
            test(
                "testNextDocsAndScoresRandomClusteredDeletions",
                test_next_docs_and_scores_random_clustered_deletions,
            ),
            test(
                "testBulkMethodsStopAtTheCurrentDocOnceTheScoreIsNotCompetitive",
                test_bulk_methods_stop_at_the_current_doc_once_the_score_is_not_competitive,
            ),
            test(
                "testEmptyBufferWithMatchesLeftIsAnError",
                test_empty_buffer_with_matches_left_is_an_error,
            ),
        ],
    )
}

/// `assertEquals(1f, scorer.score(), 0)`.
fn assert_score_one(scorer: &mut ConstantScoreScorer) -> Result<()> {
    Assert::assert_equals_float_msg(None, 1.0, scorer.score()?, 0.0);
    Ok(())
}

/// The opening steps every matching test shares: the first doc, its score,
/// and the effect of `setMinCompetitiveScore(2f)` on the current doc.
fn first_doc_then_min_competitive(scorer: &mut ConstantScoreScorer) -> Result<i32> {
    let doc = scorer.iterator().next_doc()?;
    assert_equals(&2, &doc);
    assert_score_one(scorer)?;

    // Lower bound of the scores is 1f, so setting minCompetitiveScore higher
    // than 1f should not stop the iterator from the current doc
    scorer.set_min_competitive_score(2.0)?;
    assert_equals(&doc, &Scorer::doc_id(scorer));
    assert_equals(&doc, &scorer.iterator().doc_id());
    assert_score_one(scorer)?;
    Ok(doc)
}

fn test_matching(score_mode: ScoreMode) -> Result<()> {
    let mut index = TestConstantScoreScorerIndex::new()?;
    let result = (|| -> Result<()> {
        let mut scorer = index.constant_score_scorer(term_query()?, 1.0, score_mode)?;

        // "foo bar" match
        first_doc_then_min_competitive(&mut scorer)?;

        // "bar foo" match
        let doc = scorer.iterator().next_doc()?;
        assert_equals(&3, &doc);
        assert_score_one(&mut scorer)?;

        // "foo not bar" match
        let doc = scorer.iterator().next_doc()?;
        assert_equals(&4, &doc);
        assert_score_one(&mut scorer)?;

        // "foo bar foo" match
        let doc = scorer.iterator().next_doc()?;
        assert_equals(&5, &doc);
        assert_score_one(&mut scorer)?;

        let doc = scorer.iterator().next_doc()?;
        assert_equals(&NO_MORE_DOCS, &doc);
        Ok(())
    })();
    result.and(index.close())
}

fn test_matching_top_scores() -> Result<()> {
    let mut index = TestConstantScoreScorerIndex::new()?;
    let result = (|| -> Result<()> {
        let mut scorer = index.constant_score_scorer(term_query()?, 1.0, ScoreMode::TOP_SCORES)?;

        // "foo bar" match
        first_doc_then_min_competitive(&mut scorer)?;

        // Iterator was already set to empty by setMinCompetitiveScore, so
        // next doc will be NO_MORE_DOCS
        let doc = scorer.iterator().next_doc()?;
        assert_equals(&NO_MORE_DOCS, &doc);
        Ok(())
    })();
    result.and(index.close())
}

fn test_two_phase_matching(score_mode: ScoreMode) -> Result<()> {
    let mut index = TestConstantScoreScorerIndex::new()?;
    let result = (|| -> Result<()> {
        let mut scorer = index.constant_score_scorer(phrase_query()?, 1.0, score_mode)?;

        // "foo bar" match
        first_doc_then_min_competitive(&mut scorer)?;

        // "foo not bar" will match the approximation but not the two phase
        // iterator

        // "foo bar foo" match
        let doc = scorer.iterator().next_doc()?;
        assert_equals(&5, &doc);
        assert_score_one(&mut scorer)?;

        let doc = scorer.iterator().next_doc()?;
        assert_equals(&NO_MORE_DOCS, &doc);
        Ok(())
    })();
    result.and(index.close())
}

fn test_two_phase_matching_top_scores() -> Result<()> {
    let mut index = TestConstantScoreScorerIndex::new()?;
    let result = (|| -> Result<()> {
        let mut scorer =
            index.constant_score_scorer(phrase_query()?, 1.0, ScoreMode::TOP_SCORES)?;

        // "foo bar" match
        first_doc_then_min_competitive(&mut scorer)?;

        // Iterator was already set to empty by setMinCompetitiveScore, so
        // next doc will be NO_MORE_DOCS
        let doc = scorer.iterator().next_doc()?;
        assert_equals(&NO_MORE_DOCS, &doc);
        Ok(())
    })();
    result.and(index.close())
}

/// `static class TestConstantScoreScorerIndex implements AutoCloseable`.
struct TestConstantScoreScorerIndex {
    directory: Option<TestDirectory>,
    reader: Option<Arc<dyn DirectoryReader>>,
}

impl TestConstantScoreScorerIndex {
    fn new() -> Result<Self> {
        let directory = LuceneTestCase::new_directory();

        let config = LuceneTestCase::new_index_writer_config();
        config.set_merge_policy(Some(LuceneTestCase::new_log_merge_policy_use_cfs(
            random().next_boolean(),
        )))?;
        let writer =
            RandomIndexWriter::new_with_config(&*random(), directory.as_directory(), config)?;

        for value in VALUES {
            let mut doc = Document::new();
            doc.add(LuceneTestCase::new_text_field(FIELD, value, Store::YES));
            writer.add_document(&doc)?;
        }
        writer.force_merge(1)?;

        let reader = writer.get_reader()?;
        writer.close()?;
        Ok(TestConstantScoreScorerIndex {
            directory: Some(directory),
            reader: Some(reader),
        })
    }

    fn constant_score_scorer(
        &self,
        query: Arc<dyn Query>,
        score: f32,
        score_mode: ScoreMode,
    ) -> Result<ConstantScoreScorer> {
        let searcher =
            LuceneTestCase::new_searcher(Arc::clone(self.reader.as_ref().expect("open")));
        let weight =
            searcher.create_weight(Arc::new(ConstantScoreQuery::new(query)), score_mode, 1.0)?;
        let leaves = Arc::clone(searcher.get_index_reader()).leaves()?;
        assert_equals(&1, &leaves.len());

        let context = &leaves[0];
        let scorer = weight.scorer(context)?.expect("matches");

        // `scorer.twoPhaseIterator() == null ? scorer.iterator() :
        // scorer.twoPhaseIterator()`: the scorer's own iteration, which the
        // new scorer shares.
        Ok(match into_scorer_iterator(scorer) {
            ScorerIterator::Simple(iterator) => {
                ConstantScoreScorer::from_iterator(score, score_mode, iterator)
            }
            ScorerIterator::TwoPhase(two_phase) => {
                ConstantScoreScorer::from_two_phase(score, score_mode, two_phase)
            }
        })
    }

    fn close(&mut self) -> Result<()> {
        close_reader(self.reader.take())?;
        close_dir(self.directory.take())
    }
}

fn test_early_termination() -> Result<()> {
    let analyzer: Arc<dyn Analyzer> = Arc::new(MockAnalyzer::new(&*random()));
    let dir = LuceneTestCase::new_directory();
    let config = LuceneTestCase::new_index_writer_config_analyzer(Some(analyzer));
    config.set_max_buffered_docs(2)?;
    config.set_merge_policy(Some(Arc::new(LuceneTestCase::new_log_merge_policy())))?;
    let iw = IndexWriter::new(dir.as_directory(), config)?;
    let num_docs = 50;
    for i in 0..num_docs {
        let mut doc = Document::new();
        let f = LuceneTestCase::new_text_field(
            "key",
            if i % 2 == 0 { "foo bar" } else { "baz" },
            Store::YES,
        );
        doc.add(f);
        iw.add_document(&doc)?;
    }
    let ir = directory_reader::open_with_writer(&*iw)?;

    let is = LuceneTestCase::new_searcher_threads(Arc::clone(&ir), true, true, false);

    let c = TopScoreDocCollectorManager::with_num_hits(10, 10)?;
    let top_docs =
        is.search_with_manager(Arc::new(ConstantScoreQuery::new(tq("key", "foo"))), &c)?;
    assert_equals(&11, &top_docs.total_hits.value());
    assert_equals(
        &TotalHitsRelation::GREATER_THAN_OR_EQUAL_TO,
        &top_docs.total_hits.relation(),
    );

    let c = TopScoreDocCollectorManager::with_num_hits(10, 10)?;
    let mut b = BooleanQueryBuilder::new();
    b.add(
        Arc::new(ConstantScoreQuery::new(tq("key", "foo"))),
        Occur::SHOULD,
    )?;
    b.add(
        Arc::new(ConstantScoreQuery::new(tq("key", "bar"))),
        Occur::FILTER,
    )?;
    let query: Arc<dyn Query> = Arc::new(b.build());
    let top_docs = is.search_with_manager(query, &c)?;
    assert_equals(&11, &top_docs.total_hits.value());
    assert_equals(
        &TotalHitsRelation::GREATER_THAN_OR_EQUAL_TO,
        &top_docs.total_hits.relation(),
    );

    iw.close()?;
    drop(is);
    ir.close()?;
    dir.close()?;
    Ok(())
}

/// The live docs of `testNextDocsAndScoresSkipsFullyDeletedBatches`.
#[derive(Debug)]
struct LiveFrom {
    first_live_doc: usize,
    max_doc: usize,
}

impl Bits for LiveFrom {
    fn get(&self, index: usize) -> bool {
        index >= self.first_live_doc
    }

    fn length(&self) -> usize {
        self.max_doc
    }
}

/// `new DisiWrapper(new ConstantScoreScorer(1f, ScoreMode.COMPLETE_NO_SCORES, disi), false)`.
fn constant_wrapper(disi: Box<dyn DocIdSetIterator>) -> DisiWrapper {
    DisiWrapper::new(
        Box::new(ConstantScoreScorer::from_iterator(
            1.0,
            ScoreMode::COMPLETE_NO_SCORES,
            disi,
        )),
        false,
    )
}

/// Collects every batch of `nextDocsAndScores(maxDoc, liveDocs, buffer)`.
fn collect_batches(
    scorer: &mut dyn Scorer,
    max_doc: i32,
    live_docs: &dyn Bits,
) -> Result<Vec<i32>> {
    let mut buffer = DocAndFloatFeatureBuffer::new();
    let mut collected = Vec::new();
    scorer.next_docs_and_scores(max_doc, Some(live_docs), &mut buffer)?;
    while buffer.size > 0 {
        for i in 0..buffer.size {
            collected.push(buffer.docs[i]);
            assert_equals(&2.0f32, &buffer.features[i]);
        }
        scorer.next_docs_and_scores(max_doc, Some(live_docs), &mut buffer)?;
    }
    Ok(collected)
}

/// An empty `DocAndFloatFeatureBuffer` tells callers that the iterator has no
/// doc left before `upTo`, so batches whose docs are all deleted must not be
/// reported as such.
fn test_next_docs_and_scores_skips_fully_deleted_batches() -> Result<()> {
    let max_doc = 10_000;
    let first_live_doc = 9_000;
    let live_docs = LiveFrom {
        first_live_doc: first_live_doc as usize,
        max_doc: max_doc as usize,
    };

    for score_mode in [ScoreMode::COMPLETE, ScoreMode::TOP_SCORES] {
        for disjunction in [false, true] {
            let disi: Box<dyn DocIdSetIterator> = if disjunction {
                Box::new(DisjunctionDISIApproximation::of(
                    vec![
                        constant_wrapper(Box::new(range(0, 5_000)?)),
                        constant_wrapper(Box::new(range(5_000, max_doc)?)),
                    ],
                    i64::from(max_doc),
                ))
            } else {
                Box::new(all(max_doc)?)
            };

            let mut scorer = ConstantScoreScorer::from_iterator(2.0, score_mode, disi);
            assert_equals(&0, &scorer.iterator().next_doc()?);

            let collected = collect_batches(&mut scorer, max_doc, &live_docs)?;
            let expected: Vec<i32> = (first_live_doc..max_doc).collect();
            assert_equals(&expected, &collected);
        }
    }
    Ok(())
}

/// Randomized companion to the test above. Reaching a fully deleted batch takes
/// a doc ID range that spans more than one batch together with deletions that
/// cluster, so uniformly random deletions over the small indexes that most
/// randomized tests build never get there. Scorers are wrapped in
/// `AssertingScorer` so that the buffer contract is checked as well.
fn test_next_docs_and_scores_random_clustered_deletions() -> Result<()> {
    let iters = LuceneTestCase::at_least(10);
    for _iter in 0..iters {
        let max_doc = TestUtil::next_int(&*random(), 12_000, 30_000);
        let density = 1.0 / (1 << random().next_int_bound(3)) as f32;

        let mut matches = FixedBitSet::new(max_doc as usize);
        for doc in 0..max_doc as usize {
            if random().next_float() < density {
                matches.set(doc);
            }
        }
        if matches.cardinality() == 0 {
            continue;
        }

        // A run of deleted docs wide enough to swallow a whole batch whatever its alignment, plus
        // scattered deletions.
        let mut live_docs = FixedBitSet::new(max_doc as usize);
        live_docs.set_range(0, max_doc as usize);
        let run_length = TestUtil::next_int(&*random(), 2 * 4096, (3 * 4096).min(max_doc));
        let run_start = TestUtil::next_int(&*random(), 0, max_doc - run_length);
        live_docs.clear_range(run_start as usize, (run_start + run_length) as usize);
        for _ in 0..random().next_int_bound(100) {
            live_docs.clear(random().next_int_bound(max_doc) as usize);
        }

        let expected: Vec<i32> = (0..max_doc)
            .filter(|&doc| matches.get(doc as usize) && live_docs.get(doc as usize))
            .collect();

        let bits_iterator = |bits: FixedBitSet| -> Result<Box<dyn DocIdSetIterator>> {
            let cost = bits.cardinality() as i64;
            Ok(Box::new(BitSetIterator::new(
                Arc::new(bits) as Arc<dyn BitSet>,
                cost,
            )?))
        };
        let disi: Box<dyn DocIdSetIterator> = if random().next_boolean() {
            let num_subs = TestUtil::next_int(&*random(), 2, 4);
            let mut sub_sets: Vec<FixedBitSet> = (0..num_subs)
                .map(|_| FixedBitSet::new(max_doc as usize))
                .collect();
            for doc in 0..max_doc as usize {
                if matches.get(doc) {
                    sub_sets[random().next_int_bound(num_subs) as usize].set(doc);
                }
            }
            let mut subs = Vec::new();
            for sub_set in sub_sets {
                subs.push(constant_wrapper(bits_iterator(sub_set)?));
            }
            Box::new(DisjunctionDISIApproximation::of(subs, i64::from(max_doc)))
        } else {
            bits_iterator(matches)?
        };

        let score_mode = if random().next_boolean() {
            ScoreMode::COMPLETE
        } else {
            ScoreMode::TOP_SCORES
        };
        let mut scorer = AssertingScorer::wrap(
            Box::new(ConstantScoreScorer::from_iterator(2.0, score_mode, disi)),
            true,
            false,
        );
        scorer.iterator().next_doc()?;

        let collected = collect_batches(&mut *scorer, max_doc, &live_docs)?;
        assert_equals(&expected, &collected);
    }
    Ok(())
}

/// A two-phase view of `all(maxDoc)` that confirms the even documents.
struct EvenDocs(Box<dyn DocIdSetIterator>);

impl TwoPhaseIterator for EvenDocs {
    fn approximation(&mut self) -> &mut dyn DocIdSetIterator {
        &mut *self.0
    }

    fn approximation_ref(&self) -> &dyn DocIdSetIterator {
        &*self.0
    }

    fn matches(&mut self) -> Result<bool> {
        Ok(self.0.doc_id() % 2 == 0)
    }

    fn match_cost(&self) -> f32 {
        1.0
    }
}

/// Not in Lucene: `setMinCompetitiveScore` above the constant score replaces
/// the approximation by an empty one (`ConstantScoreScorer.java`,
/// `DocIdSetIteratorWrapper`), so the bulk methods return the current document
/// at most.
fn test_bulk_methods_stop_at_the_current_doc_once_the_score_is_not_competitive() -> Result<()> {
    let max_doc = 1_000;
    let scorer = |two_phase: bool| -> Result<Box<dyn Scorer>> {
        let disi = Box::new(all(max_doc)?);
        Ok(Box::new(if two_phase {
            ConstantScoreScorer::from_two_phase(
                1.0,
                ScoreMode::TOP_SCORES,
                Box::new(EvenDocs(disi)),
            )
        } else {
            ConstantScoreScorer::from_iterator(1.0, ScoreMode::TOP_SCORES, disi)
        }))
    };
    for two_phase in [false, true] {
        let mut into_bits = scorer(two_phase)?;
        assert_equals(&10, &into_bits.iterator().advance(10)?);
        into_bits.set_min_competitive_score(2.0)?;
        let mut bits = FixedBitSet::new(max_doc as usize);
        into_bits.iterator().into_bit_set(max_doc, &mut bits, 0)?;
        assert_equals(&1, &bits.cardinality());
        assert_equals(&true, &bits.get(10));
        assert_equals(&NO_MORE_DOCS, &into_bits.iterator().doc_id());

        let mut into_docs = scorer(two_phase)?;
        assert_equals(&10, &into_docs.iterator().advance(10)?);
        into_docs.set_min_competitive_score(2.0)?;
        let mut docs = [0; 16];
        assert_equals(&1, &into_docs.iterator().into_array(max_doc, &mut docs)?);
        assert_array_equals(&[10], &docs[..1]);
    }
    Ok(())
}

/// A scorer that reports an empty batch while documents are left.
struct EmptyBatches(ConstantScoreScorer);

impl Scorable for EmptyBatches {
    fn score(&mut self) -> Result<f32> {
        self.0.score()
    }
}

impl Scorer for EmptyBatches {
    fn doc_id(&self) -> i32 {
        self.0.doc_id()
    }

    fn iterator(&mut self) -> &mut dyn DocIdSetIterator {
        self.0.iterator()
    }

    fn get_max_score(&mut self, up_to: i32) -> Result<f32> {
        self.0.get_max_score(up_to)
    }

    fn next_docs_and_scores(
        &mut self,
        _up_to: i32,
        _live_docs: Option<&dyn Bits>,
        buffer: &mut DocAndFloatFeatureBuffer,
    ) -> Result<()> {
        buffer.size = 0;
        Ok(())
    }
}

/// Not in Lucene: `AssertingScorer` rejects an empty batch when documents are
/// left before `upTo`.
fn test_empty_buffer_with_matches_left_is_an_error() -> Result<()> {
    let mut scorer = AssertingScorer::wrap(
        Box::new(EmptyBatches(ConstantScoreScorer::from_iterator(
            1.0,
            ScoreMode::COMPLETE,
            Box::new(all(100)?),
        ))),
        true,
        false,
    );
    scorer.iterator().next_doc()?;
    let mut buffer = DocAndFloatFeatureBuffer::new();
    let error = scorer
        .next_docs_and_scores(100, None, &mut buffer)
        .expect_err("an empty batch before upTo");
    let LuceneErrorKind::AssertionError(message) = error.kind() else {
        panic!("{error}");
    };
    assert_equals(
        &"An empty buffer means that no doc is left before upTo=100, but the iterator is on \
          doc=0. Implementations that filter the buffer, e.g. on liveDocs, must keep loading \
          batches until one is non-empty.",
        &message.as_str(),
    );
    Ok(())
}
