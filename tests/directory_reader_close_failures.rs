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

//! What `StandardDirectoryReader.doClose()` raises when the segment readers,
//! the writer's deleter, or both fail: the first failure, with each later one
//! suppressed into it. Compared with Lucene 10.6.1
//! (`tests/fixtures/sprint25-oracle/DirectoryReaderCloseFailuresOracle.java`,
//! which prints the same lines).

mod jvm_fixture;

use std::collections::HashSet;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rucene::document::Document;
use rucene::error::Result;
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::LogMergePolicy;
use rucene::index::merge_scheduler::SerialMergeScheduler;
use rucene::index::{CacheKey, ClosedListener};
use rucene::store::{
    ByteBuffersDirectory, Directory, FilterDirectory, IOContext, IndexInput, IndexOutput, Lock,
};
use rucene_test_framework::util::java_exceptions::java_throwable;

/// A directory that refuses to delete a file when told to.
struct RefusingDirectory {
    inner: FilterDirectory,
    refuses: AtomicBool,
}

impl Directory for RefusingDirectory {
    fn list_all(&self) -> Result<Vec<String>> {
        self.inner.list_all()
    }

    fn delete_file(&self, name: &str) -> Result<()> {
        if self.refuses.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("delete refused").into());
        }
        self.inner.delete_file(name)
    }

    fn file_length(&self, name: &str) -> Result<i64> {
        self.inner.file_length(name)
    }

    fn create_output(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        self.inner.create_output(name, context)
    }

    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        self.inner.create_temp_output(prefix, suffix, context)
    }

    fn sync(&self, names: &[&str]) -> Result<()> {
        self.inner.sync(names)
    }

    fn sync_metadata(&self) -> Result<()> {
        self.inner.sync_metadata()
    }

    fn rename(&self, source: &str, dest: &str) -> Result<()> {
        self.inner.rename(source, dest)
    }

    fn open_input(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
        self.inner.open_input(name, context)
    }

    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
        self.inner.obtain_lock(name)
    }

    fn close(&self) -> Result<()> {
        self.inner.close()
    }

    fn get_pending_deletions(&self) -> Result<HashSet<String>> {
        self.inner.get_pending_deletions()
    }

    fn ensure_open(&self) -> Result<()> {
        self.inner.ensure_open()
    }
}

/// The lines printed so far, shared with the listeners.
type Lines = Arc<Mutex<Vec<String>>>;

/// The closed listener of one segment reader.
struct Listener {
    ord: usize,
    fails: bool,
    lines: Lines,
}

impl ClosedListener for Listener {
    fn on_close(&self, _key: CacheKey) -> Result<()> {
        self.lines
            .lock()
            .unwrap()
            .push(format!("closed {}", self.ord));
        if self.fails {
            return Err(std::io::Error::other(format!("listener {}", self.ord)).into());
        }
        Ok(())
    }
}

/// `DirectoryReaderCloseFailuresOracle.close`.
fn close(listeners: bool, deletes: bool, writer_closed: bool, lines: &Lines) -> Result<()> {
    let print = |line: String| lines.lock().unwrap().push(line);
    print(format!(
        "case listeners={listeners} deletes={deletes} writerClosed={writer_closed}"
    ));
    let dir = Arc::new(RefusingDirectory {
        inner: FilterDirectory::new(Box::new(ByteBuffersDirectory::new())),
        refuses: AtomicBool::new(false),
    });
    let config = IndexWriterConfig::with_analyzer(None);
    config.set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))?;
    config.set_merge_policy(Some(Arc::new(LogMergePolicy::by_doc_count())))?;
    let writer = IndexWriter::new(Arc::clone(&dir) as _, config)?;
    for _segment in 0..2 {
        writer.add_document(&Document::new())?;
        writer.flush()?;
    }
    let reader = directory_reader::open_with_writer(&*writer)?;
    let leaves = Arc::clone(&reader).leaves()?;
    print(format!("segments {}", leaves.len()));
    for (ord, leaf) in leaves.iter().enumerate() {
        leaf.leaf_reader()
            .get_reader_cache_helper()
            .expect("a segment reader has a cache helper")
            .add_closed_listener(Arc::new(Listener {
                ord,
                fails: listeners,
                lines: Arc::clone(lines),
            }));
    }
    drop(leaves);
    writer.force_merge(1)?;
    writer.commit()?;
    if writer_closed {
        writer.close()?;
    }

    dir.refuses.store(deletes, Ordering::SeqCst);
    match reader.close() {
        Ok(()) => print("close completed".to_string()),
        Err(e) => {
            let thrown = java_throwable(&e);
            print(format!("close threw {thrown}"));
            for suppressed in thrown.suppressed() {
                print(format!("  suppressed {suppressed}"));
            }
        }
    }
    print(format!("refCount {}", reader.get_ref_count()));
    dir.refuses.store(false, Ordering::SeqCst);
    writer.close()
}

#[test]
fn every_later_failure_is_suppressed_into_the_first() {
    let lines = Lines::default();
    for writer_closed in [false, true] {
        for listeners in [false, true] {
            for deletes in [false, true] {
                close(listeners, deletes, writer_closed, &lines).expect("no other step fails");
            }
        }
    }
    let rust = lines.lock().unwrap().clone();

    let output = jvm_fixture::launch(
        Command::new("java")
            .arg("-ea")
            .arg("-cp")
            .arg(jvm_fixture::jar(jvm_fixture::LUCENE_10_6_1, "lucene-core"))
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/sprint25-oracle/DirectoryReaderCloseFailuresOracle.java"),
            ),
    )
    .output()
    .expect("a JDK 25 is required to run the oracle");
    assert!(
        output.status.success(),
        "the oracle failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let java = String::from_utf8(output.stdout).expect("UTF-8");
    let java: Vec<&str> = java.lines().collect();
    // The case the order is about: both segment readers and the deleter fail.
    let all = java
        .iter()
        .position(|line| *line == "case listeners=true deletes=true writerClosed=false")
        .expect("the oracle prints every case");
    assert_eq!(
        java[all + 4..all + 7],
        [
            "close threw java.io.IOException: listener 0",
            "  suppressed java.io.IOException: listener 1",
            "  suppressed java.io.IOException: delete refused",
        ]
    );
    assert_eq!(rust, java);
}
