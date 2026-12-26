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
//! `lucene/replicator/src/test/org/apache/lucene/replicator/nrt/ThreadPumper.java`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use randomizedtesting::jdk::system::{self, PrintSink};
use rucene::error::Result;
use rucene::store::java_nio_file::OutputStream;
use rucene::util::nano_time;
use rucene_test_framework::util::java_exceptions::java_throwable;

use super::java_lang::JoinableThread;
use super::java_process::BufferedReader;
use super::test_stress_nrt_replication;

/// The `java.io.Writer` of a child's own log file, shared by the thread that
/// starts the child and its pumper.
pub struct ChildLog(Mutex<Box<dyn OutputStream>>);

impl ChildLog {
    /// A writer over `output`, in UTF-8.
    pub fn new(output: Box<dyn OutputStream>) -> ChildLog {
        ChildLog(Mutex::new(output))
    }

    /// `write(text)`.
    ///
    /// # Errors
    ///
    /// The failure of the write.
    pub fn write(&self, text: &str) -> Result<()> {
        let mut output = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(output.write(text.as_bytes(), 0, text.len())?)
    }

    /// `flush()`.
    ///
    /// # Errors
    ///
    /// The failure of the flush.
    pub fn flush(&self) -> Result<()> {
        let mut output = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(output.flush()?)
    }

    /// `close()`.
    ///
    /// # Errors
    ///
    /// The failure of the close.
    pub fn close(&self) -> Result<()> {
        let mut output = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(output.close()?)
    }
}

impl std::fmt::Display for ChildLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let output = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        f.write_str(&output.stream_to_string())
    }
}

/// `Pattern.compile("^[0-9.]+s .*").matcher(line).matches()`: whether `line`
/// is already a well-formed log output.
pub fn log_time_start_matches(line: &str) -> bool {
    let rest = line.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
    rest.len() < line.len()
        && rest.starts_with("s ")
        // `.` matches no line terminator.
        && !rest.contains(['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}'])
}

/// A pipe thread. It'd be nice to reuse guava's implementation for this...
///
/// Port of `ThreadPumper` (`ThreadPumper.java:28-69`).
pub struct ThreadPumper;

impl ThreadPumper {
    /// `start(Runnable onExit, BufferedReader from, PrintStream to, Writer
    /// toFile, AtomicBoolean nodeClosing)` (`ThreadPumper.java:29`): `to` is
    /// never read, as in Java, which prints to `System.out`.
    pub fn start(
        on_exit: impl FnOnce() + Send + 'static,
        mut from: BufferedReader,
        _to: Option<PrintSink>,
        to_file: Option<Arc<ChildLog>>,
        node_closing: Arc<AtomicBool>,
    ) -> JoinableThread {
        let t = JoinableThread::new(move || {
            let pumped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let result = pump(&mut from, to_file.as_deref(), &node_closing);
                match result {
                    // Sub-process finished
                    Ok(()) => {}
                    Err(e) if e.is_io_exception() => system::err_println(&format!(
                        "ignore IOExc reading from forked process pipe: {}",
                        java_throwable(&e)
                    )),
                    Err(e) => java_throwable(&e).throw(),
                }
            }));
            // `finally`: what `onExit` throws replaces what the pump threw.
            on_exit();
            if let Err(payload) = pumped {
                std::panic::resume_unwind(payload);
            }
        });
        t.start();
        t
    }
}

/// The `try` block of the thread's `run()` (`ThreadPumper.java:38-59`).
fn pump(
    from: &mut BufferedReader,
    to_file: Option<&ChildLog>,
    node_closing: &AtomicBool,
) -> Result<()> {
    let start_time_ns = nano_time();
    while let Some(line) = from.read_line()? {
        if let Some(to_file) = to_file {
            to_file.write(&line)?;
            to_file.write("\n")?;
            to_file.flush()?;
        } else if log_time_start_matches(&line) {
            // Already a well-formed log output:
            system::out_println(&line);
        } else {
            test_stress_nrt_replication::message_since(&line, start_time_ns);
        }
        if line.contains("now force close server socket after") {
            node_closing.store(true, Ordering::SeqCst);
        }
    }
    Ok(())
}
