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
//! `lucene/replicator/src/test/org/apache/lucene/replicator/nrt/NodeProcess.java`.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};

use randomizedtesting::jdk::exception::{java_assert, java_assert_no_message};
use randomizedtesting::jdk::system;
use randomizedtesting::jdk::thread::Thread;
use rucene::document::Document;
use rucene::error::{LuceneError, Result};
use rucene::store::{DataInput, DataOutput};

use super::connection::Connection;
use super::java_lang::{
    catch_throwable, is_interrupted_exception, print_stack_trace, runtime_exception, JoinableThread,
};
use super::java_process::Process;
use super::{simple_primary_node, simple_replica_node};

/// Parent JVM hold this "wrapper" to refer to each child JVM. This is roughly
/// equivalent e.g. to a client-side "sugar" API.
///
/// Port of `NodeProcess` (`NodeProcess.java:31-290`).
pub struct NodeProcess {
    /// `p`.
    p: Arc<Process>,

    /// `tcpPort`: port sub-process is listening on.
    pub tcp_port: i32,

    /// `id`.
    pub id: i32,

    /// `pumper`.
    pumper: JoinableThread,

    /// `lock`: acquired when searching or indexing wants to use this node. No
    /// thread takes it twice, so a plain mutex stands for the
    /// `ReentrantLock`.
    lock: Mutex<()>,

    /// `isPrimary`.
    pub is_primary: bool,

    /// `initCommitVersion`: version in the commit point we opened on init.
    pub init_commit_version: i64,

    /// `initInfosVersion`: `SegmentInfos.version`, which can be higher than
    /// the `initCommitVersion`.
    pub init_infos_version: i64,

    /// `subprocessKiller`.
    subprocess_killer: Option<JoinableThread>,

    /// `isOpen`.
    pub is_open: AtomicBool,

    /// `nodeIsClosing`.
    pub node_is_closing: Arc<AtomicBool>,

    /// The object's monitor, which the `synchronized` methods hold.
    monitor: Mutex<()>,
}

impl NodeProcess {
    /// `NodeProcess(Process, int id, int tcpPort, Thread pumper, boolean
    /// isPrimary, long initCommitVersion, long initInfosVersion,
    /// AtomicBoolean nodeIsClosing, Optional<Thread> subprocessKiller)`
    /// (`NodeProcess.java:58`).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        p: Arc<Process>,
        id: i32,
        tcp_port: i32,
        pumper: JoinableThread,
        is_primary: bool,
        init_commit_version: i64,
        init_infos_version: i64,
        node_is_closing: Arc<AtomicBool>,
        subprocess_killer: Option<JoinableThread>,
    ) -> NodeProcess {
        java_assert(init_infos_version >= init_commit_version, || {
            format!("initInfosVersion={init_infos_version} initCommitVersion={init_commit_version}")
        });
        NodeProcess {
            p,
            tcp_port,
            id,
            pumper,
            lock: Mutex::new(()),
            is_primary,
            init_commit_version,
            init_infos_version,
            subprocess_killer,
            is_open: AtomicBool::new(true),
            node_is_closing,
            monitor: Mutex::new(()),
        }
    }

    fn synchronized(&self) -> MutexGuard<'_, ()> {
        self.monitor.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `lock.tryLock()`: dropping the guard is `lock.unlock()`.
    pub fn try_lock(&self) -> Option<MutexGuard<'_, ()>> {
        match self.lock.try_lock() {
            Ok(guard) => Some(guard),
            Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    /// `catch (InterruptedException ie) { Thread.currentThread().interrupt();
    /// throw new RuntimeException(ie); }`.
    fn rethrow_interrupted(waited: Result<()>) -> Result<()> {
        waited.map_err(|e| {
            if is_interrupted_exception(&e) {
                Thread::current().interrupt();
                LuceneError::runtime_exception(e)
            } else {
                e
            }
        })
    }

    /// `crash()` (`NodeProcess.java:91`).
    ///
    /// # Errors
    ///
    /// `RuntimeException` when the calling thread is interrupted.
    pub fn crash(&self) -> Result<()> {
        let _monitor = self.synchronized();
        if self.is_open.load(Ordering::SeqCst) {
            self.is_open.store(false, Ordering::SeqCst);
            self.p.destroy();
            Self::rethrow_interrupted((|| {
                self.p.wait_for()?;
                self.pumper.join()
            })())?;
        }
        Ok(())
    }

    /// `commit()` (`NodeProcess.java:105`).
    ///
    /// # Errors
    ///
    /// The connection's, and `RuntimeException` (`commit failed`).
    pub fn commit(&self) -> Result<bool> {
        Connection::with(self.tcp_port, |c| {
            c.out.write_byte(simple_primary_node::CMD_COMMIT)?;
            c.flush()?;
            c.s.shutdown_output()?;
            if c.r#in.read_byte()? != 1 {
                return Err(runtime_exception("commit failed"));
            }
            Ok(true)
        })
    }

    /// `commitAsync()` (`NodeProcess.java:117`).
    ///
    /// # Errors
    ///
    /// The connection's.
    pub fn commit_async(&self) -> Result<()> {
        Connection::with(self.tcp_port, |c| {
            c.out.write_byte(simple_primary_node::CMD_COMMIT)?;
            c.flush()
        })
    }

    /// `getSearchingVersion()` (`NodeProcess.java:124`).
    ///
    /// # Errors
    ///
    /// The connection's.
    pub fn get_searching_version(&self) -> Result<i64> {
        Connection::with(self.tcp_port, |c| {
            c.out
                .write_byte(simple_primary_node::CMD_GET_SEARCHING_VERSION)?;
            c.flush()?;
            c.s.shutdown_output()?;
            c.r#in.read_v_long()
        })
    }

    /// Ask the primary node process to flush. We send it all currently up
    /// replicas so it can notify them about the new NRT point. Returns the
    /// newly flushed version, or a negative (current) version if there were no
    /// changes.
    ///
    /// Port of `flush(int atLeastMarkerCount)` (`NodeProcess.java:138`).
    ///
    /// # Errors
    ///
    /// The connection's.
    pub fn flush(&self, at_least_marker_count: i32) -> Result<i64> {
        let _monitor = self.synchronized();
        java_assert_no_message(self.is_primary);
        Connection::with(self.tcp_port, |c| {
            c.out.write_byte(simple_primary_node::CMD_FLUSH)?;
            c.out.write_v_int(at_least_marker_count)?;
            c.flush()?;
            c.s.shutdown_output()?;
            c.r#in.read_long()
        })
    }

    /// `close()` (`NodeProcess.java:149`).
    ///
    /// # Errors
    ///
    /// Those of [`shutdown`](Self::shutdown).
    pub fn close(&self) -> Result<()> {
        self.shutdown().map(|_| ())
    }

    /// `shutdown()` (`NodeProcess.java:154`).
    ///
    /// # Errors
    ///
    /// `RuntimeException` when the calling thread is interrupted.
    pub fn shutdown(&self) -> Result<bool> {
        let _monitor = self.synchronized();
        let _lock = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        if self.is_open.load(Ordering::SeqCst) {
            // Ask the child process to shutdown gracefully:
            self.is_open.store(false, Ordering::SeqCst);
            let asked = catch_throwable(|| {
                Connection::with(self.tcp_port, |c| {
                    c.out.write_byte(simple_primary_node::CMD_CLOSE)?;
                    c.flush()?;
                    if c.r#in.read_byte()? != 1 {
                        return Err(runtime_exception("shutdown failed"));
                    }
                    Ok(())
                })
            });
            if let Err(t) = asked {
                system::out_println("top: shutdown failed; ignoring");
                print_stack_trace(&t);
            }
            Self::rethrow_interrupted((|| {
                if let Some(t) = &self.subprocess_killer {
                    t.interrupt();
                    t.join()?;
                }
                self.p.wait_for()?;
                self.pumper.join()
            })())?;
        }

        Ok(true)
    }

    /// `newNRTPoint(long version, long primaryGen, int primaryTCPPort)`
    /// (`NodeProcess.java:192`).
    ///
    /// # Errors
    ///
    /// The connection's.
    pub fn new_nrt_point(
        &self,
        version: i64,
        primary_gen: i64,
        primary_tcp_port: i32,
    ) -> Result<()> {
        Connection::with(self.tcp_port, |c| {
            c.out.write_byte(simple_replica_node::CMD_NEW_NRT_POINT)?;
            c.out.write_v_long(version)?;
            c.out.write_v_long(primary_gen)?;
            c.out.write_int(primary_tcp_port)?;
            c.flush()
        })
    }

    /// Simulate a replica holding a copy state open forever, by just leaking
    /// it.
    ///
    /// Port of `leakCopyState()` (`NodeProcess.java:203`).
    ///
    /// # Errors
    ///
    /// The connection's.
    pub fn leak_copy_state(&self) -> Result<()> {
        Connection::with(self.tcp_port, |c| {
            c.out.write_byte(simple_primary_node::CMD_LEAK_COPY_STATE)?;
            c.flush()
        })
    }

    /// `setRemoteCloseTimeoutMs(int timeoutMs)` (`NodeProcess.java:210`).
    ///
    /// # Errors
    ///
    /// The connection's.
    pub fn set_remote_close_timeout_ms(&self, timeout_ms: i32) -> Result<()> {
        Connection::with(self.tcp_port, |c| {
            c.out
                .write_byte(simple_primary_node::CMD_SET_CLOSE_WAIT_MS)?;
            c.out.write_int(timeout_ms)?;
            c.flush()
        })
    }

    /// `addOrUpdateDocument(Connection c, Document doc, boolean isUpdate)`
    /// (`NodeProcess.java:218`).
    ///
    /// # Errors
    ///
    /// The connection's, and `IllegalStateException` on a replica.
    pub fn add_or_update_document(
        &self,
        c: &mut Connection,
        doc: &Document,
        is_update: bool,
    ) -> Result<()> {
        if !self.is_primary {
            return Err(LuceneError::illegal_state("only primary can index"));
        }
        let mut field_count = 0;

        let title = doc.get("title");
        if title.is_some() {
            field_count += 1;
        }

        let docid = doc.get("docid");
        java_assert_no_message(docid.is_some());
        field_count += 1;

        let body = doc.get("body");
        if body.is_some() {
            field_count += 1;
        }

        let marker = doc.get("marker");
        if marker.is_some() {
            field_count += 1;
        }

        c.out.write_byte(if is_update {
            simple_primary_node::CMD_UPDATE_DOC
        } else {
            simple_primary_node::CMD_ADD_DOC
        })?;
        c.out.write_v_int(field_count)?;
        c.out.write_string("docid")?;
        c.out
            .write_string(&docid.ok_or_else(LuceneError::null_pointer)?)?;
        if let Some(title) = title {
            c.out.write_string("title")?;
            c.out.write_string(&title)?;
        }
        if let Some(body) = body {
            c.out.write_string("body")?;
            c.out.write_string(&body)?;
        }
        if let Some(marker) = marker {
            c.out.write_string("marker")?;
            c.out.write_string(&marker)?;
        }
        c.flush()?;
        c.r#in.read_byte()?;
        Ok(())
    }

    /// `deleteDocument(Connection c, String docid)` (`NodeProcess.java:263`).
    ///
    /// # Errors
    ///
    /// The connection's, and `IllegalStateException` on a replica.
    pub fn delete_document(&self, c: &mut Connection, docid: &str) -> Result<()> {
        if !self.is_primary {
            return Err(LuceneError::illegal_state(
                "only primary can delete documents",
            ));
        }
        c.out.write_byte(simple_primary_node::CMD_DELETE_DOC)?;
        c.out.write_string(docid)?;
        c.flush()?;
        c.r#in.read_byte()?;
        Ok(())
    }

    /// `deleteAllDocuments(Connection c)` (`NodeProcess.java:273`).
    ///
    /// # Errors
    ///
    /// The connection's, and `IllegalStateException` on a replica.
    pub fn delete_all_documents(&self, c: &mut Connection) -> Result<()> {
        if !self.is_primary {
            return Err(LuceneError::illegal_state(
                "only primary can delete documents",
            ));
        }
        c.out.write_byte(simple_primary_node::CMD_DELETE_ALL_DOCS)?;
        c.flush()?;
        c.r#in.read_byte()?;
        Ok(())
    }

    /// `forceMerge(Connection c)` (`NodeProcess.java:282`).
    ///
    /// # Errors
    ///
    /// The connection's, and `IllegalStateException` on a replica.
    pub fn force_merge(&self, c: &mut Connection) -> Result<()> {
        if !self.is_primary {
            return Err(LuceneError::illegal_state("only primary can force merge"));
        }
        c.out.write_byte(simple_primary_node::CMD_FORCE_MERGE)?;
        c.flush()?;
        c.r#in.read_byte()?;
        Ok(())
    }
}

impl fmt::Display for NodeProcess {
    /// `toString()` (`NodeProcess.java:82`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_primary {
            write!(f, "P{} tcpPort={}", self.id, self.tcp_port)
        } else {
            write!(f, "R{} tcpPort={}", self.id, self.tcp_port)
        }
    }
}
