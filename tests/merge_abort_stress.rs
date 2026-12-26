//! Merges, aborts, deletes, commits and near-real-time readers on one writer
//! at once: none of them may hang, fail an assertion or lose the index.
//!
//! The order in which `IndexWriter` takes its locks is Java's (`mergeInit`,
//! `commitMerge` and `abortMerges` are `synchronized`), but a Rust mutex is not
//! reentrant and a merge carries a lock of its own, so a wrong order is a
//! deadlock here where it is none in Java.
//!
//! The run lasts 5 seconds, or `RUCENE_MERGE_ABORT_STRESS_SECS` seconds, and
//! `RUCENE_MERGE_ABORT_STRESS_SEED` changes its random choices.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rucene::codecs::{register_codec, Lucene104Codec};
use rucene::document::{Document, Store, StringField};
use rucene::error::{LuceneError, LuceneErrorKind};
use rucene::index::check_index::CheckIndex;
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::TieredMergePolicy;
use rucene::index::merge_scheduler::ConcurrentMergeScheduler;
use rucene::index::terms::Term;
use rucene::index::IndexReader;
use rucene::search::{IndexSearcher, TermQuery};
use rucene::store::{ByteBuffersDirectory, Directory};
use rucene::util::InfoStream;

/// How long no operation may end before the run counts as hung.
const HANG: Duration = Duration::from_secs(120);
/// Threads that index and delete.
const INDEXERS: usize = 4;
/// Ids each of them works on.
const IDS: u64 = 40;

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % bound
    }
}

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |value| {
        value
            .parse()
            .unwrap_or_else(|_| panic!("{name}={value} is not a number"))
    })
}

fn id(thread: usize, n: u64) -> String {
    format!("{thread}-{n}")
}

/// Notes a `deleteAll` that failed after it had discarded the buffered deletes.
#[derive(Default)]
struct DeleteAllProbe(AtomicBool);

impl InfoStream for DeleteAllProbe {
    fn java_class_name(&self) -> &'static str {
        "DeleteAllProbe"
    }

    fn message(&self, _component: &str, message: &str) {
        if message == "hit exception during deleteAll" {
            self.0.store(true, Ordering::Release);
        }
    }

    fn is_enabled(&self, component: &str) -> bool {
        component == "IW"
    }

    fn close(&self) {}
}

/// What the threads of the run are doing, for the report of a hang.
struct Activity {
    ended: AtomicU64,
    running: Vec<Mutex<&'static str>>,
}

impl Activity {
    fn new(threads: usize) -> Self {
        Self {
            ended: AtomicU64::new(0),
            running: (0..threads).map(|_| Mutex::new("idle")).collect(),
        }
    }

    fn run<T>(&self, thread: usize, name: &'static str, operation: impl FnOnce() -> T) -> T {
        *self.running[thread].lock().unwrap() = name;
        let result = operation();
        *self.running[thread].lock().unwrap() = "idle";
        self.ended.fetch_add(1, Ordering::Relaxed);
        result
    }

    /// Ends the process when no operation ends for [`HANG`]: a deadlocked
    /// thread cannot be joined.
    fn watch(&self, done: &AtomicBool) {
        let mut last = (self.ended.load(Ordering::Relaxed), Instant::now());
        while !done.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(50));
            let ended = self.ended.load(Ordering::Relaxed);
            if ended != last.0 {
                last = (ended, Instant::now());
            } else if last.1.elapsed() > HANG {
                let running: Vec<&str> = self.running.iter().map(|r| *r.lock().unwrap()).collect();
                eprintln!("no operation ended for {HANG:?}; running: {running:?}");
                std::process::abort();
            }
        }
    }
}

/// Whether `error` or one of its causes is the abort of a merge.
fn is_abort(error: &LuceneError) -> bool {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = cause {
        if current.to_string().contains("merge is aborted") {
            return true;
        }
        cause = current.source();
    }
    false
}

/// Whether a thread goes on after `result`: a closing writer ends it, and
/// `forceMerge` reports a merge that `deleteAll` aborted. Anything else is a
/// failure of the run.
fn goes_on<T>(name: &str, result: Result<T, LuceneError>, closing: &AtomicBool) -> bool {
    match result {
        Ok(_) => true,
        Err(error) if name == "forceMerge" && is_abort(&error) => true,
        Err(error)
            if closing.load(Ordering::Acquire)
                && matches!(&error.kind, LuceneErrorKind::AlreadyClosed { .. }) =>
        {
            false
        }
        Err(error) => panic!("{name}: {error:?}"),
    }
}

/// One operation of an indexing thread.
fn index(
    writer: &IndexWriter,
    thread: usize,
    rng: &mut Rng,
) -> (&'static str, Result<i64, LuceneError>) {
    let id = id(thread, rng.below(IDS));
    let term = Term::from_text("id", id.as_str());
    match rng.below(20) {
        0..=15 => {
            let mut doc = Document::new();
            doc.add(StringField::new("id", id, Store::YES).unwrap());
            ("updateDocument", writer.update_document(term, &doc))
        }
        16..=17 => (
            "deleteDocuments(Term)",
            writer.delete_documents_by_terms(vec![term]),
        ),
        18 => (
            "deleteDocuments(Query)",
            writer.delete_documents_by_queries(vec![Arc::new(TermQuery::new(term))]),
        ),
        _ => ("flush", writer.flush().map(|()| 0)),
    }
}

/// `CheckIndex` finds the index clean, and with `unique_ids` at most one live
/// document holds each id: only `updateDocument` ever writes one.
fn check(dir: &Arc<dyn Directory>, round: u64, unique_ids: bool) {
    if !directory_reader::index_exists(dir.as_ref()).unwrap() {
        return;
    }
    let mut checker = CheckIndex::new(Arc::clone(dir)).unwrap();
    assert!(checker.check_index().unwrap().clean, "round {round}");
    checker.close().unwrap();
    if !unique_ids {
        return;
    }
    let reader = directory_reader::open(Arc::clone(dir)).unwrap();
    let searcher = IndexSearcher::new(Arc::clone(&reader) as Arc<dyn IndexReader>).unwrap();
    for thread in 0..INDEXERS {
        for n in 0..IDS {
            let id = id(thread, n);
            let query = Arc::new(TermQuery::new(Term::from_text("id", id.as_str())));
            let count = searcher.count(query).unwrap();
            assert!(count <= 1, "round {round}: {count} documents {id}");
        }
    }
    reader.close().unwrap();
}

/// Opens a writer, lets every thread work on it, and closes it or rolls it
/// back while they still do.
///
/// Returns whether the close cut a `deleteAll` off. Lucene's `deleteAll`
/// discards the buffered deletes first (`DocumentsWriter.java:264-323`), and
/// `merges.enable()` then throws `AlreadyClosedException` over a closing writer
/// (`IndexWriter.java:2796`, `7052-7055`): the segments stay without those
/// deletes, and a commit may write two live documents with one id.
/// `fixtures/sprint25-oracle/DeleteAllWhileClosingOracle.java` shows it in
/// Lucene 10.6.1, and in no other round.
fn round(dir: &Arc<dyn Directory>, round: u64, seed: u64, activity: &Activity) -> bool {
    let mut rng = Rng(seed ^ (round << 8));
    let config = IndexWriterConfig::new();
    config.set_max_buffered_docs(10).unwrap();
    config
        .set_merge_scheduler(Some(Arc::new(ConcurrentMergeScheduler::new())))
        .unwrap();
    let policy = TieredMergePolicy::new();
    policy.set_segments_per_tier(2.0).unwrap();
    config.set_merge_policy(Some(Arc::new(policy))).unwrap();
    if round % 2 == 1 {
        // Merges on commit and on getReader.
        config.set_max_full_flush_merge_wait_millis(20);
    }
    let probe = Arc::new(DeleteAllProbe::default());
    config
        .set_info_stream(Arc::clone(&probe) as Arc<dyn InfoStream>)
        .unwrap();
    let writer = IndexWriter::new(Arc::clone(dir), config).unwrap();
    let closing = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for thread in 0..INDEXERS {
            let mut rng = Rng(rng.below(u64::MAX));
            let (writer, closing) = (&writer, &closing);
            scope.spawn(move || loop {
                let (name, result) =
                    activity.run(thread, "index", || index(writer, thread, &mut rng));
                if !goes_on(name, result, closing) {
                    break;
                }
            });
        }
        let mut spawn =
            |thread: usize,
             name: &'static str,
             pause: u64,
             operation: fn(&Arc<IndexWriter>) -> Result<(), LuceneError>| {
                let mut rng = Rng(rng.below(u64::MAX));
                let (writer, closing) = (&writer, &closing);
                scope.spawn(move || {
                    while goes_on(
                        name,
                        activity.run(thread, name, || operation(writer)),
                        closing,
                    ) {
                        std::thread::sleep(Duration::from_millis(rng.below(pause)));
                    }
                });
            };
        spawn(INDEXERS, "commit", 10, |w| w.commit().map(|_| ()));
        spawn(INDEXERS + 1, "getReader", 5, |w| {
            directory_reader::open_with_writer(w.as_ref())?.close()
        });
        spawn(INDEXERS + 2, "forceMerge", 20, |w| w.force_merge(1));
        spawn(INDEXERS + 3, "deleteAll", 60, |w| {
            w.delete_all().map(|_| ())
        });

        std::thread::sleep(Duration::from_millis(50 + rng.below(400)));
        let roll_back = rng.below(3) > 0;
        closing.store(true, Ordering::Release);
        let closed = loop {
            let closed = activity.run(
                INDEXERS + 4,
                if roll_back { "rollback" } else { "close" },
                || {
                    if roll_back {
                        writer.rollback()
                    } else {
                        writer.close()
                    }
                },
            );
            // `shutdown` refuses while another thread is inside `commit`
            // (`IndexWriter.java:1322-1325`); the writer stays open.
            match &closed {
                Err(error) if error.to_string().contains("cannot close: prepareCommit") => {}
                _ => break closed,
            }
        };
        if closed.is_err() {
            // The other threads only end once the writer is closed.
            let _ = writer.rollback();
        }
        closed.unwrap();
    });
    assert!(
        writer.get_tragic_exception().is_none(),
        "round {round}: {:?}",
        writer.get_tragic_exception()
    );
    probe.0.load(Ordering::Acquire)
}

#[test]
fn merges_aborts_deletes_and_commits_run_together_without_a_hang() {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let time = Duration::from_secs(env("RUCENE_MERGE_ABORT_STRESS_SECS", 5));
    let seed = env("RUCENE_MERGE_ABORT_STRESS_SEED", 859);
    let activity = Activity::new(INDEXERS + 5);
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| activity.watch(&done));
        // The watcher ends with the rounds, a failed one included.
        struct Done<'a>(&'a AtomicBool);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let _done = Done(&done);
        let mut dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let deadline = Instant::now() + time;
        let (mut rounds, mut cut_off) = (0, 0);
        while rounds < 2 || Instant::now() < deadline {
            let delete_all_cut_off = round(&dir, rounds, seed, &activity);
            check(&dir, rounds, !delete_all_cut_off);
            if delete_all_cut_off {
                // The next rounds would inherit the documents.
                dir = Arc::new(ByteBuffersDirectory::new());
                cut_off += 1;
            }
            rounds += 1;
        }
        println!(
            "{rounds} rounds, {cut_off} with a deleteAll cut off, {:?} operations",
            activity.ended
        );
    });
}
