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

//! When `Node.localStartNS` is taken (`Node.java:81`): at the first use of the
//! class, before the first message reads the clock and before
//! `Node.globalStartNS` is read or assigned.
//!
//! The value is fixed once per process, so each case runs alone in a child
//! process: this test binary, asked for that case.

use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use rucene::store::ByteBuffersDirectory;
use rucene::util::nano_time;
use rucene::util::print_stream::ByteArrayPrintStream;
use rucene_replicator::nrt::node::{
    local_start_ns, node_message, node_message_with_id, GLOBAL_START_NS,
};
use rucene_replicator::nrt::NodeCore;

/// Names the case a child process runs.
const CASE: &str = "RUCENE_NODE_START_CASE";

/// How long a case waits between the first use of the class and the message.
const WAIT: Duration = Duration::from_millis(300);

/// Runs `body` alone in a child process; `test` is the name of the calling
/// test.
fn in_a_new_process(test: &str, body: impl FnOnce()) {
    if std::env::var(CASE).as_deref() == Ok(test) {
        return body();
    }
    let output = Command::new(std::env::current_exe().expect("the path of this test binary"))
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(CASE, test)
        .output()
        .expect("run this test binary again");
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{test} failed in its own process:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The seconds since `localStartNS` that `message` prints: its second field,
/// `%5.1fs:`.
fn local_seconds(message: impl FnOnce(&ByteArrayPrintStream)) -> String {
    let out = ByteArrayPrintStream::new();
    message(&out);
    let line = out.to_string_utf8();
    let field = line.split_whitespace().nth(1).expect("two times");
    field
        .strip_suffix("s:")
        .unwrap_or_else(|| panic!("no time in {line:?}"))
        .to_string()
}

/// `localStartNS` is assigned before the message reads the clock: a clock read
/// first gives a negative time, printed as `-0.0`.
#[test]
fn the_first_message_is_at_or_after_the_start() {
    in_a_new_process("the_first_message_is_at_or_after_the_start", || {
        let seconds = local_seconds(|out| node_message(Some(out), "first"));
        assert!(!seconds.starts_with('-'), "{seconds}");
    });
}

#[test]
fn the_first_message_of_a_node_is_at_or_after_the_start() {
    in_a_new_process(
        "the_first_message_of_a_node_is_at_or_after_the_start",
        || {
            let seconds = local_seconds(|out| node_message_with_id(Some(out), 7, "first"));
            assert!(!seconds.starts_with('-'), "{seconds}");
        },
    );
}

/// Asserts that `first_use` fixes the start: a message printed after
/// [`WAIT`] counts it.
fn assert_fixes_the_start(first_use: impl FnOnce()) {
    let before = nano_time();
    first_use();
    let after = nano_time();
    std::thread::sleep(WAIT);
    let seconds = local_seconds(|out| node_message(Some(out), "after the wait"));
    assert!(
        seconds.parse::<f64>().expect("a number") >= 0.3,
        "{seconds}"
    );
    assert!((before..=after).contains(&local_start_ns()));
}

#[test]
fn assigning_the_global_start_fixes_the_local_start() {
    in_a_new_process("assigning_the_global_start_fixes_the_local_start", || {
        assert_fixes_the_start(|| GLOBAL_START_NS.store(nano_time(), Ordering::Relaxed));
    });
}

#[test]
fn reading_the_global_start_fixes_the_local_start() {
    in_a_new_process("reading_the_global_start_fixes_the_local_start", || {
        assert_fixes_the_start(|| assert_eq!(GLOBAL_START_NS.load(Ordering::Relaxed), 0));
    });
}

#[test]
fn building_a_node_fixes_the_local_start() {
    in_a_new_process("building_a_node_fixes_the_local_start", || {
        assert_fixes_the_start(|| {
            NodeCore::new(0, Arc::new(ByteBuffersDirectory::new()), None, None, false);
        });
    });
}
