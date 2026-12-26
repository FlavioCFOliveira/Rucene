//! Bulk reads of the store against Apache Lucene Core 10.6.1, with a range
//! inside or outside the destination array.
//!
//! `StoreRangeOracle` reads one file through every directory implementation
//! and, for each, through the input itself, its clone, a slice, a
//! `BufferedIndexInput.wrap` slice, a `FilterIndexInput` and the checksum
//! input. It gives the same kind of ranges to `BufferedChecksum`. Each line
//! holds the outcome (the class and message of the exception), the position of
//! the input afterwards, a hash of the array and the checksum; the lines of the
//! port must be the same.
//!
//! A missing Maven or JDK is a hard failure, not a skip, as in the other tests
//! under `tests/portability/`.

#[path = "../jvm_fixture/mod.rs"]
mod jvm_fixture;

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;

use rucene::error::{LuceneError, LuceneErrorKind, Result as LuceneResult};
use rucene::store::mmap::MMapDirectory;
use rucene::store::{
    BufferedChecksum, BufferedIndexInput, ByteBuffersDirectory, ChecksumIndexInput, Directory,
    FilterIndexInput, IndexInput, NIOFSDirectory, DEFAULT_IO_CONTEXT,
};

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

const FILE_LENGTH: usize = 5003;
const STARTS: [i64; 4] = [0, 1, 1021, 4099];

/// Array length, offset, length.
const RANGES: [[usize; 3]; 12] = [
    [8, 0, 8],
    [8, 2, 6],
    [600, 0, 600],
    [8, 0, 9],
    [8, 8, 1],
    [8, 9, 0],
    [8, 3, 8],
    [8, 13, 2],
    [8, 0, 2000],
    [400, 0, 401],
    [400, 7, 600],
    [5000, 0, 5000],
];

/// Preloaded bytes, array length, offset, length.
const UPDATES: [[usize; 4]; 7] = [
    [0, 10, 5, 5],
    [0, 10, 5, 8],
    [1020, 10, 5, 8],
    [0, 10, 11, 0],
    [0, 2000, 900, 1100],
    [0, 2000, 1000, 1500],
    [3, 2000, 1000, 1500],
];

const LONG_UPDATES: [[usize; 4]; 10] = [
    [0, 10, 5, 5],
    [0, 10, 5, 8],
    [3, 10, 5, 8],
    [3, 10, 10, 1],
    [3, 10, 11, 0],
    [0, 10, 11, 0],
    [1020, 10, 5, 8],
    [0, 300, 100, 201],
    [8, 300, 100, 260],
    [1023, 200, 0, 200],
];

/// Byte `i` of the file and of the arrays given to the checksum.
fn pattern(i: usize) -> u8 {
    (i * 31 + 7) as u8
}

/// `StoreRangeOracle.outcome`: the class alone for the end of the file, whose
/// message names the input.
fn outcome(result: LuceneResult<()>) -> String {
    let error: LuceneError = match result {
        Ok(()) => return "ok".to_string(),
        Err(error) => error,
    };
    match &error.kind {
        // Java prints a missing message as `null`.
        LuceneErrorKind::Unchecked { class, message, .. } => {
            format!("{class}: {}", message.as_deref().unwrap_or("null"))
        }
        LuceneErrorKind::Io(io) if io.kind() == std::io::ErrorKind::UnexpectedEof => {
            "java.io.EOFException".to_string()
        }
        LuceneErrorKind::IllegalArgument { message, .. } => {
            format!("java.lang.IllegalArgumentException: {message}")
        }
        _ => format!("{error:?}"),
    }
}

/// `31 * hash + value` over the values, in Java's wrapping `int` arithmetic.
fn hash(values: impl Iterator<Item = i32>) -> i32 {
    values.fold(1i32, |hash, v| hash.wrapping_mul(31).wrapping_add(v))
}

/// `StoreRangeOracle.read`, but for the checksum.
fn read(input: &mut dyn IndexInput, method: &str, range: [usize; 3]) -> String {
    let [array_length, offset, length] = range;
    let (outcome, hash) = match method {
        "ints" => {
            let mut dst = vec![0i32; array_length];
            let outcome = outcome(input.read_ints(Some(&mut dst), offset, length));
            (outcome, hash(dst.into_iter()))
        }
        "longs" => {
            let mut dst = vec![0i64; array_length];
            let outcome = outcome(input.read_longs(Some(&mut dst), offset, length));
            // `Long.hashCode(v)`.
            (
                outcome,
                hash(dst.into_iter().map(|v| (v ^ (v >> 32)) as i32)),
            )
        }
        _ => {
            let mut dst = vec![0f32; array_length];
            let outcome = outcome(input.read_floats(Some(&mut dst), offset, length));
            (outcome, hash(dst.into_iter().map(|v| v.to_bits() as i32)))
        }
    };
    let position = input.file_pointer().expect("file pointer");
    format!("{array_length} {offset} {length} {outcome} {position} {hash}")
}

fn open(dir: &dyn Directory, kind: &str) -> Box<dyn IndexInput> {
    let input = dir.open_input("f", &*DEFAULT_IO_CONTEXT).expect("input");
    let slice_length = FILE_LENGTH as i64 - 5;
    match kind {
        "input" => input,
        "clone" => input.clone_input().expect("clone"),
        "slice" => input.slice("s", 3, slice_length).expect("slice"),
        "wrap" => Box::new(BufferedIndexInput::wrap("w", input, 3, slice_length).expect("wrap")),
        "filter" => Box::new(FilterIndexInput::new("filter", input)),
        other => panic!("{other}"),
    }
}

fn run(name: &str, dir: &dyn Directory, lines: &mut Vec<String>) {
    let mut out = dir
        .create_output("f", &*DEFAULT_IO_CONTEXT)
        .expect("output");
    for i in 0..FILE_LENGTH {
        out.write_byte(pattern(i)).expect("byte");
    }
    out.close().expect("close output");
    for kind in ["input", "clone", "slice", "wrap", "filter", "checksum"] {
        for start in STARTS {
            for range in RANGES {
                for method in ["ints", "longs", "floats"] {
                    let (text, checksum) = if kind == "checksum" {
                        let mut input = dir.open_checksum_input("f").expect("checksum input");
                        ChecksumIndexInput::seek(&mut *input, start).expect("seek");
                        let text = read(&mut *input, method, range);
                        (text, input.get_checksum().expect("checksum").to_string())
                    } else {
                        let mut input = open(dir, kind);
                        input.seek(start).expect("seek");
                        (read(&mut *input, method, range), "-".to_string())
                    };
                    lines.push(format!("{name}-{kind} {method} {start} {text} {checksum}"));
                }
            }
        }
    }
}

fn preloaded(count: usize) -> BufferedChecksum {
    let mut checksum = BufferedChecksum::new();
    for i in 0..count {
        checksum.update(i as u8);
    }
    checksum
}

fn checksums(lines: &mut Vec<String>) {
    let mut push = |method: &str, update: [usize; 4], outcome: String, checksum: i64| {
        let [preload, array_length, offset, length] = update;
        lines.push(format!(
            "BufferedChecksum {method} {preload} {array_length} {offset} {length} {outcome} {checksum}"
        ));
    };
    for update in UPDATES {
        let mut checksum = preloaded(update[0]);
        let bytes: Vec<u8> = (0..update[1]).map(pattern).collect();
        let result = checksum.update_bytes(&bytes, update[2], update[3]);
        push("bytes", update, outcome(result), checksum.get_value());
    }
    for update in LONG_UPDATES {
        let mut checksum = preloaded(update[0]);
        let longs: Vec<i64> = (0..update[1])
            .map(|i| (i as i64).wrapping_mul(0x0102_0304_0506_0708))
            .collect();
        let result = checksum.update_longs(&longs, update[2], update[3]);
        push("longs", update, outcome(result), checksum.get_value());
    }
}

/// `readInts`, `readLongs` and `readFloats` of every input, and the updates of
/// `BufferedChecksum`, fail where Lucene fails and with its exception, and
/// leave the position, the array and the checksum Lucene leaves.
#[test]
fn ranges_outside_the_array_fail_as_in_java() {
    let dir = scratch_dir("store-ranges");
    let stdout = run_java(
        "org.apache.lucene.store.StoreRangeOracle",
        &dir.display().to_string(),
    )
    .expect("store range oracle");
    let expected: Vec<&str> = stdout
        .lines()
        .filter(|line| {
            ["mmap-", "niofs-", "buffers-", "BufferedChecksum "]
                .iter()
                .any(|prefix| line.starts_with(prefix))
        })
        .collect();

    let rust = dir.join("rust");
    let mut actual = Vec::new();
    run(
        "mmap",
        &MMapDirectory::open(rust.join("mmap")).expect("mmap directory"),
        &mut actual,
    );
    run(
        "niofs",
        &NIOFSDirectory::open(rust.join("niofs")).expect("niofs directory"),
        &mut actual,
    );
    run("buffers", &ByteBuffersDirectory::new(), &mut actual);
    checksums(&mut actual);

    assert_eq!(expected.len(), actual.len(), "oracle output:\n{stdout}");
    let differences: Vec<String> = expected
        .iter()
        .zip(&actual)
        .filter(|(java, rust)| **java != rust.as_str())
        .map(|(java, rust)| format!("java {java}\nrust {rust}"))
        .collect();
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}
