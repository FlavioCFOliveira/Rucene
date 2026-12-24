//! Caching and replaying a concurrent collection, ported from
//! `org.apache.lucene.search.CachingCollectorManager`.

#![deny(unsafe_code)]

use std::sync::{Arc, Mutex, PoisonError};

use crate::error::{LuceneError, Result};
use crate::index::LeafReaderContext;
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
///     caching.replay(&second_pass_manager, searcher.get_leaf_contexts())?
/// } else {
///     // The cache overflowed: run the query again.
///     searcher.search_with_manager(query, &second_pass_manager)?
/// };
/// # let _ = (first_result, second_result);
/// # Ok(())
/// # }
/// ```
///
/// **Divergence from Lucene 10.6.1.** In Java the manager and the search share
/// the `CachingCollector` objects: `newCollector()` keeps a reference to each,
/// and `isCached()` and `replay` read them. In Rust the search owns the
/// collectors and hands them back to [`reduce`](CollectorManager::reduce) by
/// value, so `reduce` splits each into the wrapped collector, which it passes
/// to the wrapped manager, and its cache, which it keeps. Three things follow:
///
/// * the manager counts the collectors it created, and
///   [`is_cached`](Self::is_cached) answers `false` until all of them came
///   back; Java answers `true` between the creation of the first collector and
///   the first overflow;
/// * a search that fails before `reduce` leaves the manager without a usable
///   cache, where Java keeps the incomplete one;
/// * the caches are replayed in the order in which `reduce` received the
///   collectors, which for an
///   [`IndexSearcher`](crate::search::IndexSearcher) is the order in which they
///   were created, Java's order.
pub struct CachingCollectorManager<M: CollectorManager> {
    delegate: M,
    cache_scores: bool,
    limit: CacheLimit,
    slices: Mutex<Slices>,
}

/// The limit of each collector's cache: the one of Java's nullable `maxRAMMB`
/// and `maxDocsToCache` fields that is set.
#[derive(Debug, Clone, Copy)]
enum CacheLimit {
    MaxRamMb(f64),
    MaxDocs(i32),
}

/// What the manager knows about the collectors it created.
///
/// Equivalent to the private `cachingCollectors` list.
#[derive(Default)]
struct Slices {
    /// The number of collectors created.
    created: usize,
    /// The caches of the collectors that came back.
    caches: Vec<Arc<CachingState>>,
}

impl Slices {
    fn is_cached(&self) -> bool {
        !self.caches.is_empty()
            && self.caches.len() == self.created
            && self.caches.iter().all(|cache| cache.is_cached())
    }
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
            slices: Mutex::new(Slices::default()),
        })
    }

    /// Returns `true` when the search has run and the cache of every slice is
    /// intact, and `false` when it has not run yet or a cache overflowed.
    ///
    /// Equivalent to `CachingCollectorManager.isCached()`.
    pub fn is_cached(&self) -> bool {
        self.slices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_cached()
    }

    /// Replays the cache of each slice into a fresh second-pass collector, and
    /// reduces all of them. It can be called any number of times.
    ///
    /// Equivalent to `CachingCollectorManager.replay(CollectorManager)`.
    /// `leaves` must be the top-level leaves of the reader that was searched,
    /// for the reason given on [`CachingCollector::replay`].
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
        leaves: &[Arc<LeafReaderContext>],
    ) -> CollectionResult<M2::Output> {
        // The lock is released before any collector runs.
        let caches = {
            let slices = self.slices.lock().unwrap_or_else(PoisonError::into_inner);
            if !slices.is_cached() {
                return Err(LuceneError::illegal_state(
                    "cache is not available; re-run the query instead".to_string(),
                )
                .into());
            }
            slices.caches.clone()
        };
        let mut second_collectors = Vec::with_capacity(caches.len());
        for cache in &caches {
            let mut second_collector = second_pass_manager.new_collector()?;
            cache.replay(&mut second_collector, leaves)?;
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
        self.slices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .created += 1;
        Ok(cache)
    }

    fn reduce(&self, collectors: Vec<Self::Collector>) -> Result<Self::Output> {
        let mut originals = Vec::with_capacity(collectors.len());
        {
            let mut slices = self.slices.lock().unwrap_or_else(PoisonError::into_inner);
            for collector in collectors {
                let (original, cache) = collector.into_parts();
                originals.push(original);
                slices.caches.push(Arc::new(cache));
            }
        }
        self.delegate.reduce(originals)
    }
}
