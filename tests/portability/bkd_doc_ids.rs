//! Portability tests for the BKD leaf doc-id codec against Apache Lucene Core
//! 10.6.1.
//!
//! The Java fixture `BkdDocIdsFixture` writes a points index whose four fields
//! exercise the four doc-id encodings of `DocIdsWriter` — BITSET_IDS,
//! DELTA_BPV_16, BPV_21 and BPV_24 — and reads such an index back, printing
//! every doc id produced by a full-range `intersect`. Each test here drives
//! both sides of the same corpus:
//!
//! * `java_writes_rucene_reads` — Java writes the index, Rucene's `BKDReader`
//!   reads it and must reproduce every doc id. This is the direction that
//!   catches a Rucene reader that mis-decodes a Java leaf (the BITSET_IDS
//!   absolute-vs-relative bug, the missing BPV_21 reader, the scalar-vs-
//!   vectorized BPV_24 dispatch).
//! * `rucene_writes_java_reads` — Rucene's `BKDWriter` writes the index, Java
//!   reads it and must reproduce every doc id. This is the direction that
//!   catches a Rucene writer that emits a different byte layout than Java (the
//!   DELTA_BPV_16 adjacent-pairs bug, the missing BPV_21 writer, the scalar
//!   BPV_24 written under version 10).
//! * `a_count_the_block_does_not_hold_fails_as_in_java` — `BkdCorruptCountOracle`
//!   reads blocks of every encoding with counts no writer emits, over the three
//!   kinds of `IndexInput`; the doc ids or the exception must be Java's.
//!
//! The corpus is a single leaf of 512 points per field with distinct values,
//! so the doc-id encoding is chosen purely by the doc-id layout:
//!
//! | field   | first doc | step | span / max                          | encoding   |
//! |---------|-----------|------|-------------------------------------|------------|
//! | `bitset`| 64        | 2    | span 1023 ≤ 512<<4                  | BITSET_IDS |
//! | `delta` | 2000      | 128  | span 65409 > 512<<4, ≤ 0xFFFF       | DELTA_BPV_16 |
//! | `bpv21` | 100000    | 256  | max ≤ 0x1FFFFF                      | BPV_21     |
//! | `bpv24` | 1966336   | 256  | max > 0x1FFFFF, ≤ 0xFFFFFF          | BPV_24     |
//!
//! A missing Maven or JDK is a hard failure, not a skip: a portability test has
//! nothing to assert without the reference implementation, so skipping would
//! report success while proving nothing. This matches the other tests under
//! `tests/portability/`.

#[path = "../jvm_fixture/mod.rs"]
mod jvm_fixture;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::Mutex;

use rucene::document::IntPoint;
use rucene::error::{LuceneError, LuceneErrorKind};
use rucene::index::point_values::{IntersectVisitor, Relation};
use rucene::store::mmap::MMapDirectory;
use rucene::store::{
    ByteBuffersDirectory, Directory, FSDirectory, IndexInput, NIOFSDirectory, DEFAULT_IO_CONTEXT,
    READONCE_IO_CONTEXT,
};
use rucene::util::bkd::{BKDConfig, BKDReader, BKDWriter, DocIdsWriter};

// ---------------------------------------------------------------------------
// Corpus
// ---------------------------------------------------------------------------

/// One more than the largest doc id used (2_097_152), matching the fixture.
const MAX_DOC: i32 = 2_097_153;

/// Points per field: one full leaf of the default 512-point leaf size.
const POINTS_PER_FIELD: i32 = 512;

/// Bytes per dimension: a single `IntPoint` dimension.
const BYTES_PER_DIM: i32 = 4;

struct FieldSpec {
    name: &'static str,
    first_doc: i32,
    step: i32,
}

const FIELDS: [FieldSpec; 4] = [
    FieldSpec {
        name: "bitset",
        first_doc: 64,
        step: 2,
    },
    FieldSpec {
        name: "delta",
        first_doc: 2000,
        step: 128,
    },
    FieldSpec {
        name: "bpv21",
        first_doc: 100000,
        step: 256,
    },
    FieldSpec {
        name: "bpv24",
        first_doc: 1966336,
        step: 256,
    },
];

fn expected_doc_ids(spec: &FieldSpec) -> Vec<i32> {
    (0..POINTS_PER_FIELD)
        .map(|i| spec.first_doc + spec.step * i)
        .collect()
}

// ---------------------------------------------------------------------------
// Java harness driver
// ---------------------------------------------------------------------------

fn harness_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/java-codec-harness")
}

/// Serialises Maven invocations, which all share one `target/` directory.
static HARNESS_LOCK: Mutex<()> = Mutex::new(());

fn which_mvn() -> Result<String, String> {
    // Probed once per process: the answer cannot change during a run.
    static PROBE: std::sync::OnceLock<Result<String, String>> = std::sync::OnceLock::new();
    PROBE
        .get_or_init(|| {
            for candidate in ["mvn", "mvnw"] {
                if Command::new(candidate)
                    .arg("-v")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|status| status.success())
                    .unwrap_or(false)
                {
                    return Ok(candidate.to_string());
                }
            }
            Err("Maven is not available on PATH".to_string())
        })
        .clone()
}

/// Fails the test when Maven is unavailable.
fn require_maven() {
    if let Err(reason) = which_mvn() {
        panic!("BKD doc-id portability tests require Maven and a JDK: {reason}");
    }
}

/// Runs the fixture with the given mode and returns its stdout.
fn run_fixture(out_dir: &Path, mode: &str) -> Result<String, String> {
    run_java(
        "org.apache.lucene.rucene.codec.BkdDocIdsFixture",
        &format!("{} {mode}", out_dir.display()),
    )
}

/// Runs the harness class `main_class` with `args` and returns its stdout.
fn run_java(main_class: &str, args: &str) -> Result<String, String> {
    let _guard = HARNESS_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let harness = harness_dir();
    if !harness.join("pom.xml").exists() {
        return Err(format!("pom.xml not found in {}", harness.display()));
    }
    let mvn = which_mvn()?;
    let output = jvm_fixture::launch(
        Command::new(mvn)
            .arg("-q")
            .arg("compile")
            .arg("exec:java")
            .arg("-Dlucene.useScalarFMA=false")
            .arg(format!("-Dexec.mainClass={main_class}"))
            .arg(format!("-Dexec.args={args}"))
            .current_dir(&harness),
    )
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .output()
    .map_err(|e| format!("failed to spawn Maven: {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        return Err(format!(
            "{main_class} {args} failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        ));
    }
    Ok(stdout)
}

fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rucene-portability-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch directory is creatable");
    dir
}

// ---------------------------------------------------------------------------
// Rucene side
// ---------------------------------------------------------------------------

/// Writes the corpus with Rucene's `BKDWriter`, producing `<field>.kdm`,
/// `<field>.kdi` and `<field>.kdd` in `dir`, exactly as the Java fixture's
/// write mode does.
fn write_corpus(dir: &Path) {
    let directory = FSDirectory::open(dir).expect("directory");
    for spec in FIELDS {
        let config = BKDConfig::of(
            1,
            1,
            BYTES_PER_DIM,
            BKDConfig::DEFAULT_MAX_POINTS_IN_LEAF_NODE,
        )
        .expect("BKDConfig");
        let mut meta = directory
            .create_output(&format!("{}.kdm", spec.name), &*DEFAULT_IO_CONTEXT)
            .expect("kdm output");
        let mut index = directory
            .create_output(&format!("{}.kdi", spec.name), &*DEFAULT_IO_CONTEXT)
            .expect("kdi output");
        let mut data = directory
            .create_output(&format!("{}.kdd", spec.name), &*DEFAULT_IO_CONTEXT)
            .expect("kdd output");

        // The writer's temp directory is never touched for this corpus: 512
        // points fit in the heap budget, so the point writer stays in memory.
        let temp_dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let mut writer = BKDWriter::new_default(
            MAX_DOC,
            temp_dir,
            spec.name,
            config,
            16.0,
            POINTS_PER_FIELD as i64,
        )
        .expect("BKDWriter");
        for i in 0..POINTS_PER_FIELD {
            let mut packed = vec![0u8; BYTES_PER_DIM as usize];
            IntPoint::encode_dimension(i, &mut packed, 0);
            writer
                .add(&packed, spec.first_doc + spec.step * i)
                .expect("add point");
        }
        writer
            .finish(&mut *data)
            .expect("finish")
            .expect("the tree has points")
            .run(&mut *meta, &mut *index)
            .expect("write index");
        writer.close().expect("close writer");
        meta.close().expect("close meta");
        index.close().expect("close index");
        data.close().expect("close data");
    }
}

/// Collects every doc id a full-range `intersect` produces.
///
/// Only the single-document callbacks are overridden; the bulk ones keep their
/// interface defaults, which fan out to the single-document ones. That matters:
/// `DocIdsWriter` picks between `visit(IntsRef)`, `visit(DocIdSetIterator)` and
/// `visit(int)` according to how the doc ids of a leaf were encoded, so only
/// the fanned-out trace is a property of the traversal algorithm rather than
/// of the doc-id codec.
#[derive(Default)]
struct DocIdCollector {
    doc_ids: Vec<i32>,
}

impl IntersectVisitor for DocIdCollector {
    fn visit(&mut self, doc_id: i32) -> rucene::error::Result<()> {
        self.doc_ids.push(doc_id);
        Ok(())
    }

    fn visit_with_value(&mut self, doc_id: i32, _packed_value: &[u8]) -> rucene::error::Result<()> {
        self.doc_ids.push(doc_id);
        Ok(())
    }

    fn compare(
        &self,
        _min_packed_value: &[u8],
        _max_packed_value: &[u8],
    ) -> rucene::error::Result<Relation> {
        Ok(Relation::CellCrossesQuery)
    }
}

/// Reads the corpus with Rucene's `BKDReader` and returns the doc ids of every
/// field, in field order.
fn read_corpus(dir: &Path) -> Vec<Vec<i32>> {
    let directory = FSDirectory::open(dir).expect("directory");
    FIELDS
        .iter()
        .map(|spec| {
            let mut meta = directory
                .open_input(&format!("{}.kdm", spec.name), &*READONCE_IO_CONTEXT)
                .expect("kdm input");
            let mut index = directory
                .open_input(&format!("{}.kdi", spec.name), &*READONCE_IO_CONTEXT)
                .expect("kdi input");
            let mut data = directory
                .open_input(&format!("{}.kdd", spec.name), &*READONCE_IO_CONTEXT)
                .expect("kdd input");
            let reader = BKDReader::new(&mut *meta, &mut *index, &mut *data).expect("BKDReader");
            let mut collector = DocIdCollector::default();
            // `PointValues.intersect(IntersectVisitor)`, which is
            // `intersect(visitor, getPointTree())`.
            rucene::index::point_values::intersect(
                &mut collector,
                reader.point_tree().expect("point tree").as_mut(),
            )
            .expect("intersect");
            collector.doc_ids
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Puts the Rust side under the switch the JVM oracle gets: the environment
/// variable `lucene.useScalarFMA`, this port's form of the
/// `-Dlucene.useScalarFMA` system property (`Constants.getSysProp`), set to
/// `false` before any vector computation reads `Constants.HAS_FAST_SCALAR_FMA`
/// (`rucene::util::vector_util::use_fma`), which is evaluated once.
fn pin_scalar_fma_off() {
    static PIN: std::sync::Once = std::sync::Once::new();
    PIN.call_once(|| std::env::set_var("lucene.useScalarFMA", "false"));
}

/// Java writes the index, Rucene reads it and reproduces every doc id.
#[test]
fn java_writes_rucene_reads() {
    pin_scalar_fma_off();
    require_maven();
    let dir = scratch_dir("bkd-doc-ids-java-writes");
    let stdout = run_fixture(&dir, "write").expect("fixture write mode");

    // The fixture reports the corpus it wrote; sanity-check the header lines so
    // a fixture regression fails here rather than as a confusing doc-id diff.
    assert!(
        stdout.contains("fixture=BkdDocIdsFixture"),
        "fixture header missing:\n{stdout}"
    );
    assert!(
        stdout.contains("mode=write"),
        "fixture mode missing:\n{stdout}"
    );
    assert!(
        stdout.contains("max_doc=2097153"),
        "fixture max_doc missing:\n{stdout}"
    );
    assert!(
        stdout.contains("points_per_field=512"),
        "fixture points_per_field missing:\n{stdout}"
    );

    let doc_ids = read_corpus(&dir);
    for (spec, actual) in FIELDS.iter().zip(&doc_ids) {
        assert_eq!(
            *actual,
            expected_doc_ids(spec),
            "field {}: Rucene mis-read a Java-written leaf",
            spec.name
        );
    }
}

/// Rucene writes the index, Java reads it and reproduces every doc id.
#[test]
fn rucene_writes_java_reads() {
    pin_scalar_fma_off();
    require_maven();
    let dir = scratch_dir("bkd-doc-ids-rucene-writes");
    write_corpus(&dir);
    let stdout = run_fixture(&dir, "read").expect("fixture read mode");

    for spec in FIELDS {
        let line = stdout
            .lines()
            .find(|line| line.starts_with(&format!("field {} ", spec.name)))
            .unwrap_or_else(|| {
                panic!("fixture printed no line for field {}:\n{stdout}", spec.name)
            });
        let value = line.split_once("doc_ids=").expect("doc_ids= token").1;
        let actual: Vec<i32> = if value.is_empty() {
            Vec::new()
        } else {
            value
                .split(',')
                .map(|token| token.parse().expect("doc id"))
                .collect()
        };
        assert_eq!(
            actual,
            expected_doc_ids(&spec),
            "field {}: Java mis-read a Rucene-written leaf",
            spec.name
        );
    }
}

// ---------------------------------------------------------------------------
// Counts the block does not hold
// ---------------------------------------------------------------------------

/// `BkdCorruptCountOracle.MAX_POINTS`.
const CORRUPT_MAX_POINTS: usize = 32;

/// `BkdCorruptCountOracle.PAYLOAD`.
const CORRUPT_PAYLOAD: i32 = 2100;

/// `BkdCorruptCountOracle.COUNTS`.
const CORRUPT_COUNTS: [i32; 12] = [-1, -2, 0, 31, 32, 33, 48, 64, 65, 100, 600, 5000];

/// `BkdCorruptCountOracle.ENCODINGS`: the encoding byte and the BKD version.
const CORRUPT_ENCODINGS: [(i32, i32); 7] = [
    (-2, 10),
    (0, 10),
    (16, 10),
    (21, 10),
    (24, 9),
    (24, 10),
    (32, 10),
];

/// `31 * hash + doc` over the doc ids, in Java's wrapping `int` arithmetic.
fn hash_doc(hash: i32, doc: i32) -> i32 {
    hash.wrapping_mul(31).wrapping_add(doc)
}

struct HashingVisitor {
    hash: i32,
}

impl IntersectVisitor for HashingVisitor {
    fn visit(&mut self, doc_id: i32) -> rucene::error::Result<()> {
        self.hash = hash_doc(self.hash, doc_id);
        Ok(())
    }

    fn visit_with_value(&mut self, doc_id: i32, _packed_value: &[u8]) -> rucene::error::Result<()> {
        self.visit(doc_id)
    }

    fn compare(&self, _min: &[u8], _max: &[u8]) -> rucene::error::Result<Relation> {
        Ok(Relation::CellCrossesQuery)
    }
}

/// The outcome of the oracle for an exception: its class and message; the
/// class alone for the end of the file, whose message names the input.
fn exception_text(error: &LuceneError) -> String {
    match &error.kind {
        LuceneErrorKind::Unchecked {
            class,
            message: Some(message),
            ..
        } => format!("{class}: {message}"),
        LuceneErrorKind::Io(io) if io.kind() == std::io::ErrorKind::UnexpectedEof => {
            "java.io.EOFException".to_string()
        }
        LuceneErrorKind::IllegalArgument { message, .. } => {
            format!("java.lang.IllegalArgumentException: {message}")
        }
        _ => format!("{error:?}"),
    }
}

/// `BkdCorruptCountOracle.read`.
fn read_corrupt(input: &mut dyn IndexInput, version: i32, count: i32, visit: bool) -> String {
    let mut doc_ids = [0i32; CORRUPT_MAX_POINTS];
    let result = if visit {
        let mut visitor = HashingVisitor { hash: 1 };
        DocIdsWriter::read_doc_ids_visitor(input, count, &mut visitor, &mut doc_ids, version)
            .map(|()| visitor.hash)
    } else {
        DocIdsWriter::read_doc_ids(input, count, &mut doc_ids, version)
            .map(|()| doc_ids.iter().fold(1, |hash, &doc| hash_doc(hash, doc)))
    };
    match result {
        Ok(hash) => format!("ok {hash}"),
        Err(error) => exception_text(&error),
    }
}

/// The count of a leaf reaches `DocIdsWriter` unchecked. A count the arrays do
/// not hold must fail where Java fails and with its exception: the
/// `IndexOutOfBoundsException` of a bulk `readInts`, whose range check depends
/// on the input, or the `ArrayIndexOutOfBoundsException` of a single store.
#[test]
fn a_count_the_block_does_not_hold_fails_as_in_java() {
    require_maven();
    let dir = scratch_dir("bkd-doc-ids-corrupt-count");
    let stdout = run_java(
        "org.apache.lucene.util.bkd.BkdCorruptCountOracle",
        &dir.display().to_string(),
    )
    .expect("corrupt-count oracle");
    let expected: Vec<&str> = stdout.lines().filter(|line| line.contains(" v")).collect();

    let rust = dir.join("rust");
    let directories: [(&str, Box<dyn Directory>); 3] = [
        (
            "mmap",
            Box::new(MMapDirectory::open(rust.join("mmap")).expect("mmap directory")),
        ),
        (
            "niofs",
            Box::new(NIOFSDirectory::open(rust.join("niofs")).expect("niofs directory")),
        ),
        ("buffers", Box::new(ByteBuffersDirectory::new())),
    ];
    let mut actual = Vec::new();
    for (name, directory) in &directories {
        for (bpv, version) in CORRUPT_ENCODINGS {
            let file = format!("b{}_{version}", bpv & 0xFF);
            let mut out = directory
                .create_output(&file, &*DEFAULT_IO_CONTEXT)
                .expect("output");
            out.write_byte(bpv as u8).expect("encoding byte");
            for i in 0..CORRUPT_PAYLOAD {
                out.write_byte(((i * 7) & 0x7F) as u8).expect("payload");
            }
            out.close().expect("close output");
            for count in CORRUPT_COUNTS {
                for visit in [false, true] {
                    let mut input = directory
                        .open_input(&file, &*DEFAULT_IO_CONTEXT)
                        .expect("input");
                    let outcome = read_corrupt(input.as_mut(), version, count, visit);
                    input.close().expect("close input");
                    let mode = if visit { "visitor" } else { "array" };
                    actual.push(format!("{name} {bpv} v{version} {count} {mode} {outcome}"));
                }
            }
        }
    }
    assert_eq!(expected.len(), actual.len(), "oracle output:\n{stdout}");
    let differences: Vec<String> = expected
        .iter()
        .zip(&actual)
        .filter(|(java, rust)| **java != rust.as_str())
        .map(|(java, rust)| format!("java {java}\nrust {rust}"))
        .collect();
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}
