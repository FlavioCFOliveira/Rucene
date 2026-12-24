//! Incremental doc-values updates against Lucene 10.6.1, file by file.
//!
//! `DocValuesOverlaysFixture` (`tests/fixtures/java-codec-harness`) and this
//! test run the same operations, read from one text file, with an
//! `IndexWriter` of each side. After every commit both copy the index
//! directory, so each case compares, commit by commit:
//!
//! * the names of the files the directory holds;
//! * every file byte for byte, `segments_N`, `.dvd`, `.dvm`, `.dvs`, `.dvp`
//!   and `.fnm` included, once Lucene's random ids are replaced by Rucene's.
//!   Only `.si` is left out: it holds the JVM's version and a timestamp;
//! * the generations, the overlay map and the exceptions raised.
//!
//! Then both sides read both indexes: the four dumps of every document must be
//! equal, and `CheckIndex` of both sides must report both indexes clean.

#[path = "jvm_fixture/mod.rs"]
mod jvm_fixture;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use jvm_fixture::{LuceneVersion, LUCENE_10_5_0, LUCENE_10_6_1};
use rucene::codecs::{register_codec, Lucene104Codec};
use rucene::document::{
    BinaryDocValuesField, Document, Field, FieldType, NumericDocValuesField, SortedDocValuesField,
    SortedNumericDocValuesField, SortedSetDocValuesField, Store, StringField,
};
use rucene::error::{LuceneErrorKind, Result};
use rucene::index::check_index::{CheckIndex, Level};
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::indexing_chain::FieldInvertState;
use rucene::index::merge_policy::{LogMergePolicy, NoMergePolicy, TieredMergePolicy};
use rucene::index::merge_scheduler::{ConcurrentMergeScheduler, SerialMergeScheduler};
use rucene::index::{
    DocValuesType, FieldInfo, IndexOptions, LeafReader, SegmentInfos, Term, POSTINGS_ENUM_FREQS,
};
use rucene::search::similarities::{
    BM25Similarity, CollectionStatistics, SimScorer, Similarity, TermStatistics,
};
use rucene::search::NO_MORE_DOCS;
use rucene::store::{Directory, FSDirectory};
use rucene::util::BytesRef;

// ---------------------------------------------------------------------------
// The Java side
// ---------------------------------------------------------------------------

/// Runs `DocValuesOverlaysFixture` and splits its output into the cases.
fn java(lucene: LuceneVersion, mode: &str, paths: &[PathBuf]) -> Vec<Vec<String>> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join(
        "tests/fixtures/java-codec-harness/src/main/java/org/apache/lucene/rucene/codec/\
         DocValuesOverlaysFixture.java",
    );
    let output = jvm_fixture::launch(
        Command::new("java")
            .arg("-cp")
            .arg(jvm_fixture::jar(lucene, "lucene-core"))
            .arg(&fixture)
            .arg(mode)
            .args(paths),
    )
    .output()
    .expect("a JDK is required to run the Lucene oracle");
    assert!(
        output.status.success(),
        "DocValuesOverlaysFixture {mode} failed on Lucene {}:\n{}",
        lucene.as_str(),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let mut cases: Vec<Vec<String>> = Vec::new();
    for line in stdout.lines() {
        if line.starts_with("case ") {
            cases.push(Vec::new());
        } else {
            cases.last_mut().unwrap().push(line.trim_end().to_string());
        }
    }
    assert_eq!(cases.len(), paths.len());
    cases
}

// ---------------------------------------------------------------------------
// The Rucene side: a line for line counterpart of the fixture
// ---------------------------------------------------------------------------

/// `DocValuesOverlaysFixture.BadSimilarity`.
#[derive(Debug)]
struct BadSimilarity {
    inner: BM25Similarity,
    field: String,
}

impl Similarity for BadSimilarity {
    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.rucene.codec.DocValuesOverlaysFixture$BadSimilarity"
    }

    fn to_java_string(&self) -> String {
        "BadSimilarity".to_string()
    }

    fn compute_norm(&self, state: &FieldInvertState) -> Result<i64> {
        if state.name() == self.field {
            Ok(0)
        } else {
            self.inner.compute_norm(state)
        }
    }

    fn scorer<'a>(
        &'a self,
        boost: f32,
        collection_stats: &CollectionStatistics,
        term_stats: &[TermStatistics],
    ) -> Box<dyn SimScorer + 'a> {
        self.inner.scorer(boost, collection_stats, term_stats)
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn bytes(text: &str) -> BytesRef {
    BytesRef::new(text.as_bytes().to_vec())
}

fn term(text: &str) -> Term {
    let (field, text) = text.split_once(':').unwrap();
    Term::from_text(field.to_string(), text)
}

fn text_type() -> Arc<FieldType> {
    let t = FieldType::new();
    t.set_index_options(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS)
        .unwrap();
    t.set_tokenized(true).unwrap();
    t.set_stored(true).unwrap();
    t.set_store_term_vectors(true).unwrap();
    t.set_store_term_vector_positions(true).unwrap();
    t.freeze();
    Arc::new(t)
}

fn document(op: &[&str]) -> Result<Document> {
    let mut doc = Document::new();
    doc.add(StringField::new("id", op[1].to_string(), Store::YES)?);
    doc.add(StringField::new("grp", op[2].to_string(), Store::NO)?);
    for part in &op[3..] {
        let parts: Vec<&str> = part.splitn(3, ':').collect();
        let (name, value) = (parts[0].to_string(), parts[2]);
        match parts[1] {
            "N" => doc.add(NumericDocValuesField::new(name, value.parse().unwrap())),
            "B" => doc.add(BinaryDocValuesField::new(name, bytes(value))),
            "S" => {
                for v in value.split(',') {
                    doc.add(SortedNumericDocValuesField::new(
                        name.clone(),
                        v.parse().unwrap(),
                    ));
                }
            }
            "O" => doc.add(SortedDocValuesField::new(name, bytes(value))),
            "T" => {
                for v in value.split(',') {
                    doc.add(SortedSetDocValuesField::new(name.clone(), bytes(v)));
                }
            }
            "X" => doc.add(Field::new(name, value.replace('_', " "), text_type())?),
            other => panic!("{other}"),
        }
    }
    Ok(doc)
}

fn run_op(writer: &IndexWriter, op: &[&str]) -> Result<()> {
    let empty =
        |field_type: &FieldType| Field::new_with_type(op[2].to_string(), field_type.clone());
    match op[0] {
        "doc" => writer.add_document(&document(op)?).map(drop),
        "un" => writer
            .update_numeric_doc_value(term(op[1]), op[2], op[3].parse().unwrap())
            .map(drop),
        "ub" => writer
            .update_binary_doc_value(term(op[1]), op[2], bytes(op[3]))
            .map(drop),
        "us" => writer
            .update_sorted_numeric_doc_value(term(op[1]), op[2], op[3].parse().unwrap())
            .map(drop),
        "rn" => writer
            .update_doc_values(term(op[1]), &[empty(NumericDocValuesField::type_())?])
            .map(drop),
        "rb" => writer
            .update_doc_values(term(op[1]), &[empty(BinaryDocValuesField::type_())?])
            .map(drop),
        "rs" => writer
            .update_doc_values(term(op[1]), &[empty(SortedNumericDocValuesField::type_())?])
            .map(drop),
        "del" => writer
            .delete_documents_by_terms(vec![term(op[1])])
            .map(drop),
        "merge" => writer.force_merge(op[1].parse().unwrap()),
        "commit" => writer.commit().map(drop),
        other => panic!("{other}"),
    }
}

/// `DocValuesOverlaysFixture.write`.
fn write(case: &Path) -> Vec<String> {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let ops = std::fs::read_to_string(case.join("ops")).unwrap();
    let ops: Vec<Vec<&str>> = ops.lines().map(|line| line.split(' ').collect()).collect();
    let config = IndexWriterConfig::new();
    config.set_use_compound_file(false).unwrap();
    config
        .set_merge_policy(Some(NoMergePolicy::instance()))
        .unwrap();
    config
        .set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))
        .unwrap();
    let mut at = 0;
    loop {
        match ops[at][0] {
            "overlays" => {
                config
                    .set_max_doc_values_overlays(ops[at][1].parse().unwrap())
                    .unwrap();
            }
            "merges" => {
                let policy = LogMergePolicy::by_doc_count();
                rucene::index::merge_policy::MergePolicy::set_no_cfs_ratio(&policy, 0.0).unwrap();
                config.set_merge_policy(Some(Arc::new(policy))).unwrap();
            }
            "badsim" => {
                config
                    .set_similarity(Some(Arc::new(BadSimilarity {
                        inner: BM25Similarity::new(),
                        field: ops[at][1].to_string(),
                    })))
                    .unwrap();
            }
            _ => break,
        }
        at += 1;
    }
    let mut out = Vec::new();
    let mut commits = 0;
    let index = case.join("index");
    let dir: Arc<dyn Directory> = Arc::new(FSDirectory::open(&index).unwrap());
    let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
    for (at, op) in ops.iter().enumerate().skip(at) {
        if let Err(e) = run_op(&writer, op) {
            let (class, message) = match e.kind() {
                LuceneErrorKind::IllegalArgument { message, .. } => {
                    ("IllegalArgumentException", message)
                }
                LuceneErrorKind::IllegalState { message, .. } => ("IllegalStateException", message),
                other => panic!("operation {at} {op:?}: {other:?}"),
            };
            out.push(format!("error {at} java.lang.{class}: {message}"));
        }
        if op[0] == "commit" {
            let snapshot = case.join("snapshots").join(commits.to_string());
            std::fs::create_dir_all(&snapshot).unwrap();
            for name in dir.list_all().unwrap() {
                if name != "write.lock" {
                    std::fs::copy(index.join(&name), snapshot.join(&name)).unwrap();
                }
            }
            state(&mut out, commits, &snapshot);
            commits += 1;
        }
    }
    writer.close().unwrap();
    out
}

/// `DocValuesOverlaysFixture.state`.
fn state(out: &mut Vec<String>, commit: usize, path: &Path) {
    let dir: Arc<dyn Directory> = Arc::new(FSDirectory::open(path).unwrap());
    let infos = SegmentInfos::read_latest_commit(dir).unwrap();
    out.push(format!(
        "commit {commit} {} {}",
        infos.segments_file_name().unwrap(),
        hex(&infos.id())
    ));
    for info in infos.iter() {
        let name = &info.info.name;
        out.push(format!(
            "segment {commit} {name} {} {}",
            hex(&info.info.id()),
            hex(&info.id())
        ));
        out.push(format!(
            "gens {commit} {name} fnm={} dv={} del={}/{}",
            info.get_field_infos_gen(),
            info.get_doc_values_gen(),
            info.get_del_gen(),
            info.get_del_count()
        ));
        let mut overlays: Vec<(i32, Vec<i64>)> = info
            .get_doc_values_overlays()
            .iter()
            .map(|(field, gens)| (field, gens.clone()))
            .collect();
        overlays.sort();
        for (field, gens) in overlays {
            out.push(format!("overlay {commit} {name} {field} {gens:?}"));
        }
    }
}

/// `DocValuesOverlaysFixture.dump`.
fn dump(index: &Path) -> Vec<String> {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let dir: Arc<dyn Directory> = Arc::new(FSDirectory::open(index).unwrap());
    let mut checker = CheckIndex::new(Arc::clone(&dir)).unwrap();
    checker.set_level(Level::MAX_VALUE).unwrap();
    let status = checker.check_index().unwrap();
    checker.close().unwrap();
    let mut out = vec![format!("clean={}", status.clean)];
    let reader = directory_reader::open(dir).unwrap();
    out.push(format!("docs={}/{}", reader.num_docs(), reader.max_doc()));
    for (ord, context) in Arc::clone(&reader).leaves().unwrap().iter().enumerate() {
        dump_leaf(&mut out, ord, &context.leaf_reader()).unwrap();
    }
    reader.close().unwrap();
    out
}

fn dump_leaf(out: &mut Vec<String>, ord: usize, leaf: &Arc<dyn LeafReader>) -> Result<()> {
    let live = leaf.get_live_docs();
    let max_doc = LeafReader::max_doc(&**leaf);
    let stored = LeafReader::stored_fields(&**leaf)?;
    let vectors = LeafReader::term_vectors(&**leaf)?;
    for doc in 0..max_doc {
        let alive = live.as_ref().is_none_or(|bits| bits.get(doc as usize));
        let mut b = format!("doc {ord} {doc} {}", if alive { "live" } else { "deleted" });
        for f in stored.document(doc)?.get_fields() {
            write!(
                b,
                " {}={}",
                f.name(),
                f.string_value().unwrap().replace(' ', "_")
            )
            .unwrap();
        }
        if let Some(fields) = vectors.get(doc)? {
            let names: Vec<String> = fields.iterator().collect();
            for name in names {
                write!(b, " tv:{name}").unwrap();
                let mut te = fields.terms(&name)?.unwrap().iterator()?;
                while let Some(text) = te.next()? {
                    let text = text.utf8_to_string()?;
                    write!(b, ",{text}/{}", te.total_term_freq()?).unwrap();
                }
            }
        }
        out.push(b);
    }
    for info in leaf.get_field_infos().iter() {
        if let Some(terms) = leaf.terms(&info.name)? {
            let mut te = terms.iterator()?;
            while let Some(text) = te.next()? {
                let mut b = format!("term {ord} {} {}", info.name, text.utf8_to_string()?);
                let mut pe = te.postings(None, POSTINGS_ENUM_FREQS)?.unwrap();
                loop {
                    let doc = pe.next_doc()?;
                    if doc == NO_MORE_DOCS {
                        break;
                    }
                    write!(b, " {doc}/{}", pe.freq()?).unwrap();
                }
                out.push(b);
            }
        }
        if let Some(mut norms) = leaf.get_norm_values(&info.name)? {
            let mut b = format!("norm {ord} {}", info.name);
            loop {
                let doc = norms.next_doc()?;
                if doc == NO_MORE_DOCS {
                    break;
                }
                write!(b, " {doc}={}", norms.long_value()?).unwrap();
            }
            out.push(b);
        }
        if info.doc_values_type != DocValuesType::NONE {
            dump_values(out, ord, leaf, info)?;
        }
    }
    Ok(())
}

/// The doc values of one field, whatever their type.
trait Values {
    fn next(&mut self) -> Result<i32>;
    fn advance(&mut self, target: i32) -> Result<i32>;
    fn exact(&mut self, target: i32) -> Result<bool>;
    fn value(&mut self) -> Result<String>;
}

macro_rules! values {
    ($name:ident, $trait:ident, |$dv:ident| $value:expr) => {
        struct $name(Box<dyn rucene::index::$trait>);
        impl Values for $name {
            fn next(&mut self) -> Result<i32> {
                self.0.next_doc()
            }
            fn advance(&mut self, target: i32) -> Result<i32> {
                self.0.advance(target)
            }
            fn exact(&mut self, target: i32) -> Result<bool> {
                self.0.advance_exact(target)
            }
            fn value(&mut self) -> Result<String> {
                let $dv = &mut self.0;
                $value
            }
        }
    };
}

values!(Numeric, NumericDocValues, |dv| Ok(dv
    .long_value()?
    .to_string()));
values!(Binary, BinaryDocValues, |dv| dv
    .binary_value()?
    .utf8_to_string());
values!(SortedNumeric, SortedNumericDocValues, |dv| {
    let mut out = Vec::new();
    for _ in 0..dv.doc_value_count()? {
        out.push(dv.next_value()?.to_string());
    }
    Ok(out.join(","))
});
values!(Sorted, SortedDocValues, |dv| {
    let ord = dv.ord_value()?;
    dv.lookup_ord(ord)?.utf8_to_string()
});
values!(SortedSet, SortedSetDocValues, |dv| {
    let mut out = Vec::new();
    for _ in 0..dv.doc_value_count()? {
        let ord = dv.next_ord()?;
        out.push(dv.lookup_ord(ord)?.utf8_to_string()?);
    }
    Ok(out.join(","))
});

fn values(leaf: &Arc<dyn LeafReader>, info: &FieldInfo) -> Result<Option<Box<dyn Values>>> {
    let name = &info.name;
    Ok(match info.doc_values_type {
        DocValuesType::NONE => None,
        DocValuesType::NUMERIC => leaf
            .get_numeric_doc_values(name)?
            .map(|dv| Box::new(Numeric(dv)) as Box<dyn Values>),
        DocValuesType::BINARY => leaf
            .get_binary_doc_values(name)?
            .map(|dv| Box::new(Binary(dv)) as Box<dyn Values>),
        DocValuesType::SORTED_NUMERIC => leaf
            .get_sorted_numeric_doc_values(name)?
            .map(|dv| Box::new(SortedNumeric(dv)) as Box<dyn Values>),
        DocValuesType::SORTED => leaf
            .get_sorted_doc_values(name)?
            .map(|dv| Box::new(Sorted(dv)) as Box<dyn Values>),
        DocValuesType::SORTED_SET => leaf
            .get_sorted_set_doc_values(name)?
            .map(|dv| Box::new(SortedSet(dv)) as Box<dyn Values>),
    })
}

fn dump_values(
    out: &mut Vec<String>,
    ord: usize,
    leaf: &Arc<dyn LeafReader>,
    info: &FieldInfo,
) -> Result<()> {
    let max_doc = LeafReader::max_doc(&**leaf);
    let mut next = Vec::new();
    let mut exact = Vec::new();
    let mut skips = Vec::new();
    if let Some(mut it) = values(leaf, info)? {
        loop {
            let doc = it.next()?;
            if doc == NO_MORE_DOCS {
                break;
            }
            next.push(format!("{doc}={}", it.value()?));
        }
        let mut it = values(leaf, info)?.unwrap();
        let mut doc = 0;
        while doc < max_doc {
            let value = if it.exact(doc)? {
                it.value()?
            } else {
                "-".to_string()
            };
            exact.push(format!("{doc}={value}"));
            doc += 1 + doc % 3;
        }
        let mut it = values(leaf, info)?.unwrap();
        let mut doc = it.advance(1 % max_doc)?;
        while doc != NO_MORE_DOCS {
            skips.push(format!("{doc}={}", it.value()?));
            doc = if doc + 5 >= max_doc {
                NO_MORE_DOCS
            } else {
                it.advance(doc + 5)?
            };
        }
    } else {
        next.push("null".to_string());
    }
    let head = format!("{ord} {} gen={}", info.name, info.get_doc_values_gen());
    for (kind, list) in [("next", next), ("exact", exact), ("skip", skips)] {
        out.push(
            format!("{kind} {head} {}", list.join(" "))
                .trim_end()
                .to_string(),
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The comparison
// ---------------------------------------------------------------------------

/// The random ids of a `state` report, in order.
fn ids(report: &[String]) -> Vec<[u8; 16]> {
    report
        .iter()
        .filter(|line| line.starts_with("commit ") || line.starts_with("segment "))
        .flat_map(|line| line.split(' ').skip(3))
        .map(|text| {
            let decoded: Vec<u8> = (0..text.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
                .collect();
            decoded.try_into().unwrap()
        })
        .collect()
}

/// `report` without its random ids.
fn without_ids(report: &[String]) -> Vec<String> {
    report
        .iter()
        .map(|line| {
            if line.starts_with("commit ") || line.starts_with("segment ") {
                line.split(' ').take(3).collect::<Vec<_>>().join(" ")
            } else {
                line.clone()
            }
        })
        .collect()
}

/// The body of an index file, its ids replaced through `ids`, after checking
/// its footer.
fn body(path: &Path, ids: &BTreeMap<[u8; 16], [u8; 16]>) -> Vec<u8> {
    let mut file = std::fs::read(path).unwrap();
    let end = file.len() - 8;
    let stored = u64::from_be_bytes(file[end..].try_into().unwrap());
    assert_eq!(
        stored,
        u64::from(crc32fast::hash(&file[..end])),
        "footer of {}",
        path.display()
    );
    file.truncate(end);
    let mut at = 0;
    while at + 16 <= file.len() {
        let key: [u8; 16] = file[at..at + 16].try_into().unwrap();
        if let Some(id) = ids.get(&key) {
            file[at..at + 16].copy_from_slice(id);
            at += 16;
        } else {
            at += 1;
        }
    }
    file
}

fn listing(path: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Compares the snapshots of commit `commit` of both sides.
fn compare_snapshots(
    label: &str,
    commit: usize,
    java: &Path,
    rust: &Path,
    ids: &BTreeMap<[u8; 16], [u8; 16]>,
) -> usize {
    let java = java.join("snapshots").join(commit.to_string());
    let rust = rust.join("snapshots").join(commit.to_string());
    let names = listing(&java);
    assert_eq!(listing(&rust), names, "{label}: files of commit {commit}");
    let mut compared = 0;
    for name in names {
        if name.ends_with(".si") {
            continue;
        }
        let expected = body(&java.join(&name), ids);
        let actual = body(&rust.join(&name), &BTreeMap::new());
        if expected != actual {
            let at = expected
                .iter()
                .zip(&actual)
                .position(|(a, b)| a != b)
                .unwrap_or(expected.len().min(actual.len()));
            let window = |b: &[u8]| hex(&b[at.saturating_sub(12)..(at + 24).min(b.len())]);
            panic!(
                "{label}: {name} of commit {commit} differs at {at} ({} vs {} bytes)\n \
                 lucene {}\n rucene {}",
                expected.len(),
                actual.len(),
                window(&expected),
                window(&actual)
            );
        }
        compared += 1;
    }
    compared
}

/// Asserts that two dumps are equal, naming the first line that differs.
fn assert_lines(label: &str, expected: &[String], actual: &[String]) {
    for (at, (e, a)) in expected.iter().zip(actual).enumerate() {
        assert_eq!(e, a, "{label}: line {at}");
    }
    assert_eq!(expected.len(), actual.len(), "{label}: lines");
}

/// One case: its name, its operations, and an index both sides start from.
struct Case {
    name: String,
    ops: String,
    start: Option<PathBuf>,
}

impl Case {
    fn new(name: impl Into<String>, ops: impl Into<String>) -> Self {
        Case {
            name: name.into(),
            ops: ops.into(),
            start: None,
        }
    }
}

/// What a checked case reported.
struct Outcome {
    /// The report of `write`, ids left out.
    report: Vec<String>,
    /// The dump of the final index.
    dump: Vec<String>,
    /// The files compared.
    files: usize,
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for name in listing(from) {
        if name != "write.lock" {
            std::fs::copy(from.join(&name), to.join(&name)).unwrap();
        }
    }
}

/// Runs the cases on both sides and compares everything.
fn check(cases: &[Case]) -> Vec<Outcome> {
    let tmp = tempfile::tempdir().unwrap();
    let roots: Vec<[PathBuf; 2]> = (0..cases.len())
        .map(|i| ["java", "rust"].map(|side| tmp.path().join(side).join(i.to_string())))
        .collect();
    for (case, sides) in cases.iter().zip(&roots) {
        for side in sides {
            std::fs::create_dir_all(side.join("index")).unwrap();
            std::fs::write(side.join("ops"), &case.ops).unwrap();
            if let Some(start) = &case.start {
                copy_dir(start, &side.join("index"));
            }
        }
    }
    let java_roots: Vec<PathBuf> = roots.iter().map(|[java, _]| java.clone()).collect();
    let java_reports = java(LUCENE_10_6_1, "write", &java_roots);
    let mut outcomes = Vec::new();
    for ((case, [java, rust]), java_report) in cases.iter().zip(&roots).zip(&java_reports) {
        let label = &case.name;
        let rust_report = write(rust);
        let report = without_ids(java_report);
        assert_lines(label, &report, &without_ids(&rust_report));
        let ids: BTreeMap<_, _> = self::ids(java_report)
            .into_iter()
            .zip(self::ids(&rust_report))
            .collect();
        let commits = report.iter().filter(|l| l.starts_with("commit ")).count();
        assert!(commits > 0, "{label} commits");
        let files = (0..commits)
            .map(|commit| compare_snapshots(label, commit, java, rust, &ids))
            .sum();
        outcomes.push(Outcome {
            report,
            dump: Vec::new(),
            files,
        });
    }
    // Both sides read both indexes.
    let indexes: Vec<PathBuf> = roots
        .iter()
        .flatten()
        .map(|side| side.join("index"))
        .collect();
    let java_dumps = java(LUCENE_10_6_1, "dump", &indexes);
    for (at, index) in indexes.iter().enumerate() {
        let case = at / 2;
        let label = format!("{} read from {}", cases[case].name, index.display());
        let expected = &java_dumps[case * 2];
        assert_eq!(expected[0], "clean=true", "{label}");
        assert_lines(&format!("lucene: {label}"), expected, &java_dumps[at]);
        assert_lines(&format!("rucene: {label}"), expected, &dump(index));
        outcomes[case].dump = expected.clone();
    }
    outcomes
}

/// The overlay lines a report holds for commit `commit`.
fn overlays(outcome: &Outcome, commit: usize) -> Vec<&str> {
    outcome
        .report
        .iter()
        .filter_map(|line| line.strip_prefix(&format!("overlay {commit} ")))
        .collect()
}

// ---------------------------------------------------------------------------
// Fixed cases
// ---------------------------------------------------------------------------

/// `count` documents in groups of `count / 10`, every field on each, but `p`
/// only on every tenth.
fn documents(count: i32) -> String {
    let mut ops = String::new();
    for i in 0..count {
        write!(
            ops,
            "doc d{i} g{} n:N:{} m:N:{} b:B:b{i} s:S:{} q:S:{},{} o:O:o{} t:T:x{},y",
            i % 10,
            i * 3,
            i % 4,
            i * 7,
            i,
            i + 5,
            i % 6,
            i % 5
        )
        .unwrap();
        if i % 10 == 0 {
            write!(ops, " p:N:{i} pb:B:p{i} ps:S:{i},{i}").unwrap();
        }
        ops.push('\n');
    }
    ops
}

/// First delta, sparse fold, dense fold, removal and a new delta over the
/// dense base, for the numeric field `n` and the binary field `b`.
fn incremental_ops(overlays: Option<i32>) -> String {
    let mut ops = String::new();
    if let Some(overlays) = overlays {
        writeln!(ops, "overlays {overlays}").unwrap();
    }
    ops.push_str(&documents(40));
    ops.push_str("commit\n");
    for (update, remove, field, value) in [("un", "rn", "n", ""), ("ub", "rb", "b", "v")] {
        // 0..2: three deltas; the third folds with two overlays.
        for i in 0..3 {
            writeln!(
                ops,
                "{update} id:d{} {field} {value}{}\ncommit",
                i * 3,
                1000 + i
            )
            .unwrap();
        }
        // 3..4: two deltas over half of the documents each.
        for round in 0..2 {
            for g in round * 5..round * 5 + 5 {
                writeln!(ops, "{update} grp:g{g} {field} {value}{}", 2000 + g).unwrap();
            }
            ops.push_str("commit\n");
        }
        // 5..6: a removal, then a delta over the dense base it writes.
        writeln!(ops, "{remove} id:d4 {field}\ncommit").unwrap();
        writeln!(ops, "{update} id:d5 {field} {value}77\ncommit").unwrap();
    }
    ops
}

/// #697, #700: with two overlays, every generation, overlay map and file of
/// the sequence is Lucene's; the sequence reaches each transition it names.
#[test]
fn incremental_updates_write_lucenes_files() {
    let outcome = &check(&[Case::new("incremental", incremental_ops(Some(2)))])[0];
    // Field 2 is `n`; the first number is the base generation.
    assert_eq!(overlays(outcome, 0), Vec::<&str>::new());
    assert_eq!(overlays(outcome, 1), ["_0 2 [-1, 1]"]);
    assert_eq!(overlays(outcome, 2), ["_0 2 [-1, 2, 1]"]);
    assert_eq!(overlays(outcome, 3), ["_0 2 [-1, 3]"], "sparse fold");
    assert_eq!(overlays(outcome, 4), ["_0 2 [-1, 4, 3]"]);
    assert_eq!(overlays(outcome, 5), Vec::<&str>::new(), "dense fold");
    assert_eq!(overlays(outcome, 6), Vec::<&str>::new(), "removal");
    assert_eq!(overlays(outcome, 7), ["_0 2 [6, 7]"], "delta over a base");
    assert_eq!(
        overlays(outcome, 14),
        ["_0 2 [6, 7]", "_0 4 [13, 14]"],
        "binary"
    );
    assert!(outcome.files > 100);
}

/// #700: the default writes no overlay, and its files are those of
/// `overlays 0`.
#[test]
fn the_default_setting_rewrites_whole_columns() {
    let outcomes = check(&[
        Case::new("default", incremental_ops(None)),
        Case::new("zero", incremental_ops(Some(0))),
    ]);
    for outcome in &outcomes {
        assert!(!outcome.report.iter().any(|l| l.starts_with("overlay ")));
    }
    assert_eq!(outcomes[0].report, outcomes[1].report);
    assert_eq!(outcomes[0].dump, outcomes[1].dump);
}

/// #702: updates over a single- and a multi-valued sorted-numeric column.
fn sorted_numeric_ops(overlays: i32) -> String {
    let mut ops = format!("overlays {overlays}\n{}commit\n", documents(30));
    for field in ["s", "q", "ps"] {
        for i in 0..3 {
            writeln!(ops, "us id:d{} {field} {}\ncommit", i * 7, 500 + i).unwrap();
        }
        writeln!(ops, "rs id:d10 {field}\ncommit").unwrap();
        writeln!(ops, "us id:d11 {field} 9\ncommit").unwrap();
        for g in 0..6 {
            writeln!(ops, "us grp:g{g} {field} {g}").unwrap();
        }
        ops.push_str("commit\n");
    }
    ops.push_str(
        "us id:d1 o 5\nus id:d1 n 5\nus id:d1 absent 5\nun id:d1 s 5\nub id:d1 s v\ncommit\n",
    );
    ops
}

#[test]
fn sorted_numeric_updates_write_lucenes_files() {
    let outcomes = check(&[
        Case::new("sorted-numeric 0", sorted_numeric_ops(0)),
        Case::new("sorted-numeric 2", sorted_numeric_ops(2)),
    ]);
    assert!(!outcomes[0].report.iter().any(|l| l.starts_with("overlay ")));
    assert!(outcomes[1].report.iter().any(|l| l.starts_with("overlay ")));
    // The rejected updates, the SORTED field among them.
    for outcome in &outcomes {
        let errors: Vec<&String> = outcome
            .report
            .iter()
            .filter(|l| l.starts_with("error "))
            .collect();
        assert_eq!(errors.len(), 5, "{errors:?}");
        assert!(errors[0].ends_with(
            "Can't update [SORTED_NUMERIC] doc values; the field [o] has inconsistent doc \
             values' type of [SORTED]."
        ));
    }
    assert_eq!(
        outcomes[0]
            .dump
            .iter()
            .filter(|l| l.starts_with("exact"))
            .map(|line| without_gen(line))
            .collect::<Vec<_>>(),
        outcomes[1]
            .dump
            .iter()
            .filter(|l| l.starts_with("exact"))
            .map(|line| without_gen(line))
            .collect::<Vec<_>>(),
        "overlays do not change what is read"
    );
}

fn without_gen(line: &str) -> String {
    line.split(' ')
        .filter(|word| !word.starts_with("gen="))
        .collect::<Vec<_>>()
        .join(" ")
}

/// #706: the second field of the second of three documents fails when it is
/// finished; the segment holds what Lucene's holds.
#[test]
fn a_failed_field_finish_leaves_lucenes_segment() {
    let ops = "badsim bad\n\
               doc a g0 one:X:alpha_beta two:X:gamma three:X:delta n:N:1\n\
               doc b g1 one:X:alpha_eps bad:X:zeta three:X:eta n:N:2\n\
               doc c g2 one:X:beta_beta two:X:theta three:X:iota n:N:3\n\
               commit\n\
               doc d g3 one:X:kappa two:X:mu\n\
               commit\n\
               merge 1\n\
               commit\n";
    let outcome = &check(&[Case::new("failed finish", ops)])[0];
    let errors: Vec<&String> = outcome
        .report
        .iter()
        .filter(|l| l.starts_with("error "))
        .collect();
    assert_eq!(
        errors,
        [
            "error 2 java.lang.IllegalStateException: Similarity BadSimilarity return 0 for \
          non-empty field"
        ]
    );
}

/// Merges drop the overlays and the update generations.
#[test]
fn merges_over_overlays_write_lucenes_files() {
    let mut ops = format!("overlays 3\nmerges\n{}commit\n", documents(20));
    ops.push_str(&documents(20).replace("doc d", "doc e"));
    ops.push_str("commit\nun grp:g1 n 5\ncommit\nus grp:g2 q 6\ncommit\ndel grp:g3\ncommit\n");
    ops.push_str("ub grp:g1 b z\ncommit\nmerge 1\ncommit\nun grp:g4 p 8\ncommit\n");
    check(&[Case::new("merges", ops)]);
}

/// #698: a field of each doc-values type no document of the merged segment has
/// a value for. The field infos keep its type, and its metadata is Lucene's.
#[test]
fn merged_fields_without_values_write_lucenes_files() {
    let mut ops = format!("merges\n{}", documents(12));
    ops.push_str("doc z0 gz zn:N:7 zb:B:z zs:S:1,2 zo:O:z zt:T:z,y\ncommit\n");
    ops.push_str("doc e0 ge n:N:1\ncommit\ndel id:z0\ncommit\nmerge 1\ncommit\n");
    check(&[Case::new("empty-fields", ops)]);
}

// ---------------------------------------------------------------------------
// Random cases
// ---------------------------------------------------------------------------

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % bound
    }
}

/// Random operations. Each commit updates one field: Lucene applies the fields
/// of one commit in `Map.copyOf` order, which is salted per JVM.
fn random_ops(seed: u64) -> String {
    let mut rng = Rng(seed);
    let mut ops = format!("overlays {}\n", [0, 1, 2, 3, 6][rng.below(5) as usize]);
    if rng.below(2) == 0 {
        ops.push_str("merges\n");
    }
    let mut next_doc = 0;
    let mut add = |ops: &mut String, rng: &mut Rng| {
        for _ in 0..1 + rng.below(60) {
            write!(ops, "doc d{next_doc} g{}", rng.below(12)).unwrap();
            next_doc += 1;
            for (field, kind) in [("n", 'N'), ("p", 'N'), ("b", 'B'), ("s", 'S'), ("q", 'S')] {
                let chance = if field == "p" { 6 } else { 1 };
                if rng.below(chance) != 0 || (chance == 1 && rng.below(9) == 0) {
                    continue;
                }
                let value = match (kind, field) {
                    ('B', _) => format!("b{}", "x".repeat(rng.below(9) as usize)),
                    (_, "q") => (0..1 + rng.below(4))
                        .map(|_| (rng.below(100) as i64 - 50).to_string())
                        .collect::<Vec<_>>()
                        .join(","),
                    _ => (rng.below(1000) as i64 - 500).to_string(),
                };
                write!(ops, " {field}:{kind}:{value}").unwrap();
            }
            ops.push('\n');
        }
    };
    add(&mut ops, &mut rng);
    // Every field exists from the first commit on.
    ops.push_str("doc all g0 n:N:1 p:N:1 b:B:b s:S:1 q:S:1,2\ncommit\n");
    for _ in 0..40 {
        match rng.below(12) {
            0 | 1 => add(&mut ops, &mut rng),
            2 => writeln!(ops, "del id:d{}", rng.below(80)).unwrap(),
            3 if rng.below(4) == 0 => writeln!(ops, "merge {}", 1 + rng.below(2)).unwrap(),
            _ => {
                let field = ["n", "p", "b", "s", "q"][rng.below(5) as usize];
                let kind = match field {
                    "b" => 'b',
                    "s" | "q" => 's',
                    _ => 'n',
                };
                for _ in 0..1 + rng.below(4) {
                    let term = if rng.below(3) == 0 {
                        format!("grp:g{}", rng.below(12))
                    } else {
                        format!("id:d{}", rng.below(80))
                    };
                    if rng.below(6) == 0 {
                        writeln!(ops, "r{kind} {term} {field}").unwrap();
                    } else {
                        let prefix = if kind == 'b' { "w" } else { "" };
                        writeln!(ops, "u{kind} {term} {field} {prefix}{}", rng.below(5000))
                            .unwrap();
                    }
                }
            }
        }
        ops.push_str("commit\n");
    }
    ops
}

/// Forty commits of random documents, updates, removals, deletes and merges,
/// for sixteen seeds.
#[test]
fn random_updates_write_lucenes_files() {
    let cases: Vec<Case> = (0..16)
        .map(|seed| Case::new(format!("seed {seed}"), random_ops(seed)))
        .collect();
    let outcomes = check(&cases);
    let count = |needle: &str| {
        outcomes
            .iter()
            .flat_map(|o| &o.report)
            .filter(|l| l.starts_with(needle))
            .count()
    };
    assert!(count("overlay ") > 200, "{} overlays", count("overlay "));
    assert_eq!(count("error "), 0);
}

// ---------------------------------------------------------------------------
// 10.5.0 and version 9 indexes
// ---------------------------------------------------------------------------

/// An index Lucene 10.5.0 wrote: dense and sparse columns, and whole-column
/// updates.
fn index_of_10_5_0(root: &Path) -> (PathBuf, Vec<String>) {
    let case = root.join("v10");
    std::fs::create_dir_all(case.join("index")).unwrap();
    let mut ops = documents(40);
    ops.push_str("commit\nun id:d3 n 5\ncommit\nub id:d4 b w\ncommit\ndel id:d5\ncommit\n");
    std::fs::write(case.join("ops"), ops).unwrap();
    java(LUCENE_10_5_0, "write", std::slice::from_ref(&case));
    let index = case.join("index");
    let dump = java(LUCENE_10_5_0, "dump", std::slice::from_ref(&index)).remove(0);
    (index, dump)
}

/// #697, #698: a 10.5.0 index (`segments_N` version 10, doc-values version 2)
/// reads as Lucene 10.5.0 and 10.6.1 read it, with no overlay; updating it
/// with overlays on writes Lucene 10.6.1's files; Lucene 10.5.0 refuses the
/// `segments_N` Rucene writes.
#[test]
fn a_10_5_0_index_is_read_and_updated_as_lucene_does() {
    let tmp = tempfile::tempdir().unwrap();
    let (index, expected) = index_of_10_5_0(tmp.path());
    assert_eq!(expected[0], "clean=true");
    assert_lines("rucene over 10.5.0", &expected, &dump(&index));
    let by_10_6_1 = java(LUCENE_10_6_1, "dump", std::slice::from_ref(&index)).remove(0);
    assert_lines("lucene 10.6.1 over 10.5.0", &expected, &by_10_6_1);
    let segments = listing(&index)
        .into_iter()
        .find(|name| name.starts_with("segments_"))
        .unwrap();
    assert_eq!(version_of(&index.join(&segments)), 10);
    let infos = read_infos(&index).unwrap();
    assert!(!infos.info(0).has_doc_values_overlays());
    assert!(infos.info(0).get_doc_values_overlays().is_empty());

    let mut case = Case::new(
        "10.5.0 updated",
        "overlays 2\nun id:d7 n 70\ncommit\nus id:d8 q 80\ncommit\nub id:d9 b new\ncommit\n\
         un id:d10 p 1\ncommit\ndoc z g0 n:N:1 b:B:z s:S:1 q:S:2,3\ncommit\n",
    );
    case.start = Some(index);
    let outcome = &check(&[case])[0];
    assert_eq!(
        overlays(outcome, 0).len(),
        1,
        "n is an overlay over a 10.5.0 generation"
    );

    // A reader limited to version 10: Lucene 10.5.0 itself.
    let rust = tmp.path().join("new");
    std::fs::create_dir_all(rust.join("index")).unwrap();
    std::fs::write(rust.join("ops"), format!("{}commit\n", documents(3))).unwrap();
    write(&rust);
    let output = jvm_fixture::launch(
        Command::new("java")
            .arg("-cp")
            .arg(jvm_fixture::jar(LUCENE_10_5_0, "lucene-core"))
            .arg("org.apache.lucene.index.CheckIndex")
            .arg(rust.join("index")),
    )
    .output()
    .unwrap();
    assert!(!output.status.success());
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert!(
        text.contains("IndexFormatTooNewException") && text.contains("11 (needs to be between"),
        "{text}"
    );
}

fn read_infos(index: &Path) -> Result<SegmentInfos> {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    SegmentInfos::read_latest_commit(Arc::new(FSDirectory::open(index).unwrap()))
}

/// The version of the codec header of `path`: after the magic and the codec
/// name.
fn version_of(path: &Path) -> i32 {
    let bytes = std::fs::read(path).unwrap();
    let at = 5 + bytes[4] as usize;
    i32::from_be_bytes(bytes[at..at + 4].try_into().unwrap())
}

/// #697: `segments_N` version 9 has neither the commit's id nor the overlays.
/// The file is the version 10 one without the id; both sides read it with an
/// empty overlay map.
#[test]
fn a_version_9_segments_file_has_no_overlays() {
    let tmp = tempfile::tempdir().unwrap();
    let (index, expected) = index_of_10_5_0(tmp.path());
    let segments = listing(&index)
        .into_iter()
        .find(|name| name.starts_with("segments_"))
        .unwrap();
    let id = read_infos(&index).unwrap().info(0).id();
    let path = index.join(&segments);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.truncate(bytes.len() - 8);
    let at = bytes.windows(16).position(|w| w == id).unwrap();
    assert_eq!(bytes[at - 1], 1, "the id follows its presence byte");
    bytes.drain(at - 1..at + 16);
    let version_at = 5 + bytes[4] as usize;
    bytes[version_at..version_at + 4].copy_from_slice(&9_i32.to_be_bytes());
    let crc = u64::from(crc32fast::hash(&bytes));
    bytes.extend_from_slice(&crc.to_be_bytes());
    std::fs::write(&path, bytes).unwrap();

    let infos = read_infos(&index).unwrap();
    assert!(!infos.info(0).has_doc_values_overlays());
    assert_lines("rucene over version 9", &expected, &dump(&index));
    let by_lucene = java(LUCENE_10_6_1, "dump", std::slice::from_ref(&index)).remove(0);
    assert_lines("lucene over version 9", &expected, &by_lucene);
}

// ---------------------------------------------------------------------------
// Merges against updates
// ---------------------------------------------------------------------------

/// What one thread of [`stress`] last gave each of its documents: `None` once
/// the document is deleted.
type Latest = BTreeMap<String, Option<i64>>;

/// One writer thread: adds documents, updates the three updatable columns of
/// its own documents in one packet, and deletes some, until `deadline`.
fn stress_writer(writer: &IndexWriter, thread: usize, deadline: Instant) -> Latest {
    let mut rng = Rng(0x5EED_0700 + thread as u64);
    let mut latest = Latest::new();
    while Instant::now() < deadline {
        let next = latest.len();
        let r = rng.below(100);
        if next < 20 || r < 20 {
            let id = format!("t{thread}-{next}");
            let value = next as i64;
            let doc = document(&[
                "doc",
                &id,
                &format!("g{}", next % 5),
                &format!("n:N:{value}"),
                &format!("b:B:v{value}"),
                &format!("s:S:{value}"),
            ])
            .unwrap();
            writer.add_document(&doc).unwrap();
            latest.insert(id, Some(value));
        } else {
            let id = format!("t{thread}-{}", rng.below(next as u64));
            if latest[&id].is_none() {
                continue;
            }
            let by_id = term(&format!("id:{id}"));
            if r < 97 {
                let value = 1_000 + rng.below(1_000_000) as i64;
                writer
                    .update_doc_values(
                        by_id,
                        &[
                            Field::new_with_number(
                                "n".to_string(),
                                rucene::document::NumericValue::Long(value),
                                NumericDocValuesField::type_().clone(),
                            )
                            .unwrap(),
                            Field::new_with_bytes(
                                "b".to_string(),
                                bytes(&format!("v{value}")),
                                BinaryDocValuesField::type_().clone(),
                            )
                            .unwrap(),
                            Field::new_with_number(
                                "s".to_string(),
                                rucene::document::NumericValue::Long(value),
                                SortedNumericDocValuesField::type_().clone(),
                            )
                            .unwrap(),
                        ],
                    )
                    .unwrap();
                latest.insert(id, Some(value));
            } else {
                writer.delete_documents_by_terms(vec![by_id]).unwrap();
                latest.insert(id, None);
            }
        }
    }
    latest
}

/// Indexes, updates, deletes, reopens and merges concurrently for `time`,
/// then returns what every document must hold and the number of merged
/// segments seen.
fn stress(index: &Path, overlays: i32, time: Duration) -> (Latest, usize) {
    let dir: Arc<dyn Directory> = Arc::from(FSDirectory::open(index).unwrap());
    let config = IndexWriterConfig::new();
    config.set_max_buffered_docs(20).unwrap();
    config.set_max_doc_values_overlays(overlays).unwrap();
    config
        .set_merge_scheduler(Some(Arc::new(ConcurrentMergeScheduler::new())))
        .unwrap();
    let policy = TieredMergePolicy::new();
    policy.set_segments_per_tier(2.0).unwrap();
    config.set_merge_policy(Some(Arc::new(policy))).unwrap();
    let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();

    let deadline = Instant::now() + time;
    let done = AtomicBool::new(false);
    let mut latest = Latest::new();
    std::thread::scope(|scope| {
        let writers: Vec<_> = (0..3)
            .map(|thread| {
                let writer = &writer;
                scope.spawn(move || stress_writer(writer, thread, deadline))
            })
            .collect();
        let reopener = scope.spawn(|| {
            let mut n = 0;
            while !done.load(Ordering::Acquire) {
                if n % 4 == 3 {
                    writer.commit().unwrap();
                } else {
                    let reader = directory_reader::open_with_writer(&*writer).unwrap();
                    reader.close().unwrap();
                }
                n += 1;
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        for writer in writers {
            latest.extend(writer.join().unwrap());
        }
        done.store(true, Ordering::Release);
        reopener.join().unwrap();
    });
    writer.commit().unwrap();
    writer.close().unwrap();
    let merged = read_infos(index)
        .unwrap()
        .iter()
        .filter(|info| {
            info.info
                .get_diagnostics()
                .get("source")
                .map(String::as_str)
                == Some("merge")
        })
        .count();
    (latest, merged)
}

/// #700, #701: merges that run while other threads update, delete, commit and
/// reopen lose no update, with overlays off and on. The last value of every
/// document is the one its thread wrote, and Lucene 10.6.1 reads the same
/// index with a clean `CheckIndex`.
#[test]
fn concurrent_merges_and_updates_leave_an_index_lucene_accepts() {
    for overlays in [0, 3] {
        let tmp = tempfile::tempdir().unwrap();
        let index = tmp.path().join("index");
        let (latest, merged) = stress(&index, overlays, Duration::from_secs(12));
        assert!(merged > 0, "overlays {overlays}: no merged segment");

        let dir: Arc<dyn Directory> = Arc::from(FSDirectory::open(&index).unwrap());
        let reader = directory_reader::open(Arc::clone(&dir)).unwrap();
        let mut seen = Latest::new();
        for context in Arc::clone(&reader).leaves().unwrap().iter() {
            let leaf = context.leaf_reader();
            let live = leaf.get_live_docs();
            let stored = leaf.stored_fields().unwrap();
            let mut n = leaf.get_numeric_doc_values("n").unwrap().unwrap();
            let mut b = leaf.get_binary_doc_values("b").unwrap().unwrap();
            let mut s = leaf.get_sorted_numeric_doc_values("s").unwrap().unwrap();
            for doc in 0..leaf.max_doc() {
                if live.as_ref().is_some_and(|live| !live.get(doc as usize)) {
                    continue;
                }
                let id = stored.document(doc).unwrap().get("id").unwrap().to_string();
                assert!(
                    n.advance_exact(doc).unwrap()
                        && b.advance_exact(doc).unwrap()
                        && s.advance_exact(doc).unwrap(),
                    "{id}"
                );
                let value = n.long_value().unwrap();
                assert_eq!(
                    b.binary_value().unwrap(),
                    bytes(&format!("v{value}")),
                    "{id}"
                );
                assert_eq!(s.doc_value_count().unwrap(), 1, "{id}");
                assert_eq!(s.next_value().unwrap(), value, "{id}");
                assert_eq!(seen.insert(id, Some(value)), None);
            }
        }
        reader.close().unwrap();
        let expected: Latest = latest.into_iter().filter(|(_, v)| v.is_some()).collect();
        assert_eq!(seen, expected, "overlays {overlays}");

        let by_rucene = dump(&index);
        assert_eq!(by_rucene[0], "clean=true");
        let by_lucene = java(LUCENE_10_6_1, "dump", std::slice::from_ref(&index)).remove(0);
        assert_lines("lucene 10.6.1 after the stress", &by_rucene, &by_lucene);
    }
}
