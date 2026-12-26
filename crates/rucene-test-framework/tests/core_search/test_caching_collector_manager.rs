//! Port of `lucene/core/src/test/org/apache/lucene/search/TestCachingCollectorManager.java`.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::time::Duration;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::document::{Document, NumericDocValuesField, Store, StringField};
use rucene::error::{LuceneError, Result};
use rucene::index::directory_reader::{self, DirectoryReader};
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::NoMergePolicy;
use rucene::index::{IndexReader, LeafReaderContext};
use rucene::search::index_searcher::IndexSearcher;
use rucene::search::scorable::Scorable;
use rucene::search::top_score_doc_collector_manager::TopScoreDocCollectorManager;
use rucene::search::{
    CachingCollectorManager, CollectionError, CollectionResult, Collector, CollectorManager,
    Executor, LeafCollector, MatchAllDocsQuery, Query, ScoreMode, TopDocs,
};
use rucene::util::NamedThreadFactory;
use rucene_test_framework::index::random_index_writer::RandomIndexWriter;
use rucene_test_framework::jdk::thread_pool_executor::ThreadPoolExecutor;
use rucene_test_framework::util::java_exceptions::expect_throws;
use rucene_test_framework::util::lucene_test_case::TestDirectory;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use crate::core_search::support::tq;
use crate::core_support::{assert_equals, class, random, test, IAE};

const ISE: &str = "java.lang.IllegalStateException";
const NOT_AVAILABLE: &str = "cache is not available; re-run the query instead";

/// `TestCachingCollectorManager`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.search.TestCachingCollectorManager",
        vec![
            test("testCacheOverflow", test_cache_overflow),
            test("testNotCachedBeforeSearch", test_not_cached_before_search),
            test("testBasic", test_basic),
            test("testConstructor", test_constructor),
        ],
    )
}

/// The cases of this port that Java's class does not cover.
pub fn port_class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.search.TestCachingCollectorManagerPort",
        vec![
            test("testConcurrentSlicesReplay", test_concurrent_slices_replay),
            test("testOneSliceOverflows", test_one_slice_overflows),
            test(
                "testCachedOnceACollectorExists",
                test_cached_once_a_collector_exists,
            ),
            test(
                "testReplayAfterFailedSearch",
                test_replay_after_failed_search,
            ),
        ],
    )
}

/// `new TopScoreDocCollectorManager(10, Integer.MAX_VALUE)`.
fn top10() -> Result<TopScoreDocCollectorManager> {
    TopScoreDocCollectorManager::with_num_hits(10, i32::MAX)
}

fn match_all() -> Arc<dyn Query> {
    Arc::new(MatchAllDocsQuery::instance())
}

fn coll<T>(r: CollectionResult<T>) -> Result<T> {
    r.map_err(CollectionError::into_lucene_error)
}

/// An index of `num_docs` empty documents, and a searcher over it.
fn empty_docs(num_docs: impl Fn() -> i32) -> Result<(TestDirectory, Arc<dyn DirectoryReader>)> {
    let dir = LuceneTestCase::new_directory();
    let iw = RandomIndexWriter::new_with_mock_analyzer(&*random(), dir.as_directory())?;
    let mut i = 0;
    while i < num_docs() {
        iw.add_document(&Document::new())?;
        i += 1;
    }
    let reader = iw.get_reader()?;
    iw.close()?;
    Ok((dir, reader))
}

/// Port of `TestCachingCollectorManager.testCacheOverflow`.
fn test_cache_overflow() -> Result<()> {
    let (dir, reader) = empty_docs(|| LuceneTestCase::at_least(10))?;
    let searcher = LuceneTestCase::new_searcher(Arc::clone(&reader));

    let caching = CachingCollectorManager::new(top10()?, false, None, Some(0))?;

    searcher.search_with_manager(match_all(), &caching)?;
    Assert::assert_false(caching.is_cached());
    let e = expect_throws(ISE, || coll(caching.replay(&top10()?)));
    assert_equals(&Some(NOT_AVAILABLE), &e.message());

    drop(searcher);
    reader.close()?;
    dir.close()
}

/// Port of `TestCachingCollectorManager.testNotCachedBeforeSearch`.
fn test_not_cached_before_search() -> Result<()> {
    let caching = CachingCollectorManager::new(top10()?, false, None, Some(i32::MAX))?;
    Assert::assert_false(caching.is_cached());

    let e = expect_throws(ISE, || coll(caching.replay(&top10()?)));
    assert_equals(&Some(NOT_AVAILABLE), &e.message());
    Ok(())
}

/// Port of `TestCachingCollectorManager.testBasic`.
fn test_basic() -> Result<()> {
    let (dir, reader) = empty_docs(|| 10)?;
    let searcher = LuceneTestCase::new_searcher(Arc::clone(&reader));

    let caching = CachingCollectorManager::new(top10()?, true, None, Some(i32::MAX))?;

    let first_result = searcher.search_with_manager(match_all(), &caching)?;
    Assert::assert_true(caching.is_cached());
    assert_equals(&10, &first_result.total_hits.value());

    let replay_result = coll(caching.replay(&top10()?))?;
    assert_equals(
        &first_result.total_hits.value(),
        &replay_result.total_hits.value(),
    );
    assert_equals(
        &first_result.score_docs.len(),
        &replay_result.score_docs.len(),
    );

    drop(searcher);
    reader.close()?;
    dir.close()
}

/// Port of `TestCachingCollectorManager.testConstructor`.
fn test_constructor() -> Result<()> {
    for (max_ram_mb, max_docs) in [(None, None), (Some(1.0), Some(1))] {
        let e = expect_throws(IAE, || {
            CachingCollectorManager::new(top10()?, false, max_ram_mb, max_docs)
        });
        assert_equals(
            &Some("Exactly one of maxRAMMB or maxDocsToCache must be set"),
            &e.message(),
        );
    }
    Ok(())
}

/// `Executors.newFixedThreadPool(4)`.
fn fixed_thread_pool() -> Arc<ThreadPoolExecutor> {
    Arc::new(ThreadPoolExecutor::new(
        4,
        4,
        Duration::ZERO,
        NamedThreadFactory::new("TestCachingCollectorManager"),
    ))
}

/// `segments` segments: segment `i` holds `docs(i)` documents. Every document
/// has an `id`, a third of them the term `f:x`.
fn segments(
    segments: i32,
    docs: impl Fn(i32) -> i32,
) -> Result<(TestDirectory, Arc<dyn DirectoryReader>)> {
    let dir = LuceneTestCase::new_directory();
    let config = IndexWriterConfig::new();
    config.set_merge_policy(Some(NoMergePolicy::instance()))?;
    let w = IndexWriter::new(dir.as_directory(), config)?;
    for segment in 0..segments {
        for i in 0..docs(segment) {
            let mut doc = Document::new();
            doc.add(NumericDocValuesField::new("id", i64::from(i)));
            if i % 3 == 0 {
                doc.add(StringField::new("f", "x".to_string(), Store::NO)?);
            }
            w.add_document(&doc)?;
        }
        w.flush()?;
    }
    let reader = directory_reader::open_with_writer(&*w)?;
    w.close()?;
    assert_equals(
        &(segments as usize),
        &(Arc::clone(&reader) as Arc<dyn IndexReader>)
            .leaves()?
            .len(),
    );
    Ok((dir, reader))
}

/// `(doc, score bits)` of each hit.
fn hits(top_docs: &TopDocs) -> Vec<(i32, u32)> {
    top_docs
        .score_docs
        .iter()
        .map(|sd| (sd.doc, sd.score.to_bits()))
        .collect()
}

/// A concurrent search over several slices, replayed twice with and without
/// scores, also once the searcher and the caller's reader are gone: Java's
/// collectors keep the leaf contexts, and so the reader, reachable.
fn test_concurrent_slices_replay() -> Result<()> {
    let (dir, reader) = segments(12, |i| 20 + i)?;
    let service = fixed_thread_pool();
    for cache_scores in [true, false] {
        let searcher = IndexSearcher::with_executor(
            Arc::clone(&reader) as Arc<dyn IndexReader>,
            Some(Arc::clone(&service) as Arc<dyn Executor>),
        )?;
        Assert::assert_true(searcher.get_slices()?.len() > 1);
        for query in [match_all(), tq("f", "x")] {
            let caching =
                CachingCollectorManager::new(CollectAll::MANAGER, cache_scores, Some(1.0), None)?;
            let first = searcher.search_with_manager(Arc::clone(&query), &caching)?;
            Assert::assert_true(caching.is_cached());
            assert_equals(
                &(searcher.search_with_manager(Arc::clone(&query), &CollectAll::MANAGER)?),
                &first,
            );
            for _replay in 0..2 {
                assert_equals(&first, &coll(caching.replay(&CollectAll::MANAGER))?);
            }
            if cache_scores {
                let expected = searcher.search_with_manager(Arc::clone(&query), &top10()?)?;
                let replayed = coll(caching.replay(&top10()?))?;
                assert_equals(&hits(&expected), &hits(&replayed));
                assert_equals(&expected.total_hits.value(), &replayed.total_hits.value());
            }
        }

        let caching =
            CachingCollectorManager::new(CollectAll::MANAGER, cache_scores, None, Some(10_000))?;
        let first = searcher.search_with_manager(tq("f", "x"), &caching)?;
        drop(searcher);
        assert_equals(&first, &coll(caching.replay(&CollectAll::MANAGER))?);
    }
    TestUtil::shutdown_executor_service(Some(&*service));
    reader.close()?;
    dir.close()
}

/// One slice over its limit makes the whole cache unavailable, although the
/// other slices are cached.
fn test_one_slice_overflows() -> Result<()> {
    // The largest segment comes first in the first slice.
    let (dir, reader) = segments(12, |i| if i == 0 { 100 } else { 5 })?;
    let service = fixed_thread_pool();
    let searcher = IndexSearcher::with_executor(
        Arc::clone(&reader) as Arc<dyn IndexReader>,
        Some(Arc::clone(&service) as Arc<dyn Executor>),
    )?;
    Assert::assert_true(searcher.get_slices()?.len() > 1);
    let caching = CachingCollectorManager::new(CollectAll::MANAGER, false, None, Some(60))?;
    let first = searcher.search_with_manager(match_all(), &caching)?;
    assert_equals(&155, &first.len());
    Assert::assert_false(caching.is_cached());
    let e = expect_throws(ISE, || coll(caching.replay(&CollectAll::MANAGER)));
    assert_equals(&Some(NOT_AVAILABLE), &e.message());

    // The same search within the limit of every slice is cached.
    let caching = CachingCollectorManager::new(CollectAll::MANAGER, false, None, Some(200))?;
    searcher.search_with_manager(match_all(), &caching)?;
    Assert::assert_true(caching.is_cached());

    TestUtil::shutdown_executor_service(Some(&*service));
    drop(searcher);
    reader.close()?;
    dir.close()
}

/// Java's `isCached` looks at the collectors created so far: it answers `true`
/// as soon as one exists, and `replay` then collects nothing.
fn test_cached_once_a_collector_exists() -> Result<()> {
    let caching = CachingCollectorManager::new(CollectAll::MANAGER, false, None, Some(10))?;
    Assert::assert_false(caching.is_cached());
    let _collector = caching.new_collector()?;
    Assert::assert_true(caching.is_cached());
    assert_equals(&Vec::new(), &coll(caching.replay(&CollectAll::MANAGER))?);
    Ok(())
}

/// A search that fails in the middle of a leaf leaves that leaf with a context
/// and no documents. Java's `replay` fails on the assertion that both lists
/// have the same length, or with an `IndexOutOfBoundsException` when
/// assertions are disabled.
fn test_replay_after_failed_search() -> Result<()> {
    let (dir, reader) = segments(2, |_| 5)?;
    let searcher = IndexSearcher::new(Arc::clone(&reader) as Arc<dyn IndexReader>)?;
    for cache_scores in [false, true] {
        let caching = CachingCollectorManager::new(
            CollectAllManager { fail_at: Some(7) },
            cache_scores,
            None,
            Some(100),
        )?;
        let failure = expect_throws(ISE, || searcher.search_with_manager(match_all(), &caching));
        assert_equals(&Some("collect failed"), &failure.message());
        Assert::assert_true(caching.is_cached());

        let replayed = catch_unwind(AssertUnwindSafe(|| {
            coll(caching.replay(&CollectAll::MANAGER))
        }));
        match replayed {
            Err(_) => Assert::assert_true(cfg!(debug_assertions)),
            Ok(replayed) => {
                Assert::assert_false(cfg!(debug_assertions));
                let e = expect_throws("java.lang.IndexOutOfBoundsException", || replayed);
                assert_equals(&Some("Index 1 out of bounds for length 1"), &e.message());
            }
        }
    }
    drop(searcher);
    reader.close()?;
    dir.close()
}

/// Collects every global doc ID, failing on the `fail_at`-th one.
struct CollectAll {
    doc_base: i32,
    docs: Vec<i32>,
    fail_at: Option<usize>,
}

impl CollectAll {
    /// The manager that never fails.
    const MANAGER: CollectAllManager = CollectAllManager { fail_at: None };
}

impl LeafCollector for CollectAll {
    fn set_scorer(&mut self, _scorer: &mut dyn Scorable) -> Result<()> {
        Ok(())
    }

    fn collect(&mut self, doc: i32, _scorer: &mut dyn Scorable) -> CollectionResult<()> {
        self.docs.push(self.doc_base + doc);
        if self.fail_at == Some(self.docs.len()) {
            return Err(LuceneError::illegal_state("collect failed").into());
        }
        Ok(())
    }
}

impl Collector for CollectAll {
    fn get_leaf_collector<'a>(
        &'a mut self,
        context: &LeafReaderContext,
    ) -> CollectionResult<Box<dyn LeafCollector + 'a>> {
        self.doc_base = context.doc_base();
        Ok(Box::new(self))
    }

    fn score_mode(&self) -> ScoreMode {
        ScoreMode::COMPLETE_NO_SCORES
    }
}

/// The manager of [`CollectAll`]: its result is the sorted doc IDs.
#[derive(Clone, Copy)]
struct CollectAllManager {
    fail_at: Option<usize>,
}

impl CollectorManager for CollectAllManager {
    type Collector = CollectAll;
    type Output = Vec<i32>;

    fn new_collector(&self) -> Result<Self::Collector> {
        Ok(CollectAll {
            doc_base: 0,
            docs: Vec::new(),
            fail_at: self.fail_at,
        })
    }

    fn reduce(&self, collectors: Vec<Self::Collector>) -> Result<Self::Output> {
        let mut docs: Vec<i32> = collectors
            .into_iter()
            .flat_map(|collector| collector.docs)
            .collect();
        docs.sort_unstable();
        Ok(docs)
    }
}
