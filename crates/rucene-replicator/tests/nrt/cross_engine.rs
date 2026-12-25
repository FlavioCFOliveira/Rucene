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

//! Replication between Lucene 10.6.1 and Rucene: a Rucene replica follows a
//! Lucene primary, and a Lucene replica follows a Rucene primary. Lucene has
//! no such test, because it has one engine.
//!
//! The Lucene node is the unchanged `TestSimpleServer` of
//! `tests/fixtures/replicator-java`, on the published jars. The 11 Java files
//! of its package are compiled together, once per run of the suite, into a
//! directory at the head of the class path, because they use package-private
//! members of the module. The Java commands need a `java` of version 21 or
//! later on `PATH`, with the module `jdk.compiler`, and the jars of
//! `Module::Replicator` in the local Maven repository.
//!
//! After each flush every node searches the same version and finds the same
//! documents, and each index file both directories hold is the same byte by
//! byte ([`Cluster::check`]). At the end `CheckIndex` of both engines finds
//! each directory clean.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, PoisonError};

use randomizedtesting::jdk::reflect::{Class, Method};
use randomizedtesting::junit::{AfterClass, Assert, BeforeClass};
use rucene::error::Result;
use rucene::store::{Directory, FSDirectory};
use rucene_test_framework::util::java_exceptions::{rethrow_java, try_with};
use rucene_test_framework::util::lucene_test_case::SuppressSysoutChecks;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use super::cluster::{
    test_method, Cluster, Engine, FileValue, Group, Layout, LocalHost, Place, Role,
};
use super::java_lang::runtime_exception;
use crate::core_support::class_annotated;
use crate::sprint17_oracle::{self, Module};

/// The Java class a Lucene node runs.
const TEST_SIMPLE_SERVER: &str = "org.apache.lucene.replicator.nrt.TestSimpleServer";

/// The number of Java files of the package.
const JAVA_FILES: usize = 11;

/// The class path of the Java nodes while the suite runs.
static CLASS_PATH: Mutex<Option<String>> = Mutex::new(None);

/// A scenario: the group it leaves running.
type Scenario = fn(&mut Cluster, &Layout) -> Result<Group>;

/// The scenarios of the suite, by the prefix of their methods.
const SCENARIOS: [(&str, Scenario); 6] = [
    ("testReplicate", Cluster::replicate),
    ("testMerges", Cluster::replicate_merges),
    (
        "testUpdatesAndDeletes",
        Cluster::replicate_updates_and_deletes,
    ),
    ("testRestartReplica", Cluster::restart_replica),
    (
        "testPrimaryChangeWhileReplicaIsDown",
        Cluster::restart_replica_after_primary_change,
    ),
    ("testPromotion", promotion),
];

/// `TestCrossEngineReplication`, a class of this port only: each scenario
/// with a Lucene primary and a Rucene replica, then the other way round.
pub fn class_def() -> Arc<Class> {
    let mut methods = Vec::new();
    for (name, scenario) in SCENARIOS {
        for (direction, primary) in [
            ("LuceneToRucene", Engine::Lucene),
            ("RuceneToLucene", Engine::Rucene),
        ] {
            methods.push(test_method(&format!("{name}{direction}"), move || {
                run_scenario(primary, scenario)
            }));
        }
    }
    class_annotated(
        "org.apache.lucene.replicator.nrt.TestCrossEngineReplication",
        methods,
        |class| {
            class
                .annotate(SuppressSysoutChecks {
                    bug_url: "Stuff gets printed, important stuff for debugging a failure"
                        .to_string(),
                })
                .method(
                    Method::new("compileJavaNodes")
                        .annotate(BeforeClass)
                        .static_body(|| match compile_java_nodes() {
                            Ok(class_path) => set_class_path(Some(class_path)),
                            Err(e) => rethrow_java(e),
                        }),
                )
                .method(
                    Method::new("forgetJavaNodes")
                        .annotate(AfterClass)
                        .static_body(|| set_class_path(None)),
                )
        },
    )
}

fn set_class_path(class_path: Option<String>) {
    *CLASS_PATH.lock().unwrap_or_else(PoisonError::into_inner) = class_path;
}

/// Runs `scenario` with a primary of the engine `primary` and one replica of
/// the other, then checks the directories they leave.
fn run_scenario(primary: Engine, scenario: Scenario) -> Result<()> {
    let class_path = CLASS_PATH
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("INVARIANT: compileJavaNodes ran before the tests");
    let mut cluster = Cluster::new(
        vec![Arc::new(LocalHost::new(FileValue::Content))],
        &class_path,
    )?;
    let layout = Layout {
        primary: local(primary),
        replicas: vec![local(primary.other())],
    };
    let group = scenario(&mut cluster, &layout)?;
    let paths: Vec<String> = group.nodes().map(|node| node.path.clone()).collect();
    cluster.finish(group)?;
    for path in &paths {
        check_index_by_both(&class_path, path)?;
    }
    Ok(())
}

fn local(engine: Engine) -> Place {
    Place { engine, host: 0 }
}

/// Promotion of the replica's directory by a node of its engine, which is
/// not the old primary's ([`Cluster::promote_replica`]); then each directory
/// changes engine: a node of the other engine starts as primary on the
/// directory of the new primary, and one starts as its replica on the other
/// directory.
fn promotion(cluster: &mut Cluster, layout: &Layout) -> Result<Group> {
    let mut group = cluster.promote_replica(layout, false)?;
    cluster.add_documents(&group.primary, 10)?;
    let version = cluster.flush(&group)?;

    let mut replica = group.replicas.remove(0);
    cluster.stop(&mut replica)?;
    cluster.stop(&mut group.primary)?;
    group.primary = cluster.start_node(
        local(group.primary.place.engine.other()),
        group.primary.process.id,
        &group.primary.path,
        Role::Primary(version + 1),
    )?;
    let forced = group.primary.process.init_infos_version;
    Assert::assert_true_msg(
        &format!("version {forced} of the new primary is not above {version}"),
        forced > version,
    );
    let replica = cluster.start_node(
        local(replica.place.engine.other()),
        replica.process.id,
        &replica.path,
        Role::Replica(group.primary.process.tcp_port),
    )?;
    group.replicas.push(replica);
    cluster.check(&group, forced)?;

    group.send_replicas()?;
    cluster.add_documents(&group.primary, 10)?;
    cluster.flush(&group)?;
    Ok(group)
}

// --- the Java side ---

/// The arguments of `java` for a node with the system `properties`, in the
/// order of `TestNRTReplication.startNode`; the class path stands for
/// `getJvmForkArguments()`.
pub fn java_arguments(class_path: &str, properties: &[(String, String)]) -> Vec<String> {
    let mut arguments = vec!["-Xmx512m".to_string()];
    arguments.extend(
        properties
            .iter()
            .map(|(name, value)| format!("-D{name}={value}")),
    );
    arguments.extend(
        [
            "-ea",
            "-cp",
            class_path,
            "org.junit.runner.JUnitCore",
            TEST_SIMPLE_SERVER,
        ]
        .map(str::to_string),
    );
    arguments
}

/// Compiles the Java files of the package together into a new directory, and
/// returns the class path of the Java nodes: that directory, then the
/// verified jars. The directory is removed after the suite that calls this.
///
/// # Errors
///
/// `RuntimeException` with the compiler's output when it fails.
pub fn compile_java_nodes() -> Result<String> {
    let package = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/replicator-java/org/apache/lucene/replicator/nrt");
    let mut sources: Vec<PathBuf> = package
        .read_dir()?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<_>>()?;
    sources.retain(|path| path.extension().is_some_and(|e| e == "java"));
    sources.sort();
    Assert::assert_equals(JAVA_FILES, sources.len());

    let classes = LuceneTestCase::create_temp_dir_prefix("java-nodes").to_file();
    let class_path = std::env::join_paths(
        std::iter::once(classes.clone()).chain(sprint17_oracle::class_path(Module::Replicator)),
    )
    .map_err(|e| runtime_exception(e.to_string()))?
    .into_string()
    .map_err(|path| runtime_exception(format!("not UTF-8: {}", path.display())))?;
    // A JRE has the compiler's module but no `javac` command.
    let output = Command::new("java")
        .args(["-Xmx512m", "-m", "jdk.compiler/com.sun.tools.javac.Main"])
        .args(["-proc:none", "-encoding", "UTF-8", "-cp", &class_path, "-d"])
        .arg(&classes)
        .args(&sources)
        .output()?;
    if !output.status.success() {
        return Err(runtime_exception(format!(
            "javac failed ({}):\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(class_path)
}

/// `CheckIndex` of both engines on the closed index at `path`.
fn check_index_by_both(class_path: &str, path: &str) -> Result<()> {
    let dir: Arc<dyn Directory> = Arc::new(FSDirectory::open(Path::new(path))?);
    try_with(
        dir,
        |dir| dir.close(),
        // It fails on an index that is not clean.
        |dir| TestUtil::check_index(Arc::clone(dir)).map(|_| ()),
    )?;
    let output = Command::new("java")
        .args(["-Xmx512m", "-ea", "-cp", class_path])
        .args(["org.apache.lucene.index.CheckIndex", path, "-level", "3"])
        .output()?;
    let text = String::from_utf8_lossy(&output.stdout);
    Assert::assert_true_msg(
        &format!(
            "Lucene's CheckIndex of {path} ({}):\n{text}{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ),
        output.status.success() && text.contains("No problems were detected with this index."),
    );
    Ok(())
}
