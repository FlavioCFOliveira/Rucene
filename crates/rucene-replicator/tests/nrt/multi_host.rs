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

//! Replication between separate machines, as in real use: the primary and its
//! two replicas run on different hosts, under this one parent. Lucene's tests
//! run every node on one host.
//!
//! # Running it
//!
//! * `RUCENE_REPLICATOR_HOSTS`: the SSH destinations of the remote hosts,
//!   separated by commas (`user@host` or a `Host` of the SSH configuration).
//!   The first three are used; with fewer, the parent's host takes the place
//!   that is missing, so two give three different hosts. **Without the
//!   variable every node runs on the parent's host**, and the test needs
//!   neither `ssh` nor a network.
//! * `RUCENE_REPLICATOR_SSH_OPTIONS`: more options for each `ssh` command,
//!   separated by blanks, such as `-i <identity file> -p 2222`. Whatever else
//!   `ssh` needs (user, identity file, known hosts) comes from the user's SSH
//!   configuration. `ssh` never prompts (`BatchMode`), so the key must be
//!   usable without a password and the host key already known.
//!
//! A remote host needs the architecture and at least the glibc of the
//! parent's host, because it runs a copy of this test binary; `sha256sum`;
//! `systemd-run --user`; room for the binary in the home directory; and an
//! SSH server that allows TCP forwarding and does not force `GatewayPorts
//! yes`. The scenarios with a Lucene node need what
//! [`cross_engine`](super::cross_engine) needs, on the parent's host only.
//!
//! # How the nodes reach each other
//!
//! `Connection` and `TestSimpleServer` use the loopback address only, and stay
//! as they are. When a node prints `PORT: P`, the loopback port P of every
//! other host is forwarded to it by an SSH tunnel, with the same number,
//! because the protocol sends port numbers to the nodes. Every tunnel ends at
//! the parent's host, so the remote hosts need no access to each other, and
//! no port is open to the network.
//!
//! # What is left behind
//!
//! Nothing. Everything on a remote host hangs from an SSH session whose
//! standard input the parent holds:
//!
//! * a node runs under a shell that kills it when that input ends;
//! * a tunnel ends with its `ssh` client, which ends with that input;
//! * the only directory the test creates on a host belongs to one more
//!   session, which kills what still runs from the directory and removes it
//!   when its input ends ([`REMOTE_DIRECTORY`]).
//!
//! The input ends when the guard of the parent is dropped, by a failure or a
//! panic too, when the parent is killed, and when the connection is lost.

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};

use randomizedtesting::jdk::reflect::{Class, Method};
use randomizedtesting::junit::{AfterClass, Assert, BeforeClass};
use rucene::error::{LuceneError, Result};
use rucene::util::nano_time;
use rucene_replicator::nrt::node;
use rucene_test_framework::util::java_exceptions::rethrow_java;
use rucene_test_framework::util::lucene_test_case::SuppressSysoutChecks;

use super::cluster::{
    checksum_script, parse_checksums, sh_quote, test_method, Cluster, Engine, FileValue, Group,
    Guard, Host, Layout, LocalHost, Place, Role, StartedChild,
};
use super::cross_engine::compile_java_nodes;
use super::java_lang::runtime_exception;
use super::java_process::{java_command, ChildCommand, Process};
use super::test_stress_nrt_replication::message;
use crate::core_support::class_annotated;

/// The SSH destinations of the remote hosts, separated by commas.
const HOSTS_VARIABLE: &str = "RUCENE_REPLICATOR_HOSTS";

/// More options for `ssh`, separated by blanks.
const SSH_OPTIONS_VARIABLE: &str = "RUCENE_REPLICATOR_SSH_OPTIONS";

/// The memory cap of a remote node: Java's children run with `-Xmx512m`.
const NODE_MEMORY_MAX: &str = "1G";

/// The name of the copy of this binary on a remote host.
const REMOTE_BINARY: &str = "replicator_tests";

/// How many replicas are killed until one is killed during a copy.
const KILL_ROUNDS: usize = 6;

/// The options every `ssh` gets first, so that they win over the user's
/// configuration. A client never shares a connection: a forward given to a
/// shared one would outlive its tunnel.
const SSH_OPTIONS: [&str; 15] = [
    "-T",
    "-o",
    "BatchMode=yes",
    "-o",
    "ControlMaster=no",
    "-o",
    "ControlPath=none",
    "-o",
    "ConnectTimeout=10",
    "-o",
    "ServerAliveInterval=15",
    "-o",
    "ServerAliveCountMax=4",
    "-o",
    "LogLevel=ERROR",
];

/// Creates the directory of the test on a host and prints it with the uptime,
/// waits for the end of the standard input, then kills what still runs the
/// binary in the directory and removes it. The exit status is 1 when
/// something was still running, and 3 when the directory could not be
/// removed. `$1` is the name of the binary.
const REMOTE_DIRECTORY: &str = r#"
d=$(mktemp -d "$HOME/rucene-replicator.XXXXXXXXXX") || exit 2
if mkdir "$d/tmp"; then
  echo "DIRECTORY: $d"
  echo "UPTIME: $(cut -d' ' -f1 /proc/uptime)"
  read -r line
fi
left=0
for p in /proc/[0-9]*; do
  if [ "$(readlink "$p/exe" 2>/dev/null)" = "$d/$1" ]; then
    kill -KILL "${p#/proc/}" 2>/dev/null && left=1
  fi
done
for i in 1 2 3 4 5 6 7 8 9 10; do
  rm -rf "$d" 2>/dev/null
  [ -e "$d" ] || exit $left
  sleep 1
done
exit 3
"#;

// --- SSH ---

/// The shell command that runs `script` with `arguments` in a POSIX shell,
/// whatever the login shell of the remote user is.
fn sh_command(script: &str, arguments: &[&str]) -> String {
    let mut command = format!("exec sh -c {} sh", sh_quote(script));
    for argument in arguments {
        command.push(' ');
        command.push_str(&sh_quote(argument));
    }
    command
}

/// How to reach a remote host.
#[derive(Clone)]
struct Ssh {
    destination: String,
    user_options: Vec<String>,
}

impl Ssh {
    /// The arguments of `ssh`: the common options, `options`, the user's,
    /// the destination and `command`.
    fn arguments(&self, options: &[&str], command: &str) -> Vec<String> {
        SSH_OPTIONS
            .iter()
            .chain(options)
            .map(|option| (*option).to_string())
            .chain(self.user_options.iter().cloned())
            .chain(["--", &self.destination, command].map(str::to_string))
            .collect()
    }

    /// Runs `command` to its end, with `input` as its standard input, and
    /// returns its standard output.
    fn run(&self, command: &str, input: Stdio) -> Result<String> {
        let output = Command::new("ssh")
            .args(self.arguments(&["-o", "ClearAllForwardings=yes"], command))
            .stdin(input)
            .stderr(Stdio::inherit())
            .output()?;
        if !output.status.success() {
            return Err(runtime_exception(format!(
                "ssh {} failed ({}): {command}",
                self.destination, output.status
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Starts `command`, which lasts as long as the returned session.
    fn session(&self, options: &[&str], command: &str) -> Result<Session> {
        let mut client = Command::new("ssh")
            .args(self.arguments(options, command))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = client.stdin.take();
        let output = client
            .stdout
            .take()
            .expect("INVARIANT: the standard output is a pipe");
        Ok(Session {
            client,
            input,
            output: BufReader::new(output),
        })
    }
}

/// An `ssh` client whose standard input this process holds. The input ends
/// with this process at the latest, and the remote command with the input.
struct Session {
    client: Child,
    input: Option<ChildStdin>,
    output: BufReader<std::process::ChildStdout>,
}

impl Session {
    /// The rest of the next line that starts with `prefix`; what a login
    /// script prints before it is skipped.
    fn read_after(&mut self, prefix: &str) -> Result<String> {
        let mut line = String::new();
        loop {
            line.clear();
            if self.output.read_line(&mut line)? == 0 {
                let status = self.client.wait()?;
                return Err(runtime_exception(format!(
                    "ssh ended ({status}) before it printed \"{prefix}\""
                )));
            }
            if let Some(rest) = line.strip_prefix(prefix) {
                return Ok(rest.trim().to_string());
            }
        }
    }

    /// Ends the input and waits for the remote command: its exit status.
    fn finish(&mut self) -> io::Result<Option<i32>> {
        self.input = None;
        // Whatever it still prints, so that it cannot block.
        io::copy(&mut self.output.by_ref(), &mut io::sink())?;
        Ok(self.client.wait()?.code())
    }
}

/// A forwarded port: ends at once when it is dropped, with the connections
/// that go through it.
struct Tunnel(Session);

impl Tunnel {
    /// Forwards `port` of the loopback interface to the same port of the
    /// loopback interface of the other end: `-L` listens on this host, `-R`
    /// on the remote one.
    ///
    /// The remote command runs only after the port is bound
    /// (`ExitOnForwardFailure`), so its first line says that the tunnel is
    /// open.
    fn open(ssh: &Ssh, direction: &str, port: i32) -> Result<Tunnel> {
        let forward = format!("127.0.0.1:{port}:127.0.0.1:{port}");
        let mut session = ssh.session(
            &["-o", "ExitOnForwardFailure=yes", direction, &forward],
            &sh_command("echo OPEN; exec cat >/dev/null", &[]),
        )?;
        match session.read_after("OPEN") {
            Ok(_) => Ok(Tunnel(session)),
            Err(e) => {
                drop(Tunnel(session));
                Err(runtime_exception(format!(
                    "no tunnel {direction} {forward} with {}: {e}",
                    ssh.destination
                )))
            }
        }
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.0.input = None;
        // It fails only for a client that already ended.
        let _ = self.0.client.kill();
        let _ = self.0.client.wait();
    }
}

/// A host reached by SSH, with the directory of the test on it.
struct RemoteHost {
    ssh: Ssh,
    /// The directory, which [`REMOTE_DIRECTORY`] removes.
    directory: String,
    /// The clock of the host minus that of this one, in nanoseconds.
    clock_offset_ns: i64,
    /// The session that owns the directory.
    session: Mutex<Session>,
}

impl RemoteHost {
    /// Creates the directory of the test on the host and copies this binary
    /// into it.
    fn connect(ssh: Ssh) -> Result<RemoteHost> {
        let mut session = ssh.session(
            &["-o", "ClearAllForwardings=yes"],
            &sh_command(REMOTE_DIRECTORY, &[REMOTE_BINARY]),
        )?;
        let directory = session.read_after("DIRECTORY: ")?;
        let uptime = session.read_after("UPTIME: ")?;
        // Only the times in the messages of the nodes depend on it.
        let uptime: f64 = uptime
            .parse()
            .map_err(|_| runtime_exception(format!("not an uptime: {uptime}")))?;
        let clock_offset_ns = (uptime * 1e9) as i64 - nano_time();
        let host = RemoteHost {
            ssh,
            directory,
            clock_offset_ns,
            session: Mutex::new(session),
        };
        let binary = std::fs::File::open(java_command()?)?;
        host.ssh.run(
            &sh_command(r#"cat >"$1" && chmod 700 "$1""#, &[&host.binary()]),
            Stdio::from(binary),
        )?;
        Ok(host)
    }

    fn binary(&self) -> String {
        format!("{}/{REMOTE_BINARY}", self.directory)
    }

    /// Removes the directory, and fails when a node was still running from
    /// it.
    fn close(&self) -> Result<()> {
        let mut session = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        let status = session.finish()?;
        if status != Some(0) {
            return Err(runtime_exception(format!(
                "{}: the clean-up of {} ended with {status:?} \
                 (1: a node was still running, 3: the directory is still there)",
                self.ssh.destination, self.directory
            )));
        }
        Ok(())
    }
}

impl Drop for RemoteHost {
    fn drop(&mut self) {
        // The remote shell cleans up once its input ends; this waits for it.
        // After `close` it does nothing.
        let session = self
            .session
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        let _ = session.finish();
    }
}

/// The script that runs a node on its host. The shell stays, to kill the node
/// when the standard input ends: the session ended, or the parent dropped the
/// node or died. `systemd-run --scope`, `nice` and `env` replace themselves
/// by the program they run, so `$!` is the node.
fn node_script(child: &ChildCommand) -> String {
    let environment: Vec<String> = child
        .environment()
        .into_iter()
        .map(|(name, value)| sh_quote(&format!("{name}={value}")))
        .collect();
    let command: Vec<String> = std::iter::once(&child.program)
        .chain(&child.arguments)
        .map(|word| sh_quote(word))
        .collect();
    format!(
        r#"exec 3<&0 2>&1
cd {directory} || exit 1
systemd-run --user --scope -q --collect -p MemoryMax={NODE_MEMORY_MAX} -p MemorySwapMax=0 \
  nice -n 10 env {environment} {command} </dev/null 3<&- &
node=$!
{{ read -r line; kill -KILL "$node"; }} <&3 3<&- >/dev/null 2>&1 &
watcher=$!
exec 3<&-
wait "$node"
status=$?
kill "$watcher" 2>/dev/null
exit "$status""#,
        directory = sh_quote(&child.directory.to_string_lossy()),
        environment = environment.join(" "),
        command = command.join(" "),
    )
}

impl Host for RemoteHost {
    fn name(&self) -> String {
        self.ssh.destination.clone()
    }

    fn rucene_program(&self) -> Result<String> {
        Ok(self.binary())
    }

    fn child_temp_dir(&self) -> String {
        format!("{}/tmp", self.directory)
    }

    fn create_directory(&self, prefix: &str) -> Result<String> {
        let template = format!("{}/{prefix}.XXXXXXXXXX", self.directory);
        let created = self.ssh.run(
            &sh_command(r#"d=$(mktemp -d "$1") && echo "CREATED: $d""#, &[&template]),
            Stdio::null(),
        )?;
        created
            .lines()
            .find_map(|line| line.strip_prefix("CREATED: "))
            .map(str::to_string)
            .ok_or_else(|| runtime_exception(format!("no directory {template}: {created}")))
    }

    fn global_start_ns(&self) -> i64 {
        node::GLOBAL_START_NS.load(std::sync::atomic::Ordering::SeqCst) + self.clock_offset_ns
    }

    /// Starts `child` on the host, under a local `ssh`.
    ///
    /// The local process is a shell that waits for `ssh` and returns its exit
    /// status, which is that of the node. The shell gives `ssh` one pipe for
    /// both output streams and keeps its own standard error, on which nothing
    /// is written: that is the pipe whose end tells [`Process`] that the
    /// child ended. The standard input is the lifeline of the node.
    fn start(&self, child: &ChildCommand) -> Result<StartedChild> {
        let (input, lifeline) = io::pipe()?;
        let (output, writer) = io::pipe()?;
        let (alive, held_by_child) = io::pipe()?;
        let mut command = Command::new("sh");
        command
            // `exit` keeps the shell from replacing itself by `ssh`.
            .args(["-c", r#""$@" 2>&1; exit $?"#, "remote-node", "ssh"])
            .args(self.ssh.arguments(
                &["-o", "ClearAllForwardings=yes"],
                &sh_command(&node_script(child), &[]),
            ))
            .stdin(input)
            .stdout(writer)
            .stderr(held_by_child);
        let spawned = command.spawn()?;
        // The parent keeps no other end of the pipes of the child.
        drop(command);
        let (process, output) = Process::over(spawned, output, alive)?;
        Ok(StartedChild {
            process,
            output,
            lifeline: Some(Box::new(lifeline)),
        })
    }

    fn export_port(&self, port: i32) -> Result<Option<Guard>> {
        Ok(Some(Box::new(Tunnel::open(&self.ssh, "-L", port)?)))
    }

    fn import_port(&self, port: i32) -> Result<Option<Guard>> {
        Ok(Some(Box::new(Tunnel::open(&self.ssh, "-R", port)?)))
    }

    fn index_files(&self, directory: &str) -> Result<BTreeMap<String, Vec<u8>>> {
        let output = self
            .ssh
            .run(&sh_command(&checksum_script(directory), &[]), Stdio::null())?;
        parse_checksums(&output)
    }
}

// --- the suite ---

/// What the tests of the suite share.
struct Shared {
    remotes: Vec<Arc<RemoteHost>>,
    java_class_path: String,
}

static SHARED: Mutex<Option<Shared>> = Mutex::new(None);

/// The destinations [`HOSTS_VARIABLE`] names, three at most.
fn remote_hosts() -> Result<Vec<Ssh>> {
    let user_options: Vec<String> = std::env::var(SSH_OPTIONS_VARIABLE)
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let hosts = std::env::var(HOSTS_VARIABLE).unwrap_or_default();
    let mut remotes: Vec<Ssh> = Vec::new();
    for destination in hosts.split(',').map(str::trim).filter(|h| !h.is_empty()) {
        if remotes.iter().any(|r| r.destination == destination) {
            return Err(LuceneError::illegal_argument(format!(
                "{HOSTS_VARIABLE} names {destination} twice"
            )));
        }
        remotes.push(Ssh {
            destination: destination.to_string(),
            user_options: user_options.clone(),
        });
    }
    remotes.truncate(3);
    Ok(remotes)
}

/// `@BeforeClass`: prepares the remote hosts and the Java nodes. A failure
/// drops the hosts already prepared, which cleans them.
fn set_up_hosts() -> Result<()> {
    let java_class_path = compile_java_nodes()?;
    let mut remotes = Vec::new();
    for ssh in remote_hosts()? {
        remotes.push(Arc::new(RemoteHost::connect(ssh)?));
    }
    *SHARED.lock().unwrap_or_else(PoisonError::into_inner) = Some(Shared {
        remotes,
        java_class_path,
    });
    Ok(())
}

/// `@AfterClass`: cleans every remote host, then reports the first failure.
fn tear_down_hosts() -> Result<()> {
    let shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner).take();
    let mut result = Ok(());
    for host in shared.iter().flat_map(|shared| &shared.remotes) {
        result = result.and(host.close());
    }
    result
}

/// `TestMultiHostReplication`, a class of this port only.
pub fn class_def() -> Arc<Class> {
    let methods = vec![
        test_method("testReplicate", || {
            run_scenario(|cluster, places| cluster.replicate(&rucene(places)))
        }),
        test_method("testMerges", || {
            run_scenario(|cluster, places| cluster.replicate_merges(&rucene(places)))
        }),
        test_method("testUpdatesAndDeletes", || {
            run_scenario(|cluster, places| cluster.replicate_updates_and_deletes(&rucene(places)))
        }),
        test_method("testKillReplicaDuringCopy", || {
            run_scenario(kill_replica_during_copy)
        }),
        test_method("testKillPrimary", || {
            run_scenario(|cluster, places| cluster.promote_replica(&rucene(places), true))
        }),
        test_method("testLucenePrimary", || {
            run_scenario(|cluster, places| {
                let [primary, replica1, replica2] = lucene_first(places);
                cluster.replicate(&Layout {
                    primary,
                    replicas: vec![replica1, replica2],
                })
            })
        }),
        test_method("testLuceneReplica", || {
            run_scenario(|cluster, places| {
                let [replica1, primary, replica2] = lucene_first(places);
                cluster.replicate(&Layout {
                    primary,
                    replicas: vec![replica1, replica2],
                })
            })
        }),
    ];
    class_annotated(
        "org.apache.lucene.replicator.nrt.TestMultiHostReplication",
        methods,
        |class| {
            class
                .annotate(SuppressSysoutChecks {
                    bug_url: "Stuff gets printed, important stuff for debugging a failure"
                        .to_string(),
                })
                .method(
                    Method::new("setUpHosts")
                        .annotate(BeforeClass)
                        .static_body(|| set_up_hosts().unwrap_or_else(|e| rethrow_java(e))),
                )
                .method(
                    Method::new("tearDownHosts")
                        .annotate(AfterClass)
                        .static_body(|| tear_down_hosts().unwrap_or_else(|e| rethrow_java(e))),
                )
        },
    )
}

/// Runs `scenario` on three places, on as many different hosts as there are,
/// remote hosts first, then commits and closes its nodes.
fn run_scenario(scenario: impl FnOnce(&mut Cluster, [usize; 3]) -> Result<Group>) -> Result<()> {
    let (mut hosts, java_class_path): (Vec<Arc<dyn Host>>, String) = {
        let shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
        let shared = shared
            .as_ref()
            .expect("INVARIANT: setUpHosts ran before the tests");
        (
            shared
                .remotes
                .iter()
                .map(|remote| Arc::clone(remote) as Arc<dyn Host>)
                .collect(),
            shared.java_class_path.clone(),
        )
    };
    hosts.insert(0, Arc::new(LocalHost::new(FileValue::Checksum)));
    let places = match hosts.len() {
        1 => [0, 0, 0],
        2 => [1, 0, 1],
        3 => [1, 2, 0],
        _ => [1, 2, 3],
    };
    for (what, place) in ["first", "second", "third"].iter().zip(places) {
        message(&format!("top: {what} place: {}", hosts[place].name()));
    }
    let mut cluster = Cluster::new(hosts, &java_class_path)?;
    let group = scenario(&mut cluster, places)?;
    cluster.finish(group)
}

/// A Rucene primary at the first place and a Rucene replica at each other.
fn rucene(places: [usize; 3]) -> Layout {
    let [primary, replica1, replica2] = places.map(|host| Place {
        engine: Engine::Rucene,
        host,
    });
    Layout {
        primary,
        replicas: vec![replica1, replica2],
    }
}

/// A Lucene node on the parent's host, and Rucene nodes at the first two
/// places.
fn lucene_first(places: [usize; 3]) -> [Place; 3] {
    let [first, second, _] = places;
    [
        Place {
            engine: Engine::Lucene,
            host: 0,
        },
        Place {
            engine: Engine::Rucene,
            host: first,
        },
        Place {
            engine: Engine::Rucene,
            host: second,
        },
    ]
}

/// A replica is killed during a copy, then restarted: it syncs again.
///
/// The kill follows the replica's own report that it has created the first
/// temporary file of the copy: before that, there is no copy to cut. All the
/// files are still to be copied then, and the replica limits its rate to 20
/// MB/s at most, so the size of the index gives the kill its time.
///
/// The kill may still come after the copy: the temporary files of the copy,
/// which get their final names together at its end, tell which. Then the
/// replica is restarted all the same, and a larger copy is tried.
fn kill_replica_during_copy(cluster: &mut Cluster, places: [usize; 3]) -> Result<Group> {
    let mut group = cluster.start(&rucene(places))?;
    let mut killed_during_copy = false;
    for round in 1..=KILL_ROUNDS {
        cluster.add_large_documents(&group.primary, 60 * round, 40_000)?;
        let skip = group.replicas[0].output_len();
        let version = group.primary.process.flush(0)?;
        // Printed by `CopyOneFile` once the file exists (`CopyOneFile.java:59`).
        group.replicas[0].wait_for_output(skip, ": start copying to tmp file ")?;
        group.replicas[0].crash()?;
        let mut killed = group.replicas.remove(0);
        let files = cluster.index_files(&killed)?;
        let temporary = files.keys().filter(|name| name.ends_with(".tmp")).count();
        killed_during_copy = temporary > 0;
        message(&format!(
            "top: round {round}: killed during the copy: {killed_during_copy} \
             ({temporary} temporary files left)"
        ));

        // The others go on without it.
        group.send_replicas()?;
        cluster.check(&group, version)?;

        killed = cluster.start_node(
            killed.place,
            killed.process.id,
            &killed.path,
            Role::Replica(group.primary.process.tcp_port),
        )?;
        let (id, primary_port) = (killed.process.id, group.primary.process.tcp_port);
        message(&format!("top: ask replica {id} to sync"));
        killed
            .process
            .new_nrt_point(version, cluster.primary_gen(), primary_port)?;
        group.replicas.insert(0, killed);
        group.send_replicas()?;
        cluster.check(&group, version)?;
        if killed_during_copy {
            break;
        }
    }
    Assert::assert_true_msg(
        &format!("no replica was killed during a copy in {KILL_ROUNDS} rounds"),
        killed_during_copy,
    );
    cluster.add_documents(&group.primary, 10)?;
    cluster.flush(&group)?;
    Ok(group)
}
