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
//! `lucene/replicator/src/test/org/apache/lucene/replicator/nrt/SimplePrimaryNode.java`.

use std::collections::HashSet;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};

use randomizedtesting::jdk::exception::ILLEGAL_ARGUMENT_EXCEPTION;
use randomizedtesting::jdk::random::{JdkRandom, Random};
use rucene::document::{
    Document, Field as DocumentField, FieldType, Store, StringField, TextField,
};
use rucene::error::{LuceneError, Result};
use rucene::index::index_writer::{IndexWriter, MAX_TERM_LENGTH};
use rucene::index::merge_policy::{LogMergePolicy, TieredMergePolicy};
use rucene::index::{IndexOptions, SegmentCommitInfo, Term};
use rucene::search::{MatchAllDocsQuery, SearcherFactory, TermQuery};
use rucene::store::java_nio_file::Path;
use rucene::store::{
    DataInput, DataOutput, InputStreamDataInput, OutputStreamDataOutput, DEFAULT_IO_CONTEXT,
};
use rucene::util::java_fmt::format_fixed;
use rucene::util::{nano_time, IOUtils, InterruptedException};
use rucene_replicator::jdk::{collection_to_string, java_message, try_finally, Field};
use rucene_replicator::nrt::{
    primary_node, CopyState, FileMetaDataMap, Monitor, Node, NodeCore, PrimaryNode,
    PrimaryNodeCore, Synchronized,
};
use rucene_test_framework::analysis::MockAnalyzer;
use rucene_test_framework::util::java_exceptions::try_with;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use super::connection::Connection;
use super::java_lang::{
    catch_throwable, is_interrupted_exception, set_current_thread_name, sleep, system_out,
};
use super::java_net::{BufferedInputStream, BufferedOutputStream, ServerSocket, Socket};
use super::simple_replica_node::{
    self, get_directory, is_eof, marker_query, message_seen_markers, with_searcher,
};
use super::test_simple_server::write_files_meta_data;

/// `CMD_FLUSH`: sent to primary to cutover new SIS.
pub const CMD_FLUSH: u8 = 10;

/// `CMD_FETCH_FILES`: sent by replica to primary asking to copy a set of files
/// over.
pub const CMD_FETCH_FILES: u8 = 1;
/// `CMD_GET_SEARCHING_VERSION`.
pub const CMD_GET_SEARCHING_VERSION: u8 = 12;
/// `CMD_SEARCH`.
pub const CMD_SEARCH: u8 = 2;
/// `CMD_MARKER_SEARCH`.
pub const CMD_MARKER_SEARCH: u8 = 3;
/// `CMD_COMMIT`.
pub const CMD_COMMIT: u8 = 4;
/// `CMD_CLOSE`.
pub const CMD_CLOSE: u8 = 5;
/// `CMD_SEARCH_ALL`.
pub const CMD_SEARCH_ALL: u8 = 21;

/// `CMD_SET_REPLICAS`: send (to primary) the list of currently running
/// replicas.
pub const CMD_SET_REPLICAS: u8 = 16;

// Multiple indexing ops
/// `CMD_INDEXING`.
pub const CMD_INDEXING: u8 = 18;
/// `CMD_ADD_DOC`.
pub const CMD_ADD_DOC: u8 = 6;
/// `CMD_UPDATE_DOC`.
pub const CMD_UPDATE_DOC: u8 = 7;
/// `CMD_DELETE_DOC`.
pub const CMD_DELETE_DOC: u8 = 8;
/// `CMD_INDEXING_DONE`.
pub const CMD_INDEXING_DONE: u8 = 19;
/// `CMD_DELETE_ALL_DOCS`.
pub const CMD_DELETE_ALL_DOCS: u8 = 22;
/// `CMD_FORCE_MERGE`.
pub const CMD_FORCE_MERGE: u8 = 23;

/// `CMD_NEW_REPLICA`: sent by replica to primary when replica first starts up,
/// so primary can add it to any warming merges.
pub const CMD_NEW_REPLICA: u8 = 20;

/// `CMD_LEAK_COPY_STATE`: leak a CopyState to simulate failure.
pub const CMD_LEAK_COPY_STATE: u8 = 24;
/// `CMD_SET_CLOSE_WAIT_MS`.
pub const CMD_SET_CLOSE_WAIT_MS: u8 = 25;

/// `tokenizedWithTermVectors`.
static TOKENIZED_WITH_TERM_VECTORS: LazyLock<Arc<FieldType>> = LazyLock::new(|| {
    let build = || -> Result<FieldType> {
        let field_type = FieldType::new_from(TextField::type_stored());
        field_type.set_index_options(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS)?;
        field_type.set_store_term_vectors(true)?;
        field_type.set_store_term_vector_offsets(true)?;
        field_type.set_store_term_vector_positions(true)?;
        Ok(field_type)
    };
    Arc::new(build().expect("INVARIANT: the type is not frozen"))
});

/// A connection the list of a [`MergePreCopy`] and the thread that opened it
/// both use. Its lock is held for one call on it.
type SharedConnection = Arc<Mutex<Connection>>;

fn lock(c: &SharedConnection) -> MutexGuard<'_, Connection> {
    c.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `IOUtils.closeWhileHandlingException(connections)`.
fn close_while_handling_exception(connections: &[SharedConnection]) -> Result<()> {
    IOUtils::close_while_handling_exception(connections.iter().map(|c| {
        let s = lock(c).s.clone();
        Some(move || Ok(s.close()?))
    }))
}

/// `Arrays.toString(int[])`, and `null` for `null`.
fn array_to_string(array: Option<&Arc<[i32]>>) -> String {
    array.map_or_else(|| "null".to_string(), |a| collection_to_string(a.iter()))
}

/// Port of `MergePreCopy` (`SimplePrimaryNode.java:90`).
pub struct MergePreCopy {
    /// `connections`.
    connections: Synchronized<Vec<SharedConnection>>,
    /// `files`.
    files: FileMetaDataMap,
    /// `finished`.
    finished: Field<bool>,
    /// The monitor of the Java object.
    monitor: Monitor,
}

impl MergePreCopy {
    /// `MergePreCopy(Map<String, FileMetaData> files)`
    /// (`SimplePrimaryNode.java:95`).
    fn new(files: FileMetaDataMap) -> MergePreCopy {
        MergePreCopy {
            connections: Synchronized::default(),
            files,
            finished: Field::new(false),
            monitor: Monitor::new(),
        }
    }

    /// `tryAddConnection(Connection c)` (`SimplePrimaryNode.java:99`).
    fn try_add_connection(&self, c: SharedConnection) -> bool {
        let _monitor = self.monitor.synchronized();
        if !self.finished.get() {
            self.connections.with(|connections| connections.push(c));
            true
        } else {
            false
        }
    }

    /// `finished()` (`SimplePrimaryNode.java:108`).
    fn finished(&self) -> bool {
        let _monitor = self.monitor.synchronized();
        if self.connections.with(|connections| connections.is_empty()) {
            self.finished.set(true);
            true
        } else {
            false
        }
    }
}

/// A primary node that uses simple TCP connections to send commands and copy
/// files.
///
/// Port of `SimplePrimaryNode` (`SimplePrimaryNode.java:73`). A field the
/// constructor assigns after the one of the superclass has run is `null` or
/// empty until then: a merge may warm in between.
pub struct SimplePrimaryNode {
    core: PrimaryNodeCore,

    /// `tcpPort`.
    tcp_port: i32,

    /// `random`.
    random: OnceLock<JdkRandom>,

    // These are updated by parent test process whenever replicas change:
    /// `replicaTCPPorts`.
    replica_tcp_ports: Field<Option<Arc<[i32]>>>,
    /// `replicaIDs`.
    replica_ids: Field<Option<Arc<[i32]>>>,

    /// `bitFlipped`: so we only flip a bit once per file name.
    bit_flipped: Synchronized<HashSet<String>>,

    /// `warmingSegments`.
    warming_segments: Synchronized<Vec<Arc<MergePreCopy>>>,

    /// `doFlipBitsDuringCopy`.
    do_flip_bits_during_copy: bool,
}

impl SimplePrimaryNode {
    /// `SimplePrimaryNode(Random random, Path indexPath, int id, int tcpPort,
    /// long primaryGen, long forcePrimaryVersion, SearcherFactory
    /// searcherFactory, boolean doFlipBitsDuringCopy, boolean
    /// doCheckIndexOnClose)` (`SimplePrimaryNode.java:118`).
    ///
    /// # Errors
    ///
    /// Those of the writer and of [`primary_node::init`].
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        random: &dyn Random,
        index_path: &Path,
        id: i32,
        tcp_port: i32,
        primary_gen: i64,
        force_primary_version: i64,
        searcher_factory: Option<Arc<dyn SearcherFactory>>,
        do_flip_bits_during_copy: bool,
        do_check_index_on_close: bool,
    ) -> Result<Arc<SimplePrimaryNode>> {
        let node = Arc::new(SimplePrimaryNode {
            core: PrimaryNodeCore::new(
                init_writer(id, random, index_path, do_check_index_on_close)?,
                id,
                primary_gen,
                searcher_factory,
                Some(system_out()),
            ),
            tcp_port,
            random: OnceLock::new(),
            replica_tcp_ports: Field::new(None),
            replica_ids: Field::new(None),
            bit_flipped: Synchronized::default(),
            warming_segments: Synchronized::default(),
            do_flip_bits_during_copy,
        });
        let this: Arc<dyn PrimaryNode> = Arc::clone(&node) as _;
        primary_node::init(&this, force_primary_version)?;
        // The random numbers come first: a merge that sees the ports uses them.
        node.random
            .get_or_init(|| JdkRandom::new(random.next_long()));
        node.replica_ids.set(Some(Arc::default()));
        node.replica_tcp_ports.set(Some(Arc::default()));
        Ok(node)
    }

    /// Records currently alive replicas.
    ///
    /// Port of `setReplicas(int[] replicaIDs, int[] replicaTCPPorts)`
    /// (`SimplePrimaryNode.java:142`).
    pub fn set_replicas(&self, replica_ids: Arc<[i32]>, replica_tcp_ports: Arc<[i32]>) {
        let _monitor = self.synchronized();
        self.message(&format!(
            "top: set replicasIDs={} tcpPorts={}",
            array_to_string(Some(&replica_ids)),
            array_to_string(Some(&replica_tcp_ports))
        ));
        self.replica_ids.set(Some(replica_ids));
        self.replica_tcp_ports.set(Some(replica_tcp_ports));
    }

    /// `random`, to call a method on it.
    fn random(&self) -> Result<&JdkRandom> {
        self.random.get().ok_or_else(LuceneError::null_pointer)
    }

    /// The `try` block of `preCopyMergedSegmentFiles`
    /// (`SimplePrimaryNode.java:200-323`).
    fn warm_replicas(
        &self,
        info: &SegmentCommitInfo,
        files: &FileMetaDataMap,
        replica_tcp_ports: &[i32],
        pre_copy: &MergePreCopy,
    ) -> Result<()> {
        // Ask all currently known replicas to pre-copy this newly merged segment's files:
        for &replica_tcp_port in replica_tcp_ports {
            let warmed = catch_throwable(|| {
                let mut c = Connection::new(replica_tcp_port)?;
                c.out.write_byte(simple_replica_node::CMD_PRE_COPY_MERGE)?;
                c.out.write_v_long(self.core.primary_gen)?;
                c.out.write_v_int(self.tcp_port)?;
                write_files_meta_data(&mut c.out, files)?;
                c.flush()?;
                c.s.shutdown_output()?;
                self.message(&format!("warm connection {}", c.s));
                pre_copy
                    .connections
                    .with(|connections| connections.push(Arc::new(Mutex::new(c))));
                Ok(())
            });
            if let Err(t) = warmed {
                self.message(&format!(
                    "top: ignore exception trying to warm to replica port {replica_tcp_port}: {t}"
                ));
                // t.printStackTrace(System.out);
            }
        }

        let start_ns = nano_time();
        let mut last_warn_ns = start_ns;

        // TODO: maybe ... place some sort of time limit on how long we are willing to wait for slow
        // replica(s) to finish copying?
        while !pre_copy.finished() {
            sleep(10).map_err(|ie| {
                if is_interrupted_exception(&ie) {
                    LuceneError::thread_interrupted(InterruptedException)
                } else {
                    ie
                }
            })?;

            if self.is_closed() {
                self.message("top: primary is closing: now cancel segment warming");
                let _connections = pre_copy.connections.synchronized();
                close_while_handling_exception(&pre_copy.connections.with(|c| c.clone()))?;
                return Ok(());
            }

            let ns = nano_time();
            if ns - last_warn_ns > 1_000_000_000 {
                self.message(&format!(
                    "top: warning: still warming merge {info} to {} replicas for {} sec...",
                    pre_copy.connections.with(|connections| connections.len()),
                    format_fixed((ns - start_ns) as f64 / 1_000_000_000.0, 1)
                ));
                last_warn_ns = ns;
            }

            // Process keep-alives:
            let _connections = pre_copy.connections.synchronized();
            let mut it = 0;
            while let Some(c) = pre_copy
                .connections
                .with(|connections| connections.get(it).cloned())
            {
                match catch_throwable(|| self.process_keep_alives(&c, info, files)) {
                    Ok(false) => {
                        it += 1;
                        continue;
                    }
                    Ok(true) => {}
                    Err(t) => {
                        self.message(&format!(
                            "top: ignore exception trying to read byte during warm for \
                             segment={info} to replica socket={}: {t} files={}",
                            lock(&c).s,
                            collection_to_string(files.keys())
                        ));
                        close_while_handling_exception(std::slice::from_ref(&c))?;
                    }
                }
                // `it.remove()`.
                pre_copy
                    .connections
                    .with(|connections| connections.remove(it));
            }
        }
        Ok(())
    }

    /// The `try` block over one connection of `preCopyMergedSegmentFiles`
    /// (`SimplePrimaryNode.java:257-307`): whether the connection was closed
    /// and leaves the list (`done`).
    fn process_keep_alives(
        &self,
        c: &SharedConnection,
        info: &SegmentCommitInfo,
        files: &FileMetaDataMap,
    ) -> Result<bool> {
        let s = lock(c).s.clone();
        let now_ns = nano_time();
        let mut done = false;
        loop {
            let available = lock(c).sock_in.available()?;
            if available == 0 {
                break;
            }
            let b = lock(c).r#in.read_byte()?;
            if b == 0 {
                // keep-alive
                lock(c).last_keep_alive_ns = now_ns;
                self.message(&format!(
                    "keep-alive for socket={s} merge files={}",
                    collection_to_string(files.keys())
                ));
            } else {
                // merge is done pre-copying to this node
                if b != 1 {
                    return Err(LuceneError::unchecked_with_message(
                        ILLEGAL_ARGUMENT_EXCEPTION,
                        None,
                    ));
                }
                self.message(&format!(
                    "connection socket={s} is done warming its merge {info} files={}",
                    collection_to_string(files.keys())
                ));
                close_while_handling_exception(std::slice::from_ref(c))?;
                done = true;
                break;
            }
        }

        // If > 2 sec since we saw a keep-alive, assume this replica is dead:
        if !done && now_ns - lock(c).last_keep_alive_ns > 2_000_000_000 {
            self.message(&format!(
                "top: warning: replica socket={s} for segment={info} seems to be dead; closing \
                 files={}",
                collection_to_string(files.keys())
            ));
            close_while_handling_exception(std::slice::from_ref(c))?;
            done = true;
        }

        if !done && self.random()?.next_int_bound(1000) == 17 {
            self.message(&format!(
                "top: warning: now randomly dropping replica from merge warming; files={}",
                collection_to_string(files.keys())
            ));
            close_while_handling_exception(std::slice::from_ref(c))?;
            done = true;
        }
        Ok(done)
    }

    /// Flushes all indexing ops to disk and notifies all replicas that they
    /// should now copy.
    ///
    /// Port of `handleFlush` (`SimplePrimaryNode.java:330`).
    fn handle_flush(
        &self,
        top_in: &mut dyn DataInput,
        top_out: &mut dyn DataOutput,
        bos: &mut BufferedOutputStream,
    ) -> Result<()> {
        set_current_thread_name("flush");

        let at_least_marker_count = top_in.read_v_int()?;

        let (replica_tcp_ports, replica_ids) = {
            let _monitor = self.synchronized();
            (self.replica_tcp_ports.get(), self.replica_ids.get())
        };
        let replica_ids = replica_ids.ok_or_else(LuceneError::null_pointer)?;

        self.message(&format!("now flush; {} replicas", replica_ids.len()));

        if self.flush_and_refresh()? {
            // Something did get flushed (there were indexing ops since the last flush):

            self.verify_at_least_marker_count(at_least_marker_count, None)?;

            // Tell caller the version before pushing to replicas, so that even if we crash after
            // this, caller will know what version we
            // (possibly) pushed to some replicas.  Alternatively we could make this 2 separate ops?
            let version = self.get_copy_state_version()?;
            self.message(&format!("send flushed version={version}"));
            top_out.write_long(version)?;
            bos.flush()?;

            // Notify current replicas:
            let replica_tcp_ports = replica_tcp_ports.ok_or_else(LuceneError::null_pointer)?;
            for (i, &replica_id) in replica_ids.iter().enumerate() {
                let notified = catch_throwable(|| {
                    Connection::with(replica_tcp_ports[i], |c| {
                        self.message(&format!(
                            "send NEW_NRT_POINT to R{replica_id} at tcpPort={}",
                            replica_tcp_ports[i]
                        ));
                        c.out.write_byte(simple_replica_node::CMD_NEW_NRT_POINT)?;
                        c.out.write_v_long(version)?;
                        c.out.write_v_long(self.core.primary_gen)?;
                        c.out.write_int(self.tcp_port)?;
                        c.flush()
                        // TODO: we should use multicast to broadcast files out to replicas
                        // TODO: ... replicas could copy from one another instead of just primary
                        // TODO: we could also prioritize one replica at a time?
                    })
                });
                if let Err(t) = notified {
                    self.message(&format!(
                        "top: failed to connect R{replica_id} for newNRTPoint; skipping: {}",
                        t.message().unwrap_or("null")
                    ));
                }
            }
        } else {
            // No changes flushed:
            top_out.write_long(-self.get_copy_state_version()?)?;
        }
        Ok(())
    }

    /// Called when another node (replica) wants to copy files from us.
    ///
    /// Port of `handleFetchFiles` (`SimplePrimaryNode.java:403`).
    fn handle_fetch_files(
        &self,
        random: &dyn Random,
        socket: &Socket,
        dest_in: &mut dyn DataInput,
        dest_out: &mut dyn DataOutput,
        bos: &mut BufferedOutputStream,
    ) -> Result<bool> {
        set_current_thread_name("send");

        let replica_id = dest_in.read_v_int()?;
        self.message(&format!(
            "top: start fetch for R{replica_id} socket={socket}"
        ));
        let b = dest_in.read_byte()?;
        let copy_state = if b == 0 {
            // Caller already has CopyState
            None
        } else if b == 1 {
            // Caller does not have CopyState; we pull the latest one:
            let copy_state = self.get_copy_state()?;
            set_current_thread_name(&format!("send-R{replica_id}-{}", copy_state.version()));
            Some(copy_state)
        } else {
            // Protocol error:
            return Err(LuceneError::illegal_argument(format!(
                "invalid CopyState byte={}",
                b as i8
            )));
        };

        try_finally(
            || {
                let sent = rucene_replicator::jdk::catch_throwable(|| {
                    self.send_files(
                        random,
                        replica_id,
                        copy_state.as_deref(),
                        dest_in,
                        dest_out,
                        bos,
                    )
                });
                if let Err(t) = sent {
                    self.message(&format!(
                        "top: exception during fetch: {}; now close socket",
                        java_message(&t).unwrap_or_else(|| "null".to_string())
                    ));
                    socket.close()?;
                    return Ok(false);
                }
                Ok(true)
            },
            || {
                if let Some(copy_state) = &copy_state {
                    self.message("top: fetch: now release CopyState");
                    self.release_copy_state(copy_state)?;
                }
                Ok(())
            },
        )
    }

    /// The `try` block of `handleFetchFiles`
    /// (`SimplePrimaryNode.java:424-488`).
    fn send_files(
        &self,
        random: &dyn Random,
        replica_id: i32,
        copy_state: Option<&CopyState>,
        dest_in: &mut dyn DataInput,
        dest_out: &mut dyn DataOutput,
        bos: &mut BufferedOutputStream,
    ) -> Result<()> {
        if let Some(copy_state) = copy_state {
            // Serialize CopyState on the wire to the client:
            write_copy_state(copy_state, dest_out)?;
            bos.flush()?;
        }

        let mut buffer = vec![0u8; 16384];
        let mut file_count = 0;
        let mut tot_bytes_sent = 0i64;
        loop {
            let done = dest_in.read_byte()?;
            if done == 1 {
                break;
            } else if done != 0 {
                return Err(LuceneError::illegal_argument(format!(
                    "expected 0 or 1 byte but got {}",
                    done as i8
                )));
            }

            // Name of the file the replica wants us to send:
            let file_name = dest_in.read_string()?;

            // Starting offset in the file we should start sending bytes from:
            let fp_start = dest_in.read_v_long()?;

            try_with(
                self.core
                    .node()
                    .dir
                    .open_input(&file_name, &*DEFAULT_IO_CONTEXT)?,
                |r#in| r#in.close(),
                |r#in| {
                    let len = r#in.length();
                    // message("fetch " + fileName + ": send len=" + len);
                    dest_out.write_v_long(len)?;
                    r#in.seek(fp_start)?;
                    let mut upto = fp_start;
                    while upto < len {
                        let chunk = (buffer.len() as i64).min(len - upto) as usize;
                        r#in.read_bytes(Some(&mut buffer[..]), 0, chunk)?;
                        if self.do_flip_bits_during_copy
                            && random.next_int_bound(3000) == 17
                            && !self
                                .bit_flipped
                                .with(|bit_flipped| bit_flipped.contains(&file_name))
                        {
                            self.bit_flipped
                                .with(|bit_flipped| bit_flipped.insert(file_name.clone()));
                            self.message(&format!(
                                "file {file_name} to R{replica_id}: now randomly flipping a bit \
                                 at byte={upto}"
                            ));
                            let x = random.next_int_bound(chunk as i32) as usize;
                            let bit = random.next_int_bound(8);
                            buffer[x] ^= 1 << bit;
                        }
                        dest_out.write_bytes(&buffer, 0, chunk)?;
                        upto += chunk as i64;
                        tot_bytes_sent += chunk as i64;
                    }
                    Ok(())
                },
            )?;

            file_count += 1;
        }

        self.message(&format!(
            "top: done fetch files for R{replica_id}: sent {file_count} files; sent \
             {tot_bytes_sent} bytes"
        ));
        Ok(())
    }

    /// `handleIndexing` (`SimplePrimaryNode.java:514`).
    fn handle_indexing(
        &self,
        socket: &Socket,
        stop: &AtomicBool,
        is: &BufferedInputStream,
        r#in: &mut dyn DataInput,
        out: &mut dyn DataOutput,
        bos: &mut BufferedOutputStream,
    ) -> Result<()> {
        set_current_thread_name("indexing");
        self.message(&format!("start handling indexing socket={socket}"));
        loop {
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
                // done
                Err(eofe) if is_eof(&eofe) => return Ok(()),
                Err(e) => return Err(e),
            };
            // message("INDEXING OP " + cmd);
            if cmd == CMD_ADD_DOC {
                self.handle_add_document(r#in)?;
                out.write_byte(1)?;
                bos.flush()?;
            } else if cmd == CMD_UPDATE_DOC {
                self.handle_update_document(r#in)?;
                out.write_byte(1)?;
                bos.flush()?;
            } else if cmd == CMD_DELETE_DOC {
                self.handle_delete_document(r#in)?;
                out.write_byte(1)?;
                bos.flush()?;
            } else if cmd == CMD_DELETE_ALL_DOCS {
                self.core.writer.delete_all()?;
                out.write_byte(1)?;
                bos.flush()?;
            } else if cmd == CMD_FORCE_MERGE {
                self.core.writer.force_merge(1)?;
                out.write_byte(1)?;
                bos.flush()?;
            } else if cmd == CMD_INDEXING_DONE {
                out.write_byte(1)?;
                bos.flush()?;
                break;
            } else {
                return Err(LuceneError::illegal_argument(format!(
                    "cmd must be add, update or delete; got {}",
                    cmd as i8
                )));
            }
        }
        Ok(())
    }

    /// `handleAddDocument` (`SimplePrimaryNode.java:574`), without Java's
    /// `out`, which it does not use.
    fn handle_add_document(&self, r#in: &mut dyn DataInput) -> Result<()> {
        let field_count = r#in.read_v_int()?;
        let mut doc = Document::new();
        for _ in 0..field_count {
            let name = r#in.read_string()?;
            let value = r#in.read_string()?;
            // NOTE: clearly NOT general!
            if name == "docid" || name == "marker" {
                doc.add(StringField::new(name, value, Store::YES)?);
            } else {
                add_title_or_body(&mut doc, &name, value)?;
            }
        }
        self.core.writer.add_document(&doc)?;
        Ok(())
    }

    /// `handleUpdateDocument` (`SimplePrimaryNode.java:595`), without Java's
    /// `out`, which it does not use.
    fn handle_update_document(&self, r#in: &mut dyn DataInput) -> Result<()> {
        let field_count = r#in.read_v_int()?;
        let mut doc = Document::new();
        let mut docid = None;
        for _ in 0..field_count {
            let name = r#in.read_string()?;
            let value = r#in.read_string()?;
            // NOTE: clearly NOT general!
            if name == "docid" {
                docid = Some(value.clone());
                doc.add(StringField::new("docid", value, Store::YES)?);
            } else if name == "marker" {
                doc.add(StringField::new("marker", value, Store::YES)?);
            } else {
                add_title_or_body(&mut doc, &name, value)?;
            }
        }

        // `new BytesRef((CharSequence) null)` throws in Java.
        let docid = docid.ok_or_else(LuceneError::null_pointer)?;
        self.core
            .writer
            .update_document(Term::from_text("docid", &docid), &doc)?;
        Ok(())
    }

    /// `handleDeleteDocument` (`SimplePrimaryNode.java:621`), without Java's
    /// `out`, which it does not use.
    fn handle_delete_document(&self, r#in: &mut dyn DataInput) -> Result<()> {
        let docid = r#in.read_string()?;
        self.core
            .writer
            .delete_documents_by_terms(vec![Term::from_text("docid", &docid)])?;
        Ok(())
    }

    /// Handles incoming request to the naive TCP server wrapping this node.
    ///
    /// Port of `handleOneConnection` (`SimplePrimaryNode.java:660`).
    ///
    /// # Errors
    ///
    /// The connection's, those of the command, `InterruptedException`, and
    /// `IllegalArgumentException` for an unknown command.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_one_connection(
        &self,
        random: &dyn Random,
        ss: &ServerSocket,
        stop: &AtomicBool,
        is: &BufferedInputStream,
        socket: &Socket,
        r#in: &mut InputStreamDataInput<BufferedInputStream>,
        out: &mut OutputStreamDataOutput<BufferedOutputStream>,
        bos: &mut BufferedOutputStream,
    ) -> Result<()> {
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
                CMD_FLUSH => self.handle_flush(r#in, out, bos)?,

                CMD_FETCH_FILES => {
                    // Replica (other node) is asking us (primary node) for files to copy
                    self.handle_fetch_files(random, socket, r#in, out, bos)?;
                }

                CMD_INDEXING => self.handle_indexing(socket, stop, is, r#in, out, bos)?,

                CMD_GET_SEARCHING_VERSION => {
                    out.write_v_long(self.get_current_searching_version()?)?;
                }

                CMD_SEARCH => {
                    set_current_thread_name("search");
                    with_searcher(self, |searcher| {
                        let version = searcher.reader().version()?;
                        let hit_count = searcher
                            .searcher()
                            .count(Arc::new(TermQuery::new(Term::from_text("body", "the"))))?;
                        // message("version=" + version + " searcher=" + searcher);
                        out.write_v_long(version)?;
                        out.write_v_int(hit_count)?;
                        Ok(bos.flush()?)
                    })?;
                    bos.flush()?;
                    continue 'outer;
                }

                CMD_SEARCH_ALL => {
                    set_current_thread_name("search all");
                    with_searcher(self, |searcher| {
                        let version = searcher.reader().version()?;
                        let hit_count = searcher
                            .searcher()
                            .count(Arc::new(MatchAllDocsQuery::instance()))?;
                        // message("version=" + version + " searcher=" + searcher);
                        out.write_v_long(version)?;
                        out.write_v_int(hit_count)?;
                        Ok(bos.flush()?)
                    })?;
                    continue 'outer;
                }

                CMD_MARKER_SEARCH => {
                    set_current_thread_name("msearch");
                    let expected_at_least_count = r#in.read_v_int()?;
                    self.verify_at_least_marker_count(expected_at_least_count, Some(out))?;
                    bos.flush()?;
                    continue 'outer;
                }

                CMD_COMMIT => {
                    set_current_thread_name("commit");
                    self.commit()?;
                    out.write_byte(1)?;
                }

                CMD_CLOSE => {
                    set_current_thread_name("close");
                    self.message("top close: now close server socket");
                    ss.close()?;
                    out.write_byte(1)?;
                    self.message("top close: done close server socket");
                }

                CMD_SET_REPLICAS => {
                    set_current_thread_name("set repls");
                    let count = r#in.read_v_int()?;
                    let mut replica_ids = Vec::new();
                    let mut replica_tcp_ports = Vec::new();
                    for _ in 0..count {
                        replica_ids.push(r#in.read_v_int()?);
                        replica_tcp_ports.push(r#in.read_v_int()?);
                    }
                    out.write_byte(1)?;
                    self.set_replicas(replica_ids.into(), replica_tcp_ports.into());
                }

                CMD_NEW_REPLICA => {
                    set_current_thread_name("new repl");
                    let replica_tcp_port = r#in.read_v_int()?;
                    self.warm_new_replica(replica_tcp_port)?;
                }

                CMD_LEAK_COPY_STATE => {
                    self.message("leaking a CopyState");
                    self.get_copy_state()?;
                    continue 'outer;
                }

                CMD_SET_CLOSE_WAIT_MS => {
                    self.set_remote_close_timeout_ms(r#in.read_int()?)?;
                    continue 'outer;
                }

                _ => {
                    return Err(LuceneError::illegal_argument(format!(
                        "unrecognized cmd={} via socket={socket}",
                        cmd as i8
                    )));
                }
            }
            bos.flush()?;
            break;
        }
        Ok(())
    }

    /// The rest of `case CMD_NEW_REPLICA` (`SimplePrimaryNode.java:781-828`).
    fn warm_new_replica(&self, replica_tcp_port: i32) -> Result<()> {
        self.message(&format!(
            "new replica: {} current warming merges",
            self.warming_segments.with(|segments| segments.len())
        ));
        // Step through all currently warming segments and try to add this replica if it isn't there
        // already:
        let _warming_segments = self.warming_segments.synchronized();
        for pre_copy in self.warming_segments.with(|segments| segments.clone()) {
            self.message(&format!(
                "warming segment {}",
                collection_to_string(pre_copy.files.keys())
            ));
            let found = pre_copy.connections.with(|connections| {
                connections
                    .iter()
                    .any(|c| lock(c).dest_tcp_port == replica_tcp_port)
            });

            if found {
                self.message("this replica is already warming this segment; skipping");
                // It's possible (maybe) that the replica started up, then a merge kicked off, and
                // it warmed to this new replica, all before the
                // replica sent us this command:
                continue;
            }

            // OK, this new replica is not already warming this segment, so attempt (could fail) to
            // start warming now:

            let c = Arc::new(Mutex::new(Connection::new(replica_tcp_port)?));
            if !pre_copy.try_add_connection(Arc::clone(&c)) {
                // This can happen, if all other replicas just now finished warming this segment,
                // and so we were just a bit too late.  In this
                // case the segment will be copied over in the next nrt point sent to this replica
                self.message("failed to add connection to segment warmer (too late); closing");
                lock(&c).close()?;
            }
            lock(&c)
                .out
                .write_byte(simple_replica_node::CMD_PRE_COPY_MERGE)?;
            lock(&c).out.write_v_long(self.core.primary_gen)?;
            lock(&c).out.write_v_int(self.tcp_port)?;
            write_files_meta_data(&mut lock(&c).out, &pre_copy.files)?;
            lock(&c).flush()?;
            lock(&c).s.shutdown_output()?;
            self.message("successfully started warming");
        }
        Ok(())
    }

    /// `verifyAtLeastMarkerCount(int expectedAtLeastCount, DataOutput out)`
    /// (`SimplePrimaryNode.java:847`).
    fn verify_at_least_marker_count(
        &self,
        expected_at_least_count: i32,
        out: Option<&mut dyn DataOutput>,
    ) -> Result<()> {
        with_searcher(self, |searcher| {
            let version = searcher.reader().version()?;
            let hit_count = searcher.searcher().count(marker_query())?;

            if hit_count < expected_at_least_count {
                message_seen_markers(self, searcher, expected_at_least_count, hit_count)?;
                return Err(LuceneError::illegal_state(format!(
                    "at flush: marker count {hit_count} but expected at least \
                     {expected_at_least_count} version={version}"
                )));
            }

            if let Some(out) = out {
                out.write_v_long(version)?;
                out.write_v_int(hit_count)?;
            }
            Ok(())
        })
    }
}

/// The branches for `title` and `body`, and the last `else`, that
/// `handleAddDocument` and `handleUpdateDocument` share.
fn add_title_or_body(doc: &mut Document, name: &str, value: String) -> Result<()> {
    let tokenized = || Arc::clone(&TOKENIZED_WITH_TERM_VECTORS);
    if name == "title" {
        doc.add(StringField::new("title", value.clone(), Store::YES)?);
        doc.add(DocumentField::new("titleTokenized", value, tokenized())?);
    } else if name == "body" {
        doc.add(DocumentField::new("body", value, tokenized())?);
    } else {
        return Err(LuceneError::illegal_argument(format!(
            "unhandled field name {name}"
        )));
    }
    Ok(())
}

/// `initWriter(int id, Random random, Path indexPath, boolean
/// doCheckIndexOnClose)` (`SimplePrimaryNode.java:152`).
fn init_writer(
    id: i32,
    random: &dyn Random,
    index_path: &Path,
    do_check_index_on_close: bool,
) -> Result<Arc<IndexWriter>> {
    let dir = get_directory(random, id, index_path, do_check_index_on_close)?;

    let analyzer = MockAnalyzer::new(random);
    analyzer.set_max_token_length(TestUtil::next_int(random, 1, MAX_TERM_LENGTH as i32));
    let iwc = LuceneTestCase::new_index_writer_config_with(random, Some(Arc::new(analyzer)));

    let mp = iwc.merge_policy();
    // iwc.setInfoStream(new PrintStreamInfoStream(System.out));

    // Force more frequent merging so we stress merge warming:
    if let Some(mp) = mp.as_any() {
        if let Some(tmp) = mp.downcast_ref::<TieredMergePolicy>() {
            tmp.set_segments_per_tier(3.0)?;
            tmp.set_max_merge_at_once(3)?;
        } else if let Some(lmp) = mp.downcast_ref::<LogMergePolicy>() {
            lmp.set_merge_factor(3)?;
        }
    }

    let writer = IndexWriter::new(dir, iwc)?;

    TestUtil::reduce_open_files(&writer)?;
    Ok(writer)
}

/// Pushes CopyState on the wire.
///
/// Port of `writeCopyState(CopyState state, DataOutput out)`
/// (`SimplePrimaryNode.java:386`).
fn write_copy_state(state: &CopyState, out: &mut dyn DataOutput) -> Result<()> {
    // TODO (opto): we could encode to byte[] once when we created the copyState, and then just send
    // same byts to all replicas...
    out.write_v_int(state.infos_bytes().len() as i32)?;
    out.write_bytes(state.infos_bytes(), 0, state.infos_bytes().len())?;
    out.write_v_long(state.gen())?;
    out.write_v_long(state.version())?;
    write_files_meta_data(out, state.files())?;

    out.write_v_int(state.completed_merge_files().len() as i32)?;
    for file_name in state.completed_merge_files().iter() {
        out.write_string(file_name)?;
    }
    out.write_v_long(state.primary_gen())
}

impl Node for SimplePrimaryNode {
    fn node_core(&self) -> &NodeCore {
        self.core.node()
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

impl PrimaryNode for SimplePrimaryNode {
    fn primary_core(&self) -> &PrimaryNodeCore {
        &self.core
    }

    /// `preCopyMergedSegmentFiles(SegmentCommitInfo info, Map<String,
    /// FileMetaData> files)` (`SimplePrimaryNode.java:179`).
    fn pre_copy_merged_segment_files(
        &self,
        info: &SegmentCommitInfo,
        files: &FileMetaDataMap,
    ) -> Result<()> {
        let Some(replica_tcp_ports) = self.replica_tcp_ports.get() else {
            self.message(&format!("no replicas; skip warming {info}"));
            return Ok(());
        };

        self.message(&format!(
            "top: warm merge {info} to {} replicas; tcpPort={}: files={}",
            replica_tcp_ports.len(),
            self.tcp_port,
            collection_to_string(files.keys())
        ));

        let pre_copy = Arc::new(MergePreCopy::new(Arc::clone(files)));
        self.warming_segments
            .with(|segments| segments.push(Arc::clone(&pre_copy)));

        try_finally(
            || self.warm_replicas(info, files, &replica_tcp_ports, &pre_copy),
            || {
                self.warming_segments.with(|segments| {
                    if let Some(i) = segments.iter().position(|s| Arc::ptr_eq(s, &pre_copy)) {
                        segments.remove(i);
                    }
                });
                Ok(())
            },
        )
    }
}
