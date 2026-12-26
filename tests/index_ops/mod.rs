//! One operation language run by both sides, a dump of every document of an
//! index, and the byte comparison of the files: the engine of
//! `doc_values_overlays_portability.rs` and of the compatibility matrix of
//! `portability/index_interop.rs`.
//!
//! `DocValuesOverlaysFixture` (`tests/fixtures/java-codec-harness`) is the Java
//! side; it documents the operations and names the counterpart of each
//! function here.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use rucene::analysis::tokenattributes::{
    CharTermAttribute, OffsetAttribute, PackedTokenAttributeImpl, PayloadAttribute,
    PayloadAttributeImpl, PositionIncrementAttribute,
};
use rucene::analysis::{default_token_attribute_factory, TokenStream};
use rucene::codecs::lucene104::codec::Mode;
use rucene::codecs::lucene104::scalar_quantized_vectors::Lucene104HnswScalarQuantizedVectorsFormat;
use rucene::codecs::per_field::PerFieldKnnVectorsFormat;
use rucene::codecs::{
    register_codec, Codec, CompoundFormat, DocValuesFormat, FieldInfosFormat, KnnVectorsFormat,
    LiveDocsFormat, Lucene104Codec, Lucene99HnswVectorsFormat, NormsFormat, PointsFormat,
    PostingsFormat, SegmentInfoFormat, StoredFieldsFormat, TermVectorsFormat,
};
use rucene::document::{
    BinaryDocValuesField, Document, DoublePoint, Field, FieldType, FloatPoint, IntPoint,
    KnnByteVectorField, KnnFloatVectorField, LongPoint, NumericDocValuesField, NumericValue,
    SortedDocValuesField, SortedNumericDocValuesField, SortedSetDocValuesField, Store, StoredField,
    StringField,
};
use rucene::error::{LuceneErrorKind, Result};
use rucene::index::check_index::{CheckIndex, Level};
use rucene::index::directory_reader::{self, DirectoryReader};
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::indexing_chain::FieldInvertState;
use rucene::index::merge_policy::{LogMergePolicy, NoMergePolicy, TieredMergePolicy};
use rucene::index::merge_scheduler::SerialMergeScheduler;
use rucene::index::point_values::{IntersectVisitor, Relation};
use rucene::index::{
    DocValuesType, FieldInfo, IndexOptions, IndexReader, IndexableField, LeafReader, PostingsEnum,
    SegmentInfo, SegmentInfos, Term, VectorEncoding, VectorSimilarityFunction, POSTINGS_ENUM_ALL,
};
use rucene::search::similarities::{
    BM25Similarity, CollectionStatistics, SimScorer, Similarity, TermStatistics,
};
use rucene::search::{
    IndexSearcher, KnnByteVectorQuery, KnnFloatVectorQuery, Query, Sort, SortField, SortFieldType,
    NO_MORE_DOCS,
};
use rucene::store::{Directory, FSDirectory};
use rucene::util::atomic_ref_cell::AtomicRefCell;
use rucene::util::{AttributeSource, BytesRef};

use super::jvm_fixture::{self, LuceneVersion, LUCENE_10_6_1};

// ---------------------------------------------------------------------------
// The Java side
// ---------------------------------------------------------------------------

/// Runs `DocValuesOverlaysFixture` and splits its output into the cases.
pub fn java(lucene: LuceneVersion, mode: &str, paths: &[PathBuf]) -> Vec<Vec<String>> {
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
pub struct BadSimilarity {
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

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn bytes(text: &str) -> BytesRef {
    BytesRef::new(text.as_bytes().to_vec())
}

pub fn term(text: &str) -> Term {
    let (field, text) = text.split_once(':').unwrap();
    Term::from_text(field.to_string(), text)
}

pub fn text_type() -> Arc<FieldType> {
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

/// `DocValuesOverlaysFixture.TEXT_OFFSETS`.
pub fn text_offsets_type() -> Arc<FieldType> {
    let t = FieldType::new_from(&*text_type());
    t.set_index_options(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS_AND_OFFSETS)
        .unwrap();
    t.set_store_term_vector_offsets(true).unwrap();
    t.freeze();
    Arc::new(t)
}

/// `DocValuesOverlaysFixture.TEXT_PAYLOADS`.
pub fn text_payloads_type() -> Arc<FieldType> {
    let t = FieldType::new_from(&*text_offsets_type());
    t.set_stored(false).unwrap();
    t.set_store_term_vector_payloads(true).unwrap();
    t.freeze();
    Arc::new(t)
}

/// A token of a [`ScriptedTokenStream`].
#[derive(Clone, Debug)]
pub struct Tok {
    pub term: String,
    pub start: i32,
    pub end: i32,
    pub payload: Option<Vec<u8>>,
}

/// `DocValuesOverlaysFixture.ScriptedTokenStream` and
/// `IndexInteropFixture.ScriptedTokenStream`: a token stream over fixed tokens.
pub struct ScriptedTokenStream {
    tokens: Vec<Tok>,
    upto: usize,
    final_offset: i32,
    attributes: AttributeSource,
}

impl ScriptedTokenStream {
    pub fn new(tokens: Vec<Tok>) -> Self {
        let mut attributes = AttributeSource::new_with_factory(default_token_attribute_factory());
        attributes
            .add_attribute::<PackedTokenAttributeImpl>()
            .expect("packed token attribute");
        // As in `portability/term_vectors.rs`: the default factory does not
        // build a payload attribute, so the stream installs the instance.
        attributes.add_attribute_impl_instance(Box::new(PayloadAttributeImpl::new()));
        Self {
            tokens,
            upto: 0,
            final_offset: 0,
            attributes,
        }
    }
}

impl std::fmt::Debug for ScriptedTokenStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptedTokenStream")
            .field("tokens", &self.tokens.len())
            .finish()
    }
}

impl TokenStream for ScriptedTokenStream {
    fn increment_token(&mut self) -> Result<bool> {
        if self.upto == self.tokens.len() {
            return Ok(false);
        }
        self.attributes.clear_attributes();
        let token = self.tokens[self.upto].clone();
        self.upto += 1;
        {
            let mut packed = self
                .attributes
                .get_attribute_mut::<PackedTokenAttributeImpl>()
                .expect("packed attribute");
            packed.append_string(Some(&token.term));
            packed.set_position_increment(1);
            packed.set_offset(token.start, token.end);
        }
        {
            let mut payload = self
                .attributes
                .get_attribute_mut::<PayloadAttributeImpl>()
                .expect("payload attribute");
            payload.set_payload(token.payload.clone().map(BytesRef::new));
        }
        self.final_offset = token.end;
        Ok(true)
    }

    fn reset(&mut self) -> Result<()> {
        self.upto = 0;
        self.final_offset = 0;
        Ok(())
    }

    fn end(&mut self) -> Result<()> {
        self.attributes.end_attributes();
        let mut packed = self
            .attributes
            .get_attribute_mut::<PackedTokenAttributeImpl>()
            .expect("packed attribute");
        packed.set_offset(self.final_offset, self.final_offset);
        Ok(())
    }

    fn attribute_source(&self) -> &AttributeSource {
        &self.attributes
    }

    fn attribute_source_mut(&mut self) -> &mut AttributeSource {
        &mut self.attributes
    }
}

/// `DocValuesOverlaysFixture.tokens`: the words of `value`, joined by `_`, each
/// with the payload behind its `|`.
fn tokens(value: &str) -> Vec<Tok> {
    let mut start = 0;
    value
        .split('_')
        .map(|word| {
            let (term, payload) = match word.split_once('|') {
                Some((term, payload)) => (term, Some(payload.as_bytes().to_vec())),
                None => (word, None),
            };
            let end = start + i32::try_from(term.len()).unwrap();
            let token = Tok {
                term: term.to_string(),
                start,
                end,
                payload,
            };
            start = end + 1;
            token
        })
        .collect()
}

/// The numbers of a comma-separated value.
fn numbers<T: std::str::FromStr<Err: std::fmt::Debug>>(value: &str) -> Vec<T> {
    value.split(',').map(|v| v.parse().unwrap()).collect()
}

pub fn document(op: &[&str]) -> Result<Document> {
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
            "XO" => doc.add(Field::new(
                name,
                value.replace('_', " "),
                text_offsets_type(),
            )?),
            "XP" => {
                let stream: Arc<AtomicRefCell<dyn TokenStream>> =
                    Arc::new(AtomicRefCell::new(ScriptedTokenStream::new(tokens(value))));
                doc.add(Field::new_with_token_stream(
                    name,
                    stream,
                    text_payloads_type(),
                )?);
            }
            "NK" => doc.add(NumericDocValuesField::indexed_field(
                name,
                value.parse().unwrap(),
            )),
            "SK" => {
                for v in numbers(value) {
                    doc.add(SortedNumericDocValuesField::indexed_field(name.clone(), v));
                }
            }
            "OK" => doc.add(SortedDocValuesField::indexed_field(name, bytes(value))),
            "TK" => {
                for v in value.split(',') {
                    doc.add(SortedSetDocValuesField::indexed_field(
                        name.clone(),
                        bytes(v),
                    ));
                }
            }
            "PI" => doc.add(IntPoint::new(name, &numbers(value))?),
            "PL" => doc.add(LongPoint::new(name, &numbers(value))?),
            "PF" => doc.add(FloatPoint::new(name, &numbers(value))?),
            "PD" => doc.add(DoublePoint::new(name, &numbers(value))?),
            "VF" => doc.add(KnnFloatVectorField::new(
                name,
                numbers(value),
                VectorSimilarityFunction::EUCLIDEAN,
            )?),
            "VB" => doc.add(KnnByteVectorField::new(
                name,
                numbers::<i8>(value)
                    .into_iter()
                    .map(|v| v as u8)
                    .collect::<Vec<u8>>(),
                VectorSimilarityFunction::EUCLIDEAN,
            )?),
            "HI" => doc.add(StoredField::new_number(
                name,
                NumericValue::Int(value.parse().unwrap()),
            )?),
            "HL" => doc.add(StoredField::new_number(
                name,
                NumericValue::Long(value.parse().unwrap()),
            )?),
            "HF" => doc.add(StoredField::new_number(
                name,
                NumericValue::Float(value.parse().unwrap()),
            )?),
            "HD" => doc.add(StoredField::new_number(
                name,
                NumericValue::Double(value.parse().unwrap()),
            )?),
            "HB" => doc.add(StoredField::new_bytes(name, bytes(value))?),
            other => panic!("{other}"),
        }
    }
    Ok(doc)
}

pub fn run_op(writer: &IndexWriter, op: &[&str]) -> Result<()> {
    let empty =
        |field_type: &FieldType| Field::new_with_type(op[2].to_string(), field_type.clone());
    match op[0] {
        "doc" => writer.add_document(&document(op)?).map(drop),
        "softupdate" => writer
            .soft_update_document(
                term(op[1]),
                &document(&op[2..])?,
                &[Field::new_with_number(
                    op[2].to_string(),
                    NumericValue::Long(1),
                    NumericDocValuesField::type_().clone(),
                )?],
            )
            .map(drop),
        "un" => writer
            .update_numeric_doc_value(term(op[1]), op[2], op[3].parse().unwrap())
            .map(drop),
        "ub" => writer
            .update_binary_doc_value(term(op[1]), op[2], bytes(op[3]))
            .map(drop),
        "try" => {
            let reader = directory_reader::open_with_writer(writer)?;
            let fields: Vec<Field> = op[2..]
                .iter()
                .map(|f| {
                    let (name, value) = f.split_once(':').unwrap();
                    Field::new_with_number(
                        name.to_string(),
                        NumericValue::Long(value.parse().unwrap()),
                        NumericDocValuesField::type_().clone(),
                    )
                })
                .collect::<Result<_>>()?;
            let as_reader: Arc<dyn IndexReader> = Arc::clone(&reader) as _;
            let seq_no =
                writer.try_update_doc_value(&as_reader, op[1].parse().unwrap(), &fields)?;
            assert!(seq_no >= 0);
            reader.close()
        }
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

/// `DocValuesOverlaysFixture.codec`: `Lucene104Codec` in one stored-fields
/// mode, with the fields named `q...` on the scalar-quantized format.
#[derive(Debug)]
struct MatrixCodec {
    inner: Lucene104Codec,
    knn: PerFieldKnnVectorsFormat,
}

impl MatrixCodec {
    fn new(mode: &str) -> Self {
        let mode = match mode {
            "speed" => Mode::BestSpeed,
            "compression" => Mode::BestCompression,
            other => panic!("{other}"),
        };
        let inner = Lucene104Codec::with_mode(Some(mode)).unwrap();
        let quantized: Arc<dyn KnnVectorsFormat> =
            Arc::new(Lucene104HnswScalarQuantizedVectorsFormat::new());
        let plain: Arc<dyn KnnVectorsFormat> = Arc::new(Lucene99HnswVectorsFormat::new());
        MatrixCodec {
            inner,
            knn: PerFieldKnnVectorsFormat::new(move |field| {
                Arc::clone(if field.starts_with('q') {
                    &quantized
                } else {
                    &plain
                })
            }),
        }
    }
}

impl Codec for MatrixCodec {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn postings_format(&self) -> &dyn PostingsFormat {
        self.inner.postings_format()
    }

    fn doc_values_format(&self) -> &dyn DocValuesFormat {
        self.inner.doc_values_format()
    }

    fn stored_fields_format(&self) -> &dyn StoredFieldsFormat {
        self.inner.stored_fields_format()
    }

    fn term_vectors_format(&self) -> &dyn TermVectorsFormat {
        self.inner.term_vectors_format()
    }

    fn field_infos_format(&self) -> &dyn FieldInfosFormat {
        self.inner.field_infos_format()
    }

    fn segment_info_format(&self) -> &dyn SegmentInfoFormat {
        self.inner.segment_info_format()
    }

    fn norms_format(&self) -> &dyn NormsFormat {
        self.inner.norms_format()
    }

    fn live_docs_format(&self) -> &dyn LiveDocsFormat {
        self.inner.live_docs_format()
    }

    fn compound_format(&self) -> &dyn CompoundFormat {
        self.inner.compound_format()
    }

    fn points_format(&self) -> &dyn PointsFormat {
        self.inner.points_format()
    }

    fn knn_vectors_format(&self) -> &dyn KnnVectorsFormat {
        &self.knn
    }
}

/// `DocValuesOverlaysFixture.write`.
pub fn write(case: &Path) -> Vec<String> {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let ops = std::fs::read_to_string(case.join("ops")).unwrap();
    let ops: Vec<Vec<&str>> = ops.lines().map(|line| line.split(' ').collect()).collect();
    let config = IndexWriterConfig::new();
    config
        .set_merge_policy(Some(NoMergePolicy::instance()))
        .unwrap();
    config
        .set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))
        .unwrap();
    let mut at = 0;
    let mut merges = false;
    let mut tiered = false;
    let mut cfs = false;
    loop {
        match ops[at][0] {
            "cfs" => cfs = true,
            "codec" => {
                config
                    .set_codec(Arc::new(MatrixCodec::new(ops[at][1])))
                    .unwrap();
            }
            "sort" => {
                let field =
                    SortField::new_reverse(Some(ops[at][1].to_string()), SortFieldType::Long, true)
                        .unwrap();
                config
                    .set_index_sort(Sort::new_fields(vec![field]).unwrap())
                    .unwrap();
            }
            "parent" => {
                config.set_parent_field(Some(ops[at][1].to_string()));
            }
            "soft" => {
                config.set_soft_deletes_field(Some(ops[at][1].to_string()));
            }
            "overlays" => {
                config
                    .set_max_doc_values_overlays(ops[at][1].parse().unwrap())
                    .unwrap();
            }
            "merges" => merges = true,
            "tiered" => tiered = true,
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
    config.set_use_compound_file(cfs).unwrap();
    if merges {
        let policy = LogMergePolicy::by_doc_count();
        rucene::index::merge_policy::MergePolicy::set_no_cfs_ratio(&policy, f64::from(cfs))
            .unwrap();
        config.set_merge_policy(Some(Arc::new(policy))).unwrap();
    }
    if tiered {
        let policy = TieredMergePolicy::new();
        rucene::index::merge_policy::MergePolicy::set_no_cfs_ratio(&policy, f64::from(cfs))
            .unwrap();
        config.set_merge_policy(Some(Arc::new(policy))).unwrap();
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

/// `DocValuesOverlaysFixture.segmentInfo`.
fn segment_info(info: &SegmentInfo) -> String {
    let java_map = |map: BTreeMap<String, String>| {
        let entries: Vec<String> = map.iter().map(|(k, v)| format!("{k}={v}")).collect();
        format!("{{{}}}", entries.join(", "))
    };
    let diagnostics = ["source", "mergeFactor", "mergeMaxNumSegments"]
        .into_iter()
        .filter_map(|key| {
            let value = info.get_diagnostics().get(key)?;
            Some((key.to_string(), value.clone()))
        })
        .collect();
    let mut files: Vec<String> = info.files().unwrap().into_iter().collect();
    files.sort();
    format!(
        "version={} min={} maxDoc={} cfs={} blocks={} sort={} attributes={} diagnostics={} \
         files=[{}]",
        info.version(),
        info.min_version()
            .map_or("null".to_string(), |v| v.to_string()),
        info.max_doc().unwrap(),
        info.get_use_compound_file(),
        info.get_has_blocks(),
        info.index_sort()
            .map_or("null".to_string(), |s| s.to_string()),
        java_map(info.get_attributes().into_iter().collect()),
        java_map(diagnostics),
        files.join(", ")
    )
}

/// `DocValuesOverlaysFixture.state`.
pub fn state(out: &mut Vec<String>, commit: usize, path: &Path) {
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
        out.push(format!("si {commit} {name} {}", segment_info(&info.info)));
        out.push(format!(
            "gens {commit} {name} fnm={} dv={} del={}/{}/{}",
            info.get_field_infos_gen(),
            info.get_doc_values_gen(),
            info.get_del_gen(),
            info.get_del_count(),
            info.get_soft_del_count()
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
pub fn dump(index: &Path) -> Vec<String> {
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
    dump_searches(&mut out, &reader).unwrap();
    reader.close().unwrap();
    out
}

/// `DocValuesOverlaysFixture.text`: `text` on one line, without spaces.
fn text(text: &str) -> String {
    let mut out = String::new();
    for c in text.encode_utf16() {
        match u8::try_from(c) {
            Ok(b' ') => out.push('_'),
            Ok(c @ 0x21..=0x7e) => out.push(char::from(c)),
            _ => write!(out, "\\u{c:04x}").unwrap(),
        }
    }
    out
}

/// `DocValuesOverlaysFixture.stored`.
fn stored_value(field: &dyn IndexableField) -> String {
    match field.numeric_value() {
        Some(NumericValue::Int(v)) => format!("Integer:{v}"),
        Some(NumericValue::Long(v)) => format!("Long:{v}"),
        Some(NumericValue::Float(v)) => format!("Float:{:08x}", v.to_bits()),
        Some(NumericValue::Double(v)) => format!("Double:{:016x}", v.to_bits()),
        None => match field.binary_value() {
            Some(b) => format!("bytes:{}", hex(b.slice())),
            None => text(&field.string_value().unwrap()),
        },
    }
}

/// `DocValuesOverlaysFixture.dumpSearches`.
fn dump_searches(out: &mut Vec<String>, reader: &Arc<dyn DirectoryReader>) -> Result<()> {
    let reader: Arc<dyn IndexReader> = Arc::clone(reader) as _;
    let searcher = IndexSearcher::new(Arc::clone(&reader))?;
    let mut done = BTreeSet::new();
    for context in reader.leaves()? {
        let leaf = context.leaf_reader();
        for info in leaf.get_field_infos().iter() {
            let name = info.name.as_str();
            if !info.has_vector_values() || done.contains(name) {
                continue;
            }
            let query: Arc<dyn Query> = match info.get_vector_encoding() {
                VectorEncoding::FLOAT32 => match leaf.get_float_vector_values(name)? {
                    Some(v) if v.size() > 0 => {
                        Arc::new(KnnFloatVectorQuery::new(name, v.vector_value(0)?, 10)?)
                    }
                    _ => continue,
                },
                VectorEncoding::BYTE => match leaf.get_byte_vector_values(name)? {
                    Some(v) if v.size() > 0 => {
                        Arc::new(KnnByteVectorQuery::new(name, v.vector_value(0)?, 10)?)
                    }
                    _ => continue,
                },
            };
            done.insert(name.to_string());
            let mut b = format!("knn {name}");
            for hit in searcher.search(query, 10)?.score_docs {
                write!(b, " {}/{:08x}", hit.doc, hit.score.to_bits()).unwrap();
            }
            out.push(b);
        }
    }
    Ok(())
}

/// The visitor of `DocValuesOverlaysFixture.dumpPoints`.
struct EveryPoint<'a>(&'a mut String);

impl IntersectVisitor for EveryPoint<'_> {
    fn visit(&mut self, _doc: i32) -> Result<()> {
        unreachable!("every cell crosses the query")
    }

    fn visit_with_value(&mut self, doc: i32, value: &[u8]) -> Result<()> {
        write!(self.0, " {doc}={}", hex(value)).unwrap();
        Ok(())
    }

    fn compare(&self, _min: &[u8], _max: &[u8]) -> Result<Relation> {
        Ok(Relation::CellCrossesQuery)
    }
}

/// `DocValuesOverlaysFixture.dumpPoints`.
fn dump_points(
    out: &mut Vec<String>,
    ord: usize,
    leaf: &Arc<dyn LeafReader>,
    info: &FieldInfo,
) -> Result<()> {
    let Some(points) = leaf.get_point_values(&info.name)? else {
        return Ok(());
    };
    let mut b = format!(
        "points {ord} {} {}/{} dims={}/{}/{} min={} max={}",
        info.name,
        points.size()?,
        points.doc_count()?,
        points.num_dimensions()?,
        points.num_index_dimensions()?,
        points.bytes_per_dimension()?,
        hex(&points.min_packed_value()?.unwrap()),
        hex(&points.max_packed_value()?.unwrap()),
    );
    points.intersect(&mut EveryPoint(&mut b))?;
    out.push(b);
    Ok(())
}

/// `DocValuesOverlaysFixture.dumpVectors`.
fn dump_vectors(
    out: &mut Vec<String>,
    ord: usize,
    leaf: &Arc<dyn LeafReader>,
    info: &FieldInfo,
) -> Result<()> {
    if !info.has_vector_values() {
        return Ok(());
    }
    let mut b = format!(
        "vectors {ord} {} {:?} {:?}",
        info.name,
        info.get_vector_encoding(),
        info.get_vector_similarity_function()
    );
    match info.get_vector_encoding() {
        VectorEncoding::FLOAT32 => {
            let values = leaf.get_float_vector_values(&info.name)?.unwrap();
            write!(b, " {}/{}", values.size(), values.dimension()).unwrap();
            let mut it = values.iterator()?;
            while it.next_doc()? != NO_MORE_DOCS {
                write!(b, " {}=", it.doc_id()).unwrap();
                for v in values.vector_value(it.index())? {
                    write!(b, "{:08x}", v.to_bits()).unwrap();
                }
            }
        }
        VectorEncoding::BYTE => {
            let values = leaf.get_byte_vector_values(&info.name)?.unwrap();
            write!(b, " {}/{}", values.size(), values.dimension()).unwrap();
            let mut it = values.iterator()?;
            while it.next_doc()? != NO_MORE_DOCS {
                let value = values.vector_value(it.index())?;
                write!(b, " {}={}", it.doc_id(), hex(&value)).unwrap();
            }
        }
    }
    out.push(b);
    Ok(())
}

/// `DocValuesOverlaysFixture.dumpSkipper`.
fn dump_skipper(
    out: &mut Vec<String>,
    ord: usize,
    leaf: &Arc<dyn LeafReader>,
    info: &FieldInfo,
) -> Result<()> {
    let Some(mut skipper) = leaf.get_doc_values_skipper(&info.name)? else {
        return Ok(());
    };
    let mut b = format!(
        "skipper {ord} {} {}..{}/{}",
        info.name,
        skipper.global_min_value(),
        skipper.global_max_value(),
        skipper.global_doc_count()
    );
    skipper.advance(0)?;
    while skipper.min_doc_id(0) != NO_MORE_DOCS {
        for level in 0..skipper.num_levels() {
            write!(
                b,
                "{}{}-{}={}..{}/{}",
                if level == 0 { " " } else { "|" },
                skipper.min_doc_id(level),
                skipper.max_doc_id(level),
                skipper.min_value(level),
                skipper.max_value(level),
                skipper.doc_count(level)
            )
            .unwrap();
        }
        let next = skipper.max_doc_id(0) + 1;
        skipper.advance(next)?;
    }
    out.push(b);
    Ok(())
}

/// `DocValuesOverlaysFixture.position`.
fn position(pe: &mut dyn PostingsEnum) -> Result<String> {
    let mut b = format!(":{}", pe.next_position()?);
    write!(b, ",{},{}", pe.start_offset(), pe.end_offset()).unwrap();
    if let Some(payload) = pe.get_payload()? {
        write!(b, ",{}", hex(payload)).unwrap();
    }
    Ok(b)
}

pub fn dump_leaf(out: &mut Vec<String>, ord: usize, leaf: &Arc<dyn LeafReader>) -> Result<()> {
    let sort = leaf.get_meta_data().sort().map(|sort| sort.to_string());
    out.push(format!("sort {ord} {}", sort.as_deref().unwrap_or("null")));
    let live = leaf.get_live_docs();
    let max_doc = LeafReader::max_doc(&**leaf);
    let stored = LeafReader::stored_fields(&**leaf)?;
    let vectors = LeafReader::term_vectors(&**leaf)?;
    for doc in 0..max_doc {
        let alive = live.as_ref().is_none_or(|bits| bits.get(doc as usize));
        let mut b = format!("doc {ord} {doc} {}", if alive { "live" } else { "deleted" });
        for f in stored.document(doc)?.get_fields() {
            write!(b, " {}={}", text(f.name()), stored_value(&**f)).unwrap();
        }
        if let Some(fields) = vectors.get(doc)? {
            let names: Vec<String> = fields.iterator().collect();
            for name in names {
                write!(b, " tv:{}", text(&name)).unwrap();
                let terms = fields.terms(&name)?.unwrap();
                let placed = terms.has_positions() || terms.has_offsets();
                let mut te = terms.iterator()?;
                while let Some(term) = te.next()? {
                    let term = text(&term.utf8_to_string()?);
                    write!(b, ",{term}/{}", te.total_term_freq()?).unwrap();
                    let mut pe = te.postings(None, POSTINGS_ENUM_ALL)?.unwrap();
                    pe.next_doc()?;
                    for _ in 0..if placed { pe.freq()? } else { 0 } {
                        b.push_str(&position(&mut *pe)?);
                    }
                }
            }
        }
        out.push(b);
    }
    for info in leaf.get_field_infos().iter() {
        if let Some(terms) = leaf.terms(&info.name)? {
            let mut te = terms.iterator()?;
            while let Some(term) = te.next()? {
                let term = text(&term.utf8_to_string()?);
                let mut b = format!("term {ord} {} {term}", text(&info.name));
                let mut pe = te.postings(None, POSTINGS_ENUM_ALL)?.unwrap();
                loop {
                    let doc = pe.next_doc()?;
                    if doc == NO_MORE_DOCS {
                        break;
                    }
                    let freq = pe.freq()?;
                    write!(b, " {doc}/{freq}").unwrap();
                    for _ in 0..if terms.has_positions() { freq } else { 0 } {
                        b.push_str(&position(&mut *pe)?);
                    }
                }
                out.push(b);
            }
        }
        if let Some(mut norms) = leaf.get_norm_values(&info.name)? {
            let mut b = format!("norm {ord} {}", text(&info.name));
            loop {
                let doc = norms.next_doc()?;
                if doc == NO_MORE_DOCS {
                    break;
                }
                write!(b, " {doc}={}", norms.long_value()?).unwrap();
            }
            out.push(b);
        }
        dump_points(out, ord, leaf, info)?;
        dump_vectors(out, ord, leaf, info)?;
        dump_skipper(out, ord, leaf, info)?;
        if info.doc_values_type != DocValuesType::NONE {
            dump_values(out, ord, leaf, info)?;
        }
    }
    Ok(())
}

/// The doc values of one field, whatever their type.
pub trait Values {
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
values!(Binary, BinaryDocValues, |dv| Ok(text(
    &dv.binary_value()?.utf8_to_string()?
)));
values!(SortedNumeric, SortedNumericDocValues, |dv| {
    let mut out = Vec::new();
    for _ in 0..dv.doc_value_count()? {
        out.push(dv.next_value()?.to_string());
    }
    Ok(out.join(","))
});
values!(Sorted, SortedDocValues, |dv| {
    let ord = dv.ord_value()?;
    Ok(text(&dv.lookup_ord(ord)?.utf8_to_string()?))
});
values!(SortedSet, SortedSetDocValues, |dv| {
    let mut out = Vec::new();
    for _ in 0..dv.doc_value_count()? {
        let ord = dv.next_ord()?;
        out.push(text(&dv.lookup_ord(ord)?.utf8_to_string()?));
    }
    Ok(out.join(","))
});

pub fn values(leaf: &Arc<dyn LeafReader>, info: &FieldInfo) -> Result<Option<Box<dyn Values>>> {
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

pub fn dump_values(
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
pub fn ids(report: &[String]) -> Vec<[u8; 16]> {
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
pub fn without_ids(report: &[String]) -> Vec<String> {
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
pub fn body(name: &str, bytes: &[u8], ids: &BTreeMap<[u8; 16], [u8; 16]>) -> Vec<u8> {
    let end = bytes.len() - 8;
    let stored = u64::from_be_bytes(bytes[end..].try_into().unwrap());
    let mut file = bytes[..end].to_vec();
    assert_eq!(
        stored,
        u64::from(crc32fast::hash(&file)),
        "footer of {name}"
    );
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

/// The files inside the compound file `path`, in the order and at the offsets
/// its entry table gives (`Lucene90CompoundFormat`).
fn compound_files(path: &Path) -> Vec<(String, Vec<u8>)> {
    let table = std::fs::read(path.with_extension("cfe")).unwrap();
    let data = std::fs::read(path).unwrap();
    // The index header: magic, codec name, version, id and suffix.
    let mut at = 5 + usize::from(table[4]) + 4 + 16;
    at += 1 + usize::from(table[at]);
    let count = table[at];
    assert!(count < 0x80, "a one-byte vInt");
    at += 1;
    let mut files = Vec::new();
    for _ in 0..count {
        let length = usize::from(table[at]);
        let name = String::from_utf8(table[at + 1..at + 1 + length].to_vec()).unwrap();
        at += 1 + length;
        let long = |at: usize| u64::from_le_bytes(table[at..at + 8].try_into().unwrap()) as usize;
        let (offset, length) = (long(at), long(at + 8));
        at += 16;
        files.push((name, data[offset..offset + length].to_vec()));
    }
    files
}

/// Why a file cannot be compared byte for byte, or `None` when Lucene writes
/// it deterministically, but for the random ids.
///
/// `compressed`: the stored fields use `BEST_COMPRESSION`.
pub fn not_comparable(name: &str, compressed: bool) -> Option<&'static str> {
    if name.ends_with(".si") {
        return Some("its diagnostics hold the JVM's version and the time of the flush");
    }
    if !compressed || cfg!(feature = "zlib-c") {
        return None;
    }
    if [".fdt", ".fdx", ".fdm"].iter().any(|e| name.ends_with(e)) {
        return Some(
            "BEST_COMPRESSION deflates with the zlib of the JVM; the default zlib-rs backend \
             writes another valid stream, whose lengths .fdx and .fdm record",
        );
    }
    if name.ends_with(".cfe") {
        return Some("it records the offsets behind the deflated .fdt");
    }
    None
}

/// Asserts that a file is the same on both sides, but for the ids.
fn assert_file(label: &str, expected: &[u8], actual: &[u8], ids: &BTreeMap<[u8; 16], [u8; 16]>) {
    let expected = body(label, expected, ids);
    let actual = body(label, actual, &BTreeMap::new());
    if expected != actual {
        let at = expected
            .iter()
            .zip(&actual)
            .position(|(a, b)| a != b)
            .unwrap_or(expected.len().min(actual.len()));
        let window = |b: &[u8]| hex(&b[at.saturating_sub(12)..(at + 24).min(b.len())]);
        panic!(
            "{label} differs at {at} ({} vs {} bytes)\n lucene {}\n rucene {}",
            expected.len(),
            actual.len(),
            window(&expected),
            window(&actual)
        );
    }
}

pub fn listing(path: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Compares the snapshots of commit `commit` of both sides, compound files
/// entry by entry. Returns the number of files compared.
pub fn compare_snapshots(
    label: &str,
    commit: usize,
    java: &Path,
    rust: &Path,
    ids: &BTreeMap<[u8; 16], [u8; 16]>,
    compressed: bool,
) -> usize {
    let java = java.join("snapshots").join(commit.to_string());
    let rust = rust.join("snapshots").join(commit.to_string());
    let names = listing(&java);
    assert_eq!(listing(&rust), names, "{label}: files of commit {commit}");
    let mut compared = 0;
    for name in names {
        if not_comparable(&name, compressed).is_some() {
            continue;
        }
        let label = format!("{label}: {name} of commit {commit}");
        if name.ends_with(".cfs") {
            let expected = compound_files(&java.join(&name));
            let actual = compound_files(&rust.join(&name));
            let entries = |files: &[(String, Vec<u8>)]| -> BTreeSet<String> {
                files.iter().map(|(name, _)| name.clone()).collect()
            };
            assert_eq!(entries(&actual), entries(&expected), "{label}");
            let actual: BTreeMap<String, Vec<u8>> = actual.into_iter().collect();
            for (entry, bytes) in &expected {
                if not_comparable(entry, compressed).is_none() {
                    assert_file(&format!("{label}: {entry}"), bytes, &actual[entry], ids);
                    compared += 1;
                }
            }
        } else {
            let read = |side: &Path| std::fs::read(side.join(&name)).unwrap();
            assert_file(&label, &read(&java), &read(&rust), ids);
            compared += 1;
        }
    }
    compared
}

/// Asserts that two dumps are equal, naming the first line that differs.
pub fn assert_lines(label: &str, expected: &[String], actual: &[String]) {
    for (at, (e, a)) in expected.iter().zip(actual).enumerate() {
        assert_eq!(e, a, "{label}: line {at}");
    }
    assert_eq!(expected.len(), actual.len(), "{label}: lines");
}

/// One case: its name, its operations, and an index both sides start from.
pub struct Case {
    pub name: String,
    pub ops: String,
    pub start: Option<PathBuf>,
}

impl Case {
    pub fn new(name: impl Into<String>, ops: impl Into<String>) -> Self {
        Case {
            name: name.into(),
            ops: ops.into(),
            start: None,
        }
    }
}

/// What a checked case reported.
pub struct Outcome {
    /// The report of `write`, ids left out.
    pub report: Vec<String>,
    /// The dump of the final index.
    pub dump: Vec<String>,
    /// The files compared.
    pub files: usize,
}

pub fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for name in listing(from) {
        if name != "write.lock" {
            std::fs::copy(from.join(&name), to.join(&name)).unwrap();
        }
    }
}

/// Runs the cases on both sides and compares everything.
pub fn check(cases: &[Case]) -> Vec<Outcome> {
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
        let compressed = case.ops.contains("codec compression");
        let commits = report.iter().filter(|l| l.starts_with("commit ")).count();
        assert!(commits > 0, "{label} commits");
        let files = (0..commits)
            .map(|commit| compare_snapshots(label, commit, java, rust, &ids, compressed))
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
pub fn overlays(outcome: &Outcome, commit: usize) -> Vec<&str> {
    outcome
        .report
        .iter()
        .filter_map(|line| line.strip_prefix(&format!("overlay {commit} ")))
        .collect()
}
