//! Parity of HNSW and scalar-quantized vector files, graph merging and
//! quantizers with **Lucene 10.6.1** (rmp #720, #721, #723, #725, #726, #727
//! and #734).
//!
//! The Lucene side is [`KnnMergeParity.java`](SOURCE), run on the local JDK
//! with the Lucene 10.6.1 jars of the local Maven repository. Both sides derive
//! every vector from the same hash of a document number, so nothing is
//! exchanged but the output.
//!
//! # Indexes
//!
//! A case is `<kind>-<similarity>-<shape>`:
//!
//! * **kind** — `float` and `byte` use `Lucene99HnswVectorsFormat`, a
//!   `ScalarEncoding` constant uses `Lucene104HnswScalarQuantizedVectorsFormat`;
//!   all build a graph for every segment (threshold 0) on a single worker;
//! * **similarity** — every function. Only `DOT_PRODUCT` gets unit vectors: the
//!   others get vectors 2 to 10 times longer, `COSINE` included;
//! * **shape** — three segments, merged into one: `plain`; `equal`, three
//!   segments of one size; `deletes`, a quarter of each deleted; `decay`, few
//!   deletes in the largest; `overthreshold`, the largest one losing 60 % of
//!   its documents, so it cannot be the base graph; `sparse`, a third of the
//!   documents without a vector; `emptied`, as `sparse` with every vector
//!   deleted, so the merged field has none; `sorted`, an index sort plus deletes.
//!
//! Each side writes three segments, commits, deletes, and force-merges. The
//! `HNSW` info-stream messages, and every byte of every vector file of the
//! flushed and of the merged segments, must be Lucene's, once each random
//! segment id is replaced (each side's footer checksum is checked on its own).
//! Then both sides read both merged indexes: `CheckIndex` finds them clean, and
//! every vector and the hits of five queries are the same.

mod core_support;
#[path = "../../../tests/jvm_fixture/mod.rs"]
mod jvm_fixture;
mod vector_support;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once, PoisonError};

use rucene::codecs::hnsw::flat_vectors::{DefaultFlatVectorScorer, FlatVectorsScorer};
use rucene::codecs::knn_vectors::KnnVectorsFormat;
use rucene::codecs::lucene104::scalar_quantized_vectors::{
    Lucene104HnswScalarQuantizedVectorsFormat, Lucene104ScalarQuantizedVectorsFormat,
};
use rucene::codecs::lucene99::hnsw_vectors_format::Lucene99HnswVectorsFormat;
use rucene::document::{
    Document, KnnByteVectorField, KnnFloatVectorField, NumericDocValuesField, Store, StringField,
};
use rucene::error::{LuceneErrorKind, Result};
use rucene::index::check_index::{CheckIndex, Level};
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::{NoMergePolicy, TieredMergePolicy};
use rucene::index::merge_scheduler::SerialMergeScheduler;
use rucene::index::segment_infos::SegmentInfos;
use rucene::index::terms::Term;
use rucene::index::vector_values::from_floats;
use rucene::index::{directory_reader, IndexReader, VectorSimilarityFunction};
use rucene::search::sort::{Sort, SortField, SortFieldType};
use rucene::search::{
    Executor, IndexSearcher, KnnByteVectorQuery, KnnFloatVectorQuery, Query, TaskExecutor,
    NO_MORE_DOCS,
};
use rucene::store::{Directory, FSDirectory};
use rucene::util::hnsw::{
    DenseNodesIterator, HnswBuilder, HnswConcurrentMergeBuilder, HnswGraph, HnswGraphBuilder,
    InitializedHnswGraphBuilder, NodesIterator, OnHeapHnswGraph, UpdateGraphsUtils,
};
use rucene::util::quantization::{
    OptimizedScalarQuantizer, QuantizationResult, ScalarEncoding, ScalarQuantizer,
};
use rucene::util::{BytesRef, FixedBitSet, InfoStream};
use rucene_test_framework::util::java_exceptions::java_class_name;
use rucene_test_framework::util::TestUtil;

use vector_support::{HnswOverFlatFormat, HookFlatFormat};

/// The Java program.
const SOURCE: &str = include_str!("knn_merge_parity/KnnMergeParity.java");

/// `TestUtil.alwaysKnnVectorsFormat` is an `AssertingCodec`, which needs the
/// test framework and its dependencies.
const JARS: [&str; 6] = [
    "lucene-core",
    "lucene-codecs",
    "lucene-test-framework",
    "randomizedtesting-runner",
    "junit",
    "hamcrest",
];

/// A directory of its own under `TMPDIR`, removed on drop.
struct WorkDir(PathBuf);

impl WorkDir {
    fn new(label: &str) -> WorkDir {
        static N: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rucene-knn-merge-parity-{label}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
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

/// Runs the Java program and returns the lines it printed.
fn java(work: &Path, args: &[&str]) -> Vec<String> {
    let source = work.join("KnnMergeParity.java");
    std::fs::write(&source, SOURCE).expect("write the Java source");
    let jars = JARS.map(|artifact| jvm_fixture::jar(jvm_fixture::LUCENE_10_6_1, artifact));
    let output = jvm_fixture::launch(
        Command::new("java")
            .current_dir(work)
            .arg(format!("-Djava.io.tmpdir={}", work.display()))
            .arg("-Xmx1g")
            .arg("-cp")
            .arg(std::env::join_paths(jars).expect("a class path"))
            .arg(&source)
            .args(args),
    )
    .output()
    .expect("a JDK 25 is required");
    assert!(
        output.status.success(),
        "KnnMergeParity.java {args:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("the JVM prints UTF-8")
        .lines()
        .map(str::to_string)
        .collect()
}

/// Asserts the two outputs equal, naming the first differing line.
fn assert_same_lines(what: &str, java: &[String], rust: &[String]) {
    let mut group = "";
    for (i, (j, r)) in java.iter().zip(rust).enumerate() {
        if j.starts_with("graph ") || j.starts_with("case ") {
            group = j;
        }
        assert_eq!(
            r, j,
            "{what}: line {i} ({group}), Rucene left, Lucene right"
        );
    }
    assert_eq!(rust.len(), java.len(), "{what}: the number of lines");
}

// ---------------------------------------------------------------------------
// Vectors
// ---------------------------------------------------------------------------

fn hash(doc: i64, i: i64) -> u64 {
    let mut z = doc
        .wrapping_mul(1_000_003)
        .wrapping_add(i)
        .wrapping_add(0x9E37_79B9_7F4A_7C15_u64 as i64) as u64;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn vector(doc: i64, dim: usize, unit: bool) -> Vec<f32> {
    let mut v: Vec<f32> = (0..dim as i64)
        .map(|i| ((hash(doc, i) >> 40) as i64 - (1 << 23)) as f32 / (1 << 23) as f32)
        .collect();
    if unit {
        let length = v
            .iter()
            .map(|&x| f64::from(x) * f64::from(x))
            .sum::<f64>()
            .sqrt();
        v.iter_mut()
            .for_each(|x| *x = (f64::from(*x) / length) as f32);
    } else {
        let scale = 2.0 + (hash(doc, -1) >> 40) as f32 / (1 << 21) as f32;
        v.iter_mut().for_each(|x| *x *= scale);
    }
    v
}

fn bytes(doc: i64, dim: usize) -> Vec<u8> {
    (0..dim as i64)
        .map(|i| (hash(doc, i) >> 56) as u8)
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hexadecimal"))
        .collect()
}

/// `Integer.toHexString(Float.floatToIntBits(f))`: one `NaN`.
fn float_bits(f: f32) -> String {
    format!("{:x}", if f.is_nan() { 0x7FC0_0000 } else { f.to_bits() })
}

// ---------------------------------------------------------------------------
// Indexes
// ---------------------------------------------------------------------------

struct Case {
    name: String,
    kind: String,
    similarity: VectorSimilarityFunction,
    shape: String,
    dim: usize,
}

impl Case {
    fn new(name: &str) -> Case {
        let parts: Vec<&str> = name.split('-').collect();
        Case {
            name: name.to_string(),
            kind: parts[0].to_string(),
            similarity: SIMILARITIES
                .iter()
                .find(|(name, _)| *name == parts[1])
                .expect("a similarity")
                .1,
            shape: parts[2].to_string(),
            dim: if parts[0] == "byte" { 7 } else { 13 },
        }
    }

    fn segments(&self) -> [i32; 3] {
        if self.shape == "equal" {
            [150, 150, 150]
        } else {
            [260, 340, 150]
        }
    }

    fn encoding(&self) -> Option<ScalarEncoding> {
        ENCODINGS
            .iter()
            .find(|(name, _)| *name == self.kind)
            .map(|(_, encoding)| *encoding)
    }

    fn format(&self) -> Arc<dyn KnnVectorsFormat> {
        match self.encoding() {
            None => {
                Arc::new(Lucene99HnswVectorsFormat::with_max_conn_beam_width_threshold(8, 40, 0))
            }
            Some(encoding) => Arc::new(
                Lucene104HnswScalarQuantizedVectorsFormat::with_merge_exec(
                    encoding, 8, 40, 1, None, 0,
                )
                .unwrap(),
            ),
        }
    }

    /// The format whose writer prepares nothing for the merge scorer, which
    /// then quantizes the vectors read back.
    fn fallback_format(&self) -> Arc<dyn KnnVectorsFormat> {
        Arc::new(HnswOverFlatFormat {
            flat: HookFlatFormat {
                r#in: Arc::new(Lucene104ScalarQuantizedVectorsFormat::with_encoding(
                    self.encoding().expect("a quantized kind"),
                )),
                merge: Arc::new(|writer, field_info, merge_state, _| {
                    writer.merge_one_flat_vector_field(field_info, merge_state)?;
                    Ok(None)
                }),
                wrap_reader: None,
            },
            read: Box::new(Lucene104HnswScalarQuantizedVectorsFormat::new()),
            max_conn: 8,
            beam_width: 40,
            tiny_segments_threshold: 0,
        })
    }

    fn has_vector(&self, doc: i32) -> bool {
        !matches!(self.shape.as_str(), "sparse" | "emptied") || doc % 3 != 0
    }

    fn deleted(&self, segment: usize, i: i32, doc: i32) -> bool {
        match self.shape.as_str() {
            "deletes" | "sorted" => i % 4 == 1,
            "overthreshold" => segment == 1 && i % 5 < 3,
            "decay" => segment == 1 && i % 7 == 0,
            "emptied" => self.has_vector(doc),
            _ => false,
        }
    }

    fn unit(&self) -> bool {
        self.similarity == VectorSimilarityFunction::DOT_PRODUCT
    }

    fn add_field(&self, d: &mut Document, doc: i32) -> Result<()> {
        let doc = i64::from(doc);
        if self.kind == "byte" {
            d.add(KnnByteVectorField::new(
                "v",
                bytes(doc, self.dim),
                self.similarity,
            )?);
        } else {
            d.add(KnnFloatVectorField::new(
                "v",
                vector(doc, self.dim, self.unit()),
                self.similarity,
            )?);
        }
        Ok(())
    }

    fn query(&self, q: i64) -> Result<Arc<dyn Query>> {
        let doc = 1_000_000 + q;
        Ok(if self.kind == "byte" {
            Arc::new(KnnByteVectorQuery::new("v", bytes(doc, self.dim), 10)?)
        } else {
            Arc::new(KnnFloatVectorQuery::new(
                "v",
                vector(doc, self.dim, self.unit()),
                10,
            )?)
        })
    }
}

const SIMILARITIES: [(&str, VectorSimilarityFunction); 4] = [
    ("EUCLIDEAN", VectorSimilarityFunction::EUCLIDEAN),
    ("DOT_PRODUCT", VectorSimilarityFunction::DOT_PRODUCT),
    ("COSINE", VectorSimilarityFunction::COSINE),
    (
        "MAXIMUM_INNER_PRODUCT",
        VectorSimilarityFunction::MAXIMUM_INNER_PRODUCT,
    ),
];

const SHAPES: [&str; 8] = [
    "plain",
    "equal",
    "deletes",
    "decay",
    "overthreshold",
    "sparse",
    "emptied",
    "sorted",
];

const ENCODINGS: [(&str, ScalarEncoding); 5] = [
    ("UNSIGNED_BYTE", ScalarEncoding::UnsignedByte),
    ("PACKED_NIBBLE", ScalarEncoding::PackedNibble),
    ("SEVEN_BIT", ScalarEncoding::SevenBit),
    (
        "SINGLE_BIT_QUERY_NIBBLE",
        ScalarEncoding::SingleBitQueryNibble,
    ),
    ("DIBIT_QUERY_NIBBLE", ScalarEncoding::DibitQueryNibble),
];

/// The vector files of one segment.
#[derive(Debug, Default)]
struct Segment {
    stage: String,
    name: String,
    id: Vec<u8>,
    files: Vec<(String, Vec<u8>)>,
}

/// What writing one case produced.
#[derive(Debug, Default)]
struct Written {
    hnsw: Vec<String>,
    segments: Vec<Segment>,
}

fn parse_written(lines: &[String]) -> HashMap<String, Written> {
    let mut all: HashMap<String, Written> = HashMap::new();
    let mut case = String::new();
    for line in lines {
        let (key, rest) = line.split_once(' ').expect("a key and a value");
        if key == "case" {
            case = rest.to_string();
            all.insert(case.clone(), Written::default());
            continue;
        }
        let written = all.get_mut(&case).expect("a case");
        match key {
            "hnsw" => written.hnsw.push(rest.to_string()),
            "segment" => {
                let parts: Vec<&str> = rest.split(' ').collect();
                written.segments.push(Segment {
                    stage: parts[0].to_string(),
                    name: parts[1].to_string(),
                    id: unhex(parts[2]),
                    files: Vec::new(),
                });
            }
            "file" => {
                let (name, bytes) = rest.split_once(' ').expect("name and bytes");
                let segment = written.segments.last_mut().expect("a segment");
                segment.files.push((name.to_string(), unhex(bytes)));
            }
            _ => panic!("unexpected line {line}"),
        }
    }
    all
}

/// `KnnMergeParity.print`: the message without the time it reports.
fn without_time(message: &str) -> String {
    let mut words: Vec<&str> = message.trim().split(' ').collect();
    for i in 1..words.len() {
        if words[i] == "ms" {
            words[i - 1] = "T";
        }
    }
    words.join(" ")
}

/// Records the `HNSW` messages.
#[derive(Default)]
struct HnswMessages(Mutex<Vec<String>>);

impl InfoStream for HnswMessages {
    fn java_class_name(&self) -> &'static str {
        "KnnMergeParity$1"
    }

    fn message(&self, _component: &str, message: &str) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(without_time(message));
    }

    fn is_enabled(&self, component: &str) -> bool {
        component == "HNSW"
    }

    fn close(&self) {}
}

/// `lucene-test-framework` on the class path: segments name the `Asserting`
/// codec, which is read back by name.
fn install_services() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let loader = rucene_test_framework::class_loader();
        rucene::codecs::reload_codecs(loader).unwrap();
        rucene::codecs::knn_vectors::reload_knn_vectors_format(loader).unwrap();
        rucene::codecs::postings::reload_postings_formats(loader).unwrap();
        rucene::codecs::doc_values::reload_doc_values_formats(loader).unwrap();
    });
}

/// Rucene's `write`.
fn write(out: &Path, c: &Case, format: Arc<dyn KnnVectorsFormat>) -> Result<Written> {
    std::fs::create_dir_all(out).expect("create the case directory");
    let dir: Arc<dyn Directory> = Arc::new(FSDirectory::open(out)?);
    let messages = Arc::new(HnswMessages::default());
    let config = IndexWriterConfig::new();
    config.set_codec(TestUtil::always_knn_vectors_format(format))?;
    config.set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))?;
    config.set_merge_policy(Some(NoMergePolicy::instance()))?;
    config.set_use_compound_file(false)?;
    config.set_info_stream(Arc::clone(&messages) as Arc<dyn InfoStream>)?;
    if c.shape == "sorted" {
        config.set_index_sort(Sort::new_fields(vec![SortField::new(
            Some("sort".to_string()),
            SortFieldType::Long,
        )?])?)?;
    }
    let w = IndexWriter::new(Arc::clone(&dir), config)?;
    let mut written = Written::default();
    let mut deletes = Vec::new();
    let mut doc = 0;
    for (segment, size) in c.segments().into_iter().enumerate() {
        for i in 0..size {
            let mut d = Document::new();
            d.add(StringField::new("id", doc.to_string(), Store::YES)?);
            d.add(NumericDocValuesField::new(
                "sort",
                (hash(i64::from(doc), -2) >> 1) as i64,
            ));
            if c.has_vector(doc) {
                c.add_field(&mut d, doc)?;
            }
            w.add_document(&d)?;
            if c.deleted(segment, i, doc) {
                deletes.push(doc);
            }
            doc += 1;
        }
        w.commit()?;
    }
    dump(&dir, "flushed", out, &mut written.segments)?;
    for id in deletes {
        w.delete_documents_by_terms(vec![Term::new(
            "id",
            BytesRef::new(id.to_string().into_bytes()),
        )])?;
    }
    w.commit()?;
    w.get_config()
        .set_merge_policy(Some(Arc::new(TieredMergePolicy::new())))?;
    w.force_merge(1)?;
    w.commit()?;
    dump(&dir, "merged", out, &mut written.segments)?;
    w.close()?;
    written.hnsw = messages
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    Ok(written)
}

fn dump(dir: &Arc<dyn Directory>, stage: &str, out: &Path, to: &mut Vec<Segment>) -> Result<()> {
    for info in SegmentInfos::read_latest_commit(Arc::clone(dir))?.iter() {
        let mut names: Vec<String> = info
            .files()?
            .into_iter()
            .filter(|file| file.rsplit('.').next().is_some_and(|e| e.starts_with('v')))
            .collect();
        names.sort();
        to.push(Segment {
            stage: stage.to_string(),
            name: info.info.name.clone(),
            id: info.info.id().to_vec(),
            files: names
                .into_iter()
                .map(|name| {
                    let bytes = std::fs::read(out.join(&name)).expect("read a vector file");
                    (name, bytes)
                })
                .collect(),
        });
    }
    Ok(())
}

/// `java.util.zip.CRC32` of `bytes`.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// Replaces the id of the index header, at its fixed place after the magic, the
/// codec name and the version, and drops the footer's checksum after checking
/// it.
fn normalized(what: &str, bytes: &[u8], id: &[u8], by: &[u8]) -> Vec<u8> {
    let (body, footer) = bytes.split_at(bytes.len() - 8);
    assert_eq!(
        u64::from_be_bytes(footer.try_into().unwrap()),
        u64::from(crc32(body)),
        "{what}: the footer checksum must cover the file"
    );
    let at = 4 + 1 + usize::from(bytes[4]) + 4;
    let mut body = body.to_vec();
    assert_eq!(
        &body[at..at + 16],
        id,
        "{what}: the header names the segment"
    );
    body[at..at + 16].copy_from_slice(by);
    body
}

fn assert_written_like_lucene(case: &str, java: &Written, rust: &Written) {
    assert_eq!(rust.hnsw, java.hnsw, "{case}: the HNSW messages");
    let names = |w: &Written| -> Vec<(String, String, Vec<String>)> {
        w.segments
            .iter()
            .map(|s| {
                let files = s.files.iter().map(|(name, _)| name.clone()).collect();
                (s.stage.clone(), s.name.clone(), files)
            })
            .collect()
    };
    assert_eq!(names(rust), names(java), "{case}: the vector files");
    assert_eq!(java.segments.len(), 4, "{case}: three flushed, one merged");
    for (r, j) in rust.segments.iter().zip(&java.segments) {
        for ((name, rust_bytes), (_, java_bytes)) in r.files.iter().zip(&j.files) {
            let what = format!("{case}: {} {name}", r.stage);
            let rust_body = normalized(&format!("Rucene, {what}"), rust_bytes, &r.id, &r.id);
            let java_body = normalized(&format!("Lucene, {what}"), java_bytes, &j.id, &r.id);
            if let Some(at) = rust_body.iter().zip(&java_body).position(|(a, b)| a != b) {
                panic!(
                    "{what}: byte {at} of {} is {:#04x}, Lucene's is {:#04x}",
                    java_body.len(),
                    rust_body[at],
                    java_body[at]
                );
            }
            assert_eq!(rust_body.len(), java_body.len(), "{what}: the length");
        }
    }
}

/// Rucene's `read`.
fn read(root: &Path, c: &Case) -> Result<Vec<String>> {
    let mut out = vec![format!("case {}", c.name)];
    let dir: Arc<dyn Directory> = Arc::new(FSDirectory::open(root.join(&c.name))?);
    let mut check = CheckIndex::new(Arc::clone(&dir))?;
    check.set_level(Level::MIN_LEVEL_FOR_SLOW_CHECKS)?;
    out.push(format!("clean {}", check.check_index()?.clean));
    check.close()?;
    let reader: Arc<dyn IndexReader> = directory_reader::open(Arc::clone(&dir))?;
    let leaf = Arc::clone(&reader).leaves()?[0].leaf_reader();
    let stored = leaf.stored_fields()?;
    let mut line = |doc: i32, ord: i32, hash: i32| -> Result<()> {
        let id = stored
            .document(doc)?
            .get("id")
            .expect("a stored id")
            .to_string();
        out.push(format!("vector {doc} {ord} {id} {hash}"));
        Ok(())
    };
    // `Arrays.hashCode`
    let hash_code = |elements: &mut dyn Iterator<Item = i32>| {
        elements.fold(1i32, |h, e| h.wrapping_mul(31).wrapping_add(e))
    };
    if c.kind == "byte" {
        let values = leaf.get_byte_vector_values("v")?.expect("vectors");
        let mut it = values.iterator()?;
        while it.next_doc()? != NO_MORE_DOCS {
            let value = values.vector_value(it.index())?;
            let h = hash_code(&mut value.iter().map(|&b| i32::from(b as i8)));
            line(it.doc_id(), it.index(), h)?;
        }
    } else {
        let values = leaf.get_float_vector_values("v")?.expect("vectors");
        let mut it = values.iterator()?;
        while it.next_doc()? != NO_MORE_DOCS {
            let value = values.vector_value(it.index())?;
            let h = hash_code(&mut value.iter().map(|f| f.to_bits() as i32));
            line(it.doc_id(), it.index(), h)?;
        }
    }
    drop(stored);
    let searcher = IndexSearcher::new(Arc::clone(&reader))?;
    for q in 0..5 {
        for hit in &searcher.search(c.query(q)?, 10)?.score_docs {
            out.push(format!("hit {q} {} {}", hit.doc, float_bits(hit.score)));
        }
    }
    drop((searcher, leaf));
    reader.close()?;
    Ok(out)
}

/// Every similarity and shape for `kind`.
fn assert_merges_like_lucene(kind: &str) {
    install_services();
    let work = WorkDir::new(kind);
    let cases: Vec<Case> = SIMILARITIES
        .iter()
        .flat_map(|(similarity, _)| {
            SHAPES
                .iter()
                .map(move |shape| Case::new(&format!("{kind}-{similarity}-{shape}")))
        })
        .collect();
    let names = cases
        .iter()
        .map(|c| c.name.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let java_root = work.0.join("java");
    let rust_root = work.0.join("rust");
    let java_arg = |root: &Path| root.display().to_string();
    let lucene = parse_written(&java(&work.0, &["write", &java_arg(&java_root), &names]));

    let mut failures = Vec::new();
    for c in &cases {
        let java = &lucene[&c.name];
        let mut check = |what: &str, format: Arc<dyn KnnVectorsFormat>, root: &Path| {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let rust = write(&root.join(&c.name), c, format).unwrap();
                assert_written_like_lucene(&c.name, java, &rust);
            }));
            if result.is_err() {
                failures.push(format!("{} {what}", c.name));
            }
        };
        check("written", c.format(), &rust_root);
        if c.encoding()
            .is_some_and(|encoding| encoding.is_asymmetric())
        {
            check(
                "written without prepared query data",
                c.fallback_format(),
                &work.0.join("fallback"),
            );
        }
    }
    assert!(failures.is_empty(), "cases that differ: {failures:#?}");

    let expected = java(&work.0, &["read", &java_arg(&java_root), &names]);
    let clean = expected.iter().filter(|l| *l == "clean true").count();
    assert_eq!(clean, cases.len(), "Lucene finds its own indexes clean");
    let lucene_reads_rucene = java(&work.0, &["read", &java_arg(&rust_root), &names]);
    assert_same_lines("Lucene reading Rucene's", &expected, &lucene_reads_rucene);
    for (what, root) in [("Lucene's", &java_root), ("its own", &rust_root)] {
        let mut lines = Vec::new();
        for c in &cases {
            lines.extend(read(root, c).unwrap());
        }
        assert_same_lines(&format!("Rucene reading {what}"), &expected, &lines);
    }
}

#[test]
fn float_vector_merges_write_the_bytes_of_lucene() {
    assert_merges_like_lucene("float");
}

#[test]
fn byte_vector_merges_write_the_bytes_of_lucene() {
    assert_merges_like_lucene("byte");
}

#[test]
fn unsigned_byte_quantized_merges_write_the_bytes_of_lucene() {
    assert_merges_like_lucene("UNSIGNED_BYTE");
}

#[test]
fn packed_nibble_quantized_merges_write_the_bytes_of_lucene() {
    assert_merges_like_lucene("PACKED_NIBBLE");
}

#[test]
fn seven_bit_quantized_merges_write_the_bytes_of_lucene() {
    assert_merges_like_lucene("SEVEN_BIT");
}

#[test]
fn single_bit_quantized_merges_write_the_bytes_of_lucene() {
    assert_merges_like_lucene("SINGLE_BIT_QUERY_NIBBLE");
}

#[test]
fn dibit_quantized_merges_write_the_bytes_of_lucene() {
    assert_merges_like_lucene("DIBIT_QUERY_NIBBLE");
}

// ---------------------------------------------------------------------------
// Graphs
// ---------------------------------------------------------------------------

/// A one-level graph whose nodes have between 0 and `max` distinct neighbours.
struct TableGraph {
    neighbors: Vec<Vec<i32>>,
    node: usize,
    next: usize,
}

impl TableGraph {
    fn new(size: i32, max: i32) -> TableGraph {
        let neighbors = (0..i64::from(size))
            .map(|i| {
                let degree = ((hash(i, i64::from(max)) >> 1) % (max as u64 + 1)) as i32;
                let first = ((hash(i, -i64::from(max)) >> 1) % size as u64) as i32;
                (0..degree).map(|j| (first + 3 * j) % size).collect()
            })
            .collect();
        TableGraph {
            neighbors,
            node: 0,
            next: 0,
        }
    }
}

impl HnswGraph for TableGraph {
    fn seek(&mut self, _level: i32, target: i32) -> Result<()> {
        self.node = target as usize;
        self.next = 0;
        Ok(())
    }

    fn size(&self) -> i32 {
        self.neighbors.len() as i32
    }

    fn next_neighbor(&mut self) -> Result<i32> {
        let neighbor = self.neighbors[self.node].get(self.next).copied();
        self.next += 1;
        Ok(neighbor.unwrap_or(NO_MORE_DOCS))
    }

    fn num_levels(&self) -> Result<i32> {
        Ok(1)
    }

    fn max_conn(&self) -> i32 {
        16
    }

    fn entry_node(&self) -> Result<i32> {
        Ok(0)
    }

    fn get_nodes_on_level(&self, _level: i32) -> Result<Box<dyn NodesIterator>> {
        Ok(Box::new(DenseNodesIterator::new(self.size())))
    }

    fn neighbor_count(&self) -> i32 {
        self.neighbors[self.node].len() as i32
    }
}

/// `new TaskExecutor(Runnable::run)`.
struct SameThread;

impl Executor for SameThread {
    fn execute(
        &self,
        command: Box<dyn FnOnce() + Send + 'static>,
    ) -> std::result::Result<(), rucene::search::RejectedExecutionException> {
        command();
        Ok(())
    }
}

fn dump_graph(graph: &OnHeapHnswGraph, nodes: i32, out: &mut Vec<String>) -> Result<()> {
    out.push(format!(
        "size {} levels {} entry {}",
        graph.size(),
        graph.num_levels()?,
        graph.entry_node()?
    ));
    for level in 0..graph.num_levels()? {
        for node in 0..nodes {
            if !graph.node_exists_at_level(level, node) {
                continue;
            }
            let neighbors = graph.get_neighbors(level, node)?;
            let mut line = format!("node {level} {node}:");
            let mut seen = std::collections::HashSet::from([node]);
            for i in 0..neighbors.size() {
                let neighbor = neighbors.node(i);
                assert!(
                    seen.insert(neighbor),
                    "node {node} on level {level} has {neighbor} twice, or itself"
                );
                line += &format!(" {neighbor}/{}", float_bits(neighbors.score(i)));
            }
            out.push(line);
        }
    }
    Ok(())
}

/// `InitializedHnswGraphBuilder.initGraph` over a graph that lost nodes, and
/// `UpdateGraphsUtils.computeJoinSet` over nodes of degree 0 to 33, give
/// Lucene's levels, entry node, neighbours in order, scores and join sets.
///
/// `MAXIMUM_INNER_PRODUCT` over vectors of different lengths scores other nodes
/// above a node itself, the input on which a repair could link a node to itself
/// or twice to another. The `upper` deletes empty the upper levels, so the
/// rebalance has to promote.
#[test]
fn reused_graphs_and_join_sets_are_those_of_lucene() {
    let work = WorkDir::new("graphs");
    let expected = java(&work.0, &["graphs"]);
    let saved = HnswGraphBuilder::rand_seed();
    HnswGraphBuilder::set_rand_seed(42);
    let actual = graphs().unwrap();
    HnswGraphBuilder::set_rand_seed(saved);
    assert_same_lines("graphs", &expected, &actual);
}

fn graphs() -> Result<Vec<String>> {
    let mut out = Vec::new();
    for m in [16, 10] {
        for (name, similarity) in [SIMILARITIES[0], SIMILARITIES[3]] {
            for deletes in ["none", "sparse", "dense", "upper"] {
                let size = 600;
                let dim = 9;
                let vectors = (0..size)
                    .map(|i| vector(i64::from(i), dim, false))
                    .collect();
                let supplier = DefaultFlatVectorScorer::INSTANCE
                    .get_random_vector_scorer_supplier_float(
                        similarity,
                        Box::new(from_floats(vectors, dim as i32)),
                    )?;
                let mut builder = HnswGraphBuilder::create(&*supplier, m, 50, 42, -1)?;
                builder.build(size)?;
                let mut graph = builder.into_graph()?;
                let entry = graph.entry_node()?;
                let mut live = 0;
                let map: Vec<i32> = (0..size)
                    .map(|i| {
                        let deleted = match deletes {
                            "sparse" => i % 9 == 4,
                            "dense" => i % 5 < 3,
                            "upper" => graph.node_exists_at_level(1, i) && i != entry,
                            _ => false,
                        };
                        if deleted {
                            return -1;
                        }
                        live += 1;
                        live - 1
                    })
                    .collect();
                out.push(format!("graph {m} {name} {deletes}"));
                let merged = InitializedHnswGraphBuilder::init_graph(
                    &mut graph, &map, live, 50, &*supplier,
                )?;
                if deletes == "upper" {
                    let promoted = (0..live)
                        .filter(|&node| merged.node_exists_at_level(1, node))
                        .count();
                    assert!(promoted > 1, "the rebalance promotes nodes");
                }
                dump_graph(&merged, live, &mut out)?;
                if deletes == "sparse" {
                    let mut initialized = FixedBitSet::new(size as usize);
                    let map: Vec<i32> = (0..size)
                        .map(|i| {
                            if map[i as usize] == -1 {
                                return -1;
                            }
                            initialized.set(i as usize);
                            i
                        })
                        .collect();
                    let mut grown = InitializedHnswGraphBuilder::from_graph(
                        &*supplier,
                        50,
                        42,
                        &mut graph,
                        &map,
                        Some(initialized),
                        size,
                    )?;
                    let messages = Arc::new(HnswMessages::default());
                    grown.set_info_stream(Arc::clone(&messages) as Arc<dyn InfoStream>);
                    out.push("graph grown".to_string());
                    let grown = grown.build(size)?;
                    let messages = messages.0.lock().unwrap_or_else(PoisonError::into_inner);
                    out.extend(messages.iter().map(|message| format!("hnsw {message}")));
                    dump_graph(grown, size, &mut out)?;
                }
            }
        }
    }
    for workers in [0, -1] {
        let vectors = vec![vector(0, 4, false), vector(1, 4, false)];
        let supplier = DefaultFlatVectorScorer::INSTANCE.get_random_vector_scorer_supplier_float(
            VectorSimilarityFunction::EUCLIDEAN,
            Box::new(from_floats(vectors, 4)),
        )?;
        let mut builder = HnswGraphBuilder::create(&*supplier, 16, 50, 42, -1)?;
        builder.build(2)?;
        let built = HnswConcurrentMergeBuilder::new(
            Arc::new(TaskExecutor::new(Arc::new(SameThread))),
            workers,
            &*supplier,
            16,
            50,
            builder.into_graph()?,
            None,
        )
        .and_then(|mut builder| builder.build(2).map(|_| ()));
        out.push(match built {
            Ok(()) => format!("workers {workers} built"),
            Err(error) => format!("workers {workers} {}", java_class_name(&error)),
        });
    }
    for max in [2, 9, 13, 33] {
        let set = UpdateGraphsUtils::compute_join_set(&mut TableGraph::new(200, max))?;
        let mut joined: Vec<i32> = (0..200).filter(|&node| set.contains(node)).collect();
        joined.sort_unstable();
        out.push(format!("join {max} {joined:?}"));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Quantizers
// ---------------------------------------------------------------------------

/// The quantizers treat `NaN` of either sign, signed zeros and infinities as
/// Java's `Math.min`, `Math.max`, `Math.round` and `Arrays.sort` do.
#[test]
fn quantizers_treat_nan_and_signed_zero_as_lucene() {
    let work = WorkDir::new("quantizers");
    let expected = java(&work.0, &["quantizers"]);
    assert_same_lines("quantizers", &expected, &quantizers().unwrap());
}

fn quantizers() -> Result<Vec<String>> {
    let negative_nan = f32::from_bits(0xFFC0_0000);
    let nan = f32::from_bits(0x7FC0_0000);
    let vectors: [[f32; 4]; 9] = [
        [1.0, negative_nan, -2.0, 0.5],
        [-0.0, 0.0, -0.0, 0.0],
        [0.0, -0.0, 0.0, -0.0],
        [-0.0, 3.0, -0.0, -1.0],
        [negative_nan, negative_nan, nan, negative_nan],
        [nan, 1.0, 2.0, 3.0],
        [f32::INFINITY, 1.0, -0.0, negative_nan],
        [f32::NEG_INFINITY, 1.0, 2.0, 0.0],
        [5.0, 5.0, 5.0, 5.0],
    ];
    let centroids: [[f32; 4]; 3] = [
        [0.0, 0.0, 0.0, 0.0],
        [-0.0, -0.0, 1.0, 0.5],
        [0.0, negative_nan, 0.0, 0.0],
    ];
    let mut out = Vec::new();
    let mut print = |kind: &str, r: &QuantizationResult, dest: &[u8]| {
        out.push(format!(
            "{kind} {} {} {} {} {}",
            hex(dest),
            float_bits(r.lower_interval),
            float_bits(r.upper_interval),
            float_bits(r.additional_correction),
            r.quantized_component_sum
        ));
    };
    for similarity in [SIMILARITIES[0].1, SIMILARITIES[1].1, SIMILARITIES[3].1] {
        let osq = OptimizedScalarQuantizer::new(similarity);
        for centroid in centroids {
            for vector in vectors {
                for bits in [1, 2, 4, 7, 8] {
                    let mut dest = [0u8; 4];
                    let result =
                        osq.scalar_quantize(&mut vector.clone(), &mut dest, bits, &centroid)?;
                    print("single", &result, &dest);
                }
                let (mut low, mut high) = ([0u8; 4], [0u8; 4]);
                let results = osq.multi_scalar_quantize(
                    &mut vector.clone(),
                    &mut [&mut low, &mut high],
                    &[1, 4],
                    &centroid,
                )?;
                print("multi", &results[0], &low);
                print("multi", &results[1], &high);
            }
        }
    }
    for bits in [4, 7] {
        for vector in vectors {
            let values = from_floats(vec![vector.to_vec(), vectors[3].to_vec()], 4);
            let quantizer = match ScalarQuantizer::from_vectors(&values, 1.0, 2, bits) {
                Ok(quantizer) => quantizer,
                Err(error) => {
                    let LuceneErrorKind::IllegalState { message, .. } = error.kind() else {
                        panic!("unexpected error {error:?}");
                    };
                    out.push(format!("quantiles {message}"));
                    continue;
                }
            };
            let mut line = format!(
                "quantiles {} {}",
                float_bits(quantizer.get_lower_quantile()),
                float_bits(quantizer.get_upper_quantile())
            );
            for other in vectors {
                let mut dest = [0u8; 4];
                let offset = quantizer.quantize(
                    &other,
                    &mut dest,
                    VectorSimilarityFunction::MAXIMUM_INNER_PRODUCT,
                )?;
                line += &format!(" {}/{}", hex(&dest), float_bits(offset));
            }
            out.push(line);
        }
    }
    Ok(out)
}
