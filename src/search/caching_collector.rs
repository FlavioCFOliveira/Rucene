//! Caching and replaying a collection, ported from
//! `org.apache.lucene.search.CachingCollector`.

#![deny(unsafe_code)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::error::{LuceneError, Result};
use crate::index::multi_reader::get_top_level_context;
use crate::index::{IndexReaderContext, LeafReaderContext};
use crate::search::collection_terminated_exception::CollectionResult;
use crate::search::collector::{Collector, LeafCollector, SimpleCollector, SimpleCollectorImpl};
use crate::search::scorable::Scorable;
use crate::search::score_mode::ScoreMode;
use crate::search::weight::Weight;
use crate::util::ArrayUtil;

/// The initial capacity of a leaf's document buffer.
///
/// Equivalent to `CachingCollector.INITIAL_ARRAY_SIZE`.
const INITIAL_ARRAY_SIZE: i32 = 128;

/// The scorable that replays cached scores.
///
/// Equivalent to the private `CachingCollector.CachedScorable`.
#[derive(Debug, Default, Clone, Copy)]
struct CachedScorable {
    score: f32,
}

impl Scorable for CachedScorable {
    fn score(&mut self) -> Result<f32> {
        Ok(self.score)
    }
}

/// The scorable handed to the replay collector when scores were not cached.
///
/// **Divergence from Lucene 10.5.0.** Java replays a no-score cache without
/// ever calling `setScorer`, so the replayed collector's scorer stays `null`
/// and reading a score raises a `NullPointerException`. The port has no null
/// scorable, so it hands over one whose `score()` returns that
/// `NullPointerException`, without the JDK's helpful message, which names
/// the replayed collector's own field; the
/// documented contract — "if this instance does not cache scores, then Scorer
/// is not set on `other.setScorer` as well as scores are not replayed" — is
/// unchanged.
#[derive(Debug, Default, Clone, Copy)]
struct NoScorable;

impl Scorable for NoScorable {
    fn score(&mut self) -> Result<f32> {
        Err(LuceneError::null_pointer())
    }
}

/// A collector that does nothing.
///
/// Equivalent to the anonymous `SimpleCollector` that
/// `CachingCollector.create(boolean, double)` wraps when no collector is
/// supplied.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoOpCollector;

impl LeafCollector for NoOpCollector {
    fn set_scorer(&mut self, _scorer: &mut dyn Scorable) -> Result<()> {
        Ok(())
    }

    fn collect(&mut self, _doc: i32, _scorer: &mut dyn Scorable) -> CollectionResult<()> {
        Ok(())
    }
}

impl SimpleCollectorImpl for NoOpCollector {
    fn score_mode(&self) -> ScoreMode {
        ScoreMode::COMPLETE
    }
}

/// The cache a [`CachingCollector`] accumulates.
///
/// Equivalent to the fields Java splits between `CachingCollector`
/// (`cached`), `NoScoreCachingCollector` (`contexts`, `docs`,
/// `maxDocsToCache`) and `ScoreCachingCollector` (`scores`).
///
/// In Java a
/// [`CachingCollectorManager`](crate::search::CachingCollectorManager) keeps a
/// reference to each `CachingCollector` the search uses. The search owns its
/// collectors here, so what the manager reads of them is this state, which the
/// two share. `cached` is an atomic, for Java's `volatile`; the lists are
/// behind a lock, which the collection takes twice per leaf, when the leaf
/// starts and when it finishes, and never per document.
pub(crate) struct CachingState {
    /// Java's `volatile boolean cached`. The `Release` store and the `Acquire`
    /// load give its happens-before edge; nothing depends on the total order
    /// of several volatile accesses.
    cached: AtomicBool,
    cache_scores: bool,
    lists: Mutex<CachedLists>,
}

/// The lists of a [`CachingState`], one entry per collected leaf.
struct CachedLists {
    max_docs_to_cache: i32,
    /// The leaves that were collected; `None` once the cache has been
    /// invalidated.
    contexts: Option<Vec<Arc<CachedContext>>>,
    /// The documents of each leaf that finished; `None` once the cache has
    /// been invalidated.
    docs: Option<Vec<Arc<[i32]>>>,
    /// The scores of each leaf that finished; stays empty for the variant that
    /// caches no scores.
    scores: Vec<Arc<[f32]>>,
}

/// A leaf that was collected.
struct CachedContext {
    /// Another handle onto the context the search passed, with the same
    /// identity.
    context: LeafReaderContext,
    /// Keeps the reader context tree alive for as long as the cache: in Java a
    /// leaf context has a strong reference to its parent, here a weak one.
    /// `None` when the leaf is itself the top-level context.
    _top_level: Option<Arc<dyn IndexReaderContext>>,
}

impl CachedContext {
    fn new(context: &LeafReaderContext) -> Self {
        Self {
            context: context.clone(),
            _top_level: IndexReaderContext::parent(context)
                .and_then(|parent| parent.upgrade())
                .map(get_top_level_context),
        }
    }
}

/// `List.get(int)`, whose failure is Java's `IndexOutOfBoundsException`.
fn list_get<T>(list: &[T], index: usize) -> Result<&T> {
    list.get(index).ok_or_else(|| {
        LuceneError::unchecked(
            "java.lang.IndexOutOfBoundsException",
            format!("Index {index} out of bounds for length {}", list.len()),
        )
    })
}

impl CachingState {
    fn lists(&self) -> MutexGuard<'_, CachedLists> {
        self.lists.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Equivalent to `NoScoreCachingCollector.invalidate()`.
    fn invalidate(&self) {
        let mut lists = self.lists();
        lists.max_docs_to_cache = -1;
        lists.contexts = None;
        lists.docs = None;
    }

    /// Equivalent to `CachingCollector.isCached()`.
    pub(crate) fn is_cached(&self) -> bool {
        self.cached.load(Ordering::Acquire)
    }

    /// Equivalent to `NoScoreCachingCollector.replay(Collector)`.
    pub(crate) fn replay(&self, other: &mut dyn Collector) -> CollectionResult<()> {
        if !self.is_cached() {
            return Err(LuceneError::illegal_state(
                "cannot replay: cache was cleared because too much RAM was required".to_string(),
            )
            .into());
        }
        // The lists are copied, one reference count per leaf, so that the lock
        // is not held while `other` collects.
        let (contexts, docs, scores) = {
            let lists = self.lists();
            // A concurrent collection may have invalidated the cache since the
            // test above; Java then reads a `null` list.
            let (Some(contexts), Some(docs)) = (&lists.contexts, &lists.docs) else {
                return Err(LuceneError::null_pointer().into());
            };
            (contexts.clone(), docs.clone(), lists.scores.clone())
        };
        debug_assert_eq!(docs.len(), contexts.len());

        for (i, cached) in contexts.iter().enumerate() {
            let mut collector = other.get_leaf_collector(&cached.context)?;
            // A leaf whose collection failed has a context and no documents.
            let cached_docs = list_get(&docs, i)?;
            if self.cache_scores {
                // Equivalent to `ScoreCachingCollector.collect(LeafCollector,
                // int)`, which — unlike the no-score variant — does not call
                // `finish()`.
                let cached_scores = list_get(&scores, i)?;
                debug_assert_eq!(cached_docs.len(), cached_scores.len());
                let mut scorer = CachedScorable::default();
                collector.set_scorer(&mut scorer)?;
                for (&doc, &score) in cached_docs.iter().zip(cached_scores.iter()) {
                    scorer.score = score;
                    collector.collect(doc, &mut scorer)?;
                }
            } else {
                // Equivalent to
                // `NoScoreCachingCollector.collect(LeafCollector, int)`.
                let mut scorer = NoScorable;
                for &doc in cached_docs.iter() {
                    collector.collect(doc, &mut scorer)?;
                }
                collector.finish()?;
            }
        }
        Ok(())
    }
}

/// Caches all docs, and optionally also scores, coming from a search, and is
/// then able to replay them to another collector.
///
/// Equivalent to the abstract `org.apache.lucene.search.CachingCollector` and
/// its two concrete subclasses, `NoScoreCachingCollector` and
/// `ScoreCachingCollector`. You specify the maximum RAM this collector may use;
/// once collection is done, call [`is_cached`](Self::is_cached). If it returns
/// `true`, [`replay`](Self::replay) can drive a new collector; if it returns
/// `false`, too much RAM was required and the original search must be re-run.
///
/// **NOTE:** this type consumes 4 bytes per collected document, or 8 when
/// scores are cached. If the result set is large this can easily be a very
/// substantial amount of RAM.
///
/// **Divergence from Lucene 10.5.0.** Java models the two variants as a
/// subclass pair that override three methods — `scoreMode()`, the per-leaf
/// buffering and the replay. Rust has no implementation inheritance, so both
/// live in this one type and the variant is the presence of the score cache.
/// The buffering policy, the invalidation thresholds and the replay sequences
/// are unchanged.
pub struct CachingCollector<C: Collector> {
    inner: C,
    state: Arc<CachingState>,
}

impl<C: Collector> std::fmt::Debug for CachingCollector<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachingCollector")
            .field("cached", &self.state.is_cached())
            .field("cache_scores", &self.state.cache_scores)
            .finish_non_exhaustive()
    }
}

/// Converts a RAM budget in megabytes into a maximum number of cached
/// documents.
///
/// Equivalent to the arithmetic of
/// `CachingCollector.create(Collector, boolean, double)`.
fn max_docs_for_ram(cache_scores: bool, max_ram_mb: f64) -> i32 {
    let mut bytes_per_doc = std::mem::size_of::<i32>() as f64;
    if cache_scores {
        bytes_per_doc += std::mem::size_of::<f32>() as f64;
    }
    // Java's `(int)` cast of a double truncates towards zero and saturates;
    // Rust's `as i32` does the same.
    ((max_ram_mb * 1024.0 * 1024.0) / bytes_per_doc) as i32
}

impl CachingCollector<SimpleCollector<NoOpCollector>> {
    /// Creates a caching collector which does not wrap another collector.
    ///
    /// Equivalent to `CachingCollector.create(boolean, double)`. The cached
    /// documents and scores can later be [`replay`](Self::replay)ed.
    pub fn create_standalone(cache_scores: bool, max_ram_mb: f64) -> Self {
        Self::create_with_max_ram(
            SimpleCollector::new(NoOpCollector),
            cache_scores,
            max_ram_mb,
        )
    }
}

impl<C: Collector> CachingCollector<C> {
    /// The wrapped collector, Java's `in` field.
    pub(crate) fn into_inner(self) -> C {
        self.inner
    }

    /// The cache of this collector, which outlives it.
    pub(crate) fn state(&self) -> Arc<CachingState> {
        Arc::clone(&self.state)
    }

    /// Creates a caching collector that wraps `other` and caches documents, and
    /// optionally scores, up to the given RAM threshold.
    ///
    /// Equivalent to `CachingCollector.create(Collector, boolean, double)`.
    ///
    /// * `other` — the collector to wrap and delegate calls to;
    /// * `cache_scores` — whether to cache scores in addition to document IDs,
    ///   which increases the RAM consumed per document;
    /// * `max_ram_mb` — the maximum RAM, in megabytes, to consume for caching.
    ///   If the collector exceeds the threshold, nothing is cached.
    pub fn create_with_max_ram(other: C, cache_scores: bool, max_ram_mb: f64) -> Self {
        Self::create(
            other,
            cache_scores,
            max_docs_for_ram(cache_scores, max_ram_mb),
        )
    }

    /// Creates a caching collector that wraps `other` and caches documents, and
    /// optionally scores, up to the given document threshold.
    ///
    /// Equivalent to `CachingCollector.create(Collector, boolean, int)`.
    pub fn create(other: C, cache_scores: bool, max_docs_to_cache: i32) -> Self {
        Self {
            inner: other,
            state: Arc::new(CachingState {
                cached: AtomicBool::new(true),
                cache_scores,
                lists: Mutex::new(CachedLists {
                    max_docs_to_cache,
                    contexts: Some(Vec::new()),
                    docs: Some(Vec::new()),
                    scores: Vec::new(),
                }),
            }),
        }
    }

    /// Returns `true` if this collector is able to replay collection.
    ///
    /// Equivalent to the `final CachingCollector.isCached()`.
    pub fn is_cached(&self) -> bool {
        self.state.is_cached()
    }

    /// Replays the cached doc IDs, and their scores when they were cached, to
    /// the given collector.
    ///
    /// Equivalent to the abstract `CachingCollector.replay(Collector)`. If this
    /// instance does not cache scores, then no scorer is set on `other` and
    /// scores are not replayed.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`](crate::error::LuceneErrorKind::IllegalState) when this collector is not cached,
    /// that is, when the RAM limits were too low for the number of documents
    /// and scores to cache; that is the `IllegalStateException` Java throws.
    /// Propagates whatever the replayed collector
    /// fails with, including its early-termination signal.
    pub fn replay(&self, other: &mut dyn Collector) -> CollectionResult<()> {
        self.state.replay(other)
    }
}

impl<C: Collector> Collector for CachingCollector<C> {
    fn get_leaf_collector<'a>(
        &'a mut self,
        context: &LeafReaderContext,
    ) -> CollectionResult<Box<dyn LeafCollector + 'a>> {
        let Self { inner, state } = self;
        let inner = inner.get_leaf_collector(context)?;
        let max_docs_to_cache = {
            let mut lists = state.lists();
            if lists.max_docs_to_cache >= 0 {
                if let Some(contexts) = lists.contexts.as_mut() {
                    contexts.push(Arc::new(CachedContext::new(context)));
                }
            }
            lists.max_docs_to_cache
        };
        if max_docs_to_cache >= 0 {
            Ok(Box::new(CachingLeafCollector::new(
                inner,
                state,
                max_docs_to_cache,
            )))
        } else {
            Ok(inner)
        }
    }

    fn score_mode(&self) -> ScoreMode {
        if self.state.cache_scores {
            // Ensure the scores are collected so they can be replayed, even if
            // the wrapped collector doesn't need them.
            ScoreMode::COMPLETE
        } else {
            // Note: do *not* say the scores are not needed. Just because we
            // aren't caching the score doesn't mean the wrapped collector
            // doesn't need it to do its job.
            self.inner.score_mode()
        }
    }

    fn set_weight(&mut self, weight: Arc<dyn Weight>) {
        self.inner.set_weight(weight);
    }
}

/// The leaf collector a [`CachingCollector`] hands out.
///
/// Equivalent to `CachingCollector.NoScoreCachingLeafCollector` and its
/// subclass `ScoreCachingLeafCollector`, which Java declares as inner classes so
/// that they can write into the outer collector's cache; here that is an
/// explicit borrow.
struct CachingLeafCollector<'a> {
    inner: Box<dyn LeafCollector + 'a>,
    state: &'a CachingState,
    max_docs_to_cache: i32,
    /// The buffer of collected doc IDs; `None` once this leaf overflowed.
    docs: Option<Vec<i32>>,
    /// The buffer of collected scores, present only for the score-caching
    /// variant.
    scores: Option<Vec<f32>>,
    doc_count: i32,
}

impl<'a> CachingLeafCollector<'a> {
    /// Equivalent to
    /// `NoScoreCachingLeafCollector(LeafCollector, int, NoScoreCachingCollector)`
    /// and to its score-caching subclass's constructor.
    fn new(
        inner: Box<dyn LeafCollector + 'a>,
        state: &'a CachingState,
        max_docs_to_cache: i32,
    ) -> Self {
        let capacity = max_docs_to_cache.clamp(0, INITIAL_ARRAY_SIZE) as usize;
        Self {
            inner,
            state,
            max_docs_to_cache,
            docs: Some(vec![0; capacity]),
            scores: if state.cache_scores {
                Some(vec![0.0; capacity])
            } else {
                None
            },
            doc_count: 0,
        }
    }

    /// Equivalent to `NoScoreCachingLeafCollector.grow(int)` and its override.
    fn grow(&mut self, new_len: usize) {
        if let Some(docs) = self.docs.as_mut() {
            docs.resize(new_len, 0);
        }
        if let Some(scores) = self.scores.as_mut() {
            scores.resize(new_len, 0.0);
        }
    }

    /// Equivalent to `NoScoreCachingLeafCollector.invalidate()` and its
    /// override.
    fn invalidate(&mut self) {
        self.docs = None;
        self.scores = None;
        self.doc_count = -1;
        self.state.cached.store(false, Ordering::Release);
    }

    /// Equivalent to `NoScoreCachingLeafCollector.buffer(int)` and its override.
    fn buffer(&mut self, doc: i32, scorer: &mut dyn Scorable) -> Result<()> {
        let index = self.doc_count as usize;
        if let Some(docs) = self.docs.as_mut() {
            docs[index] = doc;
        }
        if self.scores.is_some() {
            let score = scorer.score()?;
            if let Some(scores) = self.scores.as_mut() {
                scores[index] = score;
            }
        }
        Ok(())
    }

    /// Equivalent to `NoScoreCachingLeafCollector.hasCache()`.
    fn has_cache(&self) -> bool {
        self.docs.is_some()
    }

    /// Equivalent to `NoScoreCachingLeafCollector.cachedDocs()`:
    /// `docs == null ? null : ArrayUtil.copyOfSubArray(docs, 0, docCount)`.
    fn cached_docs(&self) -> Option<Arc<[i32]>> {
        self.docs
            .as_ref()
            .map(|docs| Arc::from(&docs[..self.doc_count as usize]))
    }

    /// Equivalent to `ScoreCachingLeafCollector.cachedScores()`:
    /// `docs == null ? null : ArrayUtil.copyOfSubArray(scores, 0, docCount)`;
    /// `None` too for the variant that caches no scores.
    fn cached_scores(&self) -> Option<Arc<[f32]>> {
        self.docs.as_ref()?;
        self.scores
            .as_ref()
            .map(|scores| Arc::from(&scores[..self.doc_count as usize]))
    }

    /// Equivalent to `NoScoreCachingLeafCollector.postCollect()` and its
    /// override. Its only caller, [`finish`](LeafCollector::finish), calls it
    /// when [`has_cache`](Self::has_cache) holds, so `cachedDocs()` is never
    /// `null` here.
    fn post_collect(&mut self) {
        let Some(cached_docs) = self.cached_docs() else {
            return;
        };
        let cached_scores = self.cached_scores();
        let mut lists = self.state.lists();
        lists.max_docs_to_cache -= cached_docs.len() as i32;
        if let Some(docs) = lists.docs.as_mut() {
            docs.push(cached_docs);
        }
        if let Some(cached_scores) = cached_scores {
            lists.scores.push(cached_scores);
        }
    }
}

impl LeafCollector for CachingLeafCollector<'_> {
    fn set_scorer(&mut self, scorer: &mut dyn Scorable) -> Result<()> {
        self.inner.set_scorer(scorer)
    }

    fn collect(&mut self, doc: i32, scorer: &mut dyn Scorable) -> CollectionResult<()> {
        if let Some(capacity) = self.docs.as_ref().map(Vec::len) {
            if self.doc_count as usize >= capacity {
                if self.doc_count >= self.max_docs_to_cache {
                    self.invalidate();
                } else {
                    let new_len = ArrayUtil::oversize(self.doc_count as usize + 1, 4)
                        .min(self.max_docs_to_cache.max(0) as usize);
                    self.grow(new_len);
                }
            }
            if self.docs.is_some() {
                self.buffer(doc, scorer)?;
                self.doc_count += 1;
            }
        }
        self.inner.collect(doc, scorer)
    }

    fn finish(&mut self) -> Result<()> {
        if !self.has_cache() {
            self.state.invalidate();
        } else {
            self.post_collect();
        }
        Ok(())
    }
}
