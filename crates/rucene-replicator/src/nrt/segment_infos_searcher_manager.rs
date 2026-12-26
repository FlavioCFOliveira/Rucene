//! Port of `org.apache.lucene.replicator.nrt.SegmentInfosSearcherManager`.

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Weak};

use rucene::error::{LuceneError, Result};
use rucene::index::directory_reader::StandardDirectoryReader;
use rucene::index::index_reader::{CacheKey, ClosedListener};
use rucene::index::{DirectoryReader, LeafReader, SharedSegmentInfos};
use rucene::search::reference_manager::RefreshSource;
use rucene::search::searcher_manager::{get_searcher, ManagedSearcher, SearcherManager};
use rucene::search::{DefaultSearcherFactory, SearcherFactory};
use rucene::store::Directory;

use super::monitor::Monitor;
use super::node::Node;
use crate::jdk::Field;

/// A SearcherManager that refreshes via an externally provided (NRT)
/// [`SharedSegmentInfos`], either from `IndexWriter` or via nrt replication to
/// another index.
///
/// Equivalent to the package-private class `SegmentInfosSearcherManager`
/// (`SegmentInfosSearcherManager.java:43`).
///
/// **Divergence from Lucene 10.6.1.** Java's class extends
/// `ReferenceManager<IndexSearcher>`. Rust has no class inheritance, so this
/// one wraps the core's `ReferenceManager` ([`manager`](Self::manager)) and
/// gives it its [`RefreshSource`]; the reference-count methods `getRefCount`, `tryIncRef`
/// and `decRef` (`:69-82`) are those of [`ManagedSearcher`], which count on
/// the searcher's reader as Java's do.
pub struct SegmentInfosSearcherManager {
    manager: Arc<SearcherManager>,
    source: Arc<Source>,
}

/// The fields of the class (`SegmentInfosSearcherManager.java:44-48`).
struct Source {
    current_infos: Field<SharedSegmentInfos>,
    dir: Arc<dyn Directory>,
    /// Weak: the node owns the manager.
    node: Weak<dyn Node>,
    open_readers: Arc<OpenReaders>,
    searcher_factory: Arc<dyn SearcherFactory>,
}

/// `openReaderCount` and the monitor of the manager, which the closed
/// listeners of the readers share: a reader may outlive the manager.
#[derive(Default)]
struct OpenReaders {
    count: AtomicI32,
    monitor: Monitor,
}

impl OpenReaders {
    /// Tracks how many readers are still open, so that when we are closed, we
    /// can additionally wait until all in-flight searchers are closed.
    ///
    /// Equivalent to `onReaderClosed()`
    /// (`SegmentInfosSearcherManager.java:141`). As in Lucene, nothing waits.
    fn on_reader_closed(&self) {
        let guard = self.monitor.synchronized();
        if self.count.fetch_sub(1, Ordering::SeqCst) - 1 == 0 {
            guard.notify_all();
        }
    }
}

/// The anonymous `ClosedListener` of `addReaderClosedListener`
/// (`SegmentInfosSearcherManager.java:129-134`).
struct ReaderClosedListener {
    open_readers: Arc<OpenReaders>,
}

impl ClosedListener for ReaderClosedListener {
    fn on_close(&self, _cache_key: CacheKey) -> Result<()> {
        self.open_readers.on_reader_closed();
        Ok(())
    }
}

impl SegmentInfosSearcherManager {
    /// Opens the first reader on `infos_in`.
    ///
    /// Equivalent to `SegmentInfosSearcherManager(Directory, Node,
    /// SegmentInfos, SearcherFactory)`
    /// (`SegmentInfosSearcherManager.java:50`).
    ///
    /// # Errors
    ///
    /// Propagates what opening the reader and building the searcher raise.
    pub fn new(
        dir: Arc<dyn Directory>,
        node: Weak<dyn Node>,
        infos_in: SharedSegmentInfos,
        searcher_factory: Option<Arc<dyn SearcherFactory>>,
    ) -> Result<Self> {
        let source = Arc::new(Source {
            current_infos: Field::new(infos_in.clone()),
            dir,
            node,
            open_readers: Arc::default(),
            searcher_factory: searcher_factory.unwrap_or_else(|| Arc::new(DefaultSearcherFactory)),
        });
        source.node()?.message(&format!(
            "SegmentInfosSearcherManager.init: use incoming infos={infos_in}"
        ));
        let current = Arc::new(get_searcher(
            &*source.searcher_factory,
            StandardDirectoryReader::open_with_segment_infos(
                Arc::clone(&source.dir),
                source.current_infos.get(),
                None,
                None,
                None,
            )?,
            None,
        )?);
        source.add_reader_closed_listener(current.reader())?;
        Ok(Self {
            manager: Arc::new(SearcherManager::new(
                current,
                Arc::clone(&source) as Arc<dyn RefreshSource<ManagedSearcher>>,
            )),
            source,
        })
    }

    /// The `ReferenceManager` this class extends in Java.
    pub fn manager(&self) -> &Arc<SearcherManager> {
        &self.manager
    }

    /// Equivalent to `getCurrentInfos()`
    /// (`SegmentInfosSearcherManager.java:84`).
    pub fn get_current_infos(&self) -> SharedSegmentInfos {
        self.source.current_infos.get()
    }

    /// Switch to new segments, refreshing if necessary. Note that it's the
    /// caller job to ensure there's a held refCount for the incoming infos, so
    /// all files exist.
    ///
    /// Equivalent to `setCurrentInfos(SegmentInfos)`
    /// (`SegmentInfosSearcherManager.java:92`). `currentInfos` is never
    /// `null` after the constructor.
    ///
    /// # Errors
    ///
    /// Propagates what the refresh raises.
    pub fn set_current_infos(&self, infos: SharedSegmentInfos) -> Result<()> {
        // So that if we commit, we will go to the next (unwritten so far)
        // generation:
        infos.update_generation(&self.source.current_infos.get());
        self.source.node()?.message(&format!(
            "mgr.setCurrentInfos: carry over infos gen={}",
            infos
                .segments_file_name()
                .unwrap_or_else(|| "null".to_string())
        ));
        self.source.current_infos.set(infos);
        self.manager.maybe_refresh()?;
        Ok(())
    }
}

impl Source {
    fn node(&self) -> Result<Arc<dyn Node>> {
        self.node
            .upgrade()
            .ok_or_else(|| LuceneError::already_closed("the node was dropped"))
    }

    /// Equivalent to `addReaderClosedListener(IndexReader)`
    /// (`SegmentInfosSearcherManager.java:122`).
    fn add_reader_closed_listener(&self, r: &Arc<dyn DirectoryReader>) -> Result<()> {
        let cache_helper = r.get_reader_cache_helper().ok_or_else(|| {
            LuceneError::illegal_state("StandardDirectoryReader must support caching")
        })?;
        self.open_readers.count.fetch_add(1, Ordering::SeqCst);
        cache_helper.add_closed_listener(Arc::new(ReaderClosedListener {
            open_readers: Arc::clone(&self.open_readers),
        }));
        Ok(())
    }
}

impl RefreshSource<ManagedSearcher> for Source {
    /// Equivalent to `refreshIfNeeded(IndexSearcher)`
    /// (`SegmentInfosSearcherManager.java:103`), which always opens a new
    /// reader. Its test for a `null` old searcher has no counterpart: the
    /// `ReferenceManager` always passes one, and Java would throw a
    /// `NullPointerException` at its last statement.
    fn refresh_if_needed(
        &self,
        old: &Arc<ManagedSearcher>,
    ) -> Result<Option<Arc<ManagedSearcher>>> {
        let subs: Vec<Arc<dyn LeafReader>> = Arc::clone(old.reader())
            .leaves()?
            .iter()
            .map(|ctx| ctx.leaf_reader())
            .collect();

        // Open a new reader, sharing any common segment readers with the old
        // one:
        let r = StandardDirectoryReader::open_with_segment_infos(
            Arc::clone(&self.dir),
            self.current_infos.get(),
            Some(&subs),
            None,
            None,
        )?;
        self.add_reader_closed_listener(&r)?;
        self.node()?.message(&format!(
            "refreshed to version={} r={r}",
            self.current_infos.get().version()
        ));
        let searcher = get_searcher(&*self.searcher_factory, r, Some(Arc::clone(old.reader())))?;
        Ok(Some(Arc::new(searcher)))
    }
}
