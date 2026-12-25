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
//! `lucene/replicator/src/test/org/apache/lucene/replicator/nrt/SimpleReplicaNode.java`.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use randomizedtesting::jdk::random::{JdkRandom, Random};
use rucene::error::{LuceneError, Result};
use rucene::index::Term;
use rucene::search::{ManagedSearcher, MatchAllDocsQuery, SearcherFactory, TermQuery};
use rucene::store::java_nio_file::Path;
use rucene::store::{
    DataInput, DataOutput, Directory, IOContext, IndexOutput, InputStreamDataInput,
    OutputStreamDataOutput, RateLimitedIndexOutput, RateLimiter, SimpleRateLimiter,
};
use rucene::util::java_fmt::format_fixed;
use rucene_replicator::jdk::{catch_throwable, collection_to_string, try_finally};
use rucene_replicator::nrt::node::node_message_with_id;
use rucene_replicator::nrt::{
    replica_node, CopyJob, CopyState, FileMetaDataMap, Node, NodeCommunicationException, NodeCore,
    OnceDone, ReplicaNode, ReplicaNodeCore,
};
use rucene_test_framework::util::java_exceptions::is_instance;
use rucene_test_framework::util::LuceneTestCase;

use super::connection::Connection;
use super::java_lang::{self, parse_int, set_current_thread_name, sleep, system_out};
use super::java_net::{BufferedInputStream, BufferedOutputStream, ServerSocket, Socket};
use super::jobs::Jobs;
use super::simple_copy_job::SimpleCopyJob;
use super::simple_primary_node;
use super::test_simple_server::{read_copy_state, read_files_meta_data};

/// `CMD_NEW_NRT_POINT`.
pub const CMD_NEW_NRT_POINT: u8 = 0;

/// `CMD_PRE_COPY_MERGE`: sent by primary to replica to pre-copy merge files.
pub const CMD_PRE_COPY_MERGE: u8 = 17;

/// A replica node that receives commands and files over simple TCP
/// connections.
///
/// Port of `SimpleReplicaNode` (`SimpleReplicaNode.java:56`). The fields the
/// constructor assigns after the one of the superclass has run are empty
/// until then.
pub struct SimpleReplicaNode {
    core: ReplicaNodeCore,
    /// `tcpPort`.
    tcp_port: i32,
    /// `jobs`.
    jobs: OnceLock<Arc<Jobs>>,

    /// `fetchRateLimiter`: rate limits incoming bytes/sec when fetching files.
    fetch_rate_limiter: OnceLock<Arc<dyn RateLimiter>>,
    /// `bytesSinceLastRateLimiterCheck`.
    #[expect(dead_code, reason = "no code of Lucene 10.6.1 reads it")]
    bytes_since_last_rate_limiter_check: AtomicI64,
    /// `random`.
    random: OnceLock<JdkRandom>,

    /// `curPrimaryTCPPort`: changes over time, as primary node crashes and
    /// moves around.
    cur_primary_tcp_port: AtomicI32,
}

impl SimpleReplicaNode {
    /// `SimpleReplicaNode(Random random, int id, int tcpPort, Path indexPath,
    /// long curPrimaryGen, int primaryTCPPort, SearcherFactory
    /// searcherFactory, boolean doCheckIndexOnClose)`
    /// (`SimpleReplicaNode.java:68`).
    ///
    /// # Errors
    ///
    /// Those of [`get_directory`], [`replica_node::init`] and
    /// [`ReplicaNode::start`].
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        random: &dyn Random,
        id: i32,
        tcp_port: i32,
        index_path: &Path,
        cur_primary_gen: i64,
        primary_tcp_port: i32,
        searcher_factory: Option<Arc<dyn SearcherFactory>>,
        do_check_index_on_close: bool,
    ) -> Result<Arc<SimpleReplicaNode>> {
        let node = Arc::new(SimpleReplicaNode {
            core: ReplicaNodeCore::new(
                id,
                get_directory(random, id, index_path, do_check_index_on_close)?,
                searcher_factory,
                Some(system_out()),
            ),
            tcp_port,
            jobs: OnceLock::new(),
            fetch_rate_limiter: OnceLock::new(),
            bytes_since_last_rate_limiter_check: AtomicI64::new(0),
            random: OnceLock::new(),
            cur_primary_tcp_port: AtomicI32::new(0),
        });
        let this: Arc<dyn ReplicaNode> = Arc::clone(&node) as _;
        replica_node::init(&this)?;
        node.random
            .get_or_init(|| JdkRandom::new(random.next_long()));

        // Random IO throttling on file copies: 5 - 20 MB/sec:
        let mb_per_sec = 5.0 * (1.0 + 3.0 * random.next_double());
        node.message(&format!(
            "top: will rate limit file fetch to {} MB/sec",
            format_fixed(mb_per_sec, 2)
        ));
        node.fetch_rate_limiter
            .get_or_init(|| Arc::new(SimpleRateLimiter::new(mb_per_sec)));
        node.cur_primary_tcp_port
            .store(primary_tcp_port, Ordering::SeqCst);

        node.start(cur_primary_gen)?;

        // Handles fetching files from primary:
        let weak: Weak<SimpleReplicaNode> = Arc::downgrade(&node);
        let jobs = node.jobs.get_or_init(|| Jobs::new(weak));
        jobs.thread().set_name(format!("R{id}.copyJobs"));
        jobs.thread().set_daemon(true);
        jobs.thread().start();
        Ok(node)
    }

    /// `jobs`, to call a method on it.
    fn jobs(&self) -> Result<&Arc<Jobs>> {
        self.jobs.get().ok_or_else(LuceneError::null_pointer)
    }

    fn cur_primary_tcp_port(&self) -> i32 {
        self.cur_primary_tcp_port.load(Ordering::SeqCst)
    }

    /// Handles incoming request to the naive TCP server wrapping this node.
    ///
    /// Port of `handleOneConnection` (`SimpleReplicaNode.java:175`).
    ///
    /// # Errors
    ///
    /// The connection's, those of the command, `InterruptedException`, and
    /// `IllegalArgumentException` for an unknown command.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_one_connection(
        &self,
        ss: &ServerSocket,
        stop: &AtomicBool,
        is: &BufferedInputStream,
        _socket: &Socket,
        r#in: &mut InputStreamDataInput<BufferedInputStream>,
        out: &mut OutputStreamDataOutput<BufferedOutputStream>,
        bos: &mut BufferedOutputStream,
    ) -> Result<()> {
        use std::io::Write;

        // message("one connection: " + socket);
        'outer: loop {
            loop {
                if is.available()? > 0 {
                    break;
                }
                if stop.load(Ordering::SeqCst) {
                    return Ok(());
                }
                sleep(10)?;
            }

            let cmd = match r#in.read_byte() {
                Ok(cmd) => cmd,
                Err(eofe) if is_eof(&eofe) => break,
                Err(e) => return Err(e),
            };

            match cmd {
                CMD_NEW_NRT_POINT => {
                    let version = r#in.read_v_long()?;
                    let new_primary_gen = r#in.read_v_long()?;
                    set_current_thread_name(&format!("recv-{version}"));
                    self.cur_primary_tcp_port
                        .store(r#in.read_int()?, Ordering::SeqCst);
                    self.message(&format!(
                        "newNRTPoint primaryTCPPort={} version={version} \
                         newPrimaryGen={new_primary_gen}",
                        self.cur_primary_tcp_port()
                    ));
                    self.new_nrt_point(new_primary_gen, version)?;
                }

                simple_primary_node::CMD_GET_SEARCHING_VERSION => {
                    // This is called when primary has crashed and we need to elect a new primary
                    // from all the still running replicas:

                    // Tricky: if a sync is just finishing up, i.e. managed to finish copying all
                    // files just before we crashed primary, and is now
                    // in the process of opening a new reader, we need to wait for it, to be sure we
                    // really pick the most current replica:
                    if self.is_copying() {
                        self.message("top: getSearchingVersion: now wait for finish sync");
                        // TODO: use immediate concurrency instead of polling:
                        while self.is_copying() && !stop.load(Ordering::SeqCst) {
                            sleep(10)?;
                            self.message(&format!(
                                "top: curNRTCopy={}",
                                self.core
                                    .cur_nrt_copy
                                    .get()
                                    .map_or_else(|| "null".to_string(), |job| job.to_java_string())
                            ));
                        }
                        self.message("top: getSearchingVersion: done wait for finish sync");
                    }
                    if !stop.load(Ordering::SeqCst) {
                        out.write_v_long(self.get_current_searching_version()?)?;
                    } else {
                        self.message(
                            "top: getSearchingVersion: stop waiting for finish sync: stop is set",
                        );
                    }
                }

                simple_primary_node::CMD_SEARCH => {
                    set_current_thread_name("search");
                    with_searcher(self, |searcher| {
                        let version = searcher.reader().version()?;
                        let hit_count = searcher
                            .searcher()
                            .count(Arc::new(TermQuery::new(Term::from_text("body", "the"))))?;
                        // node.message("version=" + version + " searcher=" + searcher);
                        out.write_v_long(version)?;
                        out.write_v_int(hit_count)?;
                        Ok(bos.flush()?)
                    })?;
                    continue 'outer;
                }

                simple_primary_node::CMD_SEARCH_ALL => {
                    set_current_thread_name("search all");
                    with_searcher(self, |searcher| {
                        let version = searcher.reader().version()?;
                        let hit_count = searcher
                            .searcher()
                            .count(Arc::new(MatchAllDocsQuery::instance()))?;
                        // node.message("version=" + version + " searcher=" + searcher);
                        out.write_v_long(version)?;
                        out.write_v_int(hit_count)?;
                        Ok(bos.flush()?)
                    })?;
                    continue 'outer;
                }

                simple_primary_node::CMD_MARKER_SEARCH => {
                    set_current_thread_name("msearch");
                    let expected_at_least_count = r#in.read_v_int()?;
                    with_searcher(self, |searcher| {
                        let version = searcher.reader().version()?;
                        let hit_count = searcher.searcher().count(marker_query())?;
                        if hit_count < expected_at_least_count {
                            message_seen_markers(
                                self,
                                searcher,
                                expected_at_least_count,
                                hit_count,
                            )?;
                        }

                        out.write_v_long(version)?;
                        out.write_v_int(hit_count)?;
                        Ok(bos.flush()?)
                    })?;
                    continue 'outer;
                }

                simple_primary_node::CMD_COMMIT => {
                    set_current_thread_name("commit");
                    self.commit()?;
                    out.write_byte(1)?;
                }

                simple_primary_node::CMD_CLOSE => {
                    set_current_thread_name("close");
                    ss.close()?;
                    out.write_byte(1)?;
                    break 'outer;
                }

                CMD_PRE_COPY_MERGE => {
                    set_current_thread_name("merge copy");

                    let new_primary_gen = r#in.read_v_long()?;
                    self.cur_primary_tcp_port
                        .store(r#in.read_v_int()?, Ordering::SeqCst);
                    let files = read_files_meta_data(r#in)?;
                    self.message(&format!(
                        "done reading files to copy files={}",
                        collection_to_string(files.keys())
                    ));
                    let finished = Arc::new(AtomicBool::new(false));
                    self.launch_pre_copy_merge(
                        Arc::clone(&finished),
                        new_primary_gen,
                        Arc::clone(&files),
                    )?;
                    self.message(&format!(
                        "done launching copy job files={}",
                        collection_to_string(files.keys())
                    ));

                    // Silly keep alive mechanism, else if e.g. we (replica node) crash, the primary
                    // won't notice for a very long time:
                    let success = AtomicBool::new(false);
                    try_finally(
                        || {
                            let mut count = 0;
                            loop {
                                if finished.load(Ordering::SeqCst) || stop.load(Ordering::SeqCst) {
                                    break;
                                }
                                sleep(10)?;
                                count += 1;
                                if count == 100 {
                                    // Once per second or so, we send a keep alive
                                    self.message(&format!(
                                        "send merge pre copy keep alive... files={}",
                                        collection_to_string(files.keys())
                                    ));

                                    // To be evil, we sometimes fail to keep-alive, e.g. simulating
                                    // a long GC pausing us:
                                    if self.random()?.next_boolean() {
                                        out.write_byte(0)?;
                                        count = 0;
                                    }
                                }
                            }

                            out.write_byte(1)?;
                            bos.flush()?;
                            success.store(true, Ordering::Relaxed);
                            Ok(())
                        },
                        || {
                            self.message(&format!(
                                "done merge copy files={} success={}",
                                collection_to_string(files.keys()),
                                success.load(Ordering::Relaxed)
                            ));
                            Ok(())
                        },
                    )?;
                }

                _ => {
                    return Err(LuceneError::illegal_argument(format!(
                        "unrecognized cmd={}",
                        cmd as i8
                    )));
                }
            }
            bos.flush()?;

            break;
        }
        Ok(())
    }

    /// `random`, to call a method on it.
    fn random(&self) -> Result<&JdkRandom> {
        self.random.get().ok_or_else(LuceneError::null_pointer)
    }
}

/// Whether `catch (EOFException eofe)` catches `e`.
pub fn is_eof(e: &LuceneError) -> bool {
    is_instance(e, "java.io.EOFException")
}

/// `IndexSearcher searcher = mgr.acquire(); try { body } finally {
/// mgr.release(searcher); }`.
///
/// # Errors
///
/// Those of the body and of the manager.
pub fn with_searcher(
    node: &dyn Node,
    body: impl FnOnce(&ManagedSearcher) -> Result<()>,
) -> Result<()> {
    let searcher = node.node_core().mgr()?.acquire()?;
    try_finally(
        || body(&searcher),
        || node.node_core().mgr()?.release(Arc::clone(&searcher)),
    )
}

/// `new TermQuery(new Term("marker", "marker"))`.
pub fn marker_query() -> Arc<TermQuery> {
    Arc::new(TermQuery::new(Term::from_text("marker", "marker")))
}

/// Prints the markers a search that found too few of them sees: the statements
/// `SimpleReplicaNode.java:290-309` and `SimplePrimaryNode.java:854-872` share.
///
/// # Errors
///
/// Those of the search.
pub fn message_seen_markers(
    node: &dyn Node,
    searcher: &ManagedSearcher,
    expected_at_least_count: i32,
    hit_count: i32,
) -> Result<()> {
    node.message(&format!(
        "marker search: expectedAtLeastCount={expected_at_least_count} but hitCount={hit_count}"
    ));
    let hits = searcher
        .searcher()
        .search(marker_query(), expected_at_least_count)?;
    let stored_fields = searcher.searcher().stored_fields()?;
    let mut seen = Vec::new();
    for hit in &hits.score_docs {
        let doc = stored_fields.document(hit.doc)?;
        let docid = doc.get("docid").ok_or_else(LuceneError::null_pointer)?;
        // `substring(1)`: an identifier of these tests is ASCII and not empty.
        seen.push(parse_int(docid.get(1..).unwrap_or_default())?);
    }
    seen.sort_unstable();
    node.message("saw markers:");
    for marker in seen {
        node.message(&format!("saw m{marker}"));
    }
    Ok(())
}

/// `getDirectory(Random random, int id, Path path, boolean
/// doCheckIndexOnClose)` (`SimpleReplicaNode.java:151`), which does not use
/// `random`.
///
/// # Errors
///
/// The failure to corrupt the unknown files.
pub fn get_directory(
    _random: &dyn Random,
    id: i32,
    path: &Path,
    do_check_index_on_close: bool,
) -> Result<Arc<dyn Directory>> {
    let dir = LuceneTestCase::new_mock_fs_directory(path);

    dir.set_assert_no_unrefenced_files_on_close(true);
    dir.set_check_index_on_close(do_check_index_on_close);

    // Corrupt any index files not referenced by current commit point; this is important (increases
    // test evilness) because we may have done
    // a hard crash of the previous JVM writing to this directory and so MDW's
    // corrupt-unknown-files-on-close never ran:
    node_message_with_id(Some(&*system_out()), id, "top: corrupt unknown files");
    dir.corrupt_unknown_files()?;

    Ok(Arc::new(dir))
}

impl Node for SimpleReplicaNode {
    fn node_core(&self) -> &NodeCore {
        self.core.node()
    }

    fn commit(&self) -> Result<()> {
        replica_node::commit(self)
    }

    fn is_closed(&self) -> bool {
        replica_node::is_closed(self)
    }

    /// `close()` (`SimpleReplicaNode.java:104`).
    fn close(&self) -> Result<()> {
        // Can't be sync'd when calling jobs since it can lead to deadlock:
        self.jobs()?.close()?;
        self.message("top: jobs closed");
        {
            let _merge_copy_jobs = self.core.merge_copy_jobs.synchronized();
            for job in self.core.merge_copy_jobs.with(|jobs| jobs.clone()) {
                self.message(&format!(
                    "top: cancel merge copy job {}",
                    job.to_java_string()
                ));
                job.cancel("jobs closing", None)?;
            }
        }
        replica_node::close(self)
    }
}

impl ReplicaNode for SimpleReplicaNode {
    fn replica_core(&self) -> &ReplicaNodeCore {
        &self.core
    }

    /// `launch(CopyJob job)` (`SimpleReplicaNode.java:99`).
    fn launch(&self, job: Arc<dyn CopyJob>) -> Result<()> {
        self.jobs()?.launch(job)
    }

    /// `newCopyJob(...)` (`SimpleReplicaNode.java:118`).
    fn new_copy_job(
        &self,
        reason: &str,
        files: Option<FileMetaDataMap>,
        _prev_files: Option<FileMetaDataMap>,
        high_priority: bool,
        once_done: Option<Arc<dyn OnceDone>>,
    ) -> Result<Arc<dyn CopyJob>> {
        // Exceptions in here mean something went wrong talking over the socket, which are fine
        // (e.g. primary node crashed):
        let connected = catch_throwable(|| {
            let mut c = Connection::new(self.cur_primary_tcp_port())?;
            c.out.write_byte(simple_primary_node::CMD_FETCH_FILES)?;
            c.out.write_v_int(self.core.node().id)?;
            let copy_state: Option<Arc<CopyState>>;
            let files = match files {
                None => {
                    // No incoming CopyState: ask primary for latest one now
                    c.out.write_byte(1)?;
                    c.flush()?;
                    let pulled = read_copy_state(&mut c.r#in)?;
                    let files = Arc::clone(pulled.files());
                    copy_state = Some(Arc::new(pulled));
                    files
                }
                Some(files) => {
                    c.out.write_byte(0)?;
                    copy_state = None;
                    files
                }
            };
            Ok((c, copy_state, files))
        });
        let (c, copy_state, files) = connected.map_err(|t| {
            NodeCommunicationException::new("exc while reading files to copy", Arc::new(t))
        })?;

        Ok(Arc::new(SimpleCopyJob::new(
            reason,
            c,
            copy_state,
            &self.core.this()?,
            Some(files),
            high_priority,
            once_done,
        )?))
    }

    /// `sendNewReplica()` (`SimpleReplicaNode.java:386`).
    fn send_new_replica(&self) -> Result<()> {
        self.message(&format!(
            "send new_replica to primary tcpPort={}",
            self.cur_primary_tcp_port()
        ));
        let sent = java_lang::catch_throwable(|| {
            Connection::with(self.cur_primary_tcp_port(), |c| {
                c.out.write_byte(simple_primary_node::CMD_NEW_REPLICA)?;
                c.out.write_v_int(self.tcp_port)?;
                c.flush()?;
                Ok(c.s.shutdown_output()?)
            })
        });
        if let Err(t) = sent {
            self.message(&format!(
                "ignoring exc {t} sending new_replica to primary tcpPort={}",
                self.cur_primary_tcp_port()
            ));
        }
        Ok(())
    }

    /// `createTempOutput(String prefix, String suffix, IOContext ioContext)`
    /// (`SimpleReplicaNode.java:399`).
    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        io_context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        let out = replica_node::create_temp_output(self, prefix, suffix, io_context)?;
        let rate_limiter = self
            .fetch_rate_limiter
            .get()
            .ok_or_else(LuceneError::null_pointer)?;
        Ok(Box::new(RateLimitedIndexOutput::new(
            Arc::clone(rate_limiter),
            out,
        )))
    }
}
