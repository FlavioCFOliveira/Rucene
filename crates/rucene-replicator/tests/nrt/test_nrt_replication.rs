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
//! `lucene/replicator/src/test/org/apache/lucene/replicator/nrt/TestNRTReplication.java`.
//!
//! Each test drives one primary and its replicas, which run as child
//! processes, over loopback TCP. How a child is started, and what that
//! changes from Java, is in [`java_process`](super::java_process).

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;

use randomizedtesting::jdk::exception::NULL_POINTER_EXCEPTION;
use randomizedtesting::jdk::reflect::{Class, Constructor, Method};
use randomizedtesting::jdk::thread::Thread;
use randomizedtesting::jdk::{exception, lang, system};
use randomizedtesting::junit::Assert;
use randomizedtesting::SeedUtils;
use rucene::error::{LuceneError, Result};
use rucene::index::index_file_deleter::WRITE_LOCK_NAME;
use rucene::store::java_nio_file::Path;
use rucene::store::{DataInput, DataOutput, Directory, FSDirectory};
use rucene::util::java_fmt::format_fixed;
use rucene::util::nano_time;
use rucene_replicator::jdk::pad_left;
use rucene_replicator::nrt::node;
use rucene_test_framework::util::java_exceptions::{
    expect_throws, java_throwable, rethrow_java, try_with,
};
use rucene_test_framework::util::lucene_test_case::{
    Nightly, SuppressCodecs, SuppressSysoutChecks,
};
use rucene_test_framework::util::{
    LineFileDocs, LuceneTestCase, TestRuleIgnoreTestSuites, TestUtil,
};

use super::connection::Connection;
use super::java_lang::{
    is_interrupted_exception, parse_int, runtime_exception, sleep, throw_runtime_exception,
};
use super::java_process::{java_command, runner_arguments, start_child, ChildCommand};
use super::node_process::NodeProcess;
use super::simple_primary_node;
use super::thread_pumper::{log_time_start_matches, ThreadPumper};
use crate::core_support::random;

/// The instance of `TestNRTReplication`.
#[derive(Default)]
struct TestNRTReplication {
    /// `childTempDir`: cwd where we start each child (server) node.
    child_temp_dir: Option<Path>,
    /// `nodeStartCounter`.
    node_start_counter: AtomicI64,
    /// `nextPrimaryGen`.
    next_primary_gen: i64,
    /// `lastPrimaryGen`.
    last_primary_gen: i64,
    /// `docs`.
    docs: Option<LineFileDocs>,
}

/// A `@Nightly public void name() throws Exception` test method.
fn nightly(name: &str, body: fn(&mut TestNRTReplication) -> Result<()>) -> Method {
    Method::new(name)
        .throws(&["java.lang.Exception"])
        .annotate(Nightly)
        .body(move |inst: &mut TestNRTReplication| body(inst).unwrap_or_else(|e| rethrow_java(e)))
}

/// `TestNRTReplication`.
pub fn class_def() -> Arc<Class> {
    type T = TestNRTReplication;
    Class::builder("org.apache.lucene.replicator.nrt.TestNRTReplication")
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
        .constructor(Constructor::no_args(T::default))
        .method(
            Method::new("setUp")
                .throws(&["java.lang.Exception"])
                .body(|inst: &mut T| inst.set_up().unwrap_or_else(|e| rethrow_java(e))),
        )
        .method(
            Method::new("tearDown")
                .throws(&["java.lang.Exception"])
                .body(T::tear_down),
        )
        .method(nightly(
            "testReplicateDeleteAllDocuments",
            T::test_replicate_delete_all_documents,
        ))
        .method(nightly(
            "testReplicateForceMerge",
            T::test_replicate_force_merge,
        ))
        .method(nightly(
            "testReplicaCrashNoCommit",
            T::test_replica_crash_no_commit,
        ))
        .method(nightly(
            "testReplicaCrashWithCommit",
            T::test_replica_crash_with_commit,
        ))
        .method(nightly(
            "testIndexingWhileReplicaIsDown",
            T::test_indexing_while_replica_is_down,
        ))
        .method(nightly("testCrashPrimary1", T::test_crash_primary1))
        .method(nightly("testCrashPrimary2", T::test_crash_primary2))
        .method(nightly("testCrashPrimary3", T::test_crash_primary3))
        .method(nightly(
            "testCrashPrimaryWhileCopying",
            T::test_crash_primary_while_copying,
        ))
        .method(nightly("testCrashReplica", T::test_crash_replica))
        .method(nightly(
            "testPrimaryCloseWhileCopyingNoWait",
            T::test_primary_close_while_copying_no_wait,
        ))
        .method(nightly(
            "testPrimaryCloseWhileCopyingShortWait",
            T::test_primary_close_while_copying_short_wait,
        ))
        .method(nightly("testFullClusterCrash", T::test_full_cluster_crash))
        .build()
}

/// `new LineFileDocs(random())`.
fn new_line_file_docs() -> Result<LineFileDocs> {
    Ok(LineFileDocs::with_default_file(&*random())?)
}

impl TestNRTReplication {
    /// Launches a child "server" (separate JVM), which is either primary or
    /// replica node.
    ///
    /// Port of `startNode(int primaryTCPPort, int id, Path indexPath, long
    /// forcePrimaryVersion, boolean willCrash)`
    /// (`TestNRTReplication.java:61`).
    fn start_node(
        &mut self,
        primary_tcp_port: i32,
        id: i32,
        index_path: &Path,
        force_primary_version: i64,
        mut will_crash: bool,
    ) -> Result<NodeProcess> {
        let mut cmd = vec![java_command()?];

        let my_primary_gen;
        if primary_tcp_port != -1 {
            // I am a replica
            cmd.push(format!(
                "-Dtests.nrtreplication.primaryTCPPort={primary_tcp_port}"
            ));
            my_primary_gen = self.last_primary_gen;
        } else {
            my_primary_gen = self.next_primary_gen;
            self.next_primary_gen += 1;
            self.last_primary_gen = my_primary_gen;
        }
        cmd.push(format!(
            "-Dtests.nrtreplication.primaryGen={my_primary_gen}"
        ));
        cmd.push("-Dtests.nrtreplication.closeorcrash=false".to_string());

        cmd.push("-Dtests.nrtreplication.node=true".to_string());
        cmd.push(format!("-Dtests.nrtreplication.nodeid={id}"));
        cmd.push(format!(
            "-Dtests.nrtreplication.startNS={}",
            node::GLOBAL_START_NS.load(Ordering::SeqCst)
        ));
        cmd.push(format!("-Dtests.nrtreplication.indexpath={index_path}"));
        cmd.push("-Dtests.nrtreplication.checkonclose=true".to_string());

        if primary_tcp_port == -1 {
            // We are the primary node
            cmd.push("-Dtests.nrtreplication.isPrimary=true".to_string());
            cmd.push(format!(
                "-Dtests.nrtreplication.forcePrimaryVersion={force_primary_version}"
            ));
        }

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
        let child_temp_dir = self
            .child_temp_dir
            .as_ref()
            .ok_or_else(LuceneError::null_pointer)?;
        cmd.push(format!(
            "-Djava.io.tmpdir={}",
            child_temp_dir.to_file().display()
        ));

        cmd.extend(runner_arguments());

        message(&format!("child process command: [{}]", cmd.join(", ")));
        // Important, so that the scary looking hs_err_<pid>.log appear under our test temp dir:
        // the child runs in `childTempDir`.
        let (p, mut r) = start_child(&ChildCommand::new(&cmd, child_temp_dir)?)?;

        let mut tcp_port = -1;
        let mut init_commit_version = -1i64;
        let mut init_infos_version = -1i64;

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
                message(&format!("top: now fail test replica R{id} failed to start"));
                return Err(runtime_exception(format!("replica R{id} failed to start")));
            };

            if log_time_start_matches(&l) {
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
            } else if l.contains("will crash after") {
                will_crash = true;
            } else if l.starts_with("NODE STARTED") {
                break;
            }
            // Java ends with an empty branch for a line that contains "replica cannot start:
            // existing segments file=".
        }

        let final_will_crash = will_crash;

        // Baby sits the child process, pulling its stdout and printing to our stdout:
        let node_closing = Arc::new(AtomicBool::new(false));
        let process = Arc::clone(&p);
        let pumper = ThreadPumper::start(
            move || {
                let p = process;
                message(&format!("now wait for process {p}"));
                if let Err(t) = p.wait_for() {
                    throw_runtime_exception(java_throwable(&t));
                }

                message(&format!("done wait for process {p}"));
                let exit_value = p.exit_value();
                message(&format!(
                    "exit value={exit_value} willCrash={final_will_crash}"
                ));
                if exit_value != 0 && !final_will_crash {
                    // should fail test
                    exception::runtime(format!(
                        "node {id} process had unexpected non-zero exit status={exit_value}"
                    ));
                }
            },
            r,
            system::out(),
            None,
            Arc::clone(&node_closing),
        );
        pumper.set_name(format!("pump{id}"));

        message(&format!(
            "top: node={id} started at tcpPort={tcp_port} \
             initCommitVersion={init_commit_version} initInfosVersion={init_infos_version}"
        ));
        Ok(NodeProcess::new(
            p,
            id,
            tcp_port,
            pumper,
            primary_tcp_port == -1,
            init_commit_version,
            init_infos_version,
            node_closing,
            None,
        ))
    }

    /// `setUp()` (`TestNRTReplication.java:216`).
    fn set_up(&mut self) -> Result<()> {
        LuceneTestCase::super_set_up();
        node::GLOBAL_START_NS.store(nano_time(), Ordering::SeqCst);
        self.child_temp_dir = Some(LuceneTestCase::create_temp_dir_prefix("child"));
        self.docs = Some(new_line_file_docs()?);
        Ok(())
    }

    /// `tearDown()` (`TestNRTReplication.java:224`).
    fn tear_down(&mut self) {
        LuceneTestCase::super_tear_down();
        match &self.docs {
            Some(docs) => docs.close(),
            None => exception::throw_without_message(NULL_POINTER_EXCEPTION),
        }
    }

    /// Port of `TestNRTReplication.testReplicateDeleteAllDocuments`.
    fn test_replicate_delete_all_documents(&mut self) -> Result<()> {
        let primary_path = LuceneTestCase::create_temp_dir_prefix("primary");
        let primary = self.start_node(-1, 0, &primary_path, -1, false)?;

        let replica_path = LuceneTestCase::create_temp_dir_prefix("replica");
        let replica = self.start_node(primary.tcp_port, 1, &replica_path, -1, false)?;

        // Tell primary current replicas:
        send_replicas_to_primary(&primary, &[&replica])?;

        // Index 10 docs into primary:
        let docs = new_line_file_docs()?;
        let mut primary_c = Connection::new(primary.tcp_port)?;
        primary_c
            .out
            .write_byte(simple_primary_node::CMD_INDEXING)?;
        add_docs(&primary, &mut primary_c, &docs, 10)?;

        // Nothing in replica index yet
        assert_version_and_hits(&replica, 0, 0)?;

        // Refresh primary, which also pushes to replica:
        let primary_version1 = primary.flush(0)?;
        Assert::assert_true(primary_version1 > 0);

        // Wait for replica to show the change
        wait_for_version_and_hits(&replica, primary_version1, 10)?;

        // Delete all docs from primary
        if random().next_boolean() {
            // Inefficiently:
            for id in 0..10 {
                primary.delete_document(&mut primary_c, &id.to_string())?;
            }
        } else {
            // Efficiently:
            primary.delete_all_documents(&mut primary_c)?;
        }

        // Replica still shows 10 docs:
        assert_version_and_hits(&replica, primary_version1, 10)?;

        // Refresh primary, which also pushes to replica:
        let primary_version2 = primary.flush(0)?;
        Assert::assert_true(primary_version2 > primary_version1);

        // Wait for replica to show the change
        wait_for_version_and_hits(&replica, primary_version2, 0)?;

        // Index 10 docs again:
        add_docs(&primary, &mut primary_c, &docs, 10)?;

        // Refresh primary, which also pushes to replica:
        let primary_version3 = primary.flush(0)?;
        Assert::assert_true(primary_version3 > primary_version2);

        // Wait for replica to show the change
        wait_for_version_and_hits(&replica, primary_version3, 10)?;

        primary_c.close()?;
        docs.close();
        replica.close()?;
        primary.close()
    }

    /// Port of `TestNRTReplication.testReplicateForceMerge`.
    fn test_replicate_force_merge(&mut self) -> Result<()> {
        let primary_path = LuceneTestCase::create_temp_dir_prefix("primary");
        let primary = self.start_node(-1, 0, &primary_path, -1, false)?;

        let replica_path = LuceneTestCase::create_temp_dir_prefix("replica");
        let replica = self.start_node(primary.tcp_port, 1, &replica_path, -1, false)?;

        send_replicas_to_primary(&primary, &[&replica])?;

        // Index 10 docs into primary:
        let docs = new_line_file_docs()?;
        let mut primary_c = Connection::new(primary.tcp_port)?;
        primary_c
            .out
            .write_byte(simple_primary_node::CMD_INDEXING)?;
        add_docs(&primary, &mut primary_c, &docs, 10)?;

        // Refresh primary, which also pushes to replica:
        let primary_version1 = primary.flush(0)?;
        Assert::assert_true(primary_version1 > 0);

        // Index 10 more docs into primary:
        add_docs(&primary, &mut primary_c, &docs, 10)?;

        // Refresh primary, which also pushes to replica:
        let primary_version2 = primary.flush(0)?;
        Assert::assert_true(primary_version2 > primary_version1);

        primary.force_merge(&mut primary_c)?;

        // Refresh primary, which also pushes to replica:
        let primary_version3 = primary.flush(0)?;
        Assert::assert_true(primary_version3 > primary_version2);

        // Wait for replica to show the change
        wait_for_version_and_hits(&replica, primary_version3, 20)?;

        primary_c.close()?;
        docs.close();
        replica.close()?;
        primary.close()
    }

    /// Start up, index 10 docs, replicate, but crash and restart the replica
    /// without committing it.
    ///
    /// Port of `TestNRTReplication.testReplicaCrashNoCommit`.
    fn test_replica_crash_no_commit(&mut self) -> Result<()> {
        let primary_path = LuceneTestCase::create_temp_dir_prefix("primary");
        let primary = self.start_node(-1, 0, &primary_path, -1, false)?;

        let replica_path = LuceneTestCase::create_temp_dir_prefix("replica");
        let replica = self.start_node(primary.tcp_port, 1, &replica_path, -1, true)?;

        send_replicas_to_primary(&primary, &[&replica])?;

        // Index 10 docs into primary:
        let docs = new_line_file_docs()?;
        index_docs(&primary, &docs, 10)?;

        // Refresh primary, which also pushes to replica:
        let primary_version1 = primary.flush(0)?;
        Assert::assert_true(primary_version1 > 0);

        // Wait for replica to sync up:
        wait_for_version_and_hits(&replica, primary_version1, 10)?;

        // Crash replica:
        replica.crash()?;

        // Restart replica:
        let replica = self.start_node(primary.tcp_port, 1, &replica_path, -1, false)?;

        // On startup the replica searches the last commit (empty here):
        assert_version_and_hits(&replica, 0, 0)?;

        // Ask replica to sync:
        replica.new_nrt_point(primary_version1, 0, primary.tcp_port)?;
        wait_for_version_and_hits(&replica, primary_version1, 10)?;
        docs.close();
        replica.close()?;
        primary.close()
    }

    /// Start up, index 10 docs, replicate, commit, crash and restart the
    /// replica.
    ///
    /// Port of `TestNRTReplication.testReplicaCrashWithCommit`.
    fn test_replica_crash_with_commit(&mut self) -> Result<()> {
        let primary_path = LuceneTestCase::create_temp_dir_prefix("primary");
        let primary = self.start_node(-1, 0, &primary_path, -1, false)?;

        let replica_path = LuceneTestCase::create_temp_dir_prefix("replica");
        let replica = self.start_node(primary.tcp_port, 1, &replica_path, -1, true)?;

        send_replicas_to_primary(&primary, &[&replica])?;

        // Index 10 docs into primary:
        let docs = new_line_file_docs()?;
        index_docs(&primary, &docs, 10)?;

        // Refresh primary, which also pushes to replica:
        let primary_version1 = primary.flush(0)?;
        Assert::assert_true(primary_version1 > 0);

        // Wait for replica to sync up:
        wait_for_version_and_hits(&replica, primary_version1, 10)?;

        // Commit and crash replica:
        replica.commit()?;
        replica.crash()?;

        // Restart replica:
        let replica = self.start_node(primary.tcp_port, 1, &replica_path, -1, false)?;

        // On startup the replica searches the last commit:
        assert_version_and_hits(&replica, primary_version1, 10)?;
        docs.close();
        replica.close()?;
        primary.close()
    }

    /// Start up, index 10 docs, replicate, commit, crash, index more docs,
    /// replicate, then restart the replica.
    ///
    /// Port of `TestNRTReplication.testIndexingWhileReplicaIsDown`.
    fn test_indexing_while_replica_is_down(&mut self) -> Result<()> {
        let primary_path = LuceneTestCase::create_temp_dir_prefix("primary");
        let primary = self.start_node(-1, 0, &primary_path, -1, false)?;

        let replica_path = LuceneTestCase::create_temp_dir_prefix("replica");
        let replica = self.start_node(primary.tcp_port, 1, &replica_path, -1, true)?;

        send_replicas_to_primary(&primary, &[&replica])?;

        // Index 10 docs into primary:
        let docs = new_line_file_docs()?;
        index_docs(&primary, &docs, 10)?;

        // Refresh primary, which also pushes to replica:
        let primary_version1 = primary.flush(0)?;
        Assert::assert_true(primary_version1 > 0);

        // Wait for replica to sync up:
        wait_for_version_and_hits(&replica, primary_version1, 10)?;

        // Commit and crash replica:
        replica.commit()?;
        replica.crash()?;

        send_replicas_to_primary(&primary, &[])?;

        // Index 10 more docs, while replica is down
        index_docs(&primary, &docs, 10)?;

        // And flush:
        let primary_version2 = primary.flush(0)?;
        Assert::assert_true(primary_version2 > primary_version1);

        // Now restart replica:
        let replica = self.start_node(primary.tcp_port, 1, &replica_path, -1, false)?;

        send_replicas_to_primary(&primary, &[&replica])?;

        // On startup the replica still searches its last commit:
        assert_version_and_hits(&replica, primary_version1, 10)?;

        // Now ask replica to sync:
        replica.new_nrt_point(primary_version2, 0, primary.tcp_port)?;

        wait_for_version_and_hits(&replica, primary_version2, 20)?;
        docs.close();
        replica.close()?;
        primary.close()
    }

    /// Crash primary and promote a replica.
    ///
    /// Port of `TestNRTReplication.testCrashPrimary1`.
    fn test_crash_primary1(&mut self) -> Result<()> {
        let path1 = LuceneTestCase::create_temp_dir_prefix("1");
        let primary = self.start_node(-1, 0, &path1, -1, true)?;

        let path2 = LuceneTestCase::create_temp_dir_prefix("2");
        let replica = self.start_node(primary.tcp_port, 1, &path2, -1, true)?;

        send_replicas_to_primary(&primary, &[&replica])?;

        // Index 10 docs into primary:
        let docs = new_line_file_docs()?;
        index_docs(&primary, &docs, 10)?;

        // Refresh primary, which also pushes to replica:
        let primary_version1 = primary.flush(0)?;
        Assert::assert_true(primary_version1 > 0);

        // Wait for replica to sync up:
        wait_for_version_and_hits(&replica, primary_version1, 10)?;

        docs.close();

        // Crash primary:
        primary.crash()?;

        // Promote replica:
        replica.commit()?;
        replica.close()?;

        let primary = self.start_node(-1, 1, &path2, -1, false)?;

        // Should still see 10 docs:
        assert_version_and_hits(&primary, primary_version1, 10)?;

        primary.close()
    }

    /// Crash primary and then restart it.
    ///
    /// Port of `TestNRTReplication.testCrashPrimary2`.
    fn test_crash_primary2(&mut self) -> Result<()> {
        let path1 = LuceneTestCase::create_temp_dir_prefix("1");
        let primary = self.start_node(-1, 0, &path1, -1, true)?;

        let path2 = LuceneTestCase::create_temp_dir_prefix("2");
        let replica = self.start_node(primary.tcp_port, 1, &path2, -1, true)?;

        send_replicas_to_primary(&primary, &[&replica])?;

        // Index 10 docs into primary:
        let docs = new_line_file_docs()?;
        index_docs(&primary, &docs, 10)?;

        // Refresh primary, which also pushes to replica:
        let primary_version1 = primary.flush(0)?;
        Assert::assert_true(primary_version1 > 0);

        // Wait for replica to sync up:
        wait_for_version_and_hits(&replica, primary_version1, 10)?;

        primary.commit()?;

        // Index 10 docs, but crash before replicating or committing:
        index_docs(&primary, &docs, 10)?;

        // Crash primary:
        primary.crash()?;

        // Restart it:
        let primary = self.start_node(-1, 0, &path1, -1, true)?;

        send_replicas_to_primary(&primary, &[&replica])?;

        // Index 10 more docs
        index_docs(&primary, &docs, 10)?;

        let primary_version2 = primary.flush(0)?;
        Assert::assert_true(primary_version2 > primary_version1);

        // Wait for replica to sync up:
        wait_for_version_and_hits(&replica, primary_version2, 20)?;

        docs.close();
        primary.close()?;
        replica.close()
    }

    /// Crash primary and then restart it, while a replica node is down, then
    /// bring replica node back up and make sure it properly "unforks" itself.
    ///
    /// Port of `TestNRTReplication.testCrashPrimary3`, which indexes the
    /// documents of the field `docs`.
    fn test_crash_primary3(&mut self) -> Result<()> {
        let path1 = LuceneTestCase::create_temp_dir_prefix("1");
        let primary = self.start_node(-1, 0, &path1, -1, true)?;

        let path2 = LuceneTestCase::create_temp_dir_prefix("2");
        let replica = self.start_node(primary.tcp_port, 1, &path2, -1, true)?;

        send_replicas_to_primary(&primary, &[&replica])?;

        // Index 10 docs into primary:
        index_docs(&primary, self.docs()?, 10)?;

        // Refresh primary, which also pushes to replica:
        let primary_version1 = primary.flush(0)?;
        Assert::assert_true(primary_version1 > 0);

        // Wait for replica to sync up:
        wait_for_version_and_hits(&replica, primary_version1, 10)?;

        replica.commit()?;

        replica.close()?;
        primary.crash()?;

        // At this point replica is "in the future": it has 10 docs committed, but the primary
        // crashed before committing, so it has 0 docs

        // Restart primary:
        let primary = self.start_node(-1, 0, &path1, -1, true)?;

        // Index 20 docs into primary:
        index_docs(&primary, self.docs()?, 20)?;

        // Flush primary, but there are no replicas to sync to:
        let primary_version2 = primary.flush(0)?;

        // Now restart replica, which on init should detect on a "lost branch" because its 10 docs
        // that were committed came from a different
        // primary node:
        let replica = self.start_node(primary.tcp_port, 1, &path2, -1, true)?;

        assert_version_and_hits(&replica, primary_version2, 20)?;

        primary.close()?;
        replica.close()
    }

    /// The field `docs`.
    fn docs(&self) -> Result<&LineFileDocs> {
        self.docs.as_ref().ok_or_else(LuceneError::null_pointer)
    }

    /// Port of `TestNRTReplication.testCrashPrimaryWhileCopying`.
    fn test_crash_primary_while_copying(&mut self) -> Result<()> {
        let path1 = LuceneTestCase::create_temp_dir_prefix("1");
        let primary = self.start_node(-1, 0, &path1, -1, true)?;

        let path2 = LuceneTestCase::create_temp_dir_prefix("2");
        let replica = self.start_node(primary.tcp_port, 1, &path2, -1, true)?;

        send_replicas_to_primary(&primary, &[&replica])?;

        // Index 100 docs into primary:
        let docs = new_line_file_docs()?;
        index_docs(&primary, &docs, 100)?;

        // Refresh primary, which also pushes (async) to replica:
        let primary_version1 = primary.flush(0)?;
        Assert::assert_true(primary_version1 > 0);

        sleep(i64::from(TestUtil::next_int(&*random(), 1, 30)))?;

        // Crash primary, likely/hopefully while replica is still copying
        primary.crash()?;

        // Could see either 100 docs (replica finished before crash) or 0 docs:
        Connection::with(replica.tcp_port, |c| {
            c.out.write_byte(simple_primary_node::CMD_SEARCH_ALL)?;
            c.flush()?;
            let version = c.r#in.read_v_long()?;
            let hit_count = c.r#in.read_v_int()?;
            if version == 0 {
                Assert::assert_equals(0, hit_count);
            } else {
                Assert::assert_equals(primary_version1, version);
                Assert::assert_equals(100, hit_count);
            }
            Ok(())
        })?;
        docs.close();
        primary.close()?;
        replica.close()
    }

    /// Port of `TestNRTReplication.testCrashReplica`.
    fn test_crash_replica(&mut self) -> Result<()> {
        let path1 = LuceneTestCase::create_temp_dir_prefix("1");
        let primary = self.start_node(-1, 0, &path1, -1, true)?;

        let path2 = LuceneTestCase::create_temp_dir_prefix("2");
        let replica = self.start_node(primary.tcp_port, 1, &path2, -1, true)?;

        assert_write_lock_held(&path2)?;

        send_replicas_to_primary(&primary, &[&replica])?;

        // Index 10 docs into primary:
        let docs = new_line_file_docs()?;
        index_docs(&primary, &docs, 10)?;

        // Refresh primary, which also pushes to replica:
        let primary_version1 = primary.flush(0)?;
        Assert::assert_true(primary_version1 > 0);

        // Wait for replica to sync up:
        wait_for_version_and_hits(&replica, primary_version1, 10)?;

        // Crash replica
        replica.crash()?;

        send_replicas_to_primary(&primary, &[])?;

        // Lots of new flushes while replica is down:
        let mut primary_version2 = 0;
        for _ in 0..10 {
            // Index 10 docs into primary:
            index_docs(&primary, &docs, 10)?;
            primary_version2 = primary.flush(0)?;
        }

        // Start up replica again:
        let replica = self.start_node(primary.tcp_port, 1, &path2, -1, true)?;

        send_replicas_to_primary(&primary, &[&replica])?;

        // Now ask replica to sync:
        replica.new_nrt_point(primary_version2, 0, primary.tcp_port)?;

        // Make sure it sees all docs that were indexed while it was down:
        assert_version_and_hits(&primary, primary_version2, 110)?;

        docs.close();
        replica.close()?;
        primary.close()
    }

    /// Port of `TestNRTReplication.testPrimaryCloseWhileCopyingNoWait`.
    fn test_primary_close_while_copying_no_wait(&mut self) -> Result<()> {
        let path1 = LuceneTestCase::create_temp_dir_prefix("A");
        let primary = self.start_node(-1, 0, &path1, -1, true)?;

        let path2 = LuceneTestCase::create_temp_dir_prefix("B");
        let replica = self.start_node(primary.tcp_port, 1, &path2, -1, true)?;

        assert_write_lock_held(&path2)?;

        send_replicas_to_primary(&primary, &[&replica])?;

        let docs = new_line_file_docs()?;
        index_docs(&primary, &docs, 1)?;

        // Refresh primary, which also pushes to replica:
        let primary_version1 = primary.flush(0)?;
        Assert::assert_true(primary_version1 > 0);

        // Wait for replica to sync up:
        wait_for_version_and_hits(&replica, primary_version1, 1)?;

        primary.set_remote_close_timeout_ms(0)?;
        primary.leak_copy_state()?;
        primary.close()?;
        replica.close()
    }

    /// Port of `TestNRTReplication.testPrimaryCloseWhileCopyingShortWait`.
    fn test_primary_close_while_copying_short_wait(&mut self) -> Result<()> {
        let path1 = LuceneTestCase::create_temp_dir_prefix("A");
        let primary = self.start_node(-1, 0, &path1, -1, true)?;

        let path2 = LuceneTestCase::create_temp_dir_prefix("B");
        let replica = self.start_node(primary.tcp_port, 1, &path2, -1, true)?;

        assert_write_lock_held(&path2)?;

        send_replicas_to_primary(&primary, &[&replica])?;

        let docs = new_line_file_docs()?;
        index_docs(&primary, &docs, 1)?;

        // Refresh primary, which also pushes to replica:
        let primary_version1 = primary.flush(0)?;
        Assert::assert_true(primary_version1 > 0);

        // Wait for replica to sync up:
        wait_for_version_and_hits(&replica, primary_version1, 1)?;

        primary.set_remote_close_timeout_ms(1000)?;
        primary.leak_copy_state()?;
        primary.close()?;
        replica.close()
    }

    /// Port of `TestNRTReplication.testFullClusterCrash`.
    fn test_full_cluster_crash(&mut self) -> Result<()> {
        let path1 = LuceneTestCase::create_temp_dir_prefix("1");
        let primary = self.start_node(-1, 0, &path1, -1, true)?;

        let path2 = LuceneTestCase::create_temp_dir_prefix("2");
        let replica1 = self.start_node(primary.tcp_port, 1, &path2, -1, true)?;

        let path3 = LuceneTestCase::create_temp_dir_prefix("3");
        let replica2 = self.start_node(primary.tcp_port, 2, &path3, -1, true)?;

        send_replicas_to_primary(&primary, &[&replica1, &replica2])?;

        // Index 50 docs into primary:
        let docs = new_line_file_docs()?;
        let mut primary_version1 = 0;
        for _ in 0..5 {
            index_docs(&primary, &docs, 10)?;

            // Refresh primary, which also pushes to replicas:
            primary_version1 = primary.flush(0)?;
            Assert::assert_true(primary_version1 > 0);
        }

        // Wait for replicas to sync up:
        wait_for_version_and_hits(&replica1, primary_version1, 50)?;
        wait_for_version_and_hits(&replica2, primary_version1, 50)?;

        primary.commit()?;
        replica1.commit()?;
        replica2.commit()?;

        // Index 10 more docs, but don't sync to replicas:
        index_docs(&primary, &docs, 10)?;

        // Full cluster crash
        primary.crash()?;
        replica1.crash()?;
        replica2.crash()?;

        // Full cluster restart
        let primary = self.start_node(-1, 0, &path1, -1, true)?;
        let replica1 = self.start_node(primary.tcp_port, 1, &path2, -1, true)?;
        let replica2 = self.start_node(primary.tcp_port, 2, &path3, -1, true)?;

        // Only 50 because we didn't commit primary before the crash:

        // It's -1 because it's unpredictable how IW changes segments version on init:
        assert_version_and_hits(&primary, -1, 50)?;
        assert_version_and_hits(&replica1, primary.init_infos_version, 50)?;
        assert_version_and_hits(&replica2, primary.init_infos_version, 50)?;

        docs.close();
        primary.close()?;
        replica1.close()?;
        replica2.close()
    }
}

/// The loop every test repeats: `count` times `Document doc = docs.nextDoc();
/// primary.addOrUpdateDocument(c, doc, false);`.
fn add_docs(
    primary: &NodeProcess,
    c: &mut Connection,
    docs: &LineFileDocs,
    count: usize,
) -> Result<()> {
    for _ in 0..count {
        let doc = docs.next_doc()?;
        primary.add_or_update_document(c, &doc.borrow(), false)?;
    }
    Ok(())
}

/// The block every test repeats: over a new connection, `CMD_INDEXING`, then
/// [`add_docs`].
fn index_docs(primary: &NodeProcess, docs: &LineFileDocs, count: usize) -> Result<()> {
    Connection::with(primary.tcp_port, |c| {
        c.out.write_byte(simple_primary_node::CMD_INDEXING)?;
        add_docs(primary, c, docs, count)
    })
}

/// `assertWriteLockHeld(Path path)` (`TestNRTReplication.java:730`).
fn assert_write_lock_held(path: &Path) -> Result<()> {
    try_with(
        FSDirectory::open(path)?,
        |dir| dir.close(),
        |dir| {
            expect_throws("org.apache.lucene.store.LockObtainFailedException", || {
                dir.obtain_lock(WRITE_LOCK_NAME)
            });
            Ok(())
        },
    )
}

/// Tell primary current replicas.
///
/// Port of `sendReplicasToPrimary(NodeProcess primary, NodeProcess...
/// replicas)` (`TestNRTReplication.java:938`).
pub fn send_replicas_to_primary(primary: &NodeProcess, replicas: &[&NodeProcess]) -> Result<()> {
    Connection::with(primary.tcp_port, |c| {
        c.out.write_byte(simple_primary_node::CMD_SET_REPLICAS)?;
        c.out.write_v_int(replicas.len() as i32)?;
        for replica in replicas {
            c.out.write_v_int(replica.id)?;
            c.out.write_v_int(replica.tcp_port)?;
        }
        c.flush()?;
        c.r#in.read_byte()?;
        Ok(())
    })
}

/// Verifies this node is currently searching the specified version with the
/// specified total hit count, or that it eventually does when keepTrying is
/// true.
///
/// Port of `assertVersionAndHits(NodeProcess node, long expectedVersion, int
/// expectedHitCount)` (`TestNRTReplication.java:956`).
fn assert_version_and_hits(
    node: &NodeProcess,
    expected_version: i64,
    expected_hit_count: i32,
) -> Result<()> {
    Connection::with(node.tcp_port, |c| {
        c.out.write_byte(simple_primary_node::CMD_SEARCH_ALL)?;
        c.flush()?;
        let version = c.r#in.read_v_long()?;
        let hit_count = c.r#in.read_v_int()?;
        if expected_version != -1 {
            Assert::assert_equals_msg(
                Some(&format!(
                    "wrong searcher version, with hitCount={hit_count}"
                )),
                expected_version,
                version,
            );
        }
        Assert::assert_equals(expected_hit_count, hit_count);
        Ok(())
    })
}

/// `waitForVersionAndHits(NodeProcess node, long expectedVersion, int
/// expectedHitCount)` (`TestNRTReplication.java:970`).
fn wait_for_version_and_hits(
    node: &NodeProcess,
    expected_version: i64,
    expected_hit_count: i32,
) -> Result<()> {
    Connection::with(node.tcp_port, |c| {
        loop {
            c.out.write_byte(simple_primary_node::CMD_SEARCH_ALL)?;
            c.flush()?;
            let version = c.r#in.read_v_long()?;
            let hit_count = c.r#in.read_v_int()?;

            if version == expected_version {
                Assert::assert_equals(expected_hit_count, hit_count);
                break;
            }

            Assert::assert_true(version < expected_version);
            sleep(10)?;
        }
        Ok(())
    })
}

/// `message(String message)` (`TestNRTReplication.java:991`).
fn message(message: &str) {
    let now = nano_time();
    system::out_print(&format!(
        "{}s       :     parent [{}] {message}\n",
        pad_left(
            &format_fixed(
                (now - node::GLOBAL_START_NS.load(Ordering::SeqCst)) as f64 / 1_000_000_000.0,
                3
            ),
            5
        ),
        pad_left(&Thread::current().name(), 11),
    ));
}
