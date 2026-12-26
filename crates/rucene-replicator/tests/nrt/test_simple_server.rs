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
//! `lucene/replicator/src/test/org/apache/lucene/replicator/nrt/TestSimpleServer.java`.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use randomizedtesting::jdk::exception::RUNTIME_EXCEPTION;
use randomizedtesting::jdk::reflect::{Class, Constructor, Method};
use randomizedtesting::jdk::{lang, system};
use randomizedtesting::junit::{Assume, BeforeClass};
use rucene::error::{LuceneError, Result, NUMBER_FORMAT_EXCEPTION};
use rucene::store::java_nio_file::{IntoNioPath, Path};
use rucene::store::{DataInput, DataOutput, InputStreamDataInput, OutputStreamDataOutput};
use rucene::util::java_collections::{JavaHashMap, JavaHashSet};
use rucene::util::java_fmt::format_fixed;
use rucene::util::{nano_time, IOUtils};
use rucene_replicator::jdk::{catch_throwable, java_message};
use rucene_replicator::nrt::node::GLOBAL_START_NS;
use rucene_replicator::nrt::{
    CopyState, FileMetaData, FileMetaDataMap, Node, NodeCommunicationException, PrimaryNode,
    Synchronized,
};
use rucene_test_framework::util::java_exceptions::{
    is_instance, java_throwable, rethrow_java, try_with,
};
use rucene_test_framework::util::lucene_test_case::{SuppressCodecs, SuppressSysoutChecks};
use rucene_test_framework::util::{LuceneTestCase, TestRuleIgnoreTestSuites, TestUtil};

use super::java_lang::{
    parse_int, parse_long, print_stack_trace, set_current_thread_name, sleep,
    throw_runtime_exception, JoinableThread,
};
use super::java_net::{
    is_socket_exception, BufferedInputStream, BufferedOutputStream, ServerSocket, Socket,
};
use super::simple_primary_node::SimplePrimaryNode;
use super::simple_replica_node::SimpleReplicaNode;
use super::test_stress_nrt_replication::CRASH_MSG_PREFIX;
use crate::core_support::random;

/// `VERBOSE_CONNECTIONS`.
const VERBOSE_CONNECTIONS: bool = true;

/// `clientThreads`: a set by identity, whose iteration order Java leaves
/// unspecified.
static CLIENT_THREADS: LazyLock<Synchronized<Vec<Arc<JoinableThread>>>> =
    LazyLock::new(Synchronized::default);
/// `stop`.
static STOP: AtomicBool = AtomicBool::new(false);

/// The `Node` of the server, with the two classes `ClientHandler.run` tells
/// apart.
#[derive(Clone)]
enum ServerNode {
    Primary(Arc<SimplePrimaryNode>),
    Replica(Arc<SimpleReplicaNode>),
}

impl std::ops::Deref for ServerNode {
    type Target = dyn Node;

    fn deref(&self) -> &(dyn Node + 'static) {
        match self {
            ServerNode::Primary(node) => &**node,
            ServerNode::Replica(node) => &**node,
        }
    }
}

/// Handles one client connection.
///
/// Port of `ClientHandler` (`TestSimpleServer.java:68`), without the thread it
/// extends.
struct ClientHandler {
    /// `ss`: we hold this just so we can close it to exit the process.
    ss: ServerSocket,
    /// `socket`.
    socket: Socket,
    /// `node`.
    node: ServerNode,
    /// `bufferSize`.
    buffer_size: i32,
}

impl ClientHandler {
    /// `ClientHandler(ServerSocket ss, Node node, Socket socket)`
    /// (`TestSimpleServer.java:76`).
    fn new(ss: ServerSocket, node: ServerNode, socket: Socket) -> ClientHandler {
        let buffer_size = TestUtil::next_int(&*random(), 128, 65536);
        if VERBOSE_CONNECTIONS {
            node.message(&format!("new connection socket={socket}"));
        }
        ClientHandler {
            ss,
            socket,
            node,
            buffer_size,
        }
    }

    /// `run()` (`TestSimpleServer.java:87`).
    fn run(&self) {
        let node = &self.node;
        let socket = &self.socket;
        let handled = catch_throwable(|| self.handle());
        let success = handled.is_ok();
        let mut thrown = None;
        if let Err(t) = handled {
            if !is_socket_exception(&t) && !NodeCommunicationException::is_instance(&t) {
                node.message("unexpected exception handling client connection; now failing test:");
                let t = java_throwable(&t);
                print_stack_trace(&t);
                IOUtils::close_while_handling_exception([Some(|| Ok(self.ss.close()?))])
                    .unwrap_or_else(|e| rethrow_java(e));
                // Test should fail with this:
                thrown = Some(t);
            } else {
                node.message("exception handling client connection; ignoring:");
                print_stack_trace(&java_throwable(&t));
            }
        }
        // `finally`
        if success {
            if let Err(ioe) = socket.close() {
                throw_runtime_exception(java_throwable(&ioe.into()));
            }
        } else {
            IOUtils::close_while_handling_exception([Some(|| Ok(socket.close()?))])
                .unwrap_or_else(|e| rethrow_java(e));
        }
        if let Some(t) = thrown {
            throw_runtime_exception(t);
        }
        if VERBOSE_CONNECTIONS {
            node.message("socket.close done");
        }
    }

    /// The `try` block of `run()` (`TestSimpleServer.java:89-108`).
    fn handle(&self) -> Result<()> {
        let socket = &self.socket;
        let buffer_size = self.buffer_size as usize;
        // node.message("using stream buffer size=" + bufferSize);
        let is = BufferedInputStream::new(socket.get_input_stream(), buffer_size);
        let mut r#in = InputStreamDataInput::new(is.clone());
        let mut bos = BufferedOutputStream::with_size(socket.get_output_stream(), buffer_size);
        let mut out = OutputStreamDataOutput::new(bos.clone());

        match &self.node {
            ServerNode::Primary(node) => node.handle_one_connection(
                &*random(),
                &self.ss,
                &STOP,
                &is,
                socket,
                &mut r#in,
                &mut out,
                &mut bos,
            )?,
            ServerNode::Replica(node) => node.handle_one_connection(
                &self.ss, &STOP, &is, socket, &mut r#in, &mut out, &mut bos,
            )?,
        }

        bos.flush()?;
        if VERBOSE_CONNECTIONS {
            self.node.message("bos.flush done");
        }
        Ok(())
    }
}

/// `writeFilesMetaData(DataOutput out, Map<String, FileMetaData> files)`
/// (`TestSimpleServer.java:138`).
///
/// # Errors
///
/// Those of the output.
pub fn write_files_meta_data(out: &mut dyn DataOutput, files: &FileMetaDataMap) -> Result<()> {
    out.write_v_int(files.len() as i32)?;
    for (file_name, fmd) in files.iter() {
        out.write_string(file_name)?;

        let fmd = fmd.as_ref().ok_or_else(LuceneError::null_pointer)?;
        out.write_v_long(fmd.length())?;
        out.write_v_long(fmd.checksum())?;
        out.write_v_int(fmd.header().len() as i32)?;
        out.write_bytes(fmd.header(), 0, fmd.header().len())?;
        out.write_v_int(fmd.footer().len() as i32)?;
        out.write_bytes(fmd.footer(), 0, fmd.footer().len())?;
    }
    Ok(())
}

/// `byte[] bytes = new byte[in.readVInt()]; in.readBytes(bytes, 0,
/// bytes.length);`.
fn read_byte_array(r#in: &mut dyn DataInput) -> Result<Vec<u8>> {
    let length = r#in.read_v_int()?;
    let length = usize::try_from(length).map_err(|_| {
        LuceneError::unchecked("java.lang.NegativeArraySizeException", length.to_string())
    })?;
    let mut bytes = vec![0; length];
    r#in.read_bytes(Some(&mut bytes[..]), 0, length)?;
    Ok(bytes)
}

/// `readFilesMetaData(DataInput in)` (`TestSimpleServer.java:154`).
///
/// # Errors
///
/// Those of the input.
pub fn read_files_meta_data(r#in: &mut dyn DataInput) -> Result<FileMetaDataMap> {
    let file_count = r#in.read_v_int()?;
    // System.out.println("readFilesMetaData: fileCount=" + fileCount);
    let mut files = JavaHashMap::new();
    for _ in 0..file_count {
        let file_name = r#in.read_string()?;
        // System.out.println("readFilesMetaData: fileName=" + fileName);
        let length = r#in.read_v_long()?;
        let checksum = r#in.read_v_long()?;
        let header = read_byte_array(r#in)?;
        let footer = read_byte_array(r#in)?;
        files.insert(
            file_name,
            Some(Arc::new(FileMetaData::new(
                header, footer, length, checksum,
            ))),
        );
    }
    Ok(Arc::new(files))
}

/// Pulls CopyState off the wire.
///
/// Port of `readCopyState(DataInput in)` (`TestSimpleServer.java:173`).
///
/// # Errors
///
/// Those of the input.
pub fn read_copy_state(r#in: &mut dyn DataInput) -> Result<CopyState> {
    // Decode a new CopyState
    let infos_bytes = read_byte_array(r#in)?;

    let gen = r#in.read_v_long()?;
    let version = r#in.read_v_long()?;
    let files = read_files_meta_data(r#in)?;

    let count = r#in.read_v_int()?;
    let mut completed_merge_files = JavaHashSet::new();
    for _ in 0..count {
        completed_merge_files.insert(r#in.read_string()?);
    }
    let primary_gen = r#in.read_v_long()?;

    Ok(CopyState::new(
        files,
        version,
        gen,
        infos_bytes,
        Arc::new(completed_merge_files),
        primary_gen,
        None,
    ))
}

/// `TestSimpleServer` (`TestSimpleServer.java:61`): child process with silly
/// naive TCP socket server to handle between-node commands, launched for each
/// node by `TestNRTReplication`.
pub fn class_def() -> Arc<Class> {
    Class::builder("org.apache.lucene.replicator.nrt.TestSimpleServer")
        .extends(&LuceneTestCase::class())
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
            Method::new("ensureNested")
                .annotate(BeforeClass)
                .static_body(ensure_nested),
        )
        .method(
            Method::new("test")
                .throws(&["java.lang.Exception"])
                .body(|_: &mut ()| test().unwrap_or_else(|e| rethrow_java(e))),
        )
        .build()
}

/// `ensureNested()` (`TestSimpleServer.java:194`).
fn ensure_nested() {
    Assume::assume_true(TestRuleIgnoreTestSuites::is_running_nested());
}

/// `Integer.parseInt(System.getProperty(name))` or `Long.parseLong(...)`, as
/// `parse` says.
fn numeric_property<T>(name: &str, parse: fn(&str) -> Result<T>) -> Result<T> {
    match system::get_property(name) {
        Some(value) => parse(&value),
        None => Err(LuceneError::unchecked(
            NUMBER_FORMAT_EXCEPTION,
            "Cannot parse null string: null",
        )),
    }
}

/// `"true".equals(System.getProperty(name))`.
fn boolean_property(name: &str) -> bool {
    system::get_property(name).as_deref() == Some("true")
}

/// What `test()` reads from the system properties before it opens the server
/// socket.
struct Settings {
    id: i32,
    index_path: Path,
    is_primary: bool,
    primary_tcp_port: i32,
    force_primary_version: i64,
    primary_gen: i64,
    do_random_crash: bool,
    do_random_close: bool,
    do_flip_bits_during_copy: bool,
    do_check_index_on_close: bool,
}

/// `test()` (`TestSimpleServer.java:199`).
fn test() -> Result<()> {
    let Some(node_id) = system::get_property("tests.nrtreplication.nodeid") else {
        Assume::violated("Not a stand-alone test.");
    };

    let id = parse_int(&node_id)?;
    set_current_thread_name(&format!("main child {id}"));
    // `Paths.get(...)`.
    let index_path = system::get_property("tests.nrtreplication.indexpath")
        .ok_or_else(LuceneError::null_pointer)?
        .into_nio_path();
    let is_primary = system::get_property("tests.nrtreplication.isPrimary").is_some();
    let primary_tcp_port;
    let force_primary_version;
    if !is_primary {
        force_primary_version = -1;
        primary_tcp_port = numeric_property("tests.nrtreplication.primaryTCPPort", parse_int)?;
    } else {
        primary_tcp_port = -1;
        force_primary_version =
            numeric_property("tests.nrtreplication.forcePrimaryVersion", parse_long)?;
    }
    let primary_gen = numeric_property("tests.nrtreplication.primaryGen", parse_long)?;
    GLOBAL_START_NS.store(
        numeric_property("tests.nrtreplication.startNS", parse_long)?,
        Ordering::SeqCst,
    );

    let settings = Settings {
        id,
        index_path,
        is_primary,
        primary_tcp_port,
        force_primary_version,
        primary_gen,
        do_random_crash: boolean_property("tests.nrtreplication.doRandomCrash"),
        do_random_close: boolean_property("tests.nrtreplication.doRandomClose"),
        do_flip_bits_during_copy: boolean_property("tests.nrtreplication.doFlipBitsDuringCopy"),
        do_check_index_on_close: boolean_property("tests.nrtreplication.checkonclose"),
    };

    // Create server socket that we listen for incoming requests on:
    try_with(
        ServerSocket::bind_loopback(0)?,
        |ss| Ok(ss.close()?),
        |ss| serve(ss, &settings),
    )
}

/// The `try` block of `test()` (`TestSimpleServer.java:230-402`).
fn serve(ss: &ServerSocket, settings: &Settings) -> Result<()> {
    let &Settings {
        id,
        is_primary,
        do_random_crash,
        do_random_close,
        ..
    } = settings;
    let tcp_port = ss.get_local_port();
    system::out_println(&format!("\nPORT: {tcp_port}"));
    let node = if is_primary {
        let node = SimplePrimaryNode::new(
            &*random(),
            &settings.index_path,
            id,
            tcp_port,
            settings.primary_gen,
            settings.force_primary_version,
            None,
            settings.do_flip_bits_during_copy,
            settings.do_check_index_on_close,
        )?;
        system::out_println(&format!(
            "\nCOMMIT VERSION: {}",
            node.get_last_commit_version()?
        ));
        ServerNode::Primary(node)
    } else {
        let node = SimpleReplicaNode::new(
            &*random(),
            id,
            tcp_port,
            &settings.index_path,
            settings.primary_gen,
            settings.primary_tcp_port,
            None,
            settings.do_check_index_on_close,
        );
        match node {
            Ok(node) => ServerNode::Replica(node),
            Err(re) => {
                if is_instance(&re, RUNTIME_EXCEPTION) {
                    let message = java_message(&re).ok_or_else(LuceneError::null_pointer)?;
                    if message.starts_with("replica cannot start") {
                        // this is "OK": it means MDW's refusal to delete a segments_N commit point
                        // means we cannot start:
                        LuceneTestCase::assume_true(&message, false);
                    }
                }
                return Err(re);
            }
        }
    };
    system::out_println(&format!(
        "\nINFOS VERSION: {}",
        node.get_current_searching_version()?
    ));

    if do_random_close || do_random_crash {
        let wait_for_ms = if is_primary {
            TestUtil::next_int(&*random(), 20000, 60000)
        } else {
            TestUtil::next_int(&*random(), 5000, 60000)
        };

        let do_close = if !do_random_crash {
            true
        } else if do_random_close {
            random().next_boolean()
        } else {
            false
        };

        if do_close {
            node.message(&format!(
                "top: will close after {} seconds",
                lang::double_to_string(f64::from(wait_for_ms) / 1000.0)
            ));
        } else {
            // This message is pattern-parsed in TestStressNRTReplication, don't change it.
            node.message(&format!(
                "top: {CRASH_MSG_PREFIX}{wait_for_ms} milliseconds"
            ));
        }

        let crasher_node = node.clone();
        let crasher_ss = ss.clone();
        let t = JoinableThread::new(move || {
            close_or_crash(&crasher_node, &crasher_ss, wait_for_ms, do_close)
        });

        if is_primary {
            t.set_name(format!("crasher P{id}"));
        } else {
            t.set_name(format!("crasher R{id}"));
        }

        // So that if node exits naturally, this thread won't prevent process exit:
        t.set_daemon(true);
        t.start();
    }
    system::out_println("\nNODE STARTED");

    // List<Thread> clientThreads = new ArrayList<>();

    // Naive thread-per-connection server:
    loop {
        let socket = match ss.accept().map_err(LuceneError::from) {
            Ok(socket) => socket,
            Err(se) if is_socket_exception(&se) => {
                // when ClientHandler closes our ss we will hit this
                node.message("top: server socket exc; now exit");
                break;
            }
            Err(e) => return Err(e),
        };
        let handler = ClientHandler::new(ss.clone(), node.clone(), socket);
        let thread = Arc::new(JoinableThread::new(move || handler.run()));
        thread.set_daemon(true);
        thread.start();

        CLIENT_THREADS.with(|threads| threads.push(thread));

        // Prune finished client threads:
        CLIENT_THREADS.with(|threads| threads.retain(|t| t.is_alive()));
        // node.message(clientThreads.size() + " client threads are still alive");
    }

    STOP.store(true, Ordering::SeqCst);

    // Make sure all client threads are done, else we get annoying (yet ultimately "harmless")
    // messages about threads still running /
    // lingering for them to finish from the child processes:
    for client_thread in CLIENT_THREADS.with(|threads| threads.clone()) {
        node.message(&format!("top: join clientThread={client_thread}"));
        client_thread.join()?;
        node.message(&format!("top: done join clientThread={client_thread}"));
    }
    node.message("done join all client threads; now close node");
    node.close()
}

/// The `run()` of the crasher thread (`TestSimpleServer.java:300`).
fn close_or_crash(node: &ServerNode, ss: &ServerSocket, wait_for_ms: i32, do_close: bool) {
    let end_time = nano_time() + i64::from(wait_for_ms) * 1_000_000;
    while nano_time() < end_time {
        // `catch (InterruptedException e) {}`.
        let _ = sleep(10);
        if STOP.load(Ordering::SeqCst) {
            break;
        }
    }

    if !STOP.load(Ordering::SeqCst) {
        let seconds = f64::from(wait_for_ms) / 1000.0;
        if do_close {
            node.message(&format!(
                "top: now force close server socket after {} seconds",
                lang::double_to_string(seconds)
            ));
            node.node_core().state.set("top-closing");
            if let Err(ioe) = ss.close() {
                throw_runtime_exception(java_throwable(&ioe.into()));
            }
        } else {
            node.message(&format!(
                "Expecting this JVM (PID: {}) to crash about now (after {} seconds)",
                std::process::id(),
                format_fixed(seconds, 2)
            ));
            // `new CountDownLatch(1).await()`, again after each interrupt: we'll eventually be
            // killed by an outside process.
            loop {
                std::thread::park();
            }
        }
    }
}
