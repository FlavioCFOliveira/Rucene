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

//! What `IndexWriter` reports on its [`InfoStream`] while it flushes segments,
//! freezes and applies deletes and updates, stalls, and aborts (rmp #809,
//! #823 and #862), compared with Lucene 10.6.1
//! (`tests/fixtures/sprint25-oracle/FlushInfoStreamOracle.java`, which prints
//! the same lines).
//!
//! Only durations and segment ids are masked: the RAM and the sizes are those
//! of the writer. Every scenario runs on two threads, one of them not named
//! `main`, because some messages carry the name of the thread.

mod jvm_fixture;

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rucene::document::{Document, NumericDocValuesField, Store, StringField};
use rucene::error::{LuceneError, Result};
use rucene::index::index_writer::IndexWriter;
use rucene::index::merge_policy::NoMergePolicy;
use rucene::index::merge_scheduler::SerialMergeScheduler;
use rucene::index::{IndexWriterConfig, Term};
use rucene::search::TermQuery;
use rucene::store::{
    BufferedChecksumIndexInput, ByteBuffersDirectory, Directory, IOContext, IndexInput,
    IndexOutput, Lock,
};
use rucene::util::concurrent::panic_to_error;
use rucene::util::InfoStream;
use rucene_test_framework::util::java_exceptions::java_throwable;

/// The components the writer may report on; `DWFC` enables the stall messages.
const COMPONENTS: [&str; 6] = ["BD", "DW", "DWPT", "FP", "IW", "DWFC"];

/// The messages the scenarios reach: the component, and a text it contains.
/// They are compared, and so is any other one of `DWPT` but those of
/// [`UNSTABLE`].
const MESSAGES: [(&str, &str); 27] = [
    ("BD", "compressed "),
    ("BD", "applyTermDeletes "),
    ("BD", "applyQueryDeletes "),
    ("BD", "applyDocValuesUpdates "),
    ("DW", "startFlushOneDWPT"),
    ("DW", "startFullFlush"),
    ("DW", "flush naked frozen global deletes"),
    ("DW", "finishFullFlush "),
    ("DW", "lockAndAbortAll"),
    ("DW", "unlockAllAbortedThread"),
    ("DW", "stalling flushes"),
    ("DWPT", "flush postings as segment "),
    ("DWPT", "flushed codec="),
    ("DWPT", "flushed: segment="),
    ("DWPT", "flush time "),
    ("DWPT", "hit exception creating compound file "),
    ("DWPT", "now abort"),
    ("DWPT", "done abort"),
    ("FP", "thread state has "),
    ("FP", "in-use non-flushing threads states"),
    ("IW", "ms to write norms"),
    ("IW", "ms to write docValues"),
    ("IW", "ms to write points"),
    ("IW", "ms to write vectors"),
    ("IW", "ms to finish stored fields"),
    ("IW", "ms to write postings and finish vectors"),
    ("IW", "ms to write fieldInfos"),
];

/// The messages of `DWPT` that print an identity hash or the order of a hash
/// set.
const UNSTABLE: [&str; 2] = ["init seg=", "flushedFiles="];

/// The lines a scenario prints.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<String>>>);

impl Log {
    fn line(&self, line: impl Into<String>) {
        self.0.lock().unwrap().push(line.into());
    }

    fn begin(&self, scenario: &str) {
        let thread = std::thread::current();
        self.line(format!("scenario {scenario} on {}", thread.name().unwrap()));
    }

    /// Runs `action` and logs how it ended.
    fn attempt<T>(&self, name: &str, action: impl FnOnce() -> Result<T>) {
        let error = match catch_unwind(AssertUnwindSafe(action)) {
            Ok(Ok(_)) => return self.line(format!("{name} completed")),
            Ok(Err(e)) => e,
            Err(payload) => panic_to_error(payload.as_ref()),
        };
        self.line(format!("{name} threw {}", java_throwable(&error)));
    }
}

/// Logs the messages to compare.
struct Messages {
    log: Log,
    fail_on_abort: AtomicBool,
}

impl Messages {
    fn new(log: &Log) -> Arc<Self> {
        Arc::new(Self {
            log: log.clone(),
            fail_on_abort: AtomicBool::new(false),
        })
    }
}

impl InfoStream for Messages {
    fn java_class_name(&self) -> &'static str {
        "FlushInfoStreamOracle$Messages"
    }

    fn message(&self, component: &str, message: &str) {
        let compared = if component == "DWPT" {
            !UNSTABLE.iter().any(|text| message.contains(text))
        } else {
            MESSAGES
                .iter()
                .any(|(c, text)| *c == component && message.contains(text))
        };
        if compared {
            self.log.line(format!("{component}: {}", mask(message)));
        }
        if self.fail_on_abort.load(Ordering::SeqCst)
            && component == "DWPT"
            && message == "now abort"
        {
            std::panic::panic_any(LuceneError::illegal_state("now abort"));
        }
    }

    fn is_enabled(&self, component: &str) -> bool {
        COMPONENTS.contains(&component)
    }

    fn close(&self) {}
}

/// Whether `word` is a number as Java prints one.
fn is_number(word: &str) -> bool {
    word.starts_with(|c: char| c.is_ascii_digit())
        && word
            .chars()
            .all(|c| c.is_ascii_digit() || ".E-".contains(c))
}

/// Masks the durations and the segment ids.
fn mask(message: &str) -> String {
    let words: Vec<&str> = message.split(' ').collect();
    let mut masked = Vec::with_capacity(words.len());
    for (i, word) in words.iter().enumerate() {
        let unit = words.get(i + 1).copied().unwrap_or("");
        let duration = unit.starts_with("msec")
            || (unit == "ms" && i > 0 && words[i - 1] == "time")
            || (unit == "ms" && i == 0 && words.get(2) == Some(&"to"));
        if duration && is_number(word) {
            masked.push("TIME".to_string());
        } else if let Some((before, id)) = word.split_once("id=") {
            let rest =
                id.trim_start_matches(|c: char| c.is_ascii_digit() || c.is_ascii_lowercase());
            masked.push(format!("{before}id=ID{rest}"));
        } else {
            masked.push((*word).to_string());
        }
    }
    masked.join(" ")
}

fn config(info_stream: Arc<Messages>) -> IndexWriterConfig {
    let config = IndexWriterConfig::new();
    config.set_info_stream(info_stream).unwrap();
    config
        .set_merge_policy(Some(NoMergePolicy::instance()))
        .unwrap();
    config
        .set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))
        .unwrap();
    config
}

fn writer(log: &Log) -> Arc<IndexWriter> {
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    IndexWriter::new(dir, config(Messages::new(log))).unwrap()
}

fn id(id: i32) -> Term {
    Term::from_text("id", &id.to_string())
}

fn add(writer: &IndexWriter, ids: std::ops::Range<i32>) {
    for id in ids {
        let mut document = Document::new();
        document.add(StringField::new("id", id.to_string(), Store::NO).unwrap());
        document.add(NumericDocValuesField::new("price", i64::from(id)));
        writer.add_document(&document).unwrap();
    }
}

// ---------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------

fn deletes_and_updates(log: &Log) {
    log.begin("deletes and updates");
    let writer = writer(log);
    add(&writer, 0..10);
    log.attempt("flush", || writer.flush());
    add(&writer, 10..15);
    writer.delete_documents_by_terms(vec![id(3)]).unwrap();
    writer.delete_documents_by_terms(vec![id(12)]).unwrap();
    writer
        .delete_documents_by_queries(vec![Arc::new(TermQuery::new(id(5)))])
        .unwrap();
    writer.update_numeric_doc_value(id(7), "price", 70).unwrap();
    writer
        .update_numeric_doc_value(id(13), "price", 130)
        .unwrap();
    log.attempt("flush", || writer.flush());
    writer
        .delete_documents_by_terms(vec![id(1), id(14)])
        .unwrap();
    log.attempt("commit", || writer.commit());
    writer.rollback().unwrap();
}

fn delete_all(log: &Log) {
    log.begin("delete all");
    let writer = writer(log);
    add(&writer, 0..3);
    log.attempt("flush", || writer.flush());
    add(&writer, 3..5);
    log.attempt("deleteAll", || writer.delete_all());
    writer.rollback().unwrap();
}

fn failing_delete_all(log: &Log) {
    log.begin("failing delete all");
    let messages = Messages::new(log);
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let writer = IndexWriter::new(dir, config(Arc::clone(&messages))).unwrap();
    add(&writer, 0..3);
    messages.fail_on_abort.store(true, Ordering::SeqCst);
    log.attempt("deleteAll", || writer.delete_all());
    messages.fail_on_abort.store(false, Ordering::SeqCst);
    writer.rollback().unwrap();
}

/// One document that needs more than twice the RAM buffer.
fn stall(log: &Log) {
    log.begin("stall");
    let config = config(Messages::new(log));
    config.set_ram_buffer_size_mb(0.125).unwrap();
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let writer = IndexWriter::new(dir, config).unwrap();
    let mut document = Document::new();
    for i in 0..20 {
        let value = format!("{}{i}", "x".repeat(30000));
        document.add(StringField::new("text", value, Store::NO).unwrap());
    }
    log.attempt("addDocument", || writer.add_document(&document));
    writer.rollback().unwrap();
}

fn flush_next_buffer(log: &Log) {
    log.begin("flush next buffer");
    let writer = writer(log);
    log.attempt("flushNextBuffer", || writer.flush_next_buffer());
    add(&writer, 0..3);
    log.attempt("flushNextBuffer", || writer.flush_next_buffer());
    writer.rollback().unwrap();
}

fn failing_compound_file(log: &Log) {
    log.begin("failing compound file");
    let dir: Arc<dyn Directory> = Arc::new(NoCompoundFileDirectory(ByteBuffersDirectory::new()));
    let writer = IndexWriter::new(dir, config(Messages::new(log))).unwrap();
    add(&writer, 0..3);
    log.attempt("flush", || writer.flush());
    writer.rollback().unwrap();
}

/// A directory that refuses to create a `.cfs` file.
struct NoCompoundFileDirectory(ByteBuffersDirectory);

impl Directory for NoCompoundFileDirectory {
    fn list_all(&self) -> Result<Vec<String>> {
        self.0.list_all()
    }

    fn delete_file(&self, name: &str) -> Result<()> {
        self.0.delete_file(name)
    }

    fn file_length(&self, name: &str) -> Result<i64> {
        self.0.file_length(name)
    }

    fn create_output(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        if name.ends_with(".cfs") {
            return Err(std::io::Error::other(format!("create {name}")).into());
        }
        self.0.create_output(name, context)
    }

    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        self.0.create_temp_output(prefix, suffix, context)
    }

    fn sync(&self, names: &[&str]) -> Result<()> {
        self.0.sync(names)
    }

    fn sync_metadata(&self) -> Result<()> {
        self.0.sync_metadata()
    }

    fn rename(&self, source: &str, dest: &str) -> Result<()> {
        self.0.rename(source, dest)
    }

    fn open_input(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
        self.0.open_input(name, context)
    }

    fn open_checksum_input(&self, name: &str) -> Result<Box<BufferedChecksumIndexInput>> {
        self.0.open_checksum_input(name)
    }

    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
        self.0.obtain_lock(name)
    }

    fn close(&self) -> Result<()> {
        self.0.close()
    }

    fn get_pending_deletions(&self) -> Result<std::collections::HashSet<String>> {
        self.0.get_pending_deletions()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// The lines the oracle prints.
fn oracle() -> Vec<String> {
    let output = jvm_fixture::launch(
        Command::new("java")
            .arg("-ea")
            .arg("-cp")
            .arg(jvm_fixture::jar(jvm_fixture::LUCENE_10_6_1, "lucene-core"))
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/sprint25-oracle/FlushInfoStreamOracle.java"),
            ),
    )
    .output()
    .expect("a JDK 25 is required to run the oracle");
    assert!(
        output.status.success(),
        "FlushInfoStreamOracle failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("UTF-8")
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn the_flush_path_reports_what_lucene_reports() {
    let log = Log::default();
    for name in ["main", "flusher"] {
        let log = log.clone();
        std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                deletes_and_updates(&log);
                delete_all(&log);
                failing_delete_all(&log);
                stall(&log);
                flush_next_buffer(&log);
                failing_compound_file(&log);
            })
            .unwrap()
            .join()
            .unwrap();
    }
    let java = oracle();
    // The scenarios reach every message.
    for (component, text) in MESSAGES {
        assert!(
            java.iter()
                .any(|line| line.starts_with(&format!("{component}: ")) && line.contains(text)),
            "no scenario reaches {component}: {text}"
        );
    }
    assert_eq!(log.0.lock().unwrap().join("\n"), java.join("\n"));
}

#[test]
fn only_durations_and_ids_are_masked() {
    assert_eq!(
        mask("applyTermDeletes took 0.12 msec for 1 segments and 2 del terms; 1 new deletions"),
        "applyTermDeletes took TIME msec for 1 segments and 2 del terms; 1 new deletions"
    );
    assert_eq!(
        mask("done stalling flushes for 1.5 msec: netBytes: 0.0 MB"),
        "done stalling flushes for TIME msec: netBytes: 0.0 MB"
    );
    assert_eq!(mask("flush time 1.2E-4 ms"), "flush time TIME ms");
    assert_eq!(mask("12 ms to write norms"), "TIME ms to write norms");
    assert_eq!(mask("_1(10.6.1):C5:id=0ab9 x"), "_1(10.6.1):C5:id=ID x");
}
