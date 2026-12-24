//! Corrupt stored fields are read, or refused, as **Lucene 10.6.1** does.
//!
//! [`StoredFieldsCorruption.java`](SOURCE) writes one segment for each mode of
//! the default codec (LZ4 and DEFLATE, both with a preset dictionary) and each
//! shape of chunk:
//!
//! * `one` — one small document;
//! * `many` — forty small documents, whose lengths are packed;
//! * `big` — one document past twice the chunk size, so the chunk is sliced;
//! * `sliced` — two small documents beside such a large one.
//!
//! It then overwrites the chunk in place, at every byte of the chunk's header
//! and at points spread over its body, with `VInt`s of -5, -1 and
//! `Integer.MIN_VALUE` and with small bytes. That reaches the total, the
//! offsets, the document lengths, and the dictionary, block and compressed
//! lengths. Every variant is read by the reader and by its merge instance,
//! both to the end and by a visitor that stops after the first field, which
//! must not inflate, nor fail on, the slices after it.
//!
//! The values visited, the exception's class, and the message of every
//! `IOException` Lucene words itself must be the same.

#[path = "../../../tests/jvm_fixture/mod.rs"]
mod jvm_fixture;

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use randomizedtesting::jdk::exception::Throwable;
use rucene::error::Result;
use rucene::index::{
    directory_reader, FieldInfo, IndexReader, StoredFieldVisitor, StoredFieldVisitorStatus,
};
use rucene::store::{ByteBuffersDirectory, Directory, FSDirectory, DEFAULT_IO_CONTEXT};
use rucene_test_framework::util::java_exceptions::java_throwable;

/// The Java program.
const SOURCE: &str = include_str!("stored_fields_corruption_parity/StoredFieldsCorruption.java");

/// `StoredFieldsCorruption.VALUES`.
const VALUES: [&[u8]; 6] = [
    &[0xFB, 0xFF, 0xFF, 0xFF, 0x0F],
    &[0xFF, 0xFF, 0xFF, 0xFF, 0x0F],
    &[0x80, 0x80, 0x80, 0x80, 0x08],
    &[0],
    &[1],
    &[0x7F],
];

/// The one chunk whose damaged lengths reach past the bytes its blocks inflate
/// to without a refusal. Lucene then hands over what the output array held
/// there. The default backend of `flate2`, `zlib-rs`, copies matches in blocks
/// of its vector size, and so leaves bytes past the end of its output where
/// the C zlib of a JVM leaves none.
const READS_PAST_THE_INFLATED_BYTES: &str = "BEST_COMPRESSION-many";

/// Whether Lucene itself reads those left-over bytes in the read `java`: it
/// accepts the damaged lengths of the last document, or it reads a length of
/// 127 fields (value 5 at offset 58) until the chunk ends. The reads Lucene
/// refuses, and the other documents, stay compared. With the feature `zlib-c`
/// of `rucene` every read is equal.
fn reads_left_over_content(java: &str) -> bool {
    java.starts_with("BEST_COMPRESSION-many 58 5 ")
        || (java.contains(" 39 ") && java.ends_with(" ok"))
}

/// Prints every field it visits, and stops after `stop_after` of them.
struct Dump {
    out: String,
    stop_after: usize,
    count: usize,
}

impl Dump {
    fn add(&mut self, info: &FieldInfo, kind: char, hash: i32) -> Result<()> {
        self.count += 1;
        self.out += &format!(" {}={kind}{hash}", info.name);
        Ok(())
    }
}

/// `31 * h + e`, the hash of `String` and of `Arrays`.
fn hash(seed: i32, elements: impl Iterator<Item = i32>) -> i32 {
    elements.fold(seed, |h, e| h.wrapping_mul(31).wrapping_add(e))
}

/// `Long.hashCode(long)`.
fn long_hash(value: i64) -> i32 {
    (value ^ ((value as u64) >> 32) as i64) as i32
}

impl StoredFieldVisitor for Dump {
    fn needs_field(&mut self, _: &FieldInfo) -> Result<StoredFieldVisitorStatus> {
        Ok(if self.count >= self.stop_after {
            StoredFieldVisitorStatus::Stop
        } else {
            StoredFieldVisitorStatus::Yes
        })
    }

    fn binary_field(&mut self, info: &Arc<FieldInfo>, value: &[u8]) -> Result<()> {
        let h = hash(1, value.iter().map(|&b| i32::from(b as i8)));
        self.add(info, 'b', h)
    }

    fn string_field(&mut self, info: &Arc<FieldInfo>, value: String) -> Result<()> {
        let h = hash(0, value.encode_utf16().map(i32::from));
        self.add(info, 's', h)
    }

    fn int_field(&mut self, info: &Arc<FieldInfo>, value: i32) -> Result<()> {
        self.add(info, 'i', value)
    }

    fn long_field(&mut self, info: &Arc<FieldInfo>, value: i64) -> Result<()> {
        self.add(info, 'l', long_hash(value))
    }

    fn float_field(&mut self, info: &Arc<FieldInfo>, value: f32) -> Result<()> {
        self.add(info, 'f', value.to_bits() as i32)
    }

    fn double_field(&mut self, info: &Arc<FieldInfo>, value: f64) -> Result<()> {
        self.add(info, 'd', long_hash(value.to_bits() as i64))
    }
}

/// `StoredFieldsCorruption.describe` over the outcome of a read.
fn describe(outcome: std::thread::Result<Result<()>>) -> String {
    let throwable = match outcome {
        Ok(Ok(())) => return "ok".to_string(),
        Ok(Err(error)) => java_throwable(&error),
        Err(payload) => Throwable::from_panic(payload),
    };
    let class = throwable.class_name();
    if throwable.is_instance("java.io.IOException") && class != "java.io.EOFException" {
        let message = throwable.message().unwrap_or("null");
        let end = message.find(" (resource=").unwrap_or(message.len());
        format!("{class}: {}", &message[..end])
    } else {
        class.to_string()
    }
}

/// `StoredFieldsCorruption.visit`, checked line by line. A read that exhausts
/// Java's heap is not repeated.
fn visit(
    dir: &Arc<dyn Directory>,
    variant: &str,
    expected: &mut impl Iterator<Item = String>,
    differences: &mut Vec<(String, String)>,
) -> Result<()> {
    let reader: Arc<dyn IndexReader> = directory_reader::open(Arc::clone(dir))?;
    {
        let leaf = Arc::clone(&reader).leaves()?[0].leaf_reader();
        let fields = leaf.stored_fields()?;
        let merge = leaf
            .as_segment_reader()
            .expect("a segment reader")
            .get_fields_reader()?
            .expect("stored fields")
            .get_merge_instance()?;
        let last = leaf.max_doc() - 1;
        let docs = if last == 0 { vec![0] } else { vec![0, last] };
        for doc in docs {
            for stop_after in [1, 100] {
                for merging in [false, true] {
                    let java = expected.next().expect("a line for every read");
                    let how = if merging { "merge" } else { "read" };
                    let read = format!("{variant} {how} {doc} {stop_after}:");
                    assert!(java.starts_with(&read), "{java} is not about {read}");
                    if java.ends_with(" OutOfMemoryError") {
                        continue;
                    }
                    let mut dump = Dump {
                        out: String::new(),
                        stop_after,
                        count: 0,
                    };
                    let outcome = catch_unwind(AssertUnwindSafe(|| {
                        if merging {
                            merge.document(doc, &mut dump)
                        } else {
                            fields.document_with_visitor(doc, &mut dump)
                        }
                    }));
                    let rust = format!("{read}{} {}", dump.out, describe(outcome));
                    if rust != java {
                        differences.push((java, rust));
                    }
                }
            }
        }
    }
    reader.close()
}

fn check(
    root: &Path,
    name: &str,
    expected: &mut impl Iterator<Item = String>,
) -> Vec<(String, String)> {
    let dir: Arc<dyn Directory> = Arc::new(FSDirectory::open(root.join(name)).unwrap());
    let copy: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let mut fdt = String::new();
    for file in dir.list_all().unwrap() {
        if file.ends_with(".fdt") {
            fdt.clone_from(&file);
        }
        if file != "write.lock" {
            copy.copy_from(&*dir, &file, &file, &*DEFAULT_IO_CONTEXT)
                .unwrap();
        }
    }
    let good = std::fs::read(root.join(name).join(&fdt)).unwrap();
    let large = name.ends_with("big") || name.ends_with("sliced");
    let start = 54;
    let end = good.len() - 16;
    let step = ((end - start) / if large { 20 } else { 60 }).max(1);
    let dense_end = start + if large { 14 } else { 70 };
    let mut differences = Vec::new();
    let mut at = start;
    while at < end {
        for (v, value) in VALUES.iter().enumerate() {
            let mut bad = good.clone();
            let length = value.len().min(end - at);
            bad[at..at + length].copy_from_slice(&value[..length]);
            copy.delete_file(&fdt).unwrap();
            let mut out = copy.create_output(&fdt, &*DEFAULT_IO_CONTEXT).unwrap();
            out.write_bytes(&bad, 0, bad.len()).unwrap();
            out.close().unwrap();
            visit(
                &copy,
                &format!("{name} {at} {v}"),
                expected,
                &mut differences,
            )
            .unwrap();
        }
        at += if at < dense_end { 1 } else { step };
    }
    if name == READS_PAST_THE_INFLATED_BYTES {
        let all = differences.len();
        differences.retain(|(java, _)| !reads_left_over_content(java));
        println!(
            "{name}: {} reads differ in the bytes zlib left past its output",
            all - differences.len()
        );
    }
    differences
}

#[test]
fn corrupt_chunks_are_read_or_refused_as_lucene_does() {
    let root =
        std::env::temp_dir().join(format!("rucene-stored-corruption-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let source = root.join("StoredFieldsCorruption.java");
    std::fs::write(&source, SOURCE).unwrap();
    let output = jvm_fixture::launch(
        Command::new("java")
            .current_dir(&root)
            .args(["-ea:org.apache.lucene...", "-Xmx512m", "-cp"])
            .arg(jvm_fixture::jar(jvm_fixture::LUCENE_10_6_1, "lucene-core"))
            .arg(&source)
            .arg(&root),
    )
    .output()
    .expect("a JDK 25 is required");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut expected = std::str::from_utf8(&output.stdout)
        .unwrap()
        .lines()
        .map(str::to_string);
    let mut differences = Vec::new();
    for mode in ["BEST_SPEED", "BEST_COMPRESSION"] {
        for shape in ["one", "many", "big", "sliced"] {
            differences.extend(check(&root, &format!("{mode}-{shape}"), &mut expected));
        }
    }
    assert_eq!(expected.next(), None, "Lucene reads no other variant");
    let _ = std::fs::remove_dir_all(&root);
    assert!(
        differences.is_empty(),
        "{} reads differ:\n{}",
        differences.len(),
        differences
            .iter()
            .take(40)
            .map(|(java, rust)| format!("Lucene {java}\nRucene {rust}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}
