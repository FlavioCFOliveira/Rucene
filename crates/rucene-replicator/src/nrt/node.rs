//! Port of `org.apache.lucene.replicator.nrt.Node`.

use std::io::ErrorKind;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, LazyLock};

use rucene::codecs::codec_util;
use rucene::error::{LuceneError, LuceneErrorKind, Result};
use rucene::search::{SearcherFactory, SearcherManager};
use rucene::store::{Directory, IndexInput, DEFAULT_IO_CONTEXT};
use rucene::util::java_fmt::format_fixed;
use rucene::util::nano_time;
use rucene::util::print_stream::PrintStream;

use super::file_meta_data::{FileMetaData, FileMetaDataMap};
use super::monitor::{Monitor, MonitorGuard};
use crate::jdk::{current_thread_name, pad_left, Field};

// Keys we store into IndexWriter's commit user data:

/// Key to store the primary gen in the commit data, which increments every
/// time we promote a new primary, so replicas can detect when the primary
/// they were talking to is changed.
///
/// Equivalent to `Node.PRIMARY_GEN_KEY` (`Node.java:54`).
pub const PRIMARY_GEN_KEY: &str = "__primaryGen";

/// Key to store the version in the commit data, which increments every time
/// we open a new NRT reader.
///
/// Equivalent to `Node.VERSION_KEY` (`Node.java:60`).
pub const VERSION_KEY: &str = "__version";

/// Startup time of original test, carefully propagated to all nodes to
/// produce consistent "seconds since start time" in messages: a value of
/// [`nano_time`].
///
/// Equivalent to the public static `Node.globalStartNS` (`Node.java:78`).
pub static GLOBAL_START_NS: GlobalStartNs = GlobalStartNs(AtomicI64::new(0));

/// The type of [`GLOBAL_START_NS`]. The first access to a static of a Java class
/// initializes the class, which assigns `Node.localStartNS`; so does the first
/// access to this one.
#[derive(Debug)]
pub struct GlobalStartNs(AtomicI64);

impl GlobalStartNs {
    /// Reads `Node.globalStartNS`.
    pub fn load(&self, order: Ordering) -> i64 {
        LazyLock::force(&LOCAL_START_NS);
        self.0.load(order)
    }

    /// Assigns `Node.globalStartNS`.
    pub fn store(&self, start_ns: i64, order: Ordering) {
        LazyLock::force(&LOCAL_START_NS);
        self.0.store(start_ns, order);
    }
}

/// When this node was started.
static LOCAL_START_NS: LazyLock<i64> = LazyLock::new(nano_time);

/// When this node was started: fixed at the first use of the class in the
/// process.
///
/// Equivalent to the public static `Node.localStartNS` (`Node.java:81`).
pub fn local_start_ns() -> i64 {
    *LOCAL_START_NS
}

/// The fields of the abstract class `Node` (`Node.java:44-100`).
pub struct NodeCore {
    verbose_files: AtomicBool,
    /// Compact ordinal for this node (`Node.java:63`).
    pub id: i32,
    /// `Node.dir` (`Node.java:65`).
    pub dir: Arc<dyn Directory>,
    /// `Node.searcherFactory`, which may be `null` (`Node.java:67`).
    pub searcher_factory: Option<Arc<dyn SearcherFactory>>,
    /// Tracks NRT readers, opened from IW (primary) or opened from replicated
    /// SegmentInfos pulled across the wire (replica); `null` until the
    /// primary is built or the replica is started (`Node.java:71`).
    ///
    /// **Divergence from Lucene 10.6.1.** Java's type is
    /// `ReferenceManager<IndexSearcher>`; the core's
    /// `ReferenceManager<ManagedSearcher>` stands for it, which keeps the
    /// typed reader beside the searcher.
    pub mgr: Field<Option<Arc<SearcherManager>>>,
    /// For debug logging; may be `null` (`Node.java:84`).
    pub print_stream: Option<Arc<dyn PrintStream>>,
    /// For debugging: the `volatile`, package-private `Node.state`
    /// (`Node.java:89`), public because Lucene's tests assign it.
    pub state: Field<&'static str>,
    /// File metadata for last sync that succeeded; we use this as a cache
    /// (`Node.java:92`).
    pub last_file_meta_data: Field<Option<FileMetaDataMap>>,
    /// The monitor of the Java object: what its `synchronized` methods lock.
    pub monitor: Monitor,
    /// `this instanceof PrimaryNode`.
    primary: bool,
}

impl NodeCore {
    /// Equivalent to `Node(int, Directory, SearcherFactory, PrintStream)`
    /// (`Node.java:94`); `primary` says which of the two subclasses the node
    /// is.
    pub fn new(
        id: i32,
        dir: Arc<dyn Directory>,
        searcher_factory: Option<Arc<dyn SearcherFactory>>,
        print_stream: Option<Arc<dyn PrintStream>>,
        primary: bool,
    ) -> Self {
        // `localStartNS` is assigned when the class is initialized, before
        // its first instance is.
        LazyLock::force(&LOCAL_START_NS);
        Self {
            verbose_files: AtomicBool::new(true),
            id,
            dir,
            searcher_factory,
            mgr: Field::new(None),
            print_stream,
            state: Field::new("idle"),
            last_file_meta_data: Field::new(None),
            monitor: Monitor::new(),
            primary,
        }
    }

    /// Reads `mgr` to call a method on it.
    ///
    /// # Errors
    ///
    /// Java's `NullPointerException` while it is `null`.
    pub fn mgr(&self) -> Result<Arc<SearcherManager>> {
        self.mgr.get().ok_or_else(LuceneError::null_pointer)
    }
}

/// Common base class for [`PrimaryNode`](super::PrimaryNode) and
/// [`ReplicaNode`](super::ReplicaNode).
///
/// Equivalent to the abstract class `Node` (`Node.java:44`). A subclass
/// implements the abstract methods with the functions of its base class's
/// module, for example [`primary_node::commit`](super::primary_node::commit).
pub trait Node: Send + Sync + 'static {
    /// The fields of the class.
    fn node_core(&self) -> &NodeCore;

    /// Equivalent to the abstract `commit()` (`Node.java:116`).
    ///
    /// # Errors
    ///
    /// Propagates what the commit raises.
    fn commit(&self) -> Result<()>;

    /// Equivalent to the abstract `isClosed()` (`Node.java:165`).
    fn is_closed(&self) -> bool;

    /// Equivalent to `Closeable.close()`.
    ///
    /// # Errors
    ///
    /// Propagates what the close raises.
    fn close(&self) -> Result<()>;

    /// Locks the node, as `synchronized (this)` does.
    fn synchronized(&self) -> MonitorGuard<'_> {
        self.node_core().monitor.synchronized()
    }

    /// Returns the `ReferenceManager` to use for acquiring and releasing
    /// searchers; `None` for `null`.
    ///
    /// Equivalent to `getSearcherManager()` (`Node.java:102`).
    fn get_searcher_manager(&self) -> Option<Arc<SearcherManager>> {
        self.node_core().mgr.get()
    }

    /// Returns the [`Directory`] this node is writing to.
    ///
    /// Equivalent to `getDirectory()` (`Node.java:107`).
    fn get_directory(&self) -> &Arc<dyn Directory> {
        &self.node_core().dir
    }

    /// Equivalent to `toString()` (`Node.java:111`): the simple name of the
    /// subclass, then `(id=<id>)`.
    fn to_java_string(&self) -> String {
        let name = std::any::type_name::<Self>();
        // `getClass().getSimpleName()`.
        let name = name.split('<').next().unwrap_or(name);
        let name = name.rsplit("::").next().unwrap_or(name);
        format!("{name}(id={})", self.node_core().id)
    }

    /// Prints a message with the node's state and name.
    ///
    /// Equivalent to `message(String)` (`Node.java:145`).
    fn message(&self, message: &str) {
        let core = self.node_core();
        if let Some(print_stream) = &core.print_stream {
            let now = nano_time();
            print_stream.println(&format!(
                "{} {} {} [{}] {message}",
                elapsed(now),
                pad_left(core.state.get(), 7),
                pad_left(&self.name(), 2),
                pad_left(&current_thread_name(), 11),
            ));
        }
    }

    /// Equivalent to `name()` (`Node.java:160`): `P` or `R`, then the id.
    fn name(&self) -> String {
        let core = self.node_core();
        let mode = if core.primary { 'P' } else { 'R' };
        format!("{mode}{}", core.id)
    }

    /// Equivalent to `getCurrentSearchingVersion()` (`Node.java:167`).
    ///
    /// # Errors
    ///
    /// Java's `NullPointerException` while the node has no searcher manager;
    /// otherwise propagates what acquiring and releasing the searcher raise.
    fn get_current_searching_version(&self) -> Result<i64> {
        let mgr = self.node_core().mgr()?;
        let searcher = mgr.acquire()?;
        crate::jdk::try_finally(
            || searcher.reader().version(),
            || mgr.release(Arc::clone(&searcher)),
        )
    }

    /// Opens the specified file, reads its identifying information, including
    /// file length, full index header (includes the unique segment ID) and the
    /// full footer (includes checksum), and returns the resulting
    /// [`FileMetaData`].
    ///
    /// This returns `None`, logging a message, if there are any problems (the
    /// file does not exist, is corrupt, truncated, etc.).
    ///
    /// Equivalent to `readLocalFileMetaData(String)` (`Node.java:196`).
    ///
    /// # Errors
    ///
    /// Propagates every other error of reading the file.
    fn read_local_file_meta_data(&self, file_name: &str) -> Result<Option<Arc<FileMetaData>>> {
        let core = self.node_core();
        // Java reads the field here, not `isVerboseFiles()`.
        let verbose_files = || core.verbose_files.load(Ordering::Relaxed);
        // We may already have this file cached from the last NRT point:
        let cached = core.last_file_meta_data.get();
        if let Some(result) = cached.and_then(|cache| cache.get(file_name).cloned().flatten()) {
            return Ok(Some(result));
        }

        // Pull from the filesystem
        let result = (|| {
            let mut input = core.dir.open_input(file_name, &*DEFAULT_IO_CONTEXT)?;
            let body = (|| {
                let meta_data = match read_meta_data(&mut *input) {
                    Ok(meta_data) => meta_data,
                    Err(cie) if is_eof_or_corrupt_index(&cie) => {
                        // File exists but is busted: we must copy it.  This
                        // happens when node had crashed, corrupting an
                        // un-fsync'd file.  On init we try to delete such
                        // unreferenced files, but virus checker can block
                        // that, leaving this bad file.
                        if verbose_files() {
                            self.message(&format!(
                                "file {file_name}: will copy [existing file is corrupt]"
                            ));
                        }
                        return Ok(None);
                    }
                    Err(e) => return Err(e),
                };
                if verbose_files() {
                    self.message(&format!(
                        "file {file_name} has length={}",
                        bytes_to_string(meta_data.length())
                    ));
                }
                Ok(Some(Arc::new(meta_data)))
            })();
            // The end of the `try` with `in` as its resource.
            match (body, input.close()) {
                (Err(mut e), Err(suppressed)) => {
                    e.add_suppressed(suppressed);
                    Err(e)
                }
                (Ok(_), Err(e)) => Err(e),
                (body, Ok(())) => body,
            }
        })();
        match result {
            Err(e) if is_missing_file(&e) => {
                if verbose_files() {
                    self.message(&format!(
                        "file {file_name}: will copy [file does not exist]"
                    ));
                }
                Ok(None)
            }
            result => result,
        }
    }

    /// Equivalent to `isVerboseFiles()` (`Node.java:248`).
    fn is_verbose_files(&self) -> bool {
        self.node_core().verbose_files.load(Ordering::Relaxed)
    }

    /// Equivalent to `setVerboseFiles(boolean)` (`Node.java:252`).
    fn set_verbose_files(&self, verbose_files: bool) {
        self.node_core()
            .verbose_files
            .store(verbose_files, Ordering::Relaxed);
    }
}

/// The four reads of the inner `try` of `readLocalFileMetaData`
/// (`Node.java:216-219`).
fn read_meta_data(input: &mut dyn IndexInput) -> Result<FileMetaData> {
    let length = input.length();
    let header = codec_util::read_index_header(input)?;
    let footer = codec_util::read_footer(input)?;
    let checksum = codec_util::retrieve_checksum(input)?;
    // NOTE: checksum is redundant w/ footer, but we break it out separately
    // because when the bits cross the wire we need direct access to checksum
    // when copying to catch bit flips:
    Ok(FileMetaData::new(header, footer, length, checksum))
}

/// What `catch (EOFException | CorruptIndexException cie)` catches.
fn is_eof_or_corrupt_index(error: &LuceneError) -> bool {
    match error.kind() {
        LuceneErrorKind::Io(io) => {
            io.kind() == ErrorKind::UnexpectedEof
                || rucene::store::java_nio_file::java_class_of(io) == "java.io.EOFException"
        }
        LuceneErrorKind::CorruptIndex { .. } => true,
        LuceneErrorKind::Throwable(throwable) => throwable.java_class() == "java.io.EOFException",
        _ => false,
    }
}

/// What `catch (FileNotFoundException | NoSuchFileException e)` catches.
fn is_missing_file(error: &LuceneError) -> bool {
    match error.kind() {
        LuceneErrorKind::Io(io) => io.kind() == ErrorKind::NotFound,
        LuceneErrorKind::NotFound(_) | LuceneErrorKind::IndexNotFound(_) => true,
        LuceneErrorKind::Throwable(throwable) => matches!(
            throwable.java_class(),
            "java.io.FileNotFoundException" | "java.nio.file.NoSuchFileException"
        ),
        _ => false,
    }
}

/// `"%5.3fs %5.1fs:"` over the seconds since the global and the local start.
fn elapsed(now: i64) -> String {
    let seconds = |start: i64| now.wrapping_sub(start) as f64 / 1_000_000_000f64;
    format!(
        "{}s {}s:",
        pad_left(
            &format_fixed(seconds(GLOBAL_START_NS.load(Ordering::Relaxed)), 3),
            5
        ),
        pad_left(&format_fixed(seconds(local_start_ns()), 1), 5),
    )
}

/// Prints a message that belongs to no node.
///
/// Equivalent to the static `Node.nodeMessage(PrintStream, String)`
/// (`Node.java:118`).
pub fn node_message(print_stream: Option<&dyn PrintStream>, message: &str) {
    if let Some(print_stream) = print_stream {
        // `localStartNS` is initialized before the method runs.
        LazyLock::force(&LOCAL_START_NS);
        let now = nano_time();
        print_stream.println(&format!(
            "{}           [{}] {message}",
            elapsed(now),
            pad_left(&current_thread_name(), 11),
        ));
    }
}

/// Prints a message for the node `id`.
///
/// Equivalent to the static `Node.nodeMessage(PrintStream, int, String)`
/// (`Node.java:131`).
pub fn node_message_with_id(print_stream: Option<&dyn PrintStream>, id: i32, message: &str) {
    if let Some(print_stream) = print_stream {
        LazyLock::force(&LOCAL_START_NS);
        let now = nano_time();
        print_stream.println(&format!(
            "{}         N{id} [{}] {message}",
            elapsed(now),
            pad_left(&current_thread_name(), 11),
        ));
    }
}

/// Equivalent to the static `Node.bytesToString(long)` (`Node.java:176`).
pub fn bytes_to_string(bytes: i64) -> String {
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} b")
    } else if bytes < 1024 * 1024 {
        format!("{} KB", format_fixed(b / 1024., 1))
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{} MB", format_fixed(b / 1024. / 1024., 1))
    } else {
        format!("{} GB", format_fixed(b / 1024. / 1024. / 1024., 1))
    }
}
