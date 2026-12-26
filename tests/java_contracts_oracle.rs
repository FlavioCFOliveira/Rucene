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

//! Contracts of `DocIdSet.iterator()` and `CommandLineUtil` against Lucene
//! 10.6.1 (`tests/fixtures/java-contracts/JavaContractsOracle.java`), and of
//! `LockVerifyServer` for a command it does not know
//! (`LockVerifyServer.java:115-117`).

mod jvm_fixture;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use rucene::error::Result;
use rucene::search::doc_id_set::DocIdSet;
use rucene::store::LockVerifyServer;
use rucene::util::{CommandLineUtil, NotDocIdSet, RoaringDocIdSet};
use rucene_test_framework::util::java_exceptions::{java_class_name, java_throwable};

fn oracle(arguments: &[&str]) -> Vec<String> {
    let output = jvm_fixture::launch(
        Command::new("java")
            .arg("-cp")
            .arg(
                std::env::join_paths(
                    ["lucene-core", "lucene-analysis-common"]
                        .map(|a| jvm_fixture::jar(jvm_fixture::LUCENE_10_6_1, a)),
                )
                .expect("jars"),
            )
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/java-contracts/JavaContractsOracle.java"),
            )
            .args(arguments),
    )
    .output()
    .expect("a JDK 25 is required to run the oracle");
    assert!(
        output.status.success(),
        "JavaContractsOracle failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("UTF-8")
        .lines()
        .map(str::to_string)
        .collect()
}

/// An empty `RoaringDocIdSet` answers `null`, which a `NotDocIdSet` over it
/// dereferences only when it advances.
#[test]
fn an_empty_set_answers_no_iterator() -> Result<()> {
    let empty = Arc::new(RoaringDocIdSet::builder(10).build());
    let mut rust = vec![format!("empty {}", empty.iterator()?.is_none())];
    for target in [-1, 0, 5] {
        let set = NotDocIdSet::new(10, Arc::clone(&empty) as Arc<dyn DocIdSet + Send + Sync>);
        let mut it = set.iterator()?.expect("a NotDocIdSet always iterates");
        let before = it.doc_id();
        let moved = if target < 0 {
            it.next_doc()
        } else {
            it.advance(target)
        };
        rust.push(format!(
            "not false {before} {}",
            moved.map_or_else(|e| java_class_name(&e), |doc| doc.to_string())
        ));
    }
    assert_eq!(rust, oracle(&["sets"]));
    Ok(())
}

/// The exceptions of `newFSDirectory` and their causes.
#[test]
fn bad_directory_classes_throw_as_lucene() {
    const NAMES: &[&str] = &[
        "",
        " ",
        "Nope",
        "org.example.Nope",
        "ByteBuffersDirectory",
        "org.apache.lucene.store.ByteBuffersDirectory",
        "Directory",
        "RandomAccessInput",
        "FSDirectory",
        "NIOFSDirectory",
        "MMapDirectory",
    ];
    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().join("index");
    let rust: Vec<String> = NAMES
        .iter()
        .map(
            |name| match CommandLineUtil::new_fs_directory(name, &path) {
                Ok(_) => "OK".to_string(),
                Err(e) => {
                    let e = java_throwable(&e);
                    let cause = e
                        .cause()
                        .map_or_else(|| "-".to_string(), ToString::to_string);
                    format!("{e} <- {cause}")
                }
            },
        )
        .collect();
    let path = path.to_string_lossy();
    let arguments: Vec<&str> = ["directories", &path]
        .into_iter()
        .chain(NAMES.iter().copied())
        .collect();
    assert_eq!(rust, oracle(&arguments));
}

/// `throw new RuntimeException("Unrecognized command: " + command)`.
#[test]
fn the_lock_server_refuses_an_unknown_command() {
    let error = LockVerifyServer::run("127.0.0.1", 1, |address| {
        std::thread::spawn(move || {
            let mut client = TcpStream::connect(address).expect("connect");
            client.write_all(&[1]).expect("the client's id");
            let mut byte = [0_u8; 1];
            client.read_exact(&mut byte).expect("the starting gun");
            assert_eq!(byte[0], LockVerifyServer::START_GUN_SIGNAL);
            client.write_all(&[77]).expect("the command");
            // The server closes the connection without an answer.
            assert!(!matches!(client.read(&mut byte), Ok(n) if n > 0));
        });
    })
    .expect_err("an unknown command");
    assert_eq!(
        java_throwable(&error).to_string(),
        "java.lang.RuntimeException: Unrecognized command: 77"
    );
}
