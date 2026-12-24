//! Caching and replaying a concurrent collection, ported from
//! `org.apache.lucene.search.CachingCollectorManager`.

#![deny(unsafe_code)]

use std::sync::{Arc, Mutex, PoisonError};

use crate::error::{LuceneError, Result};
use crate::search::caching_collector::{CachingCollector, CachingState};
use crate::search::collection_terminated_exception::CollectionResult;
use crate::search::collector::CollectorManager;

/// A [`CollectorManager`] that wraps another one and caches, for each slice of
/// the search, every collected document and optionally its score, so that they
/// can be replayed into a second-pass manager without running the query again.
///
/// Equivalent to
/// `org.apache.lucene.search.CachingCollectorManager<C extends Collector, R>`,
/// which Lucene marks experimental.
///
/// One [`CachingCollector`] is created per slice. [`replay`](Self::replay)
/// replays each cached slice into a fresh second-pass collector, and reduces
/// all of them together. This works with sequential and concurrent search.
///
/// ```no_run
/// # use rucene::search::{CachingCollectorManager, CollectionResult, CollectorManager, IndexSearcher, Query};
/// # use std::sync::Arc;
/// # fn two_passes<M1, M2>(
/// #     searcher: &IndexSearcher,
/// #     query: Arc<dyn Query>,
/// #     first_pass_manager: M1,
/// #     second_pass_manager: M2,
/// # ) -> CollectionResult<()>
/// # where
/// #     M1: CollectorManager,
/// #     M1::Collector: Send + 'static,
/// #     M2: CollectorManager,
/// #     M2::Collector: Send + 'static,
/// # {
/// let caching = CachingCollectorManager::new(first_pass_manager, true, Some(64.0), None)?;
/// let first_result = searcher.search_with_manager(Arc::clone(&query), &caching)?;
///
/// let second_result = if caching.is_cached() {
///     caching.replay(&second_pass_manager)?
/// } else {
///     // The cache overflowed: run the query again.
///     searcher.search_with_manager(query, &second_pass_manager)?
/// };
/// # let _ = (first_result, second_result);
/// # Ok(())
/// # }
/// ```
///
/// Java keeps a list of the `CachingCollector` objects themselves. The search
/// owns its collectors here, so the list holds the cache of each, which the
/// collector shares: [`is_cached`](Self::is_cached) and
/// [`replay`](Self::replay) read the same state as in Java, during the search,
/// after it, and after a search that failed.
pub struct CachingCollectorManager<M: CollectorManager> {
    delegate: M,
    cache_scores: bool,
    limit: CacheLimit,
    /// One cache per slice, in the order the collectors were created.
    ///
    /// Equivalent to the private `cachingCollectors` list.
    caches: Mutex<Vec<Arc<CachingState>>>,
}

/// The limit of each collector's cache: the one of Java's nullable `maxRAMMB`
/// and `maxDocsToCache` fields that is set.
#[derive(Debug, Clone, Copy)]
enum CacheLimit {
    MaxRamMb(f64),
    MaxDocs(i32),
}

impl<M: CollectorManager> std::fmt::Debug for CachingCollectorManager<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachingCollectorManager")
            .field("cache_scores", &self.cache_scores)
            .field("limit", &self.limit)
            .finish_non_exhaustive()
    }
}

impl<M: CollectorManager> CachingCollectorManager<M> {
    /// Wraps `delegate`, the first-pass manager.
    ///
    /// Equivalent to `new CachingCollectorManager(CollectorManager, boolean,
    /// Double, Integer)`.
    ///
    /// * `cache_scores` — whether to cache scores in addition to document IDs;
    /// * `max_ram_mb` — the maximum RAM, in megabytes, of the cache of each
    ///   slice, or `None` to use `max_docs_to_cache`;
    /// * `max_docs_to_cache` — the maximum number of documents in the cache of
    ///   each slice, or `None` to use `max_ram_mb`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument)
    /// when both limits are set, or neither is.
    pub fn new(
        delegate: M,
        cache_scores: bool,
        max_ram_mb: Option<f64>,
        max_docs_to_cache: Option<i32>,
    ) -> Result<Self> {
        let limit = match (max_ram_mb, max_docs_to_cache) {
            (Some(max_ram_mb), None) => CacheLimit::MaxRamMb(max_ram_mb),
            (None, Some(max_docs_to_cache)) => CacheLimit::MaxDocs(max_docs_to_cache),
            _ => {
                return Err(LuceneError::illegal_argument(
                    "Exactly one of maxRAMMB or maxDocsToCache must be set".to_string(),
                ))
            }
        };
        Ok(Self {
            delegate,
            cache_scores,
            limit,
            caches: Mutex::new(Vec::new()),
        })
    }

    /// The caches of the collectors created so far.
    fn caches(&self) -> Vec<Arc<CachingState>> {
        self.caches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Returns `true` when a search created collectors and none of their caches
    /// overflowed; `false` before any search, or after an overflow.
    ///
    /// Equivalent to `CachingCollectorManager.isCached()`.
    pub fn is_cached(&self) -> bool {
        let caches = self.caches();
        !caches.is_empty() && caches.iter().all(|cache| cache.is_cached())
    }

    /// Replays the cache of each slice into a fresh second-pass collector, and
    /// reduces all of them. It can be called any number of times.
    ///
    /// Equivalent to `CachingCollectorManager.replay(CollectorManager)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalState`](crate::error::LuceneErrorKind::IllegalState)
    /// when [`is_cached`](Self::is_cached) answers `false`. Propagates whatever
    /// the second-pass manager and its collectors fail with, including an
    /// early-termination signal.
    pub fn replay<M2: CollectorManager>(
        &self,
        second_pass_manager: &M2,
    ) -> CollectionResult<M2::Output> {
        if !self.is_cached() {
            return Err(LuceneError::illegal_state(
                "cache is not available; re-run the query instead".to_string(),
            )
            .into());
        }
        let caches = self.caches();
        let mut second_collectors = Vec::with_capacity(caches.len());
        for cache in &caches {
            let mut second_collector = second_pass_manager.new_collector()?;
            cache.replay(&mut second_collector)?;
            second_collectors.push(second_collector);
        }
        Ok(second_pass_manager.reduce(second_collectors)?)
    }
}

impl<M: CollectorManager> CollectorManager for CachingCollectorManager<M> {
    type Collector = CachingCollector<M::Collector>;
    type Output = M::Output;

    fn new_collector(&self) -> Result<Self::Collector> {
        let collector = self.delegate.new_collector()?;
        let cache = match self.limit {
            CacheLimit::MaxDocs(max_docs_to_cache) => {
                CachingCollector::create(collector, self.cache_scores, max_docs_to_cache)
            }
            CacheLimit::MaxRamMb(max_ram_mb) => {
                CachingCollector::create_with_max_ram(collector, self.cache_scores, max_ram_mb)
            }
        };
        self.caches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(cache.state());
        Ok(cache)
    }

    fn reduce(&self, collectors: Vec<Self::Collector>) -> Result<Self::Output> {
        let originals = collectors
            .into_iter()
            .map(CachingCollector::into_inner)
            .collect();
        self.delegate.reduce(originals)
    }
}
