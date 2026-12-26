//! Tests of the points where the port could differ from
//! `lucene/replicator` 10.6.1 without any ported test noticing.

use std::any::Any;
use std::cmp::Ordering as CmpOrdering;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::time::Duration;

use rucene::error::{LuceneError, LuceneErrorKind, Result};
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::{SegmentCommitInfo, SegmentInfos};
use rucene::store::{java_nio_file, ByteBuffersDirectory, Directory, DEFAULT_IO_CONTEXT};
use rucene::util::java_collections::{JavaHashMap, JavaHashSet};
use rucene::util::print_stream::ByteArrayPrintStream;

use super::*;
use crate::jdk::{
    class_cast_exception, class_name_in, java_class_name, java_to_string, rethrow_always,
};

type Hook = Box<dyn Fn() + Send + Sync>;
type MessageHook = Box<dyn Fn(&str) + Send + Sync>;

/// A replica whose overridable methods are set by the test.
struct TestReplica {
    core: ReplicaNodeCore,
    /// Overrides `isVerboseFiles()` with `false`.
    not_verbose: AtomicBool,
    /// Runs in `message` and `isVerboseFiles`.
    hook: Mutex<Option<Arc<Hook>>>,
    /// Runs in `message`, with the message.
    on_message: Mutex<Option<Arc<MessageHook>>>,
    /// What `sendNewReplica()` throws.
    failure: Mutex<Option<LuceneError>>,
}

impl TestReplica {
    fn new(out: &ByteArrayPrintStream) -> Arc<Self> {
        let this = Arc::new(Self {
            core: ReplicaNodeCore::new(
                0,
                Arc::new(ByteBuffersDirectory::new()),
                None,
                Some(Arc::new(out.clone())),
            ),
            not_verbose: AtomicBool::new(false),
            hook: Mutex::default(),
            on_message: Mutex::default(),
            failure: Mutex::default(),
        });
        let node: Arc<dyn ReplicaNode> = this.clone();
        replica_node::init(&node).unwrap();
        this
    }

    fn run_hook(&self) {
        let hook = self.hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook();
        }
    }
}

impl Node for TestReplica {
    fn node_core(&self) -> &NodeCore {
        self.core.node()
    }

    fn commit(&self) -> Result<()> {
        replica_node::commit(self)
    }

    fn is_closed(&self) -> bool {
        replica_node::is_closed(self)
    }

    fn close(&self) -> Result<()> {
        replica_node::close(self)
    }

    fn is_verbose_files(&self) -> bool {
        self.run_hook();
        !self.not_verbose.load(Ordering::SeqCst)
    }

    fn message(&self, message: &str) {
        self.run_hook();
        let on_message = self.on_message.lock().unwrap().clone();
        if let Some(on_message) = on_message {
            on_message(message);
        }
        if let Some(print_stream) = &self.node_core().print_stream {
            print_stream.println(message);
        }
    }
}

impl ReplicaNode for TestReplica {
    fn replica_core(&self) -> &ReplicaNodeCore {
        &self.core
    }

    fn new_copy_job(
        &self,
        _: &str,
        _: Option<FileMetaDataMap>,
        _: Option<FileMetaDataMap>,
        _: bool,
        _: Option<Arc<dyn OnceDone>>,
    ) -> Result<Arc<dyn CopyJob>> {
        Err(LuceneError::illegal_state("newCopyJob"))
    }

    fn launch(&self, _: Arc<dyn CopyJob>) -> Result<()> {
        Err(LuceneError::illegal_state("launch"))
    }

    fn send_new_replica(&self) -> Result<()> {
        self.failure.lock().unwrap().take().map_or(Ok(()), Err)
    }
}

/// A job that copies nothing.
struct TestJob(CopyJobCore);

impl CopyJob for TestJob {
    fn copy_job_core(&self) -> &CopyJobCore {
        &self.0
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn compare_to(&self, _: &dyn CopyJob) -> CmpOrdering {
        CmpOrdering::Equal
    }

    fn to_java_string(&self) -> String {
        "TestJob".to_string()
    }

    fn new_copy_one_file(&self, _: &CopyOneFile) -> Arc<CopyOneFile> {
        unreachable!("this job copies no file")
    }

    fn start(&self) -> Result<()> {
        Ok(())
    }

    fn run_blocking(&self) -> Result<()> {
        Ok(())
    }

    fn conflicts(&self, _: &dyn CopyJob) -> bool {
        false
    }

    fn finish(&self) -> Result<()> {
        Ok(())
    }

    fn get_failed(&self) -> bool {
        self.0.exc.get().is_some()
    }

    fn get_file_names_to_copy(&self) -> Vec<String> {
        Vec::new()
    }

    fn get_file_names(&self) -> Vec<String> {
        Vec::new()
    }

    fn get_copy_state(&self) -> Option<Arc<CopyState>> {
        None
    }

    fn get_total_bytes_copied(&self) -> i64 {
        0
    }
}

fn touch(dir: &dyn Directory, name: &str) {
    dir.create_output(name, &*DEFAULT_IO_CONTEXT)
        .unwrap()
        .close()
        .unwrap();
}

fn meta_data(length: i64) -> Arc<FileMetaData> {
    Arc::new(FileMetaData::new(vec![1], vec![2], length, 7))
}

/// `new CorruptIndexException("exception while checking local files", "n/a",
/// t)` (`CopyJob.java:85-88`): the cause is the exception the job was
/// cancelled with. For a job without files it is the
/// `NullPointerException` of `getFilesToCopy(null)`.
#[test]
fn a_job_that_cannot_be_built_keeps_its_cause() {
    let replica: Arc<dyn ReplicaNode> = TestReplica::new(&ByteArrayPrintStream::new());
    let job = TestJob(CopyJobCore::new("test", None, &replica, true, None));
    let error = copy_job::init(&job).unwrap_err();
    let LuceneErrorKind::CorruptIndex {
        cause: Some(cause), ..
    } = error.kind()
    else {
        panic!("{error:?}");
    };
    assert_eq!(java_class_name(cause), "java.lang.NullPointerException");
    assert!(Arc::ptr_eq(cause, &job.0.exc.get().unwrap()));
}

/// `IOUtils.rethrowAlways` (`IOUtils.java:429-447`).
#[test]
fn rethrow_always_wraps_only_the_checked_exceptions() {
    let checked = Arc::new(LuceneError::unchecked(
        "java.lang.InterruptedException",
        "stop",
    ));
    let wrapped = rethrow_always(Arc::clone(&checked));
    assert_eq!(
        java_to_string(&wrapped),
        "java.lang.RuntimeException: java.lang.InterruptedException: stop"
    );
    for (error, text) in [
        (
            LuceneError::illegal_state("state"),
            "java.lang.IllegalStateException: state",
        ),
        (
            java_nio_file::no_such_file_exception("f").into(),
            "java.nio.file.NoSuchFileException: f",
        ),
        (
            LuceneError::unchecked("java.lang.OutOfMemoryError", "heap"),
            "java.lang.OutOfMemoryError: heap",
        ),
    ] {
        let error = Arc::new(error);
        // Both when the exception is held elsewhere too, and when it is not.
        assert_eq!(java_to_string(&rethrow_always(Arc::clone(&error))), text);
        assert_eq!(java_to_string(&rethrow_always(error)), text);
    }
}

/// `ReplicaNode.start` ends with `throw IOUtils.rethrowAlways(t)`
/// (`ReplicaNode.java:343`).
#[test]
fn start_wraps_a_checked_exception_in_a_runtime_exception() {
    for (failure, expected) in [
        (
            LuceneError::unchecked("java.lang.InterruptedException", "stop"),
            "java.lang.RuntimeException: java.lang.InterruptedException: stop",
        ),
        (
            java_nio_file::no_such_file_exception("f").into(),
            "java.nio.file.NoSuchFileException: f",
        ),
    ] {
        let replica = TestReplica::new(&ByteArrayPrintStream::new());
        *replica.failure.lock().unwrap() = Some(failure);
        let error = replica.start(0).unwrap_err();
        assert_eq!(java_to_string(&error), expected);
    }
}

/// The methods of `ReplicaFileDeleter` are `synchronized` and Java's monitors
/// are reentrant: `node.message` and `node.isVerboseFiles` may call the
/// deleter back.
#[test]
fn a_node_may_call_the_file_deleter_back() {
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        let out = ByteArrayPrintStream::new();
        let replica = TestReplica::new(&out);
        let dir = Arc::clone(replica.get_directory());
        for name in ["a", "b", "c"] {
            touch(&*dir, name);
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let node: Weak<TestReplica> = Arc::downgrade(&replica);
        let hook: Hook = Box::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            let node = node.upgrade().unwrap();
            assert_eq!(node.core.deleter().unwrap().get_ref_count("c"), 1);
        });

        let deleter = replica.core.deleter().unwrap();
        deleter.inc_ref(["a", "c"]);
        let before = out.to_string_utf8().len();
        *replica.hook.lock().unwrap() = Some(Arc::new(hook));
        deleter.dec_ref(["a"]).unwrap();
        deleter.delete_if_no_ref("b").unwrap();
        *replica.hook.lock().unwrap() = None;

        done.send((
            calls.load(Ordering::SeqCst) > 0,
            out.to_string_utf8()[before..].to_string(),
            dir.list_all().unwrap(),
        ))
        .unwrap();
    });
    let (called, messages, files) = finished
        .recv_timeout(Duration::from_secs(60))
        .expect("a call back must not hang or fail");
    assert!(called);
    let a = messages.find("\"a\"").or_else(|| messages.find("[a]"));
    let b = messages.find("\"b\"");
    assert!(a.is_some() && b.is_some() && a < b, "{messages}");
    assert!(!files.iter().any(|name| name == "a" || name == "b"));
    assert!(files.iter().any(|name| name == "c"));
}

/// `deleteUnknownFiles` ends with `deleteFilesIfNoRef`, which reads the count
/// of one file, sends `will delete new file`, and then reads the next one
/// (`FileDeleter.java:173-191`). The set holds `b` before `d`, so a reference
/// to `d` taken from the message about `b` keeps `d`.
#[test]
fn a_call_back_from_a_delete_message_keeps_the_next_file() {
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        let out = ByteArrayPrintStream::new();
        let replica = TestReplica::new(&out);
        let dir = Arc::clone(replica.get_directory());
        for name in ["b", "d"] {
            touch(&*dir, name);
        }
        let node: Weak<TestReplica> = Arc::downgrade(&replica);
        *replica.on_message.lock().unwrap() = Some(Arc::new(Box::new(move |message: &str| {
            if message == "will delete new file \"b\"" {
                let node = node.upgrade().unwrap();
                node.core.deleter().unwrap().inc_ref(["d"]);
            }
        })));
        let deleter = replica.core.deleter().unwrap();
        deleter.delete_unknown_files(None).unwrap();
        done.send((
            deleter.get_ref_count("d"),
            out.to_string_utf8(),
            dir.list_all().unwrap(),
        ))
        .unwrap();
    });
    let (count, messages, files) = finished
        .recv_timeout(Duration::from_secs(60))
        .expect("a call back must not hang or fail");
    assert_eq!(count, 1);
    assert!(messages.contains("now delete 1 files: [b]"), "{messages}");
    assert!(
        !messages.contains("will delete new file \"d\""),
        "{messages}"
    );
    assert!(!files.iter().any(|name| name == "b"));
    assert!(files.iter().any(|name| name == "d"));
}

/// `getFilesToCopy` (`ReplicaNode.java:840-856`): `null` metadata is passed on
/// for a file that is missing locally, and a `null` map throws.
#[test]
fn get_files_to_copy_takes_null_metadata() {
    let replica = TestReplica::new(&ByteArrayPrintStream::new());
    let mut files = JavaHashMap::new();
    files.insert("_0.cfs".to_string(), None);
    let to_copy = replica.get_files_to_copy(Some(&files)).unwrap();
    assert_eq!(to_copy, [("_0.cfs".to_string(), None)]);

    let error = replica.get_files_to_copy(None).unwrap_err();
    assert_eq!(java_class_name(&error), "java.lang.NullPointerException");
}

/// `readLocalFileMetaData` reads the field `verboseFiles`, not the
/// overridable `isVerboseFiles()` (`Node.java:224-233`).
#[test]
fn reading_the_metadata_of_a_file_reads_the_verbose_field() {
    let out = ByteArrayPrintStream::new();
    let replica = TestReplica::new(&out);
    replica.not_verbose.store(true, Ordering::SeqCst);
    assert!(replica.read_local_file_meta_data("x").unwrap().is_none());
    assert!(out
        .to_string_utf8()
        .contains("file x: will copy [file does not exist]"));
}

/// A primary whose `getRemoteCloseTimeoutMs()` is overridden.
struct TestPrimary(PrimaryNodeCore);

impl Node for TestPrimary {
    fn node_core(&self) -> &NodeCore {
        self.0.node()
    }

    fn commit(&self) -> Result<()> {
        primary_node::commit(self)
    }

    fn is_closed(&self) -> bool {
        primary_node::is_closed(self)
    }

    fn close(&self) -> Result<()> {
        primary_node::close(self)
    }
}

impl PrimaryNode for TestPrimary {
    fn primary_core(&self) -> &PrimaryNodeCore {
        &self.0
    }

    fn pre_copy_merged_segment_files(
        &self,
        _: &SegmentCommitInfo,
        _: &FileMetaDataMap,
    ) -> Result<()> {
        Ok(())
    }

    fn get_remote_close_timeout_ms(&self) -> i32 {
        panic!("Java reads the field")
    }
}

/// `waitForAllRemotesToClose` reads the field `remoteCloseTimeoutMs`
/// (`PrimaryNode.java:340-346`).
#[test]
fn closing_a_primary_reads_the_timeout_field() {
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let writer = IndexWriter::new(dir, IndexWriterConfig::new()).unwrap();
    let primary = Arc::new(TestPrimary(PrimaryNodeCore::new(writer, 0, 1, None, None)));
    let node: Arc<dyn PrimaryNode> = primary.clone();
    primary_node::init(&node, -1).unwrap();
    primary.close().unwrap();
}

/// The equality and hash code of the record `FileMetaData`: arrays by
/// identity.
#[test]
fn file_meta_data_is_equal_as_a_java_record_is() {
    let header = Arc::new(vec![1u8]);
    let footer = Arc::new(vec![2u8]);
    let new = |header: &Arc<Vec<u8>>, length| {
        FileMetaData::new(Arc::clone(header), Arc::clone(&footer), length, 7)
    };
    let a = new(&header, 5);
    assert_eq!(a, new(&header, 5));
    assert_eq!(a.hash_code(), new(&header, 5).hash_code());
    assert_ne!(a, new(&header, 6));
    assert_ne!(a, new(&Arc::new(vec![1u8]), 5));
}

/// The equality of the record `CopyState`: `files` and `completedMergeFiles`
/// by content, `infosBytes` and `infos` by identity.
#[test]
fn copy_state_is_equal_as_a_java_record_is() {
    let bytes = Arc::new(vec![1u8]);
    let value = meta_data(5);
    let infos =
        rucene::index::segment_infos::SharedSegmentInfos::new(SegmentInfos::new(10).unwrap());
    let new = |bytes: &Arc<Vec<u8>>, infos: &_| {
        let mut files = JavaHashMap::new();
        files.insert("f".to_string(), Some(Arc::clone(&value)));
        let mut merged = JavaHashSet::new();
        merged.insert("m".to_string());
        CopyState::new(
            Arc::new(files),
            1,
            2,
            Arc::clone(bytes),
            Arc::new(merged),
            3,
            Some(Clone::clone(infos)),
        )
    };
    let hash = |state: &CopyState| {
        use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
        BuildHasherDefault::<DefaultHasher>::default().hash_one(state)
    };
    let a = new(&bytes, &infos);
    assert_eq!(a, new(&bytes, &infos));
    assert_eq!(hash(&a), hash(&new(&bytes, &infos)));
    assert_ne!(a, new(&Arc::new(vec![1u8]), &infos));
    let other =
        rucene::index::segment_infos::SharedSegmentInfos::new(SegmentInfos::new(10).unwrap());
    assert_ne!(a, new(&bytes, &other));
}

/// The JVM's text for a failed cast.
#[test]
fn a_failed_cast_names_the_classes_as_the_jvm_does() {
    let error = class_cast_exception(class_name_in("a.B@1f"), "c.D");
    assert_eq!(
        java_to_string(&error),
        "java.lang.ClassCastException: class a.B cannot be cast to class c.D \
         (a.B and c.D are in unnamed module of loader 'app')"
    );
    assert_eq!(class_name_in("Reader(_0)"), "Reader(_0)");
}
