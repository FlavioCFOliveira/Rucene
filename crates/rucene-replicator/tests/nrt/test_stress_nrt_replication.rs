/*
 * Licensed to the Apache Software Foundation (ASF) under one or more
 * contributor license agreements.  See the NOTICE file distributed with
 * this work for additional information regarding copyright ownership.
 * The ASF licenses this file to You under the Apache License, Version 2.0
 * (the "License"); you may not use this file except in compliance with
 * the License.  You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! Port of
//! `lucene/replicator/src/test/org/apache/lucene/replicator/nrt/TestStressNRTReplication.java`.
//!
//! How a child is started, and what that changes from Java, is in
//! [`java_process`](super::java_process).
//!
//! Lucene's notes on the test (`TestStressNRTReplication.java:61-100`):
//!
//! ```text
//!   TODO
//!     - fangs
//!       - sometimes have one replica be really slow at copying / have random pauses (fake GC) / etc.
//!     - test should not print scary exceptions and then succeed!
//!     - are the pre-copied-completed-merged files not being cleared in primary?
//!       - hmm the logic isn't right today?  a replica may skip pulling a given copy state, that recorded the finished merged segments?
//!     - later
//!       - since all nodes are local, we could have a different test only impl that just does local file copies instead of via tcp...
//!       - get all other "single shard" functions working too: this cluster should "act like" a single shard
//!         - SLM
//!         - controlled nrt reopen thread / returning long gen on write
//!         - live field values
//!       - add indexes
//!       - replica should also track maxSegmentName its seen, and tap into inflateGens if it's later promoted to primary?
//!       - if we named index files using segment's ID we wouldn't have file name conflicts after primary crash / rollback?
//!       - back pressure on indexing if replicas can't keep up?
//!       - get xlog working on top?  needs to be checkpointed, so we can correlate IW ops to NRT reader version and prune xlog based on commit
//!         quorum
//!         - maybe fix IW to return "gen" or "seq id" or "segment name" or something?
//!       - replica can copy files from other replicas too / use multicast / rsync / something
//!       - each replica could also pre-open a SegmentReader after pre-copy when warming a merge
//!       - we can pre-copy newly flushed files too, for cases where reopen rate is low vs IW's flushing because RAM buffer is full
//!       - opto: pre-copy files as they are written; if they will become CFS, we can build CFS on the replica?
//!       - what about multiple commit points?
//!       - fix primary to init directly from an open replica, instead of having to commit/close the replica first
//! ```
//!
//! Tricky cases:
//!
//! - we are pre-copying a merge, then replica starts up part way through, so
//!   it misses that pre-copy and must do it on next nrt point
//! - a down replica starts up, but it's "from the future" vs the current
//!   primary, and must copy over file names with different contents but
//!   referenced by its latest commit point, so it must fully remove that
//!   commit ... which is a hazardous window
//! - replica comes up just as the primary is crashing / moving
//! - electing a new primary when a replica is just finishing its nrt sync: we
//!   need to wait for it so we are sure to get the "most up to date" replica
//! - replica comes up after merged segment finished so it doesn't copy over
//!   the merged segment "promptly" (i.e. only sees it on NRT refresh)

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use randomizedtesting::jdk::exception::{self, java_assert, java_assert_no_message};
use randomizedtesting::jdk::reflect::{Class, Constructor, Method};
use randomizedtesting::jdk::thread::Thread;
use randomizedtesting::jdk::{lang, system};
use randomizedtesting::junit::Assert;
use randomizedtesting::SeedUtils;
use rucene::document::{Document, Store, StringField};
use rucene::error::{LuceneError, Result};
use rucene::store::java_nio_file::{Files, JavaIoException, OpenOption, Path};
use rucene::store::{DataInput, DataOutput, Directory};
use rucene::util::java_fmt::format_fixed;
use rucene::util::{nano_time, IOUtils, InterruptedException};
use rucene_replicator::jdk::{collection_to_string, pad_left};
use rucene_replicator::nrt::node as nrt_node;
use rucene_test_framework::util::java_exceptions::{java_throwable, rethrow_java};
use rucene_test_framework::util::lucene_test_case::{
    Nightly, SuppressCodecs, SuppressSysoutChecks, RANDOM_MULTIPLIER, TEST_NIGHTLY,
};
use rucene_test_framework::util::{
    LineFileDocs, LuceneTestCase, TestRuleIgnoreTestSuites, TestUtil,
};

use super::connection::Connection;
use super::java_lang::{
    catch_throwable, is_interrupted_exception, parse_int, print_stack_trace, runtime_exception,
    sleep as pause, string_value_of, throw_runtime_exception, JoinableThread,
};
use super::java_process::{java_command, runner_arguments, start_child, ChildCommand, Process};
use super::java_util::ConcurrentHashMap;
use super::node_process::NodeProcess;
use super::simple_primary_node;
use super::simple_trans_log::SimpleTransLog;
use super::thread_pumper::{log_time_start_matches, ChildLog, ThreadPumper};
use crate::core_support::random;

/// `CRASH_MSG_PREFIX`.
pub const CRASH_MSG_PREFIX: &str = "will crash after ";

// Test evilness controls:

/// Randomly crash the current primary (losing data!) and promote the "next
/// best" replica.
const DO_CRASH_PRIMARY: bool = true;

/// Randomly crash (JVM core dumps) a replica; it will later randomly be
/// restarted and sync itself.
const DO_CRASH_REPLICA: bool = true;

/// Randomly gracefully close a replica; it will later be restarted and sync
/// itself.
const DO_CLOSE_REPLICA: bool = true;

/// Randomly gracefully close the primary; it will later be restarted and sync
/// itself.
const DO_CLOSE_PRIMARY: bool = true;

/// If false, all child + parent output is interleaved into single stdout/err.
const SEPARATE_CHILD_OUTPUT: bool = false;

/// Randomly crash whole cluster and then restart it.
const DO_FULL_CLUSTER_CRASH: bool = true;

/// True if we randomly flip a bit while copying files out.
const DO_BIT_FLIPS_DURING_COPY: bool = true;

/// Set to a non-null value to force exactly that many nodes; else, it's
/// random.
const NUM_NODES: Option<i32> = None;

/// `TimeUnit.SECONDS.toNanos(1)`.
const NANOS_PER_SECOND: f64 = 1_000_000_000.0;

/// `TimeUnit.MILLISECONDS.toNanos(1)`.
const NANOS_PER_MILLI: f64 = 1_000_000.0;

/// Test case showing how to implement NRT replication. This test spawns a
/// sub-process per-node, running TestNRTReplicationChild.
///
/// One node is primary, and segments are periodically flushed there, then
/// concurrently the N replica nodes copy the new files over and open new
/// readers, while primary also opens a new reader.
///
/// Nodes randomly crash and are restarted. If the primary crashes, a replica
/// is promoted.
///
/// Merges are currently first finished on the primary and then pre-copied out
/// to replicas with a merged segment warmer so they don't block ongoing NRT
/// reopens. Probably replicas could do their own merging instead, but this is
/// more complex and may not be better overall (merging takes a lot of IO
/// resources).
///
/// Slow network is simulated with a RateLimiter.
///
/// Port of the fields of `TestStressNRTReplication`, which [`test`] creates
/// all at once before any other thread exists. A `volatile` field and an
/// element of a `volatile` array are an atomic or a lock held only to copy or
/// replace the value.
struct TestStressNRTReplication {
    /// `failed`.
    failed: AtomicBool,
    /// `stop`.
    stop: AtomicBool,

    /// `childTempDir`: cwd where we start each child (server) node.
    child_temp_dir: Path,

    /// `primaryGen`.
    primary_gen: AtomicI64,

    /// `lastPrimaryVersion`.
    last_primary_version: AtomicI64,

    /// `primary`.
    primary: Slot,
    /// `nodes`.
    nodes: Vec<Slot>,
    /// `nodeTimeStamps`.
    node_time_stamps: Vec<AtomicI64>,
    /// `starting`.
    starting: Vec<AtomicBool>,

    /// `indexPaths`.
    index_paths: Vec<Path>,

    /// `transLog`. Java keeps its path too, in `transLogPath`, which only
    /// `test` reads.
    trans_log: SimpleTransLog,
    /// `markerUpto`.
    marker_upto: AtomicI32,
    /// `markerID`.
    marker_id: AtomicI32,

    /// `hitCounts`: maps searcher version to how many hits the query body:the
    /// matched.
    hit_counts: Mutex<ConcurrentHashMap<i32>>,

    /// `versionToMarker`: maps searcher version to how many marker documents
    /// matched. This should only ever grow (we never delete marker
    /// documents).
    version_to_marker: Mutex<ConcurrentHashMap<i32>>,

    /// `versionToTransLogLocation`: maps searcher version to xlog location
    /// when refresh of this version started.
    version_to_trans_log_location: Mutex<ConcurrentHashMap<i64>>,

    /// `nodeStartCounter`.
    node_start_counter: AtomicI64,

    /// `crashingNodes`.
    crashing_nodes: Mutex<HashSet<i32>>,
}

/// A `volatile NodeProcess` variable.
struct Slot(RwLock<Option<Arc<NodeProcess>>>);

impl Slot {
    fn null() -> Slot {
        Slot(RwLock::new(None))
    }

    fn get(&self) -> Option<Arc<NodeProcess>> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set(&self, node: Option<Arc<NodeProcess>>) {
        let old = std::mem::replace(
            &mut *self.0.write().unwrap_or_else(PoisonError::into_inner),
            node,
        );
        // Dropped after the lock is released.
        drop(old);
    }
}

/// `a == b` between two references.
fn same(a: Option<&Arc<NodeProcess>>, b: Option<&Arc<NodeProcess>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `map.keySet().toString()`.
fn key_set<V>(map: &Mutex<ConcurrentHashMap<V>>) -> String {
    collection_to_string(lock(map).keys())
}

/// `new IOException(message)`.
fn io_exception(message: &str) -> LuceneError {
    JavaIoException::new(exception::IO_EXCEPTION, Some(message.to_string()))
        .into_io_error()
        .into()
}

/// `TestStressNRTReplication`.
pub fn class_def() -> Arc<Class> {
    Class::builder("org.apache.lucene.replicator.nrt.TestStressNRTReplication")
        .extends(&LuceneTestCase::class())
        // MockRandom's .sd file has no index header/footer:
        .annotate(SuppressCodecs {
            value: ["MockRandom", "Direct", "SimpleText"]
                .map(str::to_string)
                .to_vec(),
        })
        .annotate(SuppressSysoutChecks {
            bug_url: "Stuff gets printed, important stuff for debugging a failure".to_string(),
        })
        .constructor(Constructor::no_args(|| ()))
        .method(
            Method::new("test")
                .throws(&["java.lang.Exception"])
                .annotate(Nightly)
                .body(|_: &mut ()| test().unwrap_or_else(|e| rethrow_java(e))),
        )
        .build()
}

/// Port of `TestStressNRTReplication.test`
/// (`TestStressNRTReplication.java:193`).
fn test() -> Result<()> {
    nrt_node::GLOBAL_START_NS.store(nano_time(), Ordering::SeqCst);

    message(&format!(
        "change thread name from {}",
        Thread::current().name()
    ));
    Thread::current().set_name("main");

    let child_temp_dir = LuceneTestCase::create_temp_dir_prefix("child");

    // We are parent process:

    // Silly bootstrapping:
    let mut version_to_trans_log_location = ConcurrentHashMap::new();
    version_to_trans_log_location.put(0, 0);

    let mut version_to_marker = ConcurrentHashMap::new();
    version_to_marker.put(0, 0);

    let num_nodes = match NUM_NODES {
        None => TestUtil::next_int(&*random(), 2, 10),
        Some(num_nodes) => num_nodes,
    };

    message(&format!("TEST: using {num_nodes} nodes"));

    let trans_log_path =
        LuceneTestCase::create_temp_dir_prefix("NRTReplication").resolve_str("translog");
    let trans_log = SimpleTransLog::new(&trans_log_path)?;

    // state.rateLimiters = new RateLimiter[numNodes];
    let global_start_ns = global_start_ns();
    let state = Arc::new(TestStressNRTReplication {
        failed: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        child_temp_dir,
        primary_gen: AtomicI64::new(0),
        last_primary_version: AtomicI64::new(0),
        primary: Slot::null(),
        nodes: (0..num_nodes).map(|_| Slot::null()).collect(),
        node_time_stamps: (0..num_nodes)
            .map(|_| AtomicI64::new(global_start_ns))
            .collect(),
        starting: (0..num_nodes).map(|_| AtomicBool::new(false)).collect(),
        index_paths: (0..num_nodes)
            .map(|i| LuceneTestCase::create_temp_dir_prefix(&format!("index{i}")))
            .collect(),
        trans_log,
        marker_upto: AtomicI32::new(0),
        marker_id: AtomicI32::new(0),
        hit_counts: Mutex::default(),
        version_to_marker: Mutex::new(version_to_marker),
        version_to_trans_log_location: Mutex::new(version_to_trans_log_location),
        node_start_counter: AtomicI64::new(0),
        crashing_nodes: Mutex::default(),
    });

    let indexer_count = TestUtil::next_int(&*random(), 1, 3);
    message(&format!("TEST: launch {indexer_count} indexer threads"));
    let mut indexers = Vec::new();
    for i in 0..indexer_count {
        let this = Arc::clone(&state);
        let indexer = JoinableThread::new(move || this.index_thread());
        indexer.set_name(format!("indexer{i}"));
        indexer.set_daemon(true);
        indexer.start();
        indexers.push(indexer);
    }

    let searcher_count = TestUtil::next_int(&*random(), 1, 3);
    message(&format!("TEST: launch {searcher_count} searcher threads"));
    let mut searchers = Vec::new();
    for i in 0..searcher_count {
        let this = Arc::clone(&state);
        let searcher = JoinableThread::new(move || this.search_thread());
        searcher.set_name(format!("searcher{i}"));
        searcher.set_daemon(true);
        searcher.start();
        searchers.push(searcher);
    }

    let this = Arc::clone(&state);
    let restarter = JoinableThread::new(move || this.restart_thread());
    restarter.set_name("restarter");
    restarter.set_daemon(true);
    restarter.start();

    state.run(&indexers, &searchers, &restarter)
}

impl TestStressNRTReplication {
    /// The rest of `test()`, from the choice of the run time
    /// (`TestStressNRTReplication.java:256`).
    fn run(
        self: &Arc<Self>,
        indexers: &[JoinableThread],
        searchers: &[JoinableThread],
        restarter: &JoinableThread,
    ) -> Result<()> {
        let run_time_sec = if *TEST_NIGHTLY {
            *RANDOM_MULTIPLIER * TestUtil::next_int(&*random(), 120, 240)
        } else {
            *RANDOM_MULTIPLIER * TestUtil::next_int(&*random(), 20, 60)
        };

        message(&format!("TEST: will run for {run_time_sec} sec"));

        let end_time = nano_time() + i64::from(run_time_sec) * 1_000_000_000;

        self.send_replicas_to_primary();

        while !self.failed.load(Ordering::SeqCst) && nano_time() < end_time {
            // Wait a bit:
            pause(i64::from(TestUtil::next_int(
                &*random(),
                (run_time_sec * 4).min(200),
                run_time_sec * 4,
            )))?;
            if self.primary.get().is_some() && random().next_boolean() {
                let cur_primary = self.primary.get();
                if cur_primary.is_some() {
                    // Save these before we start flush:
                    let next_trans_log_loc = self.trans_log.get_next_location()?;
                    let marker_upto_sav = self.marker_upto.load(Ordering::SeqCst);
                    message(&format!(
                        "top: now flush primary; at least marker count={marker_upto_sav}"
                    ));

                    // Java reads the field again, which can be null by now.
                    let result = match catch_throwable(|| {
                        self.primary
                            .get()
                            .ok_or_else(LuceneError::null_pointer)?
                            .flush(marker_upto_sav)
                    }) {
                        Ok(result) => result,
                        Err(t) => {
                            message(&format!(
                                "top: flush failed; skipping: {}",
                                t.message().unwrap_or("null")
                            ));
                            -1
                        }
                    };
                    if result > 0 {
                        // There were changes
                        message(&format!(
                            "top: flush finished with changed; new primary version={result}"
                        ));
                        self.last_primary_version.store(result, Ordering::SeqCst);
                        self.add_trans_log_loc(
                            self.last_primary_version.load(Ordering::SeqCst),
                            next_trans_log_loc,
                        );
                        self.add_version_marker(
                            self.last_primary_version.load(Ordering::SeqCst),
                            marker_upto_sav,
                        )?;
                    }
                }
            }

            let mut sb = String::new();
            let mut live_count = 0;
            for (i, node) in self.nodes.iter().enumerate() {
                if let Some(node) = node.get() {
                    if !sb.is_empty() {
                        sb.push(' ');
                    }
                    live_count += 1;
                    if node.is_primary {
                        sb.push('P');
                    } else {
                        sb.push('R');
                    }
                    sb.push_str(&i.to_string());
                }
            }

            let pg = if self.primary.get().is_none() {
                "X".to_string()
            } else {
                self.primary_gen.load(Ordering::SeqCst).to_string()
            };
            message(&format!(
                "PG={pg} {live_count} (of {}) nodes running: {sb}",
                self.nodes.len()
            ));

            // Commit a random node, primary or replica

            if random().next_int_bound(10) == 1 {
                let node = self.nodes[self.random_node()].get();
                if let Some(node) = node.filter(|n| !n.node_is_closing.load(Ordering::SeqCst)) {
                    // TODO: if this node is primary, it means we committed an unpublished version
                    // (not exposed as an NRT point)... not sure it matters.
                    // maybe we somehow allow IW to commit a specific sis (the one we just
                    // flushed)?
                    message(&format!("top: now commit node={node}"));
                    if let Err(t) = catch_throwable(|| node.commit_async()) {
                        message(&format!(
                            "top: hit exception during commit with R{}; skipping",
                            node.id
                        ));
                        print_stack_trace(&t);
                    }
                }
            }
        }

        message("TEST: top: test done, now close");
        self.stop.store(true, Ordering::SeqCst);
        for thread in indexers {
            thread.join()?;
        }
        for thread in searchers {
            thread.join()?;
        }
        restarter.join()?;

        // Close replicas before primary so we cancel any in-progress replications:
        message("TEST: top: now close replicas");
        let mut to_close = Vec::new();
        for node in &self.nodes {
            let node = node.get();
            if !same(node.as_ref(), self.primary.get().as_ref()) {
                if let Some(node) = node {
                    to_close.push(node);
                }
            }
        }
        IOUtils::close(to_close.iter().map(|node| Some(|| node.close())))?;
        let primary = self.primary.get();
        IOUtils::close([primary.as_ref().map(|primary| || primary.close())])?;
        IOUtils::close([Some(|| self.trans_log.close())])?;

        if self.failed.load(Ordering::SeqCst) {
            message("TEST: failed; skip checkIndex");
        } else {
            message("TEST: top: now checkIndex");
            for path in &self.index_paths {
                message(&format!("TEST: check {path}"));
                let dir = LuceneTestCase::new_mock_fs_directory(path);
                // Just too slow otherwise
                dir.set_cross_check_term_vectors_on_close(false);
                dir.close()?;
            }
        }
        Ok(())
    }

    /// `random().nextInt(nodes.length)`.
    fn random_node(&self) -> usize {
        random().next_int_bound(self.nodes.len() as i32) as usize
    }

    /// `anyNodesStarting()` (`TestStressNRTReplication.java:377`).
    fn any_nodes_starting(&self) -> bool {
        self.starting.iter().any(|s| s.load(Ordering::SeqCst))
    }

    /// Picks a replica and promotes it as new primary.
    ///
    /// Port of `promoteReplica()` (`TestStressNRTReplication.java:388`).
    fn promote_replica(self: &Arc<Self>) -> Result<()> {
        message("top: primary crashed; now pick replica to promote");
        let mut max_searching_version = -1;
        let mut replica_to_promote: Option<Arc<NodeProcess>> = None;

        // We must promote the most current replica, because otherwise file name reuse can cause a
        // replication to fail when it needs to copy
        // over a file currently held open for searching.  This also minimizes recovery work since
        // the most current replica means less xlog
        // replay to catch up:
        for node in &self.nodes {
            if let Some(node) = node.get() {
                message(&format!("ask {node} for its current searching version"));
                let searching_version = match catch_throwable(|| node.get_searching_version()) {
                    Ok(searching_version) => searching_version,
                    Err(t) => {
                        message(&format!(
                            "top: hit SocketException during getSearchingVersion with R{}; \
                             skipping",
                            node.id
                        ));
                        print_stack_trace(&t);
                        continue;
                    }
                };
                message(&format!("{node} has searchingVersion={searching_version}"));
                if searching_version > max_searching_version {
                    max_searching_version = searching_version;
                    replica_to_promote = Some(node);
                }
            }
        }

        let Some(replica_to_promote) = replica_to_promote else {
            message("top: no replicas running; skipping primary promotion");
            return Ok(());
        };

        message(&format!(
            "top: promote {replica_to_promote} version={max_searching_version}; now commit"
        ));
        if let Err(t) = catch_throwable(|| replica_to_promote.commit()) {
            // Something wrong with this replica; skip it:
            message(&format!(
                "top: hit exception during commit with R{}; skipping",
                replica_to_promote.id
            ));
            print_stack_trace(&t);
            return Ok(());
        }

        message(&format!("top: now shutdown {replica_to_promote}"));
        if !replica_to_promote.shutdown()? {
            message(&format!(
                "top: shutdown failed for R{}; skipping primary promotion",
                replica_to_promote.id
            ));
            return Ok(());
        }

        message(&format!("top: now startPrimary {replica_to_promote}"));
        self.start_primary(replica_to_promote.id)
    }

    /// `startPrimary(int id)` (`TestStressNRTReplication.java:446`).
    fn start_primary(self: &Arc<Self>, id: i32) -> Result<()> {
        let index = id as usize;
        message(&format!(
            "{id}: top: startPrimary lastPrimaryVersion={}",
            self.last_primary_version.load(Ordering::SeqCst)
        ));
        java_assert_no_message(self.nodes[index].get().is_none());

        // Force version of new primary to advance beyond where old primary was, so we never re-use
        // versions.  It may have
        // already advanced beyond newVersion, e.g. if it flushed new segments while during xlog
        // replay:

        // First start node as primary (it opens an IndexWriter) but do not publish it for
        // searching until we replay xlog:
        let new_primary = self.start_node(
            id,
            &self.index_paths[index],
            true,
            self.last_primary_version.load(Ordering::SeqCst) + 1,
        )?;
        let Some(new_primary) = new_primary else {
            message("top: newPrimary failed to start; abort");
            return Ok(());
        };

        // Get xlog location that this node was guaranteed to already have indexed through; this
        // may replay some ops already indexed but it's OK
        // because the ops are idempotent: we updateDocument (by docid) on replay even for original
        // addDocument:
        let init_commit_version = new_primary.init_commit_version;
        let (start_trans_log_loc, marker_count) = if init_commit_version == 0 {
            (Some(0), Some(0))
        } else {
            (
                lock(&self.version_to_trans_log_location)
                    .get(&init_commit_version)
                    .copied(),
                lock(&self.version_to_marker)
                    .get(&init_commit_version)
                    .copied(),
            )
        };
        java_assert(start_trans_log_loc.is_some(), || {
            format!(
                "newPrimary.initCommitVersion={init_commit_version} is missing from \
                 versionToTransLogLocation: keys={}",
                key_set(&self.version_to_trans_log_location)
            )
        });
        java_assert(marker_count.is_some(), || {
            format!(
                "newPrimary.initCommitVersion={init_commit_version} is missing from \
                 versionToMarker: keys={}",
                key_set(&self.version_to_marker)
            )
        });
        // Java unboxes them.
        let start_trans_log_loc = start_trans_log_loc.ok_or_else(LuceneError::null_pointer)?;

        // When the primary starts, the userData in its latest commit point tells us which version
        // it had indexed up to, so we know where to
        // replay from in the xlog.  However, we forcefully advance the version, and then IW on
        // init (or maybe getReader) also adds 1 to it.
        // Since we publish the primary in this state (before xlog replay is done), a replica can
        // start up at this point and pull this version,
        // and possibly later be chosen as a primary, causing problems if the version is known
        // recorded in the translog map.  So we record it
        // here:

        self.add_trans_log_loc(new_primary.init_infos_version, start_trans_log_loc);
        let marker_count = marker_count.ok_or_else(LuceneError::null_pointer)?;
        self.add_version_marker(new_primary.init_infos_version, marker_count)?;

        java_assert_no_message(
            new_primary.init_infos_version >= self.last_primary_version.load(Ordering::SeqCst),
        );
        message(&format!(
            "top: now change lastPrimaryVersion from {} to {}; startup marker count {marker_count}",
            self.last_primary_version.load(Ordering::SeqCst),
            new_primary.init_infos_version
        ));
        self.last_primary_version
            .store(new_primary.init_infos_version, Ordering::SeqCst);

        let next_trans_log_loc = self.trans_log.get_next_location()?;
        let t0 = nano_time();
        message(&format!(
            "top: start translog replay {start_trans_log_loc} (version={init_commit_version}) to \
             {next_trans_log_loc} (translog end)"
        ));
        if let Err(ioe) =
            self.trans_log
                .replay(&new_primary, start_trans_log_loc, next_trans_log_loc)
        {
            if !ioe.is_io_exception() {
                return Err(ioe);
            }
            message("top: replay xlog failed; shutdown new primary");
            print_stack_trace(&java_throwable(&ioe));
            new_primary.shutdown()?;
            return Ok(());
        }

        let t1 = nano_time();
        message(&format!(
            "top: done translog replay; took {} ms; now publish primary",
            lang::double_to_string((t1 - t0) as f64 / NANOS_PER_MILLI)
        ));

        // Publish new primary only after translog has succeeded in replaying; this is important,
        // for this test anyway, so we keep a "linear"
        // history so enforcing marker counts is correct.  E.g., if we publish first and replay
        // translog concurrently with incoming ops, then
        // a primary commit that happens while translog is still replaying will incorrectly record
        // the translog loc into the commit user data
        // when in fact that commit did NOT reflect all prior ops.  So if we crash and start up
        // again from that commit point, we are missing
        // ops.
        let new_primary = Arc::new(new_primary);
        self.nodes[index].set(Some(Arc::clone(&new_primary)));
        self.primary.set(Some(new_primary));

        self.send_replicas_to_primary();
        Ok(())
    }

    /// Launches a child "server" (separate JVM), which is either primary or
    /// replica node.
    ///
    /// Port of `startNode(int id, Path indexPath, boolean isPrimary, long
    /// forcePrimaryVersion)` (`TestStressNRTReplication.java:552`).
    fn start_node(
        self: &Arc<Self>,
        id: i32,
        index_path: &Path,
        is_primary: bool,
        force_primary_version: i64,
    ) -> Result<Option<NodeProcess>> {
        self.node_time_stamps[id as usize].store(nano_time(), Ordering::SeqCst);

        let cur_primary = self.primary.get();

        let mut cmd = vec![java_command()?];

        if let Some(cur_primary) = &cur_primary {
            cmd.push(format!(
                "-Dtests.nrtreplication.primaryTCPPort={}",
                cur_primary.tcp_port
            ));
        } else if !is_primary {
            // We cannot start a replica when there is no primary:
            return Ok(None);
        }

        // This is very costly (takes more time to check than it did to index); we do this
        // ourselves in the end instead of each time a replica
        // is restarted:
        // cmd.add("-Dtests.nrtreplication.checkonclose=true");

        cmd.push("-Dtests.nrtreplication.node=true".to_string());
        cmd.push(format!("-Dtests.nrtreplication.nodeid={id}"));
        cmd.push(format!(
            "-Dtests.nrtreplication.startNS={}",
            global_start_ns()
        ));
        cmd.push(format!("-Dtests.nrtreplication.indexpath={index_path}"));
        if is_primary {
            cmd.push("-Dtests.nrtreplication.isPrimary=true".to_string());
            cmd.push(format!(
                "-Dtests.nrtreplication.forcePrimaryVersion={force_primary_version}"
            ));
            if DO_CRASH_PRIMARY {
                cmd.push("-Dtests.nrtreplication.doRandomCrash=true".to_string());
            }
            if DO_CLOSE_PRIMARY {
                cmd.push("-Dtests.nrtreplication.doRandomClose=true".to_string());
            }
        } else {
            if DO_CRASH_REPLICA {
                cmd.push("-Dtests.nrtreplication.doRandomCrash=true".to_string());
            }
            if DO_CLOSE_REPLICA {
                cmd.push("-Dtests.nrtreplication.doRandomClose=true".to_string());
            }
        }

        if DO_BIT_FLIPS_DURING_COPY {
            cmd.push("-Dtests.nrtreplication.doFlipBitsDuringCopy=true".to_string());
        }

        let my_primary_gen = self.primary_gen.load(Ordering::SeqCst);
        cmd.push(format!(
            "-Dtests.nrtreplication.primaryGen={my_primary_gen}"
        ));

        // Mark as running nested.
        cmd.push(format!(
            "-D{}=true",
            TestRuleIgnoreTestSuites::PROPERTY_RUN_NESTED
        ));

        // Mixin our own counter because this is called from a fresh thread which means the seed
        // otherwise isn't changing each time we spawn a
        // new node:
        let seed = random()
            .next_long()
            .wrapping_mul(self.node_start_counter.fetch_add(1, Ordering::SeqCst) + 1);
        cmd.push(format!("-Dtests.seed={}", SeedUtils::format_seed(seed)));
        cmd.push(format!(
            "-Djava.io.tmpdir={}",
            self.child_temp_dir.to_file().display()
        ));
        cmd.extend(runner_arguments());

        let child_log = if SEPARATE_CHILD_OUTPUT {
            let child_out = self.child_temp_dir.resolve_str(&format!("{id}.log"));
            message(&format!("logging to {child_out}"));
            let child_log = ChildLog::new(Files::new_output_stream(
                &child_out,
                &[OpenOption::Append, OpenOption::Create],
            )?);
            child_log.write("\n\nSTART NEW CHILD:\n")?;
            Some(Arc::new(child_log))
        } else {
            None
        };

        // message("child process command: " + cmd);
        // Important, so that the scary looking hs_err_<pid>.log appear under our test temp dir:
        // the child runs in `childTempDir`.
        let (p, mut r) = start_child(&ChildCommand::new(&cmd, &self.child_temp_dir)?)?;

        let mut tcp_port = -1;
        let mut init_commit_version = -1i64;
        let mut init_infos_version = -1i64;
        let mut will_crash = false;
        let mut subprocess_killer = None;

        loop {
            let Some(l) = r.read_line()? else {
                message(&format!("top: node={id} failed to start"));
                p.wait_for().map_err(|e| {
                    if is_interrupted_exception(&e) {
                        LuceneError::runtime_exception(e)
                    } else {
                        e
                    }
                })?;
                message(&format!("exit value={}", p.exit_value()));
                if p.exit_value() == 0 {
                    message("zero exit status; assuming failed to remove segments_N; skipping");
                    return Ok(None);
                }

                // Hackity hack, in case primary crashed/closed and we haven't noticed (reaped the
                // process) yet:
                if !is_primary {
                    for _ in 0..100 {
                        let primary2 = self.primary.get();
                        if self.primary_gen.load(Ordering::SeqCst) != my_primary_gen
                            || primary2.is_none_or(|p| p.node_is_closing.load(Ordering::SeqCst))
                        {
                            // OK: primary crashed while we were trying to start, so it's
                            // expected/allowed that we could not start the replica:
                            message(&format!(
                                "primary crashed/closed while replica R{id} tried to start; \
                                 skipping"
                            ));
                            return Ok(None);
                        }
                        pause(10)
                            .map_err(|_| LuceneError::thread_interrupted(InterruptedException))?;
                    }
                }

                // Should fail the test:
                message(&format!("top: now fail test replica R{id} failed to start"));
                self.failed.store(true, Ordering::SeqCst);
                return Err(runtime_exception(format!("replica R{id} failed to start")));
            };

            if let Some(child_log) = &child_log {
                child_log.write(&l)?;
                child_log.write("\n")?;
                child_log.flush()?;
            } else if log_time_start_matches(&l) {
                // Already a well-formed log output:
                system::out_println(&l);
            } else {
                message(&l);
            }

            if let Some(port) = l.strip_prefix("PORT: ") {
                tcp_port = parse_int(lang::trim(port))?;
            } else if let Some(version) = l.strip_prefix("COMMIT VERSION: ") {
                init_commit_version = i64::from(parse_int(lang::trim(version))?);
            } else if let Some(version) = l.strip_prefix("INFOS VERSION: ") {
                init_infos_version = i64::from(parse_int(lang::trim(version))?);
            } else if l.contains(CRASH_MSG_PREFIX) {
                will_crash = true;
                let Some(millis) = crash_millis(&l) else {
                    exception::throw(
                        exception::ASSERTION_ERROR,
                        format!("Expected the crash message to include the timeout: {l}"),
                    )
                };
                let deadline = nano_time() + i64::from(parse_int(millis)?) * 1_000_000;
                // Fork a new thread that will attempt to terminate the subprocess after a certain
                // delay. We don't keep track of these "killer" subprocesses; they will end
                // gracefully if the subprocess is terminated prior to the timeout.
                let killer = kill_at(deadline, Arc::clone(&p));
                killer.start();
                subprocess_killer = Some(killer);
            } else if l.starts_with("NODE STARTED") {
                break;
            }
        }

        let final_will_crash = will_crash;
        let node_is_closing = Arc::new(AtomicBool::new(false));

        // Baby sits the child process, pulling its stdout and printing to our stdout, calling
        // nodeClosed once it exits:
        let this = Arc::clone(self);
        let process = Arc::clone(&p);
        let log = child_log.clone();
        let pumper = ThreadPumper::start(
            move || this.node_process_ended(id, &process, final_will_crash, log.as_deref()),
            r,
            system::out(),
            child_log,
            Arc::clone(&node_is_closing),
        );
        pumper.set_name(format!("pump{id}"));

        message(&format!(
            "top: node={id} started at tcpPort={tcp_port} \
             initCommitVersion={init_commit_version} initInfosVersion={init_infos_version}"
        ));
        Ok(Some(NodeProcess::new(
            p,
            id,
            tcp_port,
            pumper,
            is_primary,
            init_commit_version,
            init_infos_version,
            node_is_closing,
            subprocess_killer,
        )))
    }

    /// The `onExit` of the pumper `startNode` starts
    /// (`TestStressNRTReplication.java:751`).
    fn node_process_ended(
        &self,
        id: i32,
        p: &Process,
        final_will_crash: bool,
        child_log: Option<&ChildLog>,
    ) {
        message(&format!("now wait for process {p}"));
        if let Err(t) = p.wait_for() {
            throw_runtime_exception(java_throwable(&t));
        }

        message(&format!("done wait for process {p}"));
        let exit_value = p.exit_value();
        message(&format!(
            "exit value={exit_value} willCrash={final_will_crash}"
        ));
        if let Some(child_log) = child_log {
            let written = child_log
                .write(&format!("process done; exitValue={exit_value}\n"))
                .and_then(|()| child_log.close());
            if let Err(ioe) = written {
                throw_runtime_exception(java_throwable(&ioe));
            }
        }
        if exit_value != 0 && !final_will_crash && !lock(&self.crashing_nodes).remove(&id) {
            // should fail test
            self.failed.store(true, Ordering::SeqCst);
            let message =
                format!("node {id} process had unexpected non-zero exit status={exit_value}");
            match child_log {
                Some(child_log) => {
                    exception::runtime(format!("{message}; see {child_log} for details"))
                }
                None => exception::runtime(message),
            }
        }
        self.node_closed(id);
    }

    /// `nodeClosed(int id)` (`TestStressNRTReplication.java:822`).
    fn node_closed(&self, id: i32) {
        let index = id as usize;
        let old_node = self.nodes[index].get();
        if self.primary.get().is_some() && same(old_node.as_ref(), self.primary.get().as_ref()) {
            message(&format!(
                "top: {}: primary process finished",
                string_value_of(self.primary.get().as_deref())
            ));
            self.primary.set(None);
            self.primary_gen.fetch_add(1, Ordering::SeqCst);
        } else {
            message(&format!(
                "top: {}: replica process finished",
                string_value_of(old_node.as_deref())
            ));
        }
        if let Some(old_node) = &old_node {
            old_node.is_open.store(false, Ordering::SeqCst);
        }
        self.nodes[index].set(None);
        self.node_time_stamps[index].store(nano_time(), Ordering::SeqCst);

        self.send_replicas_to_primary();
    }

    /// Sends currently alive replicas to primary, which uses this to know who
    /// to notify when it does a refresh.
    ///
    /// Port of `sendReplicasToPrimary()`
    /// (`TestStressNRTReplication.java:844`).
    fn send_replicas_to_primary(&self) {
        if let Some(cur_primary) = self.primary.get() {
            let mut replicas = Vec::new();
            for node in &self.nodes {
                if let Some(node) = node.get().filter(|node| !node.is_primary) {
                    replicas.push(node);
                }
            }

            message(&format!("top: send {} replicas to primary", replicas.len()));

            let sent = catch_throwable(|| {
                Connection::with(cur_primary.tcp_port, |c| {
                    c.out.write_byte(simple_primary_node::CMD_SET_REPLICAS)?;
                    c.out.write_v_int(replicas.len() as i32)?;
                    for replica in &replicas {
                        c.out.write_v_int(replica.id)?;
                        c.out.write_v_int(replica.tcp_port)?;
                    }
                    c.flush()?;
                    c.r#in.read_byte()?;
                    Ok(())
                })
            });
            if let Err(t) = sent {
                message(&format!(
                    "top: ignore exc sending replicas to primary P{} at tcpPort={}",
                    cur_primary.id, cur_primary.tcp_port
                ));
                print_stack_trace(&t);
            }
        }
    }

    /// `addVersionMarker(long version, int count)`
    /// (`TestStressNRTReplication.java:876`).
    fn add_version_marker(&self, version: i64, count: i32) -> Result<()> {
        // System.out.println("ADD VERSION MARKER version=" + version + " count=" + count);
        let cur_count = lock(&self.version_to_marker).get(&version).copied();
        if let Some(cur_count) = cur_count {
            if cur_count != count {
                message(&format!(
                    "top: wrong marker count version={version} count={count} curCount={cur_count}"
                ));
                return Err(LuceneError::illegal_state(format!(
                    "version={version} count={count} curCount={cur_count}"
                )));
            }
        } else {
            message(&format!(
                "top: record marker count: version={version} count={count}"
            ));
            lock(&self.version_to_marker).put(version, count);
        }
        Ok(())
    }

    /// `addTransLogLoc(long version, long loc)`
    /// (`TestStressNRTReplication.java:897`).
    fn add_trans_log_loc(&self, version: i64, loc: i64) {
        message(&format!(
            "top: record transLogLoc: version={version} loc={loc}"
        ));
        lock(&self.version_to_trans_log_location).put(version, loc);
    }

    /// `failed.set(true); stop.set(true);`.
    fn fail_and_stop(&self) {
        self.failed.store(true, Ordering::SeqCst);
        self.stop.store(true, Ordering::SeqCst);
    }

    /// Periodically wakes up and starts up any down nodes.
    ///
    /// Port of `RestartThread.run()` (`TestStressNRTReplication.java:906`).
    fn restart_thread(self: &Arc<Self>) {
        if let Err(t) = catch_throwable(|| self.restart_down_nodes()) {
            self.fail_and_stop();
            throw_runtime_exception(t);
        }
    }

    /// The `try` block of `RestartThread.run()`.
    fn restart_down_nodes(self: &Arc<Self>) -> Result<()> {
        let startup_threads: Arc<Mutex<Vec<Thread>>> = Arc::default();

        while !self.stop.load(Ordering::SeqCst) {
            pause(i64::from(TestUtil::next_int(&*random(), 50, 500)))?;
            // message("top: restarter cycle");

            // Randomly crash full cluster:
            if DO_FULL_CLUSTER_CRASH && random().next_int_bound(500) == 17 {
                message("top: full cluster crash");
                for i in 0..self.nodes.len() {
                    if self.starting[i].load(Ordering::SeqCst) {
                        message(&format!("N{i}: top: wait for startup so we can crash..."));
                        while self.starting[i].load(Ordering::SeqCst) {
                            pause(10)?;
                        }
                        message(&format!("N{i}: top: done wait for startup"));
                    }
                    if let Some(node) = self.nodes[i].get() {
                        lock(&self.crashing_nodes).insert(i as i32);
                        message(&format!("top: N{}: top: now crash node", node.id));
                        node.crash()?;
                        message(&format!("top: N{}: top: done crash node", node.id));
                    }
                }
            }

            let mut down_nodes = Vec::new();
            let mut b = String::new();
            let now_ns = nano_time();
            for i in 0..self.nodes.len() {
                b.push(' ');
                let sec = (now_ns - self.node_time_stamps[i].load(Ordering::SeqCst)) as f64
                    / NANOS_PER_SECOND;
                let mut prefix = String::new();
                if self.nodes[i].get().is_none() {
                    down_nodes.push(i);
                    if self.starting[i].load(Ordering::SeqCst) {
                        prefix.push('s');
                    } else {
                        prefix.push('x');
                    }
                }
                if self.primary.get().is_some()
                    && same(self.nodes[i].get().as_ref(), self.primary.get().as_ref())
                {
                    prefix.push('p');
                }
                b.push_str(&format!("{prefix}{i}({}s)", format_fixed(sec, 1)));
            }
            message(&format!("node status{b}"));
            message(&format!("downNodes={down_nodes:?}"));

            // If primary is down, promote a replica:
            if self.primary.get().is_none() {
                if self.any_nodes_starting() {
                    message("top: skip promote replica: nodes are still starting");
                    continue;
                }
                self.promote_replica()?;
            }

            // Randomly start up a down a replica:

            // Stop or start a replica
            if !down_nodes.is_empty() {
                let idx = down_nodes[random().next_int_bound(down_nodes.len() as i32) as usize];
                if self.starting[idx].load(Ordering::SeqCst) {
                    message(&format!("node {idx} still starting"));
                } else if self.primary.get().is_none() {
                    if down_nodes.len() == self.nodes.len() {
                        // Cold start: entire cluster is down, start this node up as the new
                        // primary
                        message(&format!("N{idx}: top: cold start as primary"));
                        self.start_primary(idx as i32)?;
                    }
                } else if random().next_double() < down_nodes.len() as f64 / self.nodes.len() as f64
                {
                    // Start up replica:
                    self.starting[idx].store(true, Ordering::SeqCst);
                    message(&format!("N{idx}: top: start up: launch thread"));
                    let this = Arc::clone(self);
                    let threads = Arc::clone(&startup_threads);
                    let t = Thread::unnamed(move || this.start_replica(idx, &threads));
                    lock(&startup_threads).push(t.clone());
                    t.set_name(format!("start R{idx}"));
                    t.start();
                }
            }
        }

        message(&format!(
            "Restarter: now stop: join {} startup threads",
            lock(&startup_threads).len()
        ));

        while !lock(&startup_threads).is_empty() {
            pause(1000)?;
            message("Waiting for startup threads to terminate.");
        }
        Ok(())
    }

    /// The `run()` of a startup thread (`TestStressNRTReplication.java:989`).
    fn start_replica(self: &Arc<Self>, idx: usize, startup_threads: &Mutex<Vec<Thread>>) {
        let started = catch_throwable(|| {
            message(&format!("N{idx}: top: start up thread"));
            let node = self.start_node(idx as i32, &self.index_paths[idx], false, -1)?;
            self.nodes[idx].set(node.map(Arc::new));
            self.send_replicas_to_primary();
            Ok(())
        });
        if started.is_err() {
            self.fail_and_stop();
        }
        // `finally`
        self.starting[idx].store(false, Ordering::SeqCst);
        let current = Thread::current();
        let mut threads = lock(startup_threads);
        if let Some(position) = threads.iter().position(|t| *t == current) {
            threads.remove(position);
        }
        drop(threads);
        message(&format!("N{idx}: top: removed thread"));
        if let Err(t) = started {
            throw_runtime_exception(t);
        }
    }

    /// Randomly picks a node and runs a search against it.
    ///
    /// Port of `SearchThread.run()` (`TestStressNRTReplication.java:1033`).
    fn search_thread(&self) {
        // Persists connections
        let mut connections = HashMap::new();

        while !self.stop.load(Ordering::SeqCst) {
            let Some(node) = self.nodes[self.random_node()]
                .get()
                .filter(|node| node.is_open.load(Ordering::SeqCst))
            else {
                continue;
            };

            let Some(node_lock) = node.try_lock() else {
                // Node is in the process of closing or crashing or something
                continue;
            };

            let node_is_primary = same(Some(&node), self.primary.get().as_ref());

            let searched =
                catch_throwable(|| self.search(&node, node_is_primary, &mut connections));
            if searched.is_err() {
                self.fail_and_stop();
            }
            drop(node_lock);
            if let Err(t) = searched {
                throw_runtime_exception(t);
            }
        }
        system::out_println("Searcher: now stop");
        for c in connections.values() {
            close_while_handling_exception(c);
        }
    }

    /// The `try` block of `SearchThread.run()`: one search on `node`, whose
    /// lock the thread holds.
    fn search(
        &self,
        node: &NodeProcess,
        node_is_primary: bool,
        connections: &mut HashMap<i32, Connection>,
    ) -> Result<()> {
        Thread::current().set_name(format!("Searcher node={node}"));

        // System.out.println("S: cycle; conns=" + connections);

        let version = match self.search_hits(node, node_is_primary, connections) {
            Ok(version) => version,
            Err(ioe) if ioe.is_io_exception() => {
                // message("top: searcher: ignore exc talking to node " + node + ": " + ioe);
                // ioe.printStackTrace(System.out);
                if let Some(c) = connections.remove(&node.id) {
                    close_while_handling_exception(&c);
                }
                return Ok(());
            }
            Err(e) => return Err(e),
        };

        // This can be null if primary is flushing, has already refreshed its searcher, but is e.g.
        // still notifying replicas and hasn't
        // yet returned the version to us, in which case this searcher thread can see the version
        // before the main thread has added it to
        // versionToMarker:
        let expected_at_least_hit_count = lock(&self.version_to_marker).get(&version).copied();

        if let Some(expected) = expected_at_least_hit_count {
            if expected > 0 && random().next_int_bound(10) == 7 {
                let c = connections
                    .get_mut(&node.id)
                    .ok_or_else(LuceneError::null_pointer)?;
                match self.search_markers(node, c, expected) {
                    Ok(()) => {}
                    Err(ioe) if ioe.is_io_exception() => {
                        // message("top: searcher: ignore exc talking to node " + node + ": " +
                        // ioe);
                        // throw new RuntimeException(ioe);
                        // ioe.printStackTrace(System.out);
                        if let Some(c) = connections.remove(&node.id) {
                            close_while_handling_exception(&c);
                        }
                        return Ok(());
                    }
                    Err(e) => return Err(e),
                }
            }
        }

        pause(10)
    }

    /// `while (c.sockIn.available() == 0)`: waits for the node's answer, and
    /// throws `new IOException(closed)` when the node is not open any more.
    fn wait_for_answer(&self, node: &NodeProcess, c: &Connection, closed: &str) -> Result<()> {
        while c.sock_in.available()? == 0 {
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            if !node.is_open.load(Ordering::SeqCst) {
                return Err(io_exception(closed));
            }
            pause(1)?;
        }
        Ok(())
    }

    /// The first inner `try` block of `SearchThread.run()`
    /// (`TestStressNRTReplication.java:1059`): the version searched.
    fn search_hits(
        &self,
        node: &NodeProcess,
        node_is_primary: bool,
        connections: &mut HashMap<i32, Connection>,
    ) -> Result<i64> {
        let c = match connections.entry(node.id) {
            // System.out.println("S: reuse connection " + node.id + " " +
            // Thread.currentThread().getName());
            std::collections::hash_map::Entry::Occupied(c) => c.into_mut(),
            // System.out.println("S: new connection " + node.id + " " +
            // Thread.currentThread().getName());
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(Connection::new(node.tcp_port)?)
            }
        };

        c.out.write_byte(simple_primary_node::CMD_SEARCH)?;
        c.flush()?;

        self.wait_for_answer(node, c, "node closed")?;
        let version = c.r#in.read_v_long()?;

        self.wait_for_answer(node, c, "node closed")?;
        let hit_count = c.r#in.read_v_int()?;

        let old_hit_count = lock(&self.hit_counts).get(&version).copied();

        // TODO: we never prune this map...
        match old_hit_count {
            None => {
                lock(&self.hit_counts).put(version, hit_count);
                message(&format!(
                    "top: searcher: record search hitCount version={version} \
                     hitCount={hit_count} node={node}"
                ));
                if node_is_primary && version > self.last_primary_version.load(Ordering::SeqCst) {
                    // It's possible a search request sees a new primary version because it's in
                    // the process of flushing, but then the primary
                    // crashes.  In this case we need to ensure new primary forces its version
                    // beyond this:
                    message(&format!(
                        "top: searcher: set lastPrimaryVersion={} vs {version}",
                        self.last_primary_version.load(Ordering::SeqCst)
                    ));
                    self.last_primary_version.store(version, Ordering::SeqCst);
                }
            }
            Some(old_hit_count) => {
                // Just ensure that all nodes show the same hit count for
                // the same version, i.e. they really are replicas of one another:
                if old_hit_count != hit_count {
                    self.fail_and_stop();
                    message(&format!(
                        "top: searcher: wrong version hitCount: version={version} \
                         oldHitCount={old_hit_count} hitCount={hit_count}"
                    ));
                    Assert::fail(&format!(
                        "version={version} oldHitCount={old_hit_count} hitCount={hit_count}"
                    ));
                }
            }
        }
        Ok(version)
    }

    /// The second inner `try` block of `SearchThread.run()`
    /// (`TestStressNRTReplication.java:1156`).
    fn search_markers(
        &self,
        node: &NodeProcess,
        c: &mut Connection,
        expected_at_least_hit_count: i32,
    ) -> Result<()> {
        c.out.write_byte(simple_primary_node::CMD_MARKER_SEARCH)?;
        c.out.write_v_int(expected_at_least_hit_count)?;
        c.flush()?;
        self.wait_for_answer(node, c, "node died")?;

        let version = c.r#in.read_v_long()?;

        self.wait_for_answer(node, c, "node died")?;

        let hit_count = c.r#in.read_v_int()?;

        // Look for data loss: make sure all marker docs are visible:

        if hit_count < expected_at_least_hit_count {
            let fail_message = format!(
                "node={node}: documents were lost version={version} hitCount={hit_count} vs \
                 expectedAtLeastHitCount={expected_at_least_hit_count}"
            );
            message(&fail_message);
            self.fail_and_stop();
            Assert::fail(&fail_message);
        }
        Ok(())
    }

    /// `IndexThread.run()` (`TestStressNRTReplication.java:1232`).
    fn index_thread(&self) {
        let mut docs = None;
        let indexed = catch_throwable(|| {
            let docs = docs.insert(LineFileDocs::with_default_file(&*random())?);
            self.index(docs)
        });
        if indexed.is_err() {
            self.fail_and_stop();
        }
        if let Some(docs) = &docs {
            // `IOUtils.closeWhileHandlingException(docs)`: this close has no failure.
            docs.close();
        }
        if let Err(t) = indexed {
            throw_runtime_exception(t);
        }
    }

    /// The `try` block of `IndexThread.run()`.
    fn index(&self, docs: &LineFileDocs) -> Result<()> {
        let mut doc_count = 0;

        // How often we do an update/delete vs add:
        let update_pct = random().next_double();

        // Varies how many docs/sec we index:
        let sleep_chance = TestUtil::next_int(&*random(), 4, 100);

        message(&format!(
            "top: indexer: updatePct={} sleepChance={sleep_chance}",
            lang::double_to_string(update_pct)
        ));

        // `curPrimary` and `c`.
        let mut cur_primary: Option<Arc<NodeProcess>> = None;
        let mut c: Option<Connection> = None;

        while !self.stop.load(Ordering::SeqCst) {
            match self.index_one(docs, update_pct, &mut doc_count, &mut cur_primary, &mut c) {
                Ok(true) => {}
                Ok(false) => break,
                Err(se) if se.is_io_exception() => {
                    // Assume primary crashed
                    if c.is_some() {
                        message("top: indexer lost connection to primary");
                    }
                    if let Some(c) = &c {
                        close_while_handling_exception(c);
                    }
                    cur_primary = None;
                    c = None;
                }
                Err(e) => return Err(e),
            }

            if random().next_int_bound(sleep_chance) == 0 {
                pause(10)?;
            }

            if random().next_int_bound(100) == 17 {
                let pause_ms = TestUtil::next_int(&*random(), 500, 2000);
                message(&format!("Indexer: now pause for {pause_ms} ms..."));
                pause(i64::from(pause_ms))?;
                message("Indexer: done pause for a bit...");
            }
        }
        if cur_primary.is_some() {
            // Java's `c` is set whenever `curPrimary` is.
            let mut c = c.ok_or_else(LuceneError::null_pointer)?;
            let done = (|| {
                c.out.write_byte(simple_primary_node::CMD_INDEXING_DONE)?;
                c.flush()?;
                c.r#in.read_byte()
            })();
            match done {
                Ok(_) => {}
                Err(se) if se.is_io_exception() => {
                    // Assume primary crashed
                    message("top: indexer lost connection to primary");
                    close_while_handling_exception(&c);
                }
                Err(e) => return Err(e),
            }
        }
        system::out_println("Indexer: now stop");
        Ok(())
    }

    /// The inner `try` block of `IndexThread.run()`
    /// (`TestStressNRTReplication.java:1251`): `false` where Java breaks out
    /// of the loop.
    fn index_one(
        &self,
        docs: &LineFileDocs,
        update_pct: f64,
        doc_count: &mut i32,
        cur_primary: &mut Option<Arc<NodeProcess>>,
        c: &mut Option<Connection>,
    ) -> Result<bool> {
        while !self.stop.load(Ordering::SeqCst) && cur_primary.is_none() {
            pause(10)?;
            *cur_primary = self.primary.get();
            if let Some(cur_primary) = cur_primary {
                let c = c.insert(Connection::new(cur_primary.tcp_port)?);
                c.out.write_byte(simple_primary_node::CMD_INDEXING)?;
                break;
            }
        }

        if self.stop.load(Ordering::SeqCst) {
            return Ok(false);
        }

        let (Some(cur_primary), Some(c)) = (cur_primary, c) else {
            return Err(LuceneError::null_pointer());
        };

        Thread::current().set_name(format!("indexer p{}", cur_primary.id));

        if random().next_int_bound(10) == 7 {
            // We use the marker docs to check for data loss in search thread:
            let mut doc = Document::new();
            let id = self.marker_id.fetch_add(1, Ordering::SeqCst);
            let id_string = format!("m{id}");
            doc.add(LuceneTestCase::new_string_field(
                "docid",
                &id_string,
                Store::YES,
            ));
            doc.add(LuceneTestCase::new_string_field(
                "marker",
                "marker",
                Store::YES,
            ));
            cur_primary.add_or_update_document(c, &doc, false)?;
            self.trans_log.add_document(&id_string, &doc)?;
            // Only increment after primary replies:
            self.marker_upto.fetch_add(1, Ordering::SeqCst);
            // message("index marker=" + idString + "; translog is " +
            // Node.bytesToString(Files.size(transLogPath)));
        }

        if *doc_count > 0 && random().next_double() < update_pct {
            let random_id = random().next_int_bound(*doc_count);
            let random_id_string = random_id.to_string();
            if random().next_boolean() {
                // Replace previous doc
                let doc = docs.next_doc()?;
                set_docid(&mut doc.borrow_mut(), &random_id_string)?;
                cur_primary.add_or_update_document(c, &doc.borrow(), true)?;
                self.trans_log
                    .update_document(&random_id_string, &doc.borrow())?;
            } else {
                // Delete previous doc
                cur_primary.delete_document(c, &random_id_string)?;
                self.trans_log.delete_documents(&random_id_string)?;
            }
        } else {
            // Add new doc:
            let doc = docs.next_doc()?;
            let id_string = doc_count.to_string();
            *doc_count += 1;
            set_docid(&mut doc.borrow_mut(), &id_string)?;
            cur_primary.add_or_update_document(c, &doc.borrow(), false)?;
            self.trans_log.add_document(&id_string, &doc.borrow())?;
        }
        Ok(true)
    }
}

/// `((Field) doc.getField("docid")).setStringValue(docid)`.
pub fn set_docid(doc: &mut Document, docid: &str) -> Result<()> {
    doc.get_field_mut_as::<StringField>("docid")
        .ok_or_else(LuceneError::null_pointer)?
        .set_string_value(docid.to_string())
}

/// `IOUtils.closeWhileHandlingException(c)`.
fn close_while_handling_exception(c: &Connection) {
    // The close of a connection that failed: nobody can act on its failure.
    let _ = c.close();
}

/// The group `millis` of the first match of
/// `Pattern.quote(CRASH_MSG_PREFIX) + "\\s*(?<millis>[0-9]+)"` in `line`.
fn crash_millis(line: &str) -> Option<&str> {
    line.match_indices(CRASH_MSG_PREFIX)
        .find_map(|(at, prefix)| {
            let rest = line[at + prefix.len()..]
                .trim_start_matches([' ', '\t', '\n', '\u{b}', '\u{c}', '\r']);
            let digits = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            (digits > 0).then(|| &rest[..digits])
        })
}

/// The thread, not started, that ends the process `p` at `deadline`
/// (`TestStressNRTReplication.java:721`).
fn kill_at(deadline: i64, p: Arc<Process>) -> JoinableThread {
    JoinableThread::new(move || {
        while nano_time() < deadline && p.is_alive() {
            if pause(250).is_err() {
                // If we do get interrupted, it's likely we're being cleaned up. Do
                // proceed immediately then.
                break;
            }
        }
        if p.is_alive() {
            message(&format!("now killing process {p}"));
            p.destroy_forcibly();
        }
    })
}

/// `Node.globalStartNS`.
fn global_start_ns() -> i64 {
    nrt_node::GLOBAL_START_NS.load(Ordering::SeqCst)
}

/// `(now - start) / (double) TimeUnit.SECONDS.toNanos(1)`.
fn seconds_between(start: i64, now: i64) -> f64 {
    (now - start) as f64 / NANOS_PER_SECOND
}

/// `message(String message)` (`TestStressNRTReplication.java:1364`).
pub fn message(message: &str) {
    let now = nano_time();
    system::out_print(&format!(
        "{}s       :     parent [{}] {message}\n",
        pad_left(&format_fixed(seconds_between(global_start_ns(), now), 3), 5),
        pad_left(&Thread::current().name(), 11),
    ));
}

/// `message(String message, long localStartNS)`
/// (`TestStressNRTReplication.java:1374`).
pub fn message_since(message: &str, local_start_ns: i64) {
    let now = nano_time();
    system::out_print(&format!(
        "{}s {}s:     parent [{}] {message}\n",
        pad_left(&format_fixed(seconds_between(global_start_ns(), now), 3), 5),
        pad_left(&format_fixed(seconds_between(local_start_ns, now), 1), 5),
        pad_left(&Thread::current().name(), 11),
    ));
}
