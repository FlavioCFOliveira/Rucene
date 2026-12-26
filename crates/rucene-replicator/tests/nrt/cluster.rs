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

//! A primary and its replicas for the tests Lucene does not have: nodes of
//! either engine ([`cross_engine`](super::cross_engine)), on one host or on
//! several ([`multi_host`](super::multi_host)), and the scenarios those two
//! suites share.
//!
//! [`Cluster::start_node`] follows `TestNRTReplication.startNode`
//! (`TestNRTReplication.java:61`): same system properties in the same order,
//! same parsing of the child's output. It adds `tests.codec=Lucene104`, the
//! default codec of Lucene 10.6.1, because the random codecs of the test
//! framework are not all readable by the other engine, and it retries a node
//! whose port cannot be offered to the other hosts.
//!
//! A [`Node`] that is dropped, by a failure or a panic too, is killed with
//! everything that serves it.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use randomizedtesting::jdk::exception;
use randomizedtesting::jdk::reflect::Method;
use randomizedtesting::jdk::{lang, system};
use randomizedtesting::junit::Assert;
use randomizedtesting::SeedUtils;
use rucene::document::{Document, Store};
use rucene::error::{LuceneError, Result};
use rucene::index::index_file_names::is_codec_file;
use rucene::store::java_nio_file::OutputStream;
use rucene::store::{DataInput, DataOutput};
use rucene::util::nano_time;
use rucene_replicator::nrt::node;
use rucene_test_framework::util::java_exceptions::{java_throwable, rethrow_java};
use rucene_test_framework::util::{LineFileDocs, LuceneTestCase, TestRuleIgnoreTestSuites};

use super::connection::Connection;
use super::cross_engine::java_arguments;
use super::java_lang::{parse_int, runtime_exception, sleep, throw_runtime_exception};
use super::java_process::{
    java_command, runner_arguments, start_child, BufferedReader, ChildCommand, Process,
};
use super::node_process::NodeProcess;
use super::simple_primary_node;
use super::test_nrt_replication::send_replicas_to_primary;
use super::test_stress_nrt_replication::{message, message_since, set_docid};
use super::thread_pumper::{log_time_start_matches, ChildLog, ThreadPumper};
use crate::core_support::random;

/// `public void name() throws Exception` with the body `body`.
pub fn test_method(name: &str, body: impl Fn() -> Result<()> + Send + Sync + 'static) -> Method {
    Method::new(name)
        .throws(&["java.lang.Exception"])
        .body_any(move || body().unwrap_or_else(|e| rethrow_java(e)))
}

/// The longest a node may take to reach a state it was asked for.
const WAIT: Duration = Duration::from_secs(60);

/// How often a node is started when its port cannot be offered to the other
/// hosts.
const START_ATTEMPTS: usize = 5;

/// What the replica prints when a merged segment is copied before the next
/// NRT point (`SimpleReplicaNode.java:337`).
const PRE_COPY_LAUNCHED: &str = "done launching copy job files=";

/// What the replica prints when `ReplicaNode.start` runs the initial sync
/// (`ReplicaNode.java:207`).
const INITIAL_SYNC: &str = "top: init: primary changed while we were down";

/// The engine a node runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    /// Lucene 10.6.1: the Java `TestSimpleServer`.
    Lucene,
    /// This port: `test_simple_server` of this test binary.
    Rucene,
}

impl Engine {
    /// The other engine.
    pub fn other(self) -> Engine {
        match self {
            Engine::Lucene => Engine::Rucene,
            Engine::Rucene => Engine::Lucene,
        }
    }
}

/// Where a node runs and what it runs; `host` indexes the hosts of the
/// [`Cluster`].
#[derive(Clone, Copy, Debug)]
pub struct Place {
    /// The engine.
    pub engine: Engine,
    /// The host.
    pub host: usize,
}

/// The nodes of a scenario at its start.
pub struct Layout {
    /// The primary.
    pub primary: Place,
    /// The replicas, one at least.
    pub replicas: Vec<Place>,
}

/// Something that ends when it is dropped: a tunnel, or what keeps a remote
/// node alive.
pub type Guard = Box<dyn Send>;

/// A child node a [`Host`] started.
pub struct StartedChild {
    /// The local process: the node itself, or the client of its host.
    pub process: Arc<Process>,
    /// The merged output of the node.
    pub output: BufferedReader,
    /// On another host, what keeps the node alive: dropping it kills the node
    /// there. `None` for a node of this host, which
    /// [`Process::destroy`] kills.
    pub lifeline: Option<Guard>,
}

/// A machine that runs nodes.
pub trait Host: Send + Sync {
    /// The name to print.
    fn name(&self) -> String;

    /// The program that runs a Rucene node there.
    ///
    /// # Errors
    ///
    /// The failure to find it.
    fn rucene_program(&self) -> Result<String>;

    /// The working and temporary directory of the nodes.
    fn child_temp_dir(&self) -> String;

    /// Creates an empty directory for an index; it is removed after the
    /// suite.
    ///
    /// # Errors
    ///
    /// The failure to create it.
    fn create_directory(&self, prefix: &str) -> Result<String>;

    /// `Node.globalStartNS` on the clock of the host.
    fn global_start_ns(&self) -> i64;

    /// Starts `child`.
    ///
    /// # Errors
    ///
    /// The failure to start it.
    fn start(&self, child: &ChildCommand) -> Result<StartedChild>;

    /// Makes the loopback port `port` of this host the same port of the
    /// parent's host; `None` when it already is.
    ///
    /// # Errors
    ///
    /// The port is in use on the parent's host, or the host is unreachable.
    fn export_port(&self, port: i32) -> Result<Option<Guard>>;

    /// Makes the loopback port `port` of the parent's host the same port of
    /// this host; `None` when it already is.
    ///
    /// # Errors
    ///
    /// The port is in use on this host, or the host is unreachable.
    fn import_port(&self, port: i32) -> Result<Option<Guard>>;

    /// The index files (`IndexFileNames.CODEC_FILE_PATTERN`, so neither
    /// `write.lock` nor `segments_N`) in `directory`, each with its content
    /// or a checksum of it. A file that disappears meanwhile is left out.
    ///
    /// # Errors
    ///
    /// The failure to read the directory.
    fn index_files(&self, directory: &str) -> Result<BTreeMap<String, Vec<u8>>>;
}

/// What [`LocalHost::index_files`](Host::index_files) returns for a file. All
/// the hosts of a cluster return the same.
#[derive(Clone, Copy)]
pub enum FileValue {
    /// Its bytes.
    Content,
    /// Its SHA-256, by the command every host runs ([`checksum_script`]).
    Checksum,
}

/// The parent's host.
pub struct LocalHost {
    temp_dir: String,
    value: FileValue,
}

impl LocalHost {
    /// The parent's host, with a new `childTempDir`.
    pub fn new(value: FileValue) -> LocalHost {
        LocalHost {
            temp_dir: local_directory("child"),
            value,
        }
    }
}

/// `createTempDir(prefix)`, as the operating system names it.
fn local_directory(prefix: &str) -> String {
    let path = LuceneTestCase::create_temp_dir_prefix(prefix);
    path.to_file().display().to_string()
}

impl Host for LocalHost {
    fn name(&self) -> String {
        "local".to_string()
    }

    fn rucene_program(&self) -> Result<String> {
        java_command()
    }

    fn child_temp_dir(&self) -> String {
        self.temp_dir.clone()
    }

    fn create_directory(&self, prefix: &str) -> Result<String> {
        Ok(local_directory(prefix))
    }

    fn global_start_ns(&self) -> i64 {
        node::GLOBAL_START_NS.load(Ordering::SeqCst)
    }

    fn start(&self, child: &ChildCommand) -> Result<StartedChild> {
        let (process, output) = start_child(child)?;
        Ok(StartedChild {
            process,
            output,
            lifeline: None,
        })
    }

    fn export_port(&self, _port: i32) -> Result<Option<Guard>> {
        Ok(None)
    }

    fn import_port(&self, _port: i32) -> Result<Option<Guard>> {
        Ok(None)
    }

    fn index_files(&self, directory: &str) -> Result<BTreeMap<String, Vec<u8>>> {
        if matches!(self.value, FileValue::Checksum) {
            let output = Command::new("sh")
                .args(["-c", &checksum_script(directory)])
                .output()?;
            if !output.status.success() {
                return Err(runtime_exception(format!(
                    "cannot list {directory}: {}",
                    String::from_utf8_lossy(&output.stderr)
                )));
            }
            return parse_checksums(&String::from_utf8_lossy(&output.stdout));
        }
        let mut files = BTreeMap::new();
        for entry in Path::new(directory).read_dir()? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_codec_file(&name) || !entry.path().is_file() {
                continue;
            }
            match std::fs::read(entry.path()) {
                Ok(content) => files.insert(name, content),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(e.into()),
            };
        }
        Ok(files)
    }
}

/// `text` as one word of a POSIX shell.
pub fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// The shell script that prints the SHA-256 of each index file of
/// `directory`, in the format of `sha256sum`.
pub fn checksum_script(directory: &str) -> String {
    format!(
        r#"cd {} || exit 1
for f in _*; do [ -f "$f" ] && sha256sum "$f" 2>/dev/null; done
exit 0"#,
        sh_quote(directory)
    )
}

/// What [`checksum_script`] printed, by file name.
///
/// # Errors
///
/// A line that is not one of `sha256sum`.
pub fn parse_checksums(output: &str) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    for line in output.lines() {
        // "<64 hexadecimal digits>  <name>".
        match line.split_once("  ") {
            Some((sum, name)) if sum.len() == 64 => {
                if is_codec_file(name) {
                    files.insert(name.to_string(), sum.as_bytes().to_vec());
                }
            }
            _ => return Err(runtime_exception(format!("not a checksum: {line}"))),
        }
    }
    Ok(files)
}

/// The lines a node printed.
#[derive(Clone, Default)]
struct NodeOutput(Arc<Mutex<Vec<String>>>);

impl NodeOutput {
    /// Keeps `line`, and prints it as `startNode` and `ThreadPumper` do.
    fn add(&self, line: &str, print: impl FnOnce(&str)) {
        if log_time_start_matches(line) {
            // Already a well-formed log output:
            system::out_println(line);
        } else {
            print(line);
        }
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(line.to_string());
    }

    fn len(&self) -> usize {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    /// Whether a line after the first `skip` contains `text`.
    fn contains(&self, skip: usize, text: &str) -> bool {
        let lines = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        lines.iter().skip(skip).any(|line| line.contains(text))
    }
}

/// The `Writer` the pumper of a node writes to: it splits lines again and
/// gives them to a [`NodeOutput`].
struct OutputLines {
    output: NodeOutput,
    line: Vec<u8>,
    start_time_ns: i64,
}

impl OutputStream for OutputLines {
    fn write_byte(&mut self, b: i32) -> io::Result<()> {
        self.write(&[b as u8], 0, 1)
    }

    fn write(&mut self, b: &[u8], off: usize, len: usize) -> io::Result<()> {
        self.line.extend_from_slice(&b[off..off + len]);
        while let Some(end) = self.line.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.line.drain(..=end).collect();
            let start_time_ns = self.start_time_ns;
            self.output
                .add(&String::from_utf8_lossy(&line[..end]), |line| {
                    message_since(line, start_time_ns)
                });
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn close(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn stream_to_string(&self) -> String {
        "OutputLines".to_string()
    }
}

/// The process of a node and what serves it: dropping it kills the node, on
/// its host, then ends its tunnels.
struct Running {
    process: Arc<Process>,
    lifeline: Option<Guard>,
    tunnels: Vec<Guard>,
    /// `willCrash`: whether an exit status other than 0 is expected.
    will_crash: Arc<AtomicBool>,
}

impl Running {
    fn kill(&mut self) {
        if self.process.is_alive() {
            self.will_crash.store(true, Ordering::SeqCst);
            match self.lifeline.take() {
                Some(lifeline) => drop(lifeline),
                None => self.process.destroy(),
            }
            // Only an interrupt of this thread ends the wait early; the node
            // is dying all the same.
            let _ = self.process.wait_for();
        }
        self.lifeline = None;
        self.tunnels.clear();
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.kill();
    }
}

/// A running node.
pub struct Node {
    /// Where it runs, and what.
    pub place: Place,
    /// Its index directory, on its host.
    pub path: String,
    /// The handle the ported tests use.
    pub process: NodeProcess,
    running: Running,
    output: NodeOutput,
}

impl Node {
    /// Kills the node on its host.
    ///
    /// # Errors
    ///
    /// Those of [`NodeProcess::crash`].
    pub fn crash(&mut self) -> Result<()> {
        message(&format!("top: kill {}", self.process));
        self.running.kill();
        self.process.crash()
    }

    /// Asks the node to close, and checks that it ends without a failure,
    /// which includes the `CheckIndex` it runs when it closes its directory.
    ///
    /// # Errors
    ///
    /// Those of [`NodeProcess::close`].
    pub fn close(&mut self) -> Result<()> {
        self.process.close()?;
        Assert::assert_equals_msg(
            Some(&format!("exit value of {}", self.process)),
            0,
            self.running.process.exit_value(),
        );
        self.running.lifeline = None;
        self.running.tunnels.clear();
        Ok(())
    }

    /// The number of lines the node printed so far, for
    /// [`wait_for_output`](Self::wait_for_output).
    pub fn output_len(&self) -> usize {
        self.output.len()
    }

    /// Waits until the node has printed `text`, not counting its first `skip`
    /// lines.
    ///
    /// # Errors
    ///
    /// `InterruptedException`; it fails the test after [`WAIT`].
    pub fn wait_for_output(&self, skip: usize, text: &str) -> Result<()> {
        let start = Instant::now();
        while !self.output.contains(skip, text) {
            if start.elapsed() > WAIT {
                Assert::fail(&format!("{} did not print \"{text}\"", self.process));
            }
            sleep(1)?;
        }
        Ok(())
    }

    /// The version and the hit count of `CMD_SEARCH_ALL`.
    fn search_all(&self) -> Result<(i64, i32)> {
        Connection::with(self.process.tcp_port, |c| {
            c.out.write_byte(simple_primary_node::CMD_SEARCH_ALL)?;
            c.flush()?;
            Ok((c.r#in.read_v_long()?, c.r#in.read_v_int()?))
        })
    }

    /// The version and the hit count of `CMD_MARKER_SEARCH`.
    fn marker_search(&self, at_least: i32) -> Result<(i64, i32)> {
        Connection::with(self.process.tcp_port, |c| {
            c.out.write_byte(simple_primary_node::CMD_MARKER_SEARCH)?;
            c.out.write_v_int(at_least)?;
            c.flush()?;
            Ok((c.r#in.read_v_long()?, c.r#in.read_v_int()?))
        })
    }

    /// `waitForVersionAndHits` (`TestNRTReplication.java:970`) without the
    /// hits, and with a limit, so that a lost NRT point fails the test
    /// instead of hanging it.
    fn wait_for_version(&self, expected: i64) -> Result<()> {
        let start = Instant::now();
        loop {
            let (version, _) = self.search_all()?;
            if version == expected {
                return Ok(());
            }
            Assert::assert_true_msg(
                &format!("{} searches {version}, after {expected}", self.process),
                version < expected,
            );
            if start.elapsed() > WAIT {
                Assert::fail(&format!(
                    "{} still searches {version}, not {expected}",
                    self.process
                ));
            }
            sleep(10)?;
        }
    }
}

/// What a node is started as.
#[derive(Clone, Copy)]
pub enum Role {
    /// A primary, with its `forcePrimaryVersion` (-1 for none).
    Primary(i64),
    /// A replica of the primary at this port.
    Replica(i32),
}

/// The primary and the replicas of a scenario.
pub struct Group {
    /// The primary.
    pub primary: Node,
    /// The live replicas.
    pub replicas: Vec<Node>,
}

/// The hosts, the documents that must be searchable, and the counters of
/// `TestNRTReplication`.
pub struct Cluster {
    hosts: Vec<Arc<dyn Host>>,
    java_class_path: String,
    node_start_counter: i64,
    next_primary_gen: i64,
    last_primary_gen: i64,
    docs: LineFileDocs,
    next_doc_id: usize,
    /// The `docid` of each live document; those of the marker documents start
    /// with `m`.
    live: BTreeSet<String>,
}

impl Cluster {
    /// A cluster without nodes. `hosts[0]` is the parent's host, the only one
    /// that runs Java nodes, on `java_class_path`.
    ///
    /// # Errors
    ///
    /// The failure to open the documents.
    pub fn new(hosts: Vec<Arc<dyn Host>>, java_class_path: &str) -> Result<Cluster> {
        node::GLOBAL_START_NS.store(nano_time(), Ordering::SeqCst);
        Ok(Cluster {
            hosts,
            java_class_path: java_class_path.to_string(),
            node_start_counter: 0,
            next_primary_gen: 0,
            last_primary_gen: 0,
            docs: LineFileDocs::with_default_file(&*random())?,
            next_doc_id: 0,
            live: BTreeSet::new(),
        })
    }

    /// The generation of the last primary started.
    pub fn primary_gen(&self) -> i64 {
        self.last_primary_gen
    }

    /// The index files of `node`; see [`Host::index_files`].
    ///
    /// # Errors
    ///
    /// The failure to read them.
    pub fn index_files(&self, node: &Node) -> Result<BTreeMap<String, Vec<u8>>> {
        self.hosts[node.place.host].index_files(&node.path)
    }

    /// Starts a node on a new directory.
    ///
    /// # Errors
    ///
    /// Those of [`start_node`](Self::start_node).
    pub fn start_new_node(&mut self, place: Place, id: i32, role: Role) -> Result<Node> {
        let path = self.hosts[place.host].create_directory(&format!("node{id}"))?;
        self.start_node(place, id, &path, role)
    }

    /// Starts a node on the directory `path` of its host, and makes its port
    /// reachable from every host. A port that is in use on one of them is a
    /// failed start: the node is killed and started again.
    ///
    /// # Errors
    ///
    /// `RuntimeException` when the node ends before `NODE STARTED`, or when
    /// no start gave a port free on every host.
    pub fn start_node(&mut self, place: Place, id: i32, path: &str, role: Role) -> Result<Node> {
        for _ in 0..START_ATTEMPTS {
            if let Some(node) = self.try_start_node(place, id, path, role)? {
                return Ok(node);
            }
        }
        Err(runtime_exception(format!(
            "node {id}: no port could be offered to every host in {START_ATTEMPTS} starts"
        )))
    }

    /// The system properties `startNode` gives a child, in its order.
    fn properties(
        &mut self,
        host: &dyn Host,
        id: i32,
        path: &str,
        role: Role,
    ) -> Vec<(String, String)> {
        let mut properties = Vec::new();
        let mut add = |name: &str, value: String| properties.push((name.to_string(), value));
        let my_primary_gen = match role {
            Role::Replica(primary_tcp_port) => {
                add(
                    "tests.nrtreplication.primaryTCPPort",
                    primary_tcp_port.to_string(),
                );
                self.last_primary_gen
            }
            Role::Primary(_) => {
                self.last_primary_gen = self.next_primary_gen;
                self.next_primary_gen += 1;
                self.last_primary_gen
            }
        };
        add(
            "tests.nrtreplication.primaryGen",
            my_primary_gen.to_string(),
        );
        add("tests.nrtreplication.closeorcrash", "false".to_string());
        add("tests.nrtreplication.node", "true".to_string());
        add("tests.nrtreplication.nodeid", id.to_string());
        add(
            "tests.nrtreplication.startNS",
            host.global_start_ns().to_string(),
        );
        add("tests.nrtreplication.indexpath", path.to_string());
        add("tests.nrtreplication.checkonclose", "true".to_string());
        if let Role::Primary(force_primary_version) = role {
            add("tests.nrtreplication.isPrimary", "true".to_string());
            add(
                "tests.nrtreplication.forcePrimaryVersion",
                force_primary_version.to_string(),
            );
        }
        add(
            TestRuleIgnoreTestSuites::PROPERTY_RUN_NESTED,
            "true".to_string(),
        );
        // Not in `startNode`: see the module docs.
        add("tests.codec", "Lucene104".to_string());
        self.node_start_counter += 1;
        let seed = random().next_long().wrapping_mul(self.node_start_counter);
        add("tests.seed", SeedUtils::format_seed(seed));
        add("java.io.tmpdir", host.child_temp_dir());
        properties
    }

    /// One start of [`start_node`](Self::start_node); `None` when the port
    /// could not be offered to every host.
    fn try_start_node(
        &mut self,
        place: Place,
        id: i32,
        path: &str,
        role: Role,
    ) -> Result<Option<Node>> {
        let host = Arc::clone(&self.hosts[place.host]);
        let properties = self.properties(&*host, id, path, role);
        let directory = host.child_temp_dir().into();
        let child = match place.engine {
            Engine::Rucene => ChildCommand {
                program: host.rucene_program()?,
                arguments: runner_arguments().to_vec(),
                properties,
                directory,
            },
            Engine::Lucene => {
                Assert::assert_equals_msg(Some("a Java node runs locally"), 0, place.host);
                ChildCommand {
                    program: "java".to_string(),
                    arguments: java_arguments(&self.java_class_path, &properties),
                    properties: Vec::new(),
                    directory,
                }
            }
        };
        message(&format!(
            "child process on {}: {} {:?} {:?}",
            host.name(),
            child.program,
            child.arguments,
            child.properties
        ));
        let StartedChild {
            process,
            output: mut reader,
            lifeline,
        } = host.start(&child)?;
        // From here on, whatever leaves this method without the node kills it.
        let mut running = Running {
            process: Arc::clone(&process),
            lifeline,
            tunnels: Vec::new(),
            will_crash: Arc::default(),
        };

        let output = NodeOutput::default();
        let mut tcp_port = -1;
        let mut init_commit_version = -1i64;
        let mut init_infos_version = -1i64;
        loop {
            let Some(l) = reader.read_line()? else {
                process.wait_for()?;
                return Err(runtime_exception(format!(
                    "node {id} on {} failed to start: exit value={}",
                    host.name(),
                    process.exit_value()
                )));
            };
            output.add(&l, message);
            if let Some(port) = l.strip_prefix("PORT: ") {
                tcp_port = parse_int(lang::trim(port))?;
                // Before the node goes on: the primary may connect to a
                // replica that is still starting.
                match self.offer_port(place.host, tcp_port) {
                    Ok(tunnels) => running.tunnels = tunnels,
                    Err(e) => {
                        message(&format!(
                            "top: node={id}: port {tcp_port} is not free on every host: {}",
                            java_throwable(&e)
                        ));
                        return Ok(None);
                    }
                }
            } else if let Some(version) = l.strip_prefix("COMMIT VERSION: ") {
                init_commit_version = i64::from(parse_int(lang::trim(version))?);
            } else if let Some(version) = l.strip_prefix("INFOS VERSION: ") {
                init_infos_version = i64::from(parse_int(lang::trim(version))?);
            } else if l.starts_with("NODE STARTED") {
                break;
            }
        }

        let node_closing = Arc::new(AtomicBool::new(false));
        let will_crash = Arc::clone(&running.will_crash);
        let ended = Arc::clone(&process);
        let pumper = ThreadPumper::start(
            move || {
                if let Err(t) = ended.wait_for() {
                    throw_runtime_exception(java_throwable(&t));
                }
                let exit_value = ended.exit_value();
                let will_crash = will_crash.load(Ordering::SeqCst);
                message(&format!("exit value={exit_value} willCrash={will_crash}"));
                if exit_value != 0 && !will_crash {
                    // should fail test
                    exception::runtime(format!(
                        "node {id} process had unexpected non-zero exit status={exit_value}"
                    ));
                }
            },
            reader,
            system::out(),
            Some(Arc::new(ChildLog::new(Box::new(OutputLines {
                output: output.clone(),
                line: Vec::new(),
                start_time_ns: nano_time(),
            })))),
            Arc::clone(&node_closing),
        );
        pumper.set_name(format!("pump{id}"));

        message(&format!(
            "top: node={id} ({:?} on {}) started at tcpPort={tcp_port} \
             initCommitVersion={init_commit_version} initInfosVersion={init_infos_version}",
            place.engine,
            host.name()
        ));
        Ok(Some(Node {
            place,
            path: path.to_string(),
            process: NodeProcess::new(
                process,
                id,
                tcp_port,
                pumper,
                matches!(role, Role::Primary(_)),
                init_commit_version,
                init_infos_version,
                node_closing,
                None,
            ),
            running,
            output,
        }))
    }

    /// Makes `port` of `hosts[owner]` reachable from every other host, under
    /// the same number, because the protocol sends port numbers to the nodes.
    fn offer_port(&self, owner: usize, port: i32) -> Result<Vec<Guard>> {
        let mut tunnels = Vec::new();
        tunnels.extend(self.hosts[owner].export_port(port)?);
        for (i, host) in self.hosts.iter().enumerate() {
            if i != owner {
                tunnels.extend(host.import_port(port)?);
            }
        }
        Ok(tunnels)
    }

    /// Starts the nodes of `layout` on new directories and tells the primary
    /// its replicas.
    ///
    /// # Errors
    ///
    /// Those of [`start_node`](Self::start_node) and of the connection.
    pub fn start(&mut self, layout: &Layout) -> Result<Group> {
        let primary = self.start_new_node(layout.primary, 0, Role::Primary(-1))?;
        let mut replicas = Vec::new();
        for (place, id) in layout.replicas.iter().zip(1..) {
            let role = Role::Replica(primary.process.tcp_port);
            replicas.push(self.start_new_node(*place, id, role)?);
        }
        let group = Group { primary, replicas };
        group.send_replicas()?;
        Ok(group)
    }

    /// Runs `body` over a connection of `primary` in indexing mode.
    fn indexing(
        &mut self,
        primary: &Node,
        body: impl FnOnce(&mut Cluster, &mut Connection) -> Result<()>,
    ) -> Result<()> {
        Connection::with(primary.process.tcp_port, |c| {
            c.out.write_byte(simple_primary_node::CMD_INDEXING)?;
            body(self, c)?;
            c.out.write_byte(simple_primary_node::CMD_INDEXING_DONE)?;
            c.flush()?;
            Assert::assert_equals(1, c.r#in.read_byte()?);
            Ok(())
        })
    }

    /// Adds `count` documents of `LineFileDocs`, and one marker document
    /// after every five.
    ///
    /// # Errors
    ///
    /// The connection's.
    pub fn add_documents(&mut self, primary: &Node, count: usize) -> Result<()> {
        self.indexing(primary, |cluster, c| {
            for _ in 0..count {
                let id = cluster.next_doc_id;
                cluster.next_doc_id += 1;
                let docid = id.to_string();
                let doc = cluster.docs.next_doc()?;
                set_docid(&mut doc.borrow_mut(), &docid)?;
                primary
                    .process
                    .add_or_update_document(c, &doc.borrow(), false)?;
                cluster.live.insert(docid);
                if id % 5 == 4 {
                    let docid = format!("m{id}");
                    let mut doc = Document::new();
                    for (name, value) in [("docid", docid.as_str()), ("marker", "marker")] {
                        doc.add(LuceneTestCase::new_string_field(name, value, Store::YES));
                    }
                    primary.process.add_or_update_document(c, &doc, false)?;
                    cluster.live.insert(docid);
                }
            }
            Ok(())
        })
    }

    /// Adds `count` documents whose body has at least `body_len` bytes, so
    /// that copying them takes time.
    ///
    /// # Errors
    ///
    /// The connection's.
    pub fn add_large_documents(
        &mut self,
        primary: &Node,
        count: usize,
        body_len: usize,
    ) -> Result<()> {
        self.indexing(primary, |cluster, c| {
            for _ in 0..count {
                let mut body = String::new();
                while body.len() < body_len {
                    let doc = cluster.docs.next_doc()?;
                    let text = doc.borrow().get("body");
                    body.push_str(&text.ok_or_else(LuceneError::null_pointer)?);
                    body.push(' ');
                }
                let docid = cluster.next_doc_id.to_string();
                cluster.next_doc_id += 1;
                let mut doc = Document::new();
                doc.add(LuceneTestCase::new_string_field(
                    "docid",
                    &docid,
                    Store::YES,
                ));
                doc.add(LuceneTestCase::new_text_field("body", &body, Store::YES));
                primary.process.add_or_update_document(c, &doc, false)?;
                cluster.live.insert(docid);
            }
            Ok(())
        })
    }

    /// Replaces `updates` live documents and deletes `deletes` others and one
    /// marker document.
    fn update_and_delete(&mut self, primary: &Node, updates: usize, deletes: usize) -> Result<()> {
        self.indexing(primary, |cluster, c| {
            let (markers, docids): (Vec<String>, Vec<String>) =
                cluster.live.iter().cloned().partition(|id| is_marker(id));
            for docid in &docids[..updates] {
                let doc = cluster.docs.next_doc()?;
                set_docid(&mut doc.borrow_mut(), docid)?;
                primary
                    .process
                    .add_or_update_document(c, &doc.borrow(), true)?;
            }
            for docid in docids[updates..updates + deletes]
                .iter()
                .chain(&markers[..1])
            {
                primary.process.delete_document(c, docid)?;
                cluster.live.remove(docid);
            }
            Ok(())
        })
    }

    /// Flushes `group.primary`, which pushes a new NRT point to its replicas,
    /// checks every node ([`check`](Self::check)) and returns the version.
    ///
    /// # Errors
    ///
    /// The connection's.
    pub fn flush(&self, group: &Group) -> Result<i64> {
        let version = group.primary.process.flush(self.marker_count())?;
        Assert::assert_true_msg(
            &format!("nothing was flushed: version={version}"),
            version > 0,
        );
        self.check(group, version)?;
        Ok(version)
    }

    fn marker_count(&self) -> i32 {
        self.live.iter().filter(|id| is_marker(id)).count() as i32
    }

    /// Waits until each replica searches `version`, then checks that every
    /// node searches it, with the live documents and the live markers, and
    /// that each index file two nodes hold under one name is the same.
    ///
    /// # Errors
    ///
    /// The connection's, and the failure to read a directory.
    pub fn check(&self, group: &Group, version: i64) -> Result<()> {
        for replica in &group.replicas {
            replica.wait_for_version(version)?;
        }
        let markers = self.marker_count();
        for node in group.nodes() {
            for (what, expected, found) in [
                ("all", self.live.len() as i32, node.search_all()?),
                ("marker", markers, node.marker_search(markers)?),
            ] {
                Assert::assert_equals_msg(
                    Some(&format!("version of {} ({what})", node.process)),
                    version,
                    found.0,
                );
                Assert::assert_equals_msg(
                    Some(&format!("hits of {} ({what})", node.process)),
                    expected,
                    found.1,
                );
            }
        }
        self.check_files(group)
    }

    /// The comparison of the files.
    ///
    /// The primary is read last: a replica gets a file under its final name
    /// only when it is complete, whereas the primary may be writing a merged
    /// segment, which must not be read before the replica's copy of it.
    fn check_files(&self, group: &Group) -> Result<()> {
        let nodes: Vec<&Node> = group.replicas.iter().chain([&group.primary]).collect();
        let mut listings = Vec::new();
        for node in &nodes {
            listings.push(self.index_files(node)?);
        }
        for (i, files) in listings.iter().enumerate() {
            for (j, others) in listings.iter().enumerate().skip(i + 1) {
                let mut common = 0;
                for (name, value) in files {
                    if let Some(other) = others.get(name) {
                        common += 1;
                        Assert::assert_true_msg(
                            &format!(
                                "file {name} of {} differs from that of {}",
                                nodes[i].process, nodes[j].process
                            ),
                            value == other,
                        );
                    }
                }
                Assert::assert_true_msg(
                    &format!(
                        "{} and {} have no index file in common",
                        nodes[i].process, nodes[j].process
                    ),
                    common > 0 || self.live.is_empty(),
                );
            }
        }
        Ok(())
    }

    /// Commits and closes every node, the replicas first.
    ///
    /// # Errors
    ///
    /// The connection's.
    pub fn finish(&self, mut group: Group) -> Result<()> {
        group.primary.process.commit()?;
        for replica in &mut group.replicas {
            replica.process.commit()?;
            replica.close()?;
        }
        group.primary.close()
    }

    /// Commits and closes `node`.
    ///
    /// # Errors
    ///
    /// The connection's.
    pub fn stop(&self, node: &mut Node) -> Result<()> {
        node.process.commit()?;
        node.close()
    }

    // --- the scenarios both suites run ---

    /// Index, flush, replicate: the same version and hit count on every node.
    ///
    /// # Errors
    ///
    /// A node's failure.
    pub fn replicate(&mut self, layout: &Layout) -> Result<Group> {
        let group = self.start(layout)?;
        for _ in 0..2 {
            self.add_documents(&group.primary, 10)?;
            self.flush(&group)?;
        }
        Ok(group)
    }

    /// Several flushes with merges forced, so that merged segments are
    /// pre-copied (`CMD_PRE_COPY_MERGE`).
    ///
    /// # Errors
    ///
    /// A node's failure.
    pub fn replicate_merges(&mut self, layout: &Layout) -> Result<Group> {
        let group = self.start(layout)?;
        for _ in 0..4 {
            self.add_documents(&group.primary, 10)?;
            self.flush(&group)?;
        }
        for _ in 0..2 {
            // Documents not flushed yet, so that there is a segment to merge
            // whatever merges the writer already ran.
            self.add_documents(&group.primary, 5)?;
            let skip: Vec<usize> = group.replicas.iter().map(Node::output_len).collect();
            self.indexing(&group.primary, |_, c| group.primary.process.force_merge(c))?;
            for (replica, skip) in group.replicas.iter().zip(skip) {
                replica.wait_for_output(skip, PRE_COPY_LAUNCHED)?;
            }
            self.flush(&group)?;
        }
        Ok(group)
    }

    /// Updates, deletes, and delete-all.
    ///
    /// # Errors
    ///
    /// A node's failure.
    pub fn replicate_updates_and_deletes(&mut self, layout: &Layout) -> Result<Group> {
        let group = self.start(layout)?;
        self.add_documents(&group.primary, 20)?;
        self.flush(&group)?;

        self.update_and_delete(&group.primary, 5, 3)?;
        self.flush(&group)?;

        self.indexing(&group.primary, |_, c| {
            group.primary.process.delete_all_documents(c)
        })?;
        self.live.clear();
        self.flush(&group)?;

        self.add_documents(&group.primary, 10)?;
        self.flush(&group)?;
        Ok(group)
    }

    /// Promotion: the primary stops, by a kill when `crash`, and a node of
    /// the first replica's engine starts as primary on that replica's
    /// directory with a higher `forcePrimaryVersion`. The old primary comes
    /// back as a replica.
    ///
    /// # Errors
    ///
    /// A node's failure.
    pub fn promote_replica(&mut self, layout: &Layout, crash: bool) -> Result<Group> {
        let Group {
            mut primary,
            mut replicas,
        } = {
            let group = self.start(layout)?;
            self.add_documents(&group.primary, 10)?;
            self.flush(&group)?;
            group
        };
        if crash {
            primary.crash()?;
        } else {
            primary.close()?;
        }

        let mut promoted = replicas.remove(0);
        let (version, _) = promoted.search_all()?;
        self.stop(&mut promoted)?;
        let new_primary = self.start_node(
            promoted.place,
            promoted.process.id,
            &promoted.path,
            Role::Primary(version + 1),
        )?;
        let mut group = Group {
            primary: new_primary,
            replicas: Vec::new(),
        };
        let forced = group.primary.process.init_infos_version;
        Assert::assert_true_msg(
            &format!("version {forced} of the new primary is not above {version}"),
            forced > version,
        );
        // Nothing was lost.
        self.check(&group, forced)?;

        let old_primary = self.start_node(
            primary.place,
            primary.process.id,
            &primary.path,
            Role::Replica(group.primary.process.tcp_port),
        )?;
        group.replicas.push(old_primary);
        group.replicas.append(&mut replicas);
        group.send_replicas()?;
        self.add_documents(&group.primary, 10)?;
        self.flush(&group)?;
        Ok(group)
    }

    /// The replica is committed and restarted, and replicates again.
    ///
    /// # Errors
    ///
    /// A node's failure.
    pub fn restart_replica(&mut self, layout: &Layout) -> Result<Group> {
        let mut group = self.start(layout)?;
        self.add_documents(&group.primary, 10)?;
        let version = self.flush(&group)?;

        let mut replica = group.replicas.remove(0);
        self.stop(&mut replica)?;
        group.send_replicas()?;
        let replica = self.start_node(
            replica.place,
            replica.process.id,
            &replica.path,
            Role::Replica(group.primary.process.tcp_port),
        )?;
        // On startup the replica searches the last commit:
        Assert::assert_equals(version, replica.process.init_infos_version);
        group.replicas.push(replica);
        self.check(&group, version)?;

        group.send_replicas()?;
        self.add_documents(&group.primary, 10)?;
        self.flush(&group)?;
        Ok(group)
    }

    /// The replica is down during indexing, and restarted after a change of
    /// primary, so that it runs the initial sync of `ReplicaNode.start`.
    ///
    /// # Errors
    ///
    /// A node's failure.
    pub fn restart_replica_after_primary_change(&mut self, layout: &Layout) -> Result<Group> {
        let mut group = self.start(layout)?;
        self.add_documents(&group.primary, 10)?;
        self.flush(&group)?;

        let mut replica = group.replicas.remove(0);
        self.stop(&mut replica)?;
        group.send_replicas()?;
        self.add_documents(&group.primary, 10)?;
        let version = self.flush(&group)?;

        self.stop(&mut group.primary)?;
        group.primary = self.start_node(
            group.primary.place,
            group.primary.process.id,
            &group.primary.path,
            Role::Primary(version + 1),
        )?;
        self.add_documents(&group.primary, 10)?;
        let version = self.flush(&group)?;

        let replica = self.start_node(
            replica.place,
            replica.process.id,
            &replica.path,
            Role::Replica(group.primary.process.tcp_port),
        )?;
        // No NRT point was sent: the start copied everything.
        replica.wait_for_output(0, INITIAL_SYNC)?;
        Assert::assert_equals(version, replica.process.init_infos_version);
        group.replicas.push(replica);
        self.check(&group, version)?;

        group.send_replicas()?;
        self.add_documents(&group.primary, 10)?;
        self.flush(&group)?;
        Ok(group)
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        self.docs.close();
    }
}

/// Whether `docid` is that of a marker document.
fn is_marker(docid: &str) -> bool {
    docid.starts_with('m')
}

impl Group {
    /// The primary, then the replicas.
    pub fn nodes(&self) -> impl Iterator<Item = &Node> {
        std::iter::once(&self.primary).chain(&self.replicas)
    }

    /// `sendReplicasToPrimary`: tells the primary its live replicas.
    ///
    /// # Errors
    ///
    /// The connection's.
    pub fn send_replicas(&self) -> Result<()> {
        let replicas: Vec<&NodeProcess> = self.replicas.iter().map(|r| &r.process).collect();
        send_replicas_to_primary(&self.primary.process, &replicas)
    }
}
