//! The oracle harness on every Lucene version of
//! `tests/jvm_fixture/mod.rs`: one process runs the same source-file oracle
//! and the same main class of `java-codec-harness` against each version, and
//! each run reports the `Version.LATEST` of its own jars.
//!
//! A missing JDK, Maven or Lucene jar is a hard failure, not a skip.

#[path = "jvm_fixture/mod.rs"]
mod jvm_fixture;

use std::path::{Path, PathBuf};
use std::process::Command;

use jvm_fixture::{jar, jar_in, LuceneVersion, DEFAULT_LUCENE, LUCENE_10_6_1, LUCENE_VERSIONS};

/// The directory of `java-codec-harness`.
fn harness() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/java-codec-harness")
}

/// A directory of its own under `TMPDIR`, removed on drop.
struct WorkDir(PathBuf);

impl WorkDir {
    fn new(name: &str) -> WorkDir {
        let path = std::env::temp_dir().join(format!(
            "rucene-oracle-versions-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create the work directory");
        WorkDir(path)
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The value of the `version=` line `command` prints.
fn reported_version(command: &Command) -> String {
    let output = jvm_fixture::launch(command)
        .output()
        .expect("a JDK and Maven are required to run the Lucene oracles");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "the oracle failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
        .lines()
        .find_map(|l| l.strip_prefix("version="))
        .unwrap_or_else(|| panic!("no version line in:\n{stdout}"))
        .to_string()
}

/// `MergedFieldsFixture.java`, launched as a single source file on `lucene`.
fn source_file_oracle(lucene: LuceneVersion, out: &Path) -> String {
    reported_version(
        Command::new("java")
            .arg("-cp")
            .arg(jar(lucene, "lucene-core"))
            .arg(
                harness()
                    .join("src/main/java/org/apache/lucene/rucene/codec/MergedFieldsFixture.java"),
            )
            .arg(out)
            .arg("postings"),
    )
}

/// `CodecIndexWriter`, a main class of the Maven harness; on `lucene` when
/// given, else on what the harness runs by default.
fn harness_oracle(lucene: Option<LuceneVersion>, out: &Path) -> String {
    let mut command = Command::new("mvn");
    command
        .arg("-q")
        .arg("compile")
        .arg("exec:java")
        .arg("-Dexec.mainClass=org.apache.lucene.rucene.codec.CodecIndexWriter")
        .arg(format!("-Dexec.args={} postings", out.display()))
        .current_dir(harness());
    if let Some(lucene) = lucene {
        command.arg(lucene.maven_property());
    }
    reported_version(&command)
}

#[test]
fn both_kinds_of_oracle_run_on_every_lucene_version_in_one_process() {
    let work = WorkDir::new("run");
    // Twice, so that the second round reuses what the first prepared for the
    // other version.
    for round in 0..2 {
        for lucene in LUCENE_VERSIONS {
            let out = work.0.join(format!("{lucene}-{round}"));
            assert_eq!(
                source_file_oracle(lucene, &out.join("source")),
                lucene.as_str(),
                "source-file oracle, round {round}"
            );
            assert_eq!(
                harness_oracle(Some(lucene), &out.join("harness")),
                lucene.as_str(),
                "java-codec-harness, round {round}"
            );
        }
    }
    assert_eq!(
        harness_oracle(None, &work.0.join("default")),
        DEFAULT_LUCENE.as_str(),
        "java-codec-harness without a version"
    );
}

/// `pom.xml` runs a plain `mvn` on the default version too.
#[test]
fn the_pom_defaults_to_the_default_version() {
    let pom = std::fs::read_to_string(harness().join("pom.xml")).expect("read pom.xml");
    assert!(pom.contains(&format!(
        "<lucene.version>{DEFAULT_LUCENE}</lucene.version>"
    )));
}

#[test]
fn a_missing_jar_names_its_artifact_and_version() {
    let empty = WorkDir::new("empty");
    for (artifact, version) in [
        ("lucene-core", LUCENE_10_6_1.as_str()),
        (
            "randomizedtesting-runner",
            LUCENE_10_6_1.randomizedtesting(),
        ),
    ] {
        let panic = std::panic::catch_unwind(|| jar_in(&empty.0, LUCENE_10_6_1, artifact))
            .expect_err("the repository is empty");
        let message = panic.downcast_ref::<String>().expect("a message");
        assert!(
            message.contains(&format!("the jar of {artifact} {version} is required")),
            "{message}"
        );
    }
}
