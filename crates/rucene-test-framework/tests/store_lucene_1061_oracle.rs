//! The store against Apache Lucene Core 10.6.1, call by call (rmp #736,
//! #739, #741 and the divergences of the store closed with sprint 23): each
//! test makes the calls one mode of
//! `tests/fixtures/sprint23-oracle/StoreOracle.java` makes, drawn from the same
//! generator, and compares what every one returned or threw.

mod hook_directory;
#[path = "../../../tests/jvm_fixture/mod.rs"]
mod jvm_fixture;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rucene::codecs::lucene104::scalar_quantized_vectors::Lucene104HnswScalarQuantizedVectorsFormat;
use rucene::codecs::{
    Codec, CompoundFormat, DocValuesFormat, FieldInfosFormat, KnnVectorsFormat, LiveDocsFormat,
    Lucene104Codec, NormsFormat, PerFieldKnnVectorsFormat, PointsFormat, PostingsFormat,
    SegmentInfoFormat, StoredFieldsFormat, TermVectorsFormat,
};
use rucene::document::{
    Document, Field, FieldType, KnnFloatVectorField, NumericDocValuesField, NumericValue,
    SortedNumericDocValuesField, Store, StoredField, StringField,
};
use rucene::error::{LuceneError, Result};
use rucene::index::check_index::{CheckIndex, Level};
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::{LogMergePolicy, MergePolicy};
use rucene::index::merge_scheduler::SerialMergeScheduler;
use rucene::index::postings_enum::POSTINGS_ENUM_ALL;
use rucene::index::{directory_reader, IndexOptions, IndexReader, Term, VectorSimilarityFunction};
use rucene::search::index_searcher::IndexSearcher;
use rucene::search::knn_float_vector_query::KnnFloatVectorQuery;
use rucene::search::term_query::TermQuery;
use rucene::store::{
    ByteArrayDataInput, ByteBuffersDataOutput, ByteBuffersDirectory, ByteBuffersIndexInput,
    ByteBuffersIndexOutput, DataInput, DataOutput, Directory, FSDirectory, IOContext, IndexInput,
    IndexOutput, RandomAccessInput,
};
use rucene::util::concurrent::panic_to_error;
use rucene::util::java_collections::java_string_hash_code;
use rucene::util::quantization::ScalarEncoding;
use rucene::util::{BytesRef, IOUtils};
use rucene_test_framework::analysis::base_token_stream_test_case::java_message;
use rucene_test_framework::util::java_exceptions::java_class_name;

use hook_directory::{render, DirectoryHooks, HookDirectory, Recorder};

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/// A directory of its own, removed when dropped.
struct WorkDir(PathBuf);

impl WorkDir {
    fn new(name: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rucene-store-1061-{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("create the work directory");
        Self(path)
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs one mode of `StoreOracle` on Lucene 10.6.1.
fn java(args: &[&str]) -> String {
    let work = WorkDir::new("jvm");
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/sprint23-oracle/StoreOracle.java")
        .canonicalize()
        .expect("the oracle's source");
    let output = jvm_fixture::launch(
        Command::new("java")
            .current_dir(&work.0)
            .arg(format!("-Djava.io.tmpdir={}", work.0.display()))
            .arg("-Xmx512m")
            .arg("-Dstdout.encoding=UTF-8")
            // Compiled code throws exceptions without a message otherwise.
            .arg("-XX:-OmitStackTraceInFastThrow")
            .arg("-cp")
            .arg(jvm_fixture::jar(jvm_fixture::LUCENE_10_6_1, "lucene-core"))
            .arg(source)
            .args(args),
    )
    .output()
    .expect("a JDK is required to run the Lucene oracle");
    assert!(
        output.status.success(),
        "StoreOracle {args:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("the JVM prints UTF-8")
}

/// Compares two dumps line by line and shows where they part, with the lines
/// before.
#[track_caller]
fn assert_same_lines(java: &str, rust: &str) {
    let (java, rust): (Vec<&str>, Vec<&str>) = (java.lines().collect(), rust.lines().collect());
    assert!(java.len() > 1, "the oracle printed nothing");
    let differing: Vec<usize> = (0..java.len().max(rust.len()))
        .filter(|&i| java.get(i) != rust.get(i))
        .collect();
    if let Some(&first) = differing.first() {
        let from = first.saturating_sub(12);
        let context = java[from.min(java.len())..first.min(java.len())].join("\n");
        let more: Vec<String> = differing
            .iter()
            .take(12)
            .map(|&i| {
                format!(
                    "line {i}\n  java: {:?}\n  rust: {:?}",
                    java.get(i),
                    rust.get(i)
                )
            })
            .collect();
        panic!(
            "{} of {} lines differ; before the first:\n{context}\n{}",
            differing.len(),
            java.len(),
            more.join("\n")
        );
    }
}

/// The generator both sides draw from.
struct Draws(i64);

impl Draws {
    fn next(&mut self, bound: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (((self.0 as u64) >> 33) % bound as u64) as usize
    }
}

fn throwable(error: &LuceneError) -> String {
    format!(
        "{}: {}",
        java_class_name(error),
        java_message(error).unwrap_or_else(|| "null".to_string())
    )
}

/// What a call returned, or the exception it threw, returned or raised as a
/// panic.
fn outcome(call: impl FnOnce() -> Result<String>) -> String {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(call)) {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => throwable(&error),
        Err(payload) => throwable(&panic_to_error(&*payload)),
    }
}

/// `Arrays.toString` of signed bytes.
fn signed(bytes: &[u8]) -> String {
    let signed: Vec<i8> = bytes.iter().map(|&b| b as i8).collect();
    format!("{signed:?}")
}

// ---------------------------------------------------------------------------
// ByteArrayDataInput
// ---------------------------------------------------------------------------

/// Every read of a `ByteArrayDataInput`, past its end too, returns or throws
/// what Java's does and leaves the position Java leaves.
#[test]
fn byte_array_data_input_matches_lucene() {
    let mut draws = Draws(42);
    let mut out = String::new();
    for round in 0..400 {
        let length = draws.next(24);
        let bytes: Vec<u8> = (0..length).map(|_| draws.next(256) as u8).collect();
        let mut input = ByteArrayDataInput::new(&bytes);
        writeln!(out, "round {round} {length}").unwrap();
        for _ in 0..12 {
            let kind = draws.next(8);
            let n = draws.next(12);
            let result = outcome(|| {
                Ok(match kind {
                    0 => (input.read_byte()? as i8).to_string(),
                    1 => input.read_short()?.to_string(),
                    2 => input.read_int()?.to_string(),
                    3 => input.read_long()?.to_string(),
                    4 => input.read_v_int()?.to_string(),
                    5 => input.read_v_long()?.to_string(),
                    6 => {
                        let mut dst = vec![0u8; n];
                        input.read_bytes(Some(&mut dst), 0, n)?;
                        signed(&dst)
                    }
                    _ => {
                        input.skip_bytes(n as i64)?;
                        "skipped".to_string()
                    }
                })
            });
            writeln!(out, "{kind} {n} {result} @{}", input.position()).unwrap();
        }
    }
    assert_same_lines(&java(&["array"]), &out);
}

// ---------------------------------------------------------------------------
// ByteBuffers inputs and outputs
// ---------------------------------------------------------------------------

/// The byte at a stream position.
fn at(i: usize) -> u8 {
    (i * 7 + (i >> 5)) as u8
}

fn filled(bits: usize, length: usize) -> Result<ByteBuffersDataOutput> {
    let mut out = ByteBuffersDataOutput::with_config(bits, bits, false)?;
    let bytes: Vec<u8> = (0..length).map(at).collect();
    out.write_bytes(&bytes, 0, length)?;
    Ok(out)
}

/// Reads, seeks and absolute reads of a `ByteBuffersIndexInput` over blocks of
/// 16 bytes, whole and sliced, inside the stream, before it and past it.
#[test]
fn byte_buffers_index_input_matches_lucene() {
    let mut draws = Draws(4711);
    let mut out = String::new();
    for round in 0..1500 {
        let length = 1 + draws.next(70);
        let whole = ByteBuffersIndexInput::new(
            filled(4, length).unwrap().to_data_input().unwrap(),
            "whole",
        );
        let from = draws.next(length + 1);
        let len = draws.next(length - from + 1);
        let sliced = draws.next(3) != 0;
        // The same views twice: Java's one object is both an `IndexInput` and
        // a `RandomAccessInput`.
        let (mut input, mut random) = if sliced {
            (
                whole.slice("s", from as i64, len as i64).unwrap(),
                whole.random_access_slice(from as i64, len as i64).unwrap(),
            )
        } else {
            (
                // Not a clone, whose blocks gain an empty one at a block boundary.
                Box::new(whole) as Box<dyn IndexInput>,
                Box::new(ByteBuffersIndexInput::new(
                    filled(4, length).unwrap().to_data_input().unwrap(),
                    "whole",
                )) as Box<dyn RandomAccessInput>,
            )
        };
        writeln!(out, "round {round} {length} {sliced} {from} {len}").unwrap();
        for _ in 0..14 {
            let kind = draws.next(13);
            let pos = draws.next(100) as i64 - 20;
            let n = draws.next(40);
            let mut dst = vec![0u8; n];
            let mut floats = vec![0f32; n / 4];
            let mut longs = vec![0i64; n / 8];
            let read = || "read".to_string();
            let result = outcome(|| {
                Ok(match kind {
                    0 => (input.read_byte()? as i8).to_string(),
                    1 => input.read_short()?.to_string(),
                    2 => input.read_int()?.to_string(),
                    3 => input.read_long()?.to_string(),
                    4 => {
                        input.read_bytes(Some(&mut dst), 0, n)?;
                        read()
                    }
                    5 => {
                        input.read_floats(Some(&mut floats), 0, n / 4)?;
                        read()
                    }
                    6 => {
                        input.read_longs(Some(&mut longs), 0, n / 8)?;
                        read()
                    }
                    7 => {
                        input.seek(pos)?;
                        "sought".to_string()
                    }
                    8 => (random.read_byte_at(pos)? as i8).to_string(),
                    9 => random.read_short_at(pos)?.to_string(),
                    10 => random.read_int_at(pos)?.to_string(),
                    11 => random.read_long_at(pos)?.to_string(),
                    _ => {
                        random.read_bytes_at(pos, &mut dst, 0, n)?;
                        read()
                    }
                })
            });
            let values = match kind {
                4 | 12 => signed(&dst),
                5 => {
                    let bits: Vec<i32> = floats.iter().map(|f| f.to_bits() as i32).collect();
                    format!("{bits:?}")
                }
                6 => format!("{longs:?}"),
                _ => String::new(),
            };
            let position = input.file_pointer().unwrap();
            writeln!(out, "{kind} {pos} {n} {result} {values} @{position}").unwrap();
        }
    }
    assert_same_lines(&java(&["buffers"]), &out);
}

/// Resource descriptions of slices, and what closed inputs and outputs throw.
#[test]
fn byte_buffers_descriptions_and_closed_state_match_lucene() {
    let mut out = String::new();
    let mut line = |s: String| writeln!(out, "{s}").unwrap();
    let mut whole =
        ByteBuffersIndexInput::new(filled(4, 50).unwrap().to_data_input().unwrap(), "whole");
    line(whole.resource_description().to_string());
    line(
        whole
            .slice("part", 3, 20)
            .unwrap()
            .resource_description()
            .to_string(),
    );
    let random = whole.random_access_slice(3, 20).unwrap();
    line(random.to_java_string().into_owned());
    line(
        random
            .random_access_slice(1, 2)
            .unwrap()
            .to_java_string()
            .into_owned(),
    );
    line(outcome(|| {
        whole.random_access_slice(40, 20).map(|_| String::new())
    }));
    let mut clone = whole.clone_input().unwrap();
    whole.close().unwrap();
    line(outcome(|| whole.file_pointer().map(|p| p.to_string())));
    line(outcome(|| Ok(whole.length().to_string())));
    line(outcome(|| {
        whole.random_access_slice(0, 1).map(|_| String::new())
    }));
    line(outcome(|| whole.read_byte().map(|b| b.to_string())));
    line(outcome(|| clone.read_byte().map(|b| b.to_string())));

    let mut output =
        ByteBuffersIndexOutput::new(ByteBuffersDataOutput::new(), "described", "named");
    output.write_int(3).unwrap();
    line(outcome(|| Ok(output.file_pointer().to_string())));
    line(outcome(|| output.checksum().map(|c| c.to_string())));
    output.close().unwrap();
    line(outcome(|| Ok(output.file_pointer().to_string())));
    line(outcome(|| output.checksum().map(|c| c.to_string())));
    line(outcome(|| {
        output.write_byte(1).map(|()| "written".to_string())
    }));
    assert_same_lines(&java(&["descriptions"]), &out);
}

// ---------------------------------------------------------------------------
// IOUtils.getDecodingReader
// ---------------------------------------------------------------------------

const CHARSETS: [&str; 8] = [
    "UTF-8",
    "US-ASCII",
    "ISO-8859-1",
    "UTF-16",
    "UTF-16BE",
    "UTF-16LE",
    "latin1",
    "utf8",
];

const ALPHABET: [u8; 22] = [
    0x41, 0x62, 0x00, 0x7F, 0x80, 0xBF, 0xC0, 0xC2, 0xE0, 0xA0, 0xED, 0x9F, 0xEF, 0xF0, 0x90, 0xF4,
    0x8F, 0xF5, 0xFF, 0xFE, 0xD8, 0xDC,
];

/// `text.getBytes(Charset.forName(name))`.
fn encode(text: &str, name: &str) -> Vec<u8> {
    let single = |max: u32| {
        text.chars()
            .map(|c| if u32::from(c) > max { b'?' } else { c as u8 })
            .collect()
    };
    match name {
        "US-ASCII" => single(0x7F),
        "ISO-8859-1" | "latin1" => single(0xFF),
        "UTF-16BE" => text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
        "UTF-16LE" => text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
        // Java's encoder writes a byte order mark before the first unit.
        "UTF-16" if text.is_empty() => Vec::new(),
        "UTF-16" => std::iter::once(0xFEFF)
            .chain(text.encode_utf16())
            .flat_map(u16::to_be_bytes)
            .collect(),
        _ => text.as_bytes().to_vec(),
    }
}

/// Well-formed, malformed and truncated text in every supported charset, read
/// through windows of one unit and more.
#[test]
fn decoding_reader_matches_java() {
    let mut draws = Draws(815);
    let mut out = String::new();
    for _ in 0..6000 {
        let name = CHARSETS[draws.next(CHARSETS.len())];
        let bytes: Vec<u8> = if draws.next(2) == 0 {
            let length = draws.next(9);
            (0..length)
                .map(|_| ALPHABET[draws.next(ALPHABET.len())])
                .collect()
        } else {
            let text: String = "a\u{e9}\u{20ac}\u{1f600}z"
                .chars()
                .take(draws.next(6))
                .collect();
            let mut bytes = encode(&text, name);
            bytes.truncate(bytes.len().saturating_sub(draws.next(3)));
            bytes
        };
        let window = [1, 2, 3, 64, 9000][draws.next(5)];
        writeln!(out, "{name} {} {window}", signed(&bytes)).unwrap();
        let mut reader = IOUtils::get_decoding_reader(&bytes[..], name).unwrap();
        for _ in 0..12 {
            let read = outcome(|| {
                let mut units = vec![0u16; window];
                let n = reader.read_units(&mut units)?;
                Ok(if n == 0 {
                    "end".to_string()
                } else {
                    let units: Vec<String> = units[..n].iter().map(|u| format!("{u:x}")).collect();
                    units.join(",")
                })
            });
            writeln!(out, "{read}").unwrap();
            if read == "end" || read.contains("Exception") {
                break;
            }
        }
    }
    for name in ["no-such-charset", "bad name!", ""] {
        let refused = outcome(|| {
            IOUtils::get_decoding_reader(&b""[..], name)?;
            Ok("a charset".to_string())
        });
        writeln!(out, "{refused}").unwrap();
    }
    assert_same_lines(&java(&["decode"]), &out);
}

// ---------------------------------------------------------------------------
// RAM accounting
// ---------------------------------------------------------------------------

/// `ramBytesUsed()` of the doc-values set query and of its `long` set.
#[test]
fn set_query_ram_matches_lucene() {
    let mut out = String::new();
    for size in [1usize, 2, 3, 5, 100, 1000] {
        let values: Vec<i64> = (0..size as i64).map(|i| i * 3).collect();
        for field in ["f", "a longer field name", "\u{e9}\u{20ac}"] {
            let query = SortedNumericDocValuesField::new_slow_set_query(field, &values);
            let ram = query
                .as_accountable()
                .map_or("not accountable".to_string(), |a| {
                    a.ram_bytes_used().to_string()
                });
            writeln!(out, "{size} {ram}").unwrap();
        }
    }
    assert_same_lines(&java(&["ram"]), &out);
}

// ---------------------------------------------------------------------------
// The hints of every file
// ---------------------------------------------------------------------------

/// Logs every open and create, and advises its inputs by their context.
struct Logging {
    log: Arc<Mutex<String>>,
    inputs: Recorder,
}

impl Logging {
    fn line(&self, line: &str) {
        writeln!(self.log.lock().unwrap(), "{line}").unwrap();
    }
}

impl DirectoryHooks for Logging {
    fn open_input(
        &self,
        r#in: &dyn Directory,
        name: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexInput>> {
        self.line(&format!("open {name} {}", java_render(context)));
        self.inputs.open_input(r#in, name, context)
    }
    fn create_output(
        &self,
        r#in: &dyn Directory,
        name: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        self.line(&format!("create {name} {}", java_render(context)));
        r#in.create_output(name, context)
    }
    fn create_temp_output(
        &self,
        r#in: &dyn Directory,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        let output = r#in.create_temp_output(prefix, suffix, context)?;
        self.line(&format!("temp {} {}", output.name(), java_render(context)));
        Ok(output)
    }
}

/// `MERGE[DataAccessHint.SEQUENTIAL,...]`.
fn java_render(context: &dyn IOContext) -> String {
    let rendered = render(context);
    let (name, hints) = rendered.split_once('[').unwrap();
    format!("{}[{hints}", name.to_uppercase())
}

fn text_type(offsets: bool) -> Result<FieldType> {
    let text = FieldType::new();
    text.set_index_options(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS)?;
    text.set_tokenized(true)?;
    text.set_store_term_vectors(true)?;
    text.set_store_term_vector_positions(true)?;
    text.set_store_term_vector_offsets(offsets)?;
    text.freeze();
    Ok(text)
}

fn document(id: i32) -> Result<Document> {
    let mut doc = Document::new();
    doc.add(StringField::new("id", id.to_string(), Store::YES)?);
    doc.add(StoredField::new_string("stored", format!("value {id}"))?);
    doc.add(Field::new(
        "text",
        format!("some words {id}"),
        text_type(false)?,
    )?);
    doc.add(NumericDocValuesField::new("dv", i64::from(id)));
    let vector: Vec<f32> = (0..8)
        .map(|d| ((id * 31 + d * 7) % 97 + 1) as f32)
        .collect();
    doc.add(KnnFloatVectorField::new(
        "vector",
        vector,
        VectorSimilarityFunction::EUCLIDEAN,
    )?);
    Ok(doc)
}

fn config(compound: bool) -> Result<IndexWriterConfig> {
    let config = IndexWriterConfig::new();
    config.set_use_compound_file(compound)?;
    let policy = LogMergePolicy::by_doc_count();
    policy.set_no_cfs_ratio(if compound { 1.0 } else { 0.0 })?;
    config.set_merge_policy(Some(Arc::new(policy)))?;
    config.set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))?;
    Ok(config)
}

/// The oracle's anonymous `Lucene104Codec`, whose `getKnnVectorsFormatForField`
/// returns one format.
#[derive(Debug)]
struct VectorsCodec {
    lucene: Lucene104Codec,
    vectors: PerFieldKnnVectorsFormat,
}

impl Codec for VectorsCodec {
    fn name(&self) -> &str {
        self.lucene.name()
    }
    fn postings_format(&self) -> &dyn PostingsFormat {
        self.lucene.postings_format()
    }
    fn doc_values_format(&self) -> &dyn DocValuesFormat {
        self.lucene.doc_values_format()
    }
    fn stored_fields_format(&self) -> &dyn StoredFieldsFormat {
        self.lucene.stored_fields_format()
    }
    fn term_vectors_format(&self) -> &dyn TermVectorsFormat {
        self.lucene.term_vectors_format()
    }
    fn field_infos_format(&self) -> &dyn FieldInfosFormat {
        self.lucene.field_infos_format()
    }
    fn segment_info_format(&self) -> &dyn SegmentInfoFormat {
        self.lucene.segment_info_format()
    }
    fn norms_format(&self) -> &dyn NormsFormat {
        self.lucene.norms_format()
    }
    fn live_docs_format(&self) -> &dyn LiveDocsFormat {
        self.lucene.live_docs_format()
    }
    fn compound_format(&self) -> &dyn CompoundFormat {
        self.lucene.compound_format()
    }
    fn points_format(&self) -> &dyn PointsFormat {
        self.lucene.points_format()
    }
    fn knn_vectors_format(&self) -> &dyn KnnVectorsFormat {
        &self.vectors
    }
}

fn log_hints(compound: bool) -> Result<String> {
    let log = Arc::new(Mutex::new(String::new()));
    let line = |text: &str| writeln!(log.lock().unwrap(), "{text}").unwrap();
    let dir: Arc<dyn Directory> = Arc::new(HookDirectory::new(
        Arc::new(ByteBuffersDirectory::new()),
        Arc::new(Logging {
            log: Arc::clone(&log),
            inputs: Recorder {
                advises: Some(true),
                ..Recorder::default()
            },
        }),
    ));
    let config = config(compound)?;
    let vectors: Arc<dyn KnnVectorsFormat> =
        Arc::new(Lucene104HnswScalarQuantizedVectorsFormat::with_merge_exec(
            ScalarEncoding::SingleBitQueryNibble,
            16,
            100,
            1,
            None,
            0,
        )?);
    config.set_codec(Arc::new(VectorsCodec {
        lucene: Lucene104Codec::new(),
        vectors: PerFieldKnnVectorsFormat::new(move |_| Arc::clone(&vectors)),
    }))?;
    let writer = IndexWriter::new(Arc::clone(&dir), config)?;
    line("# index");
    for segment in 0..2 {
        for i in 0..20 {
            writer.add_document(&document(segment * 20 + i)?)?;
        }
        writer.commit()?;
    }
    line("# near real time");
    let near = directory_reader::open_with_writer(&*writer)?;
    line("# merge");
    writer.force_merge(1)?;
    near.close()?;
    line("# commit");
    writer.commit()?;
    writer.close()?;
    line("# search");
    let reader = directory_reader::open(Arc::clone(&dir))? as Arc<dyn IndexReader>;
    let searcher = IndexSearcher::new(Arc::clone(&reader))?;
    let mut hits =
        searcher.count(Arc::new(TermQuery::new(Term::from_text("text", "words"))))? as usize;
    hits += searcher
        .search(
            Arc::new(KnnFloatVectorQuery::new(
                "vector",
                vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0],
                5,
            )?),
            5,
        )?
        .score_docs
        .len();
    line(&format!("hits {hits}"));
    line(&reader.stored_fields()?.document(3)?.get("stored").unwrap());
    line(&format!(
        "vectors {}",
        reader.term_vectors()?.get(3)?.is_some()
    ));
    reader.close()?;
    let log = log.lock().unwrap().clone();
    Ok(log)
}

/// The name and the hints of every file opened or created while indexing,
/// merging and searching one index, in order: text, stored fields, term
/// vectors, doc values and quantized vectors, over inputs that serve one
/// access pattern each.
#[test]
fn the_hints_of_every_file_match_lucene() {
    for compound in [false, true] {
        assert_same_lines(
            &java(&["hints", &compound.to_string()]),
            &log_hints(compound).unwrap(),
        );
    }
}

// ---------------------------------------------------------------------------
// Stored fields and term vectors, both directions
// ---------------------------------------------------------------------------

fn rich(id: i32) -> Result<Document> {
    let mut doc = Document::new();
    doc.add(StringField::new("id", id.to_string(), Store::YES)?);
    doc.add(StoredField::new_number(
        "int",
        NumericValue::Int(id * 1000 - 5000),
    )?);
    doc.add(StoredField::new_number(
        "long",
        NumericValue::Long(i64::from(id) * 86_400_000 * 7 - 3),
    )?);
    doc.add(StoredField::new_number(
        "float",
        NumericValue::Float(id as f32 * 0.5 - 3.0),
    )?);
    doc.add(StoredField::new_number(
        "double",
        NumericValue::Double(f64::from(id) / 3.0),
    )?);
    let bytes: Vec<u8> = (0..id as usize % 50).map(|i| at(i + id as usize)).collect();
    doc.add(StoredField::new_bytes("bytes", BytesRef::new(bytes))?);
    if id % 40 == 7 {
        doc.add(StoredField::new_string(
            "big",
            format!("block {id} ").repeat(20000),
        )?);
    }
    doc.add(Field::new(
        "text",
        format!(
            "one two one word{} {}",
            id % 5,
            "tail ".repeat(id as usize % 9)
        ),
        text_type(true)?,
    )?);
    Ok(doc)
}

/// `StoreOracle.write`.
fn write(path: &Path) -> Result<()> {
    let dir: Arc<dyn Directory> = Arc::from(FSDirectory::open(path)?);
    let writer = IndexWriter::new(Arc::clone(&dir), config(false)?)?;
    for id in 0..400 {
        writer.add_document(&rich(id)?)?;
        if id % 100 == 99 {
            writer.commit()?;
        }
    }
    for id in (0..200).step_by(11) {
        writer.delete_documents_by_terms(vec![Term::from_text("id", &id.to_string())])?;
    }
    writer.force_merge(1)?;
    for id in 400..500 {
        writer.add_document(&rich(id)?)?;
    }
    writer.commit()?;
    writer.close()?;
    dir.close()
}

/// `StoreOracle.check`.
fn check(path: &Path) -> Result<String> {
    let mut out = String::new();
    let dir: Arc<dyn Directory> = Arc::from(FSDirectory::open(path)?);
    let mut checker = CheckIndex::new(Arc::clone(&dir))?;
    checker.set_level(Level::MIN_LEVEL_FOR_SLOW_CHECKS)?;
    let status = checker.check_index()?;
    checker.close()?;
    writeln!(out, "clean {}", status.clean).unwrap();
    let reader = directory_reader::open(Arc::clone(&dir))? as Arc<dyn IndexReader>;
    writeln!(
        out,
        "documents {} of {}",
        reader.num_docs(),
        reader.max_doc()
    )
    .unwrap();
    let stored = reader.stored_fields()?;
    let vectors = reader.term_vectors()?;
    for doc in 0..reader.max_doc() {
        for field in stored.document(doc)?.get_fields() {
            let value = if let Some(bytes) = field.binary_value() {
                bytes.to_string()
            } else {
                match field.numeric_value() {
                    Some(NumericValue::Float(f)) => format!("float {}", f.to_bits() as i32),
                    Some(NumericValue::Double(d)) => format!("double {}", d.to_bits() as i64),
                    Some(NumericValue::Int(i)) => i.to_string(),
                    Some(NumericValue::Long(l)) => l.to_string(),
                    None => {
                        let text = field.string_value().expect("a string");
                        format!("{} {}", text.len(), java_string_hash_code(&text))
                    }
                }
            };
            writeln!(out, "{doc} {} {value}", field.name()).unwrap();
        }
        let terms = vectors.get_field(doc, "text")?.expect("term vectors");
        let mut terms = terms.iterator()?;
        while let Some(term) = terms.next()?.cloned() {
            let mut postings = terms
                .postings(None, POSTINGS_ENUM_ALL)?
                .expect("postings of a term vector");
            postings.next_doc()?;
            write!(out, "{doc} {}", term.utf8_to_string()?).unwrap();
            for _ in 0..postings.freq()? {
                let position = postings.next_position()?;
                write!(
                    out,
                    " {position}:{}-{}",
                    postings.start_offset(),
                    postings.end_offset()
                )
                .unwrap();
            }
            writeln!(out).unwrap();
        }
    }
    drop((stored, vectors));
    reader.close()?;
    dir.close()?;
    Ok(out)
}

/// An index of merged and flushed stored fields and term vectors written by
/// Rucene is clean to Java's `CheckIndex` and reads the same there, and one
/// written by Lucene 10.6.1 is clean and reads the same here. The four dumps
/// are equal.
#[test]
fn stored_fields_and_term_vectors_cross_both_ways() {
    let (ours, theirs) = (WorkDir::new("rust"), WorkDir::new("java"));
    write(&ours.0).unwrap();
    java(&["write", theirs.0.to_str().unwrap()]);
    let java_reads_ours = java(&["check", ours.0.to_str().unwrap()]);
    let java_reads_theirs = java(&["check", theirs.0.to_str().unwrap()]);
    assert!(java_reads_ours.starts_with("clean true\ndocuments 481 of 481\n"));
    assert_same_lines(&java_reads_theirs, &java_reads_ours);
    assert_same_lines(&java_reads_theirs, &check(&theirs.0).unwrap());
    assert_same_lines(&java_reads_ours, &check(&ours.0).unwrap());
}
