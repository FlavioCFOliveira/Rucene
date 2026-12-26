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

//! `java.lang.Process`, the `BufferedReader` over its output, and the launch
//! of a child node, which `TestNRTReplication.startNode` and
//! `TestStressNRTReplication.startNode` share.

use std::fmt;
use std::io::{self, PipeReader, Read};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use randomizedtesting::jdk::exception::{self, ILLEGAL_THREAD_STATE_EXCEPTION, IO_EXCEPTION};
use rucene::error::{LuceneError, Result};
use rucene::store::java_nio_file::{JavaIoException, Path};
use rucene_replicator::jdk::Field;
use rucene_replicator::nrt::Monitor;

use super::java_lang::wait;

/// The `#[test]` of this binary that runs `TestSimpleServer`.
pub const CHILD_TEST: &str = "test_simple_server";

/// `java.lang.Process`: a child process, which several threads may wait for
/// while another destroys it.
///
/// As in the JDK (`ProcessHandleImpl.completion`), one thread, the process
/// reaper, waits for the child and publishes its exit status, and every other
/// thread waits for that status.
///
/// **Divergence from Lucene 10.6.1 (the JDK).** `std::process::Child` waits
/// and kills through `&mut`, so a reaper blocked in `Child::wait` would keep
/// the child from being destroyed. It blocks instead on a pipe whose only
/// writing end is the child's standard input: the system closes that end when
/// the child ends, and `Child::wait` then only collects a status that is
/// about to exist. The child therefore cannot read its standard input, which
/// a node never does.
pub struct Process {
    pid: u32,
    child: Mutex<Child>,
    /// `hasExited` and `exitcode`: the status the child ended with, `None`
    /// while it runs.
    exit: Field<Option<ExitStatus>>,
    /// The monitor of the Java object, notified when `exit` is set.
    monitor: Monitor,
    /// Whether `destroy()` closed the parent's side of the child's streams.
    streams_closed: Arc<AtomicBool>,
}

impl Process {
    /// The process of the started `child`, whose merged output `input` reads.
    /// `alive` reaches its end when the child does.
    ///
    /// # Errors
    ///
    /// The failure to start the process reaper.
    pub fn over(
        child: Child,
        input: PipeReader,
        alive: PipeReader,
    ) -> Result<(Arc<Process>, BufferedReader)> {
        let streams_closed = Arc::new(AtomicBool::new(false));
        let process = Arc::new(Process {
            pid: child.id(),
            child: Mutex::new(child),
            exit: Field::new(None),
            monitor: Monitor::new(),
            streams_closed: Arc::clone(&streams_closed),
        });
        let reaped = Arc::clone(&process);
        std::thread::Builder::new()
            .name(format!("process reaper (pid {})", process.pid))
            .spawn(move || reaped.reap(alive))?;
        let reader = BufferedReader {
            input,
            streams_closed,
            buf: vec![0; 8192],
            pos: 0,
            count: 0,
            skip_lf: false,
        };
        Ok((process, reader))
    }

    /// The body of the process reaper.
    fn reap(&self, mut alive: PipeReader) {
        // Nothing is ever written: the read returns when the child has ended.
        while matches!(alive.read(&mut [0; 1]), Err(e) if e.kind() == io::ErrorKind::Interrupted) {}
        let status = self
            .child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .wait()
            .expect("INVARIANT: only this handle reaps the child");
        let monitor = self.monitor.synchronized();
        self.exit.set(Some(status));
        monitor.notify_all();
    }

    /// `isAlive()`.
    pub fn is_alive(&self) -> bool {
        self.exit.get().is_none()
    }

    /// `waitFor()`.
    ///
    /// # Errors
    ///
    /// `InterruptedException` when the calling thread is interrupted.
    pub fn wait_for(&self) -> Result<i32> {
        let monitor = self.monitor.synchronized();
        while self.is_alive() {
            wait(&monitor)?;
        }
        Ok(self.exit_value())
    }

    /// `exitValue()`: 128 plus the signal for a child a signal ended, as the
    /// JDK reports it.
    ///
    /// # Panics
    ///
    /// `IllegalThreadStateException` (`process hasn't exited`) while the
    /// child runs.
    pub fn exit_value(&self) -> i32 {
        match self.exit.get() {
            Some(status) => status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or_default()),
            None => exception::throw(ILLEGAL_THREAD_STATE_EXCEPTION, "process hasn't exited"),
        }
    }

    /// `destroy()`: kills the child and closes its streams.
    ///
    /// **Divergence from Lucene 10.6.1.** Java's `destroy()` sends `SIGTERM`
    /// (`NodeProcess.java:94`); `std::process` sends only `SIGKILL`. A Rust
    /// child has no shutdown hooks, so both end it the same way, but the exit
    /// value is 137 instead of 143. The tests only print it.
    pub fn destroy(&self) {
        self.destroy_forcibly();
    }

    /// `destroyForcibly()`: `SIGKILL`, and closes the child's streams.
    pub fn destroy_forcibly(&self) {
        if self.is_alive() {
            // `kill` does nothing for a child already reaped, and fails for
            // no other reason.
            let _ = self
                .child
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .kill();
        }
        self.streams_closed.store(true, Ordering::SeqCst);
    }
}

impl fmt::Display for Process {
    /// `ProcessImpl.toString()` of JDK 25.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Process[pid={}, exitValue=", self.pid)?;
        if self.is_alive() {
            f.write_str("\"not exited\"]")
        } else {
            write!(f, "{}]", self.exit_value())
        }
    }
}

/// `new BufferedReader(new InputStreamReader(p.getInputStream(), UTF_8))`:
/// reads the merged standard output and error of a child by line.
///
/// A read returns what the pipe holds and never waits for more, so a line is
/// returned as soon as its terminator arrives (the emulation of
/// `rucene_analysis_common::jdk::io` reads one byte ahead, which would block
/// on a pipe).
pub struct BufferedReader {
    input: PipeReader,
    streams_closed: Arc<AtomicBool>,
    buf: Vec<u8>,
    pos: usize,
    count: usize,
    /// `skipLF`: the last line ended at a carriage return.
    skip_lf: bool,
}

impl BufferedReader {
    /// `getBufIfOpen()` of the child's `BufferedInputStream`.
    fn ensure_open(&self) -> io::Result<()> {
        if self.streams_closed.load(Ordering::SeqCst) {
            return Err(
                JavaIoException::new(IO_EXCEPTION, Some("Stream closed".to_string()))
                    .into_io_error(),
            );
        }
        Ok(())
    }

    /// `fill()`: whether bytes were read, `false` at the end of the stream.
    fn fill(&mut self) -> io::Result<bool> {
        self.ensure_open()?;
        let n = loop {
            match self.input.read(&mut self.buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                read => break read?,
            }
        };
        if n > 0 {
            // `BufferedInputStream.read1` looks again before it copies; the
            // end of the stream is returned as such.
            self.ensure_open()?;
        }
        self.pos = 0;
        self.count = n;
        Ok(n > 0)
    }

    /// `readLine()`: the next line without its terminator, `None` at the end
    /// of the stream.
    ///
    /// # Errors
    ///
    /// The `IOException` (`Stream closed`) of a destroyed process, or the
    /// failure of the read.
    pub fn read_line(&mut self) -> Result<Option<String>> {
        // The terminators are ASCII, so a line is cut before it is decoded.
        let mut line = Vec::new();
        loop {
            if self.pos >= self.count && !self.fill()? {
                return Ok((!line.is_empty()).then(|| decode(&line)));
            }
            if std::mem::take(&mut self.skip_lf) && self.buf[self.pos] == b'\n' {
                self.pos += 1;
                continue;
            }
            let rest = &self.buf[self.pos..self.count];
            match rest.iter().position(|&b| b == b'\n' || b == b'\r') {
                Some(end) => {
                    line.extend_from_slice(&rest[..end]);
                    self.skip_lf = rest[end] == b'\r';
                    self.pos += end + 1;
                    return Ok(Some(decode(&line)));
                }
                None => {
                    line.extend_from_slice(rest);
                    self.pos = self.count;
                }
            }
        }
    }
}

/// The UTF-8 decoder of `InputStreamReader`: malformed input is replaced.
fn decode(line: &[u8]) -> String {
    String::from_utf8_lossy(line).into_owned()
}

/// The first element of a child's command line: the program.
///
/// **Divergence from Lucene 10.6.1.** Java starts a JVM, `<java.home>/bin/java
/// -Xmx512m`; there is none here, so the child is this test binary, without a
/// counterpart of the heap limit.
///
/// # Errors
///
/// The failure to find the current executable.
pub fn java_command() -> Result<String> {
    Ok(std::env::current_exe()?.to_string_lossy().into_owned())
}

/// The last elements of a child's command line: what the child runs.
///
/// **Divergence from Lucene 10.6.1.** Java adds the arguments of
/// `getJvmForkArguments()` (class path and module options) and runs
/// `org.junit.runner.JUnitCore` on `TestSimpleServer`; this binary runs the
/// `#[test]` of that suite, with its output not captured.
pub fn runner_arguments() -> [String; 4] {
    ["--exact", CHILD_TEST, "--nocapture", "--test-threads=1"].map(str::to_string)
}

/// Whether the child must not inherit the environment variable `name`.
///
/// A Java child has no system property but the `-D` options of its command
/// line, whereas `get_property` falls back to the environment: an inherited
/// `tests.nightly` or `tempDir` would change the child.
fn is_parent_property(name: &str) -> bool {
    name.starts_with("tests.")
        || name.starts_with("NEXTEST")
        || matches!(name, "RUCENE_SUITE_SEEDS" | "tempDir" | "java.io.tmpdir")
}

/// What a child node runs: the program, its arguments, its system properties
/// and its working directory, apart from how it is started, so that another
/// launcher can start the same child elsewhere.
pub struct ChildCommand {
    /// The first element of the command line.
    pub program: String,
    /// The elements that are not system properties.
    pub arguments: Vec<String>,
    /// The options `-Dname=value`, in the order of the command line.
    pub properties: Vec<(String, String)>,
    /// `childTempDir`, the working directory.
    pub directory: PathBuf,
}

impl ChildCommand {
    /// The child of `new ProcessBuilder(cmd).directory(childTempDir)`.
    ///
    /// **Divergence from Lucene 10.6.1.** `-ea` has no counterpart: Java's
    /// `assert` is `debug_assert!`, which the build of this binary decides.
    ///
    /// # Errors
    ///
    /// `IndexOutOfBoundsException` for an empty command, as
    /// `ProcessBuilder.start()` throws.
    pub fn new(cmd: &[String], child_temp_dir: &Path) -> Result<ChildCommand> {
        let Some((program, options)) = cmd.split_first() else {
            return Err(LuceneError::unchecked(
                "java.lang.IndexOutOfBoundsException",
                "Index 0 out of bounds for length 0",
            ));
        };
        let mut arguments = Vec::new();
        let mut properties = Vec::new();
        for option in options {
            match option
                .strip_prefix("-D")
                .and_then(|property| property.split_once('='))
            {
                Some((name, value)) => properties.push((name.to_string(), value.to_string())),
                None => arguments.push(option.clone()),
            }
        }
        Ok(ChildCommand {
            program: program.clone(),
            arguments,
            properties,
            directory: child_temp_dir.to_file(),
        })
    }

    /// The environment variables the child gets: each system property under
    /// its own name, which `randomizedtesting::jdk::system::get_property`
    /// reads, and `java.io.tmpdir` also as `TMPDIR`.
    pub fn environment(&self) -> Vec<(&str, &str)> {
        let mut environment = Vec::new();
        for (name, value) in &self.properties {
            environment.push((name.as_str(), value.as_str()));
            if name == "java.io.tmpdir" {
                environment.push(("TMPDIR", value.as_str()));
            }
        }
        environment
    }
}

/// Starts `child` on this machine, as `pb.redirectErrorStream(true);
/// pb.start()` does, with the reader both `startNode`s create over the
/// process's output.
///
/// # Errors
///
/// The failure to start the process.
pub fn start_child(child: &ChildCommand) -> Result<(Arc<Process>, BufferedReader)> {
    let mut command = Command::new(&child.program);
    for (name, _) in std::env::vars_os() {
        if name.to_str().is_some_and(is_parent_property) {
            command.env_remove(name);
        }
    }
    command.envs(child.environment()).args(&child.arguments);
    // `redirectErrorStream(true)`: one pipe for both streams.
    let (input, output) = io::pipe()?;
    let (alive, held_by_child) = io::pipe()?;
    command
        .current_dir(&child.directory)
        .stdin(Stdio::from(held_by_child))
        .stderr(output.try_clone()?)
        .stdout(output);
    let spawned = command.spawn()?;
    // The parent keeps no writing end, so both readers see the end of their
    // pipe once the child is gone.
    drop(command);
    Process::over(spawned, input, alive)
}
