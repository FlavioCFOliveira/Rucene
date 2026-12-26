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

//! Small contracts of Lucene Core 10.6.1: a closed directory (rmp #850), the
//! temporary files of a sorted flush (#851), the names of resources (#853), the
//! explanation of a value-source rescorer (#854), a `SimpleCollector` that ends
//! a leaf (#855), and the order in which a `SearcherLifetimeManager` closes its
//! searchers and a `getReader` that fails the readers of merged segments (#856),
//! and the text of a blended query with an invalid boost (#886).
//!
//! `tests/fixtures/sprint25-oracle/CoreContractsOracle.java` prints the same
//! lines.

mod jvm_fixture;

use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use rucene::codecs::{register_codec, Lucene104Codec};
use rucene::document::{
    Document, Field, FieldType, LateInteractionField, NumericDocValuesField, Store, StoredField,
    StringField,
};
use rucene::error::Result;
use rucene::index::index_file_names;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::{
    MergeContext, MergePolicy, MergeSpecification, MergeTrigger, NoMergePolicy, OneMerge,
};
use rucene::index::merge_scheduler::{MergeScheduler, MergeSource, SerialMergeScheduler};
use rucene::index::{
    directory_reader, CacheKey, ClosedListener, IndexOptions, IndexReader, LeafReaderContext,
    SegmentCommitInfo, SegmentInfos, Term, VectorSimilarityFunction,
};
use rucene::search::double_values_source::{self, DoubleValuesSource};
use rucene::search::double_values_source_rescorer::{
    DoubleValuesSourceRescorer, DoubleValuesSourceRescorerImpl,
};
use rucene::search::late_interaction_rescorer::LateInteractionRescorer;
use rucene::search::long_values_source;
use rucene::search::query_rescorer::{LinearCombination, QueryRescorer, QueryRescorerImpl};
use rucene::search::rescorer::Rescorer;
use rucene::search::similarities::Explanation;
use rucene::search::{
    get_searcher, BlendedTermQueryBuilder, CollectionResult, CollectionTerminatedException,
    CollectorManager, DefaultSearcherFactory, IndexSearcher, LeafCollector, MatchAllDocsQuery,
    Query, Scorable, ScoreMode, SearcherLifetimeManager, SimpleCollector, SimpleCollectorImpl,
    Sort, SortField, SortFieldType,
};
use rucene::store::mmap::MMapDirectory;
use rucene::store::{
    ByteBuffersDirectory, Directory, IOContext, IndexInput, IndexOutput, Lock, NIOFSDirectory,
    DEFAULT_IO_CONTEXT,
};
use rucene::util::java_fmt::float_to_string;
use rucene::util::resource_loader::{ClasspathResourceLoader, ResourceLoader};
use rucene::util::SameThreadExecutorService;
use rucene_test_framework::util::java_exceptions::java_throwable;

/// The lines one mode of the Java oracle prints.
fn oracle(mode: &str, folder: Option<&Path>) -> Vec<String> {
    let mut command = Command::new("java");
    command
        .arg("-ea")
        .arg("-cp")
        .arg(jvm_fixture::jar(jvm_fixture::LUCENE_10_6_1, "lucene-core"))
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/sprint25-oracle/CoreContractsOracle.java"),
        )
        .arg(mode);
    if let Some(folder) = folder {
        command.arg(folder);
    }
    let output = jvm_fixture::launch(&command)
        .output()
        .expect("a JDK 25 is required to run the oracle");
    assert!(
        output.status.success(),
        "CoreContractsOracle {mode} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("UTF-8")
        .lines()
        .map(str::to_string)
        .collect()
}

/// `true`, `done`, ... or the exception's `toString()`.
fn outcome<T: ToString>(result: Result<T>) -> String {
    match result {
        Ok(value) => value.to_string(),
        Err(error) => java_throwable(&error).to_string(),
    }
}

/// `Collection.toString()`.
fn java_list<T: ToString>(values: impl IntoIterator<Item = T>) -> String {
    let values: Vec<String> = values.into_iter().map(|value| value.to_string()).collect();
    format!("[{}]", values.join(", "))
}

/// A folder of this test process, removed at the end.
struct TempFolder(PathBuf);

impl TempFolder {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("core-contracts-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }
}

impl Drop for TempFolder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `CoreContractsOracle.directory(Path)`.
#[test]
fn a_closed_directory_answers_as_java() {
    let root = TempFolder::new("rust");
    let mut lines = Vec::new();
    for name in ["nio", "mmap"] {
        let path = root.0.join(name);
        std::fs::create_dir(&path).unwrap();
        let dir: Arc<dyn Directory> = match name {
            "nio" => Arc::new(NIOFSDirectory::open(&path).unwrap()),
            _ => Arc::new(MMapDirectory::open(&path).unwrap()),
        };
        let context = &*DEFAULT_IO_CONTEXT;
        let mut out = dir.create_output("a", context).unwrap();
        out.write_int(1).unwrap();
        out.close().unwrap();
        drop(out);
        dir.close().unwrap();
        let root = path.to_str().unwrap();
        let mut line = |method: &str, outcome: String| {
            lines.push(format!(
                "{name} {method}: {}",
                outcome.replace(root, "<dir>")
            ));
        };
        let done = |result: Result<()>| outcome(result.map(|()| "done"));
        line("listAll", outcome(dir.list_all().map(java_list)));
        line("fileLength", outcome(dir.file_length("a")));
        line(
            "createOutput",
            outcome(dir.create_output("b", context).map(|_| true)),
        );
        line(
            "createTempOutput",
            outcome(dir.create_temp_output("c", "d", context).map(|_| true)),
        );
        line("sync", done(dir.sync(&["a"])));
        line("syncMetaData", done(dir.sync_metadata()));
        line("rename", done(dir.rename("a", "z")));
        line(
            "openInput",
            outcome(dir.open_input("a", context).map(|_| true)),
        );
        line("obtainLock", outcome(dir.obtain_lock("l").map(|_| true)));
        line(
            "getPendingDeletions",
            outcome(dir.get_pending_deletions().map(java_list)),
        );
        for _ in 0..2 {
            line("deleteFile", done(dir.delete_file("a")));
        }
        line("close", done(dir.close()));
        lines.push(format!("{name} a exists {}", path.join("a").exists()));
    }
    let folder = TempFolder::new("java");
    assert_eq!(lines, oracle("directory", Some(&folder.0)));
}

/// `CoreContractsOracle.FailingDirectory`: fails to open some temporary files,
/// and logs the deletion of all of them.
#[derive(Debug)]
struct FailingDirectory {
    inner: ByteBuffersDirectory,
    failing: &'static str,
    log: Mutex<Vec<String>>,
}

impl Directory for FailingDirectory {
    fn list_all(&self) -> Result<Vec<String>> {
        self.inner.list_all()
    }
    fn delete_file(&self, name: &str) -> Result<()> {
        if name.ends_with(".tmp") {
            self.log.lock().unwrap().push(format!("delete {name}"));
        }
        self.inner.delete_file(name)
    }
    fn file_length(&self, name: &str) -> Result<i64> {
        self.inner.file_length(name)
    }
    fn create_output(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        self.inner.create_output(name, context)
    }
    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        self.inner.create_temp_output(prefix, suffix, context)
    }
    fn sync(&self, names: &[&str]) -> Result<()> {
        self.inner.sync(names)
    }
    fn sync_metadata(&self) -> Result<()> {
        self.inner.sync_metadata()
    }
    fn rename(&self, source: &str, dest: &str) -> Result<()> {
        self.inner.rename(source, dest)
    }
    fn open_input(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
        if name.contains(self.failing) && name.ends_with(".tmp") {
            self.log.lock().unwrap().push(format!("open {name}"));
            return Err(std::io::Error::other(format!("cannot open {name}")).into());
        }
        self.inner.open_input(name, context)
    }
    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
        self.inner.obtain_lock(name)
    }
    fn close(&self) -> Result<()> {
        self.inner.close()
    }
    fn get_pending_deletions(&self) -> Result<HashSet<String>> {
        self.inner.get_pending_deletions()
    }
}

/// `CoreContractsOracle.sorting()`: `SortingStoredFieldsConsumer.flush` and
/// `SortingTermVectorsConsumer.flush` open the reader over the temporary files
/// outside their `try`, so the files stay until `abort`, which deletes them
/// once.
#[test]
fn a_sorted_flush_that_cannot_read_back_leaves_its_files_to_the_abort() {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let vectors = FieldType::new();
    vectors.set_index_options(IndexOptions::DOCS).unwrap();
    vectors.set_tokenized(false).unwrap();
    vectors.set_omit_norms(true).unwrap();
    vectors.set_store_term_vectors(true).unwrap();
    vectors.freeze();
    let mut lines = Vec::new();
    for failing in [".fdt", ".tvd"] {
        let failing_dir = Arc::new(FailingDirectory {
            inner: ByteBuffersDirectory::new(),
            failing,
            log: Mutex::default(),
        });
        let dir: Arc<dyn Directory> = Arc::clone(&failing_dir) as Arc<dyn Directory>;
        let config = IndexWriterConfig::new();
        let sort = SortField::new(Some("sort".to_string()), SortFieldType::Long).unwrap();
        config
            .set_index_sort(Sort::new_fields(vec![sort]).unwrap())
            .unwrap();
        config
            .set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))
            .unwrap();
        let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
        for i in 0..3i64 {
            let mut doc = Document::new();
            doc.add(NumericDocValuesField::new("sort", 3 - i));
            doc.add(StoredField::new_string("stored", format!("value {i}")).unwrap());
            doc.add(Field::new("vectors", format!("word{i}"), vectors.clone()).unwrap());
            writer.add_document(&doc).unwrap();
        }
        lines.push(format!(
            "{failing} commit: {}",
            outcome(writer.commit().map(|_| "done"))
        ));
        writer.rollback().unwrap();
        // The temporary files are the values of a `HashMap`.
        let mut log = failing_dir.log.lock().unwrap().clone();
        log.sort();
        lines.extend(log.into_iter().map(|line| format!("{failing} {line}")));
        lines.push(format!(
            "{failing} files {}",
            java_list(dir.list_all().unwrap())
        ));
    }
    assert_eq!(lines, oracle("sorting", None));
}

/// `CoreContractsOracle.resources()`: `Class.getResourceAsStream` removes the
/// leading `/` of a name and looks from the root, and looks for any other name
/// below the package; `ClassLoader.getResourceAsStream` takes the name as it is.
#[test]
fn a_classpath_loader_finds_the_names_java_finds() {
    const SERVICE: &str = "META-INF/services/org.apache.lucene.codecs.Codec";
    const TYPE: &str = "org/apache/lucene/codecs/Codec.class";
    let table = || -> HashMap<String, Arc<Vec<u8>>> {
        [SERVICE, TYPE]
            .into_iter()
            .map(|name| (name.to_string(), Arc::new(name.as_bytes().to_vec())))
            .collect()
    };
    let names = [
        SERVICE.to_string(),
        format!("/{SERVICE}"),
        format!("//{SERVICE}"),
        TYPE.to_string(),
        format!("/{TYPE}"),
        "Codec.class".to_string(),
        "/Codec.class".to_string(),
    ];
    let mut lines = Vec::new();
    for (label, loader) in [
        (
            "class",
            ClasspathResourceLoader::with_prefix("org/apache/lucene/codecs", table()),
        ),
        ("loader", ClasspathResourceLoader::new(table())),
    ] {
        for name in &names {
            let found = outcome(loader.open_resource(name).map(|_| true));
            lines.push(format!("{label} {name}: {found}"));
        }
    }
    assert_eq!(lines, oracle("resources", None));
}

/// `CoreContractsOracle.Combine`.
struct Combine;

impl DoubleValuesSourceRescorerImpl for Combine {
    fn combine(&self, first_pass_score: f32, value_present: bool, source_value: f64) -> f32 {
        if value_present {
            source_value as f32
        } else {
            first_pass_score
        }
    }

    fn combiner_name(&self) -> String {
        "class CoreContractsOracle$Combine".to_string()
    }
}

/// `CoreContractsOracle.Sum`.
struct Sum;

impl QueryRescorerImpl for Sum {
    fn combine(&self, first_pass_score: f32, _matches: bool, second_pass_score: f32) -> f32 {
        first_pass_score + second_pass_score
    }

    fn combiner_name(&self) -> String {
        "class CoreContractsOracle$Sum".to_string()
    }
}

/// `CoreContractsOracle.explain()`: `DoubleValuesSourceRescorer.explain` prints
/// `source.getClass()` and `getClass()`, and `QueryRescorer.explain` prints
/// `getClass()` (rmp #854, #868).
#[test]
fn rescorers_explain_with_the_classes_of_java() {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let writer = IndexWriter::new(Arc::clone(&dir), IndexWriterConfig::new()).unwrap();
    let mut doc = Document::new();
    doc.add(NumericDocValuesField::new("n", 7));
    doc.add(LateInteractionField::new("late", Some(&[Some(vec![1.0, 0.0])])).unwrap());
    writer.add_document(&doc).unwrap();
    writer.close().unwrap();
    let reader = directory_reader::open(dir).unwrap();
    let searcher = IndexSearcher::new(Arc::clone(&reader) as Arc<dyn IndexReader>).unwrap();

    let combine = |source: Arc<dyn DoubleValuesSource>| -> Box<dyn Rescorer> {
        Box::new(DoubleValuesSourceRescorer::new(source, Combine))
    };
    let query = || vec![vec![1.0f32, 0.0]];
    let rescorers: Vec<Box<dyn Rescorer>> = vec![
        combine(double_values_source::from_long_field("n")),
        combine(double_values_source::constant(2.0)),
        combine(double_values_source::from_query(Arc::new(
            MatchAllDocsQuery::instance(),
        ))),
        combine(long_values_source::to_double_values_source(
            long_values_source::constant(3),
        )),
        Box::new(LateInteractionRescorer::create("late", query()).unwrap()),
        Box::new(
            LateInteractionRescorer::with_fallback_to_first_pass_score(
                "late",
                query(),
                VectorSimilarityFunction::DOT_PRODUCT,
            )
            .unwrap(),
        ),
        Box::new(QueryRescorer::new(
            Arc::new(MatchAllDocsQuery::instance()),
            LinearCombination::new(2.0),
        )),
        Box::new(QueryRescorer::new(
            Arc::new(MatchAllDocsQuery::instance()),
            Sum,
        )),
    ];
    let first = Explanation::matched(1.5f32, "first", Vec::new());
    let lines: Vec<String> = rescorers
        .iter()
        .map(|rescorer| {
            rescorer
                .explain(&searcher, &first, 0)
                .unwrap()
                .description()
                .to_string()
        })
        .collect();
    assert_eq!(lines, oracle("explain", None));
}

/// `CoreContractsOracle.SkipSecondLeaf`.
struct SkipSecondLeaf {
    docs: Arc<Mutex<Vec<i32>>>,
    doc_base: i32,
}

impl LeafCollector for SkipSecondLeaf {
    fn set_scorer(&mut self, _scorer: &mut dyn Scorable) -> Result<()> {
        Ok(())
    }

    fn collect(&mut self, doc: i32, _scorer: &mut dyn Scorable) -> CollectionResult<()> {
        self.docs.lock().unwrap().push(self.doc_base + doc);
        Ok(())
    }
}

impl SimpleCollectorImpl for SkipSecondLeaf {
    fn score_mode(&self) -> ScoreMode {
        ScoreMode::COMPLETE_NO_SCORES
    }

    fn do_set_next_reader(&mut self, context: &LeafReaderContext) -> CollectionResult<()> {
        if context.ord() == 1 {
            return Err(CollectionTerminatedException::new().into());
        }
        self.doc_base = context.doc_base();
        Ok(())
    }
}

/// The manager, which shares one list with its collectors.
#[derive(Default)]
struct SkipSecondLeafManager {
    docs: Arc<Mutex<Vec<i32>>>,
}

impl CollectorManager for SkipSecondLeafManager {
    type Collector = SimpleCollector<SkipSecondLeaf>;
    type Output = Vec<i32>;

    fn new_collector(&self) -> Result<Self::Collector> {
        Ok(SimpleCollector::new(SkipSecondLeaf {
            docs: Arc::clone(&self.docs),
            doc_base: 0,
        }))
    }

    fn reduce(&self, _collectors: Vec<Self::Collector>) -> Result<Vec<i32>> {
        Ok(self.docs.lock().unwrap().clone())
    }
}

/// `CoreContractsOracle.leaf()`: the searcher goes on with the leaf after the
/// one whose `doSetNextReader` threw `CollectionTerminatedException`.
#[test]
fn a_simple_collector_ends_one_leaf_and_collects_the_others() {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let config = IndexWriterConfig::new();
    config
        .set_merge_policy(Some(NoMergePolicy::instance()))
        .unwrap();
    let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
    for i in 0..6 {
        writer.add_document(&Document::new()).unwrap();
        if i % 2 == 1 {
            writer.commit().unwrap();
        }
    }
    writer.close().unwrap();
    let reader = directory_reader::open(dir).unwrap();
    let searcher = IndexSearcher::new(Arc::clone(&reader) as Arc<dyn IndexReader>).unwrap();
    let docs = searcher
        .search_with_manager(
            Arc::new(MatchAllDocsQuery::instance()),
            &SkipSecondLeafManager::default(),
        )
        .unwrap();
    assert_eq!([java_list(docs)].as_slice(), oracle("leaf", None));
}

/// Logs the close of the reader of one version.
struct LogClose {
    version: i64,
    lines: Arc<Mutex<Vec<String>>>,
}

impl ClosedListener for LogClose {
    fn on_close(&self, _key: CacheKey) -> Result<()> {
        self.lines
            .lock()
            .unwrap()
            .push(format!("close {}", self.version));
        Ok(())
    }
}

/// `CoreContractsOracle.lifetime()`.
fn lifetime() -> Vec<String> {
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let writer = IndexWriter::new(Arc::clone(&dir), IndexWriterConfig::new()).unwrap();
    let lines = Arc::new(Mutex::new(Vec::new()));
    let manager = SearcherLifetimeManager::new();
    for _ in 0..12 {
        writer.add_document(&Document::new()).unwrap();
        writer.commit().unwrap();
        let reader = directory_reader::open(Arc::clone(&dir)).unwrap();
        let searcher =
            Arc::new(get_searcher(&DefaultSearcherFactory, Arc::clone(&reader), None).unwrap());
        let version = manager.record(&searcher).unwrap();
        lines.lock().unwrap().push(format!("record {version}"));
        reader
            .get_reader_cache_helper()
            .unwrap()
            .add_closed_listener(Arc::new(LogClose {
                version,
                lines: Arc::clone(&lines),
            }));
        reader.close().unwrap();
    }
    manager.close().unwrap();
    writer.close().unwrap();
    let lines = lines.lock().unwrap().clone();
    lines
}

/// `SearcherLifetimeManager.close()` closes the searchers in the iteration order
/// of its map, the same in every run. Twelve searchers are the size at which a
/// `ConcurrentHashMap` has resized and a `HashMap` has not.
#[test]
fn a_searcher_lifetime_manager_closes_in_the_order_of_java() {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let java = oracle("lifetime", None);
    for _ in 0..5 {
        assert_eq!(lifetime(), java);
    }
}

/// `CoreContractsOracle.Pairs`: the merges a `getReader` waits for, the first 26
/// segments, two by two.
#[derive(Debug)]
struct Pairs;

impl std::fmt::Display for Pairs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Pairs")
    }
}

impl MergePolicy for Pairs {
    fn find_merges(
        &self,
        _merge_trigger: MergeTrigger,
        _segment_infos: &SegmentInfos,
        _merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        Ok(None)
    }

    fn find_forced_merges(
        &self,
        _segment_infos: &SegmentInfos,
        _max_num_segments: i32,
        _segments_to_merge: &HashMap<String, bool>,
        _merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        Ok(None)
    }

    fn find_forced_deletes_merges(
        &self,
        _segment_infos: &SegmentInfos,
        _merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        Ok(None)
    }

    fn find_full_flush_merges(
        &self,
        merge_trigger: MergeTrigger,
        segment_infos: &SegmentInfos,
        _merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        if merge_trigger != MergeTrigger::GetReader {
            return Ok(None);
        }
        let segments: Vec<SegmentCommitInfo> = segment_infos.iter().cloned().collect();
        let mut merges = MergeSpecification::new();
        for pair in segments.chunks(2) {
            merges.add(OneMerge::new(pair.to_vec())?);
        }
        Ok(Some(merges))
    }

    fn use_compound_file(
        &self,
        infos: &SegmentInfos,
        merged_info: &SegmentCommitInfo,
        merge_context: &dyn MergeContext,
    ) -> Result<bool> {
        NoMergePolicy::instance().use_compound_file(infos, merged_info, merge_context)
    }
}

/// `CoreContractsOracle.FailingScheduler`: runs the merges a `getReader` waits
/// for, then deletes every segment and fails, so that only the merged readers
/// hold the files of the merged segments.
struct FailingScheduler {
    writer: OnceLock<Weak<IndexWriter>>,
    executor: Arc<SameThreadExecutorService>,
}

impl std::fmt::Display for FailingScheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FailingScheduler")
    }
}

impl MergeScheduler for FailingScheduler {
    fn merge(&self, merge_source: Arc<dyn MergeSource>, trigger: MergeTrigger) -> Result<()> {
        while let Some(merge) = merge_source.get_next_merge()? {
            merge_source.merge(merge)?;
        }
        if trigger == MergeTrigger::GetReader {
            let writer = self.writer.get().and_then(Weak::upgrade).unwrap();
            writer.delete_all()?;
            return Err(std::io::Error::other("no reader").into());
        }
        Ok(())
    }

    fn same_thread_executor(&self) -> &Arc<SameThreadExecutorService> {
        &self.executor
    }

    fn close(&self) -> Result<()> {
        Ok(())
    }
}

/// Logs the merged segments in the order in which their `.si` is deleted.
#[derive(Debug, Default)]
struct DeletionLog {
    inner: ByteBuffersDirectory,
    deleted: Mutex<Vec<String>>,
}

/// The segments `CoreContractsOracle.merged()` flushes.
const FLUSHED: u32 = 26;

impl Directory for DeletionLog {
    fn list_all(&self) -> Result<Vec<String>> {
        self.inner.list_all()
    }
    fn delete_file(&self, name: &str) -> Result<()> {
        if name.ends_with(".si") {
            let segment = index_file_names::parse_segment_name(name);
            if u32::from_str_radix(&segment[1..], 36).unwrap() >= FLUSHED {
                self.deleted.lock().unwrap().push(segment.to_string());
            }
        }
        self.inner.delete_file(name)
    }
    fn file_length(&self, name: &str) -> Result<i64> {
        self.inner.file_length(name)
    }
    fn create_output(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        self.inner.create_output(name, context)
    }
    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        self.inner.create_temp_output(prefix, suffix, context)
    }
    fn sync(&self, names: &[&str]) -> Result<()> {
        self.inner.sync(names)
    }
    fn sync_metadata(&self) -> Result<()> {
        self.inner.sync_metadata()
    }
    fn rename(&self, source: &str, dest: &str) -> Result<()> {
        self.inner.rename(source, dest)
    }
    fn open_input(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
        self.inner.open_input(name, context)
    }
    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
        self.inner.obtain_lock(name)
    }
    fn close(&self) -> Result<()> {
        self.inner.close()
    }
    fn get_pending_deletions(&self) -> Result<HashSet<String>> {
        self.inner.get_pending_deletions()
    }
}

/// `CoreContractsOracle.merged()`.
fn merged() -> Vec<String> {
    let log = Arc::new(DeletionLog::default());
    let scheduler = Arc::new(FailingScheduler {
        writer: OnceLock::new(),
        executor: Arc::new(SameThreadExecutorService::new()),
    });
    let config = IndexWriterConfig::new();
    config.set_merge_policy(Some(Arc::new(Pairs))).unwrap();
    config
        .set_merge_scheduler(Some(Arc::clone(&scheduler) as Arc<dyn MergeScheduler>))
        .unwrap();
    config.set_max_full_flush_merge_wait_millis(60_000);
    let writer = IndexWriter::new(Arc::clone(&log) as Arc<dyn Directory>, config).unwrap();
    scheduler.writer.set(Arc::downgrade(&writer)).unwrap();
    for _ in 0..FLUSHED {
        writer.add_document(&Document::new()).unwrap();
        writer.flush().unwrap();
    }
    let opened = directory_reader::open_with_writer(&*writer).map(|_| "done");
    let lines = vec![
        format!("open: {}", outcome(opened)),
        java_list(log.deleted.lock().unwrap().iter()),
    ];
    writer.close().unwrap();
    lines
}

/// A `getReader` that fails after its merges closes the readers of the merged
/// segments in the iteration order of a `HashMap` of their names, the same in
/// every run.
#[test]
fn a_failed_get_reader_closes_the_merged_readers_in_the_order_of_java() {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let java = oracle("merged", None);
    for _ in 0..5 {
        assert_eq!(merged(), java);
    }
}

/// `CoreContractsOracle.blended()`: the constructor of `BoostQuery` refuses a
/// boost that is negative or not finite, when the query is printed and when it
/// is rewritten.
#[test]
fn a_blended_query_refuses_an_invalid_boost_as_java() {
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let writer = IndexWriter::new(Arc::clone(&dir), IndexWriterConfig::new()).unwrap();
    let mut document = Document::new();
    document.add(StringField::new("f", "a".to_string(), Store::NO).unwrap());
    writer.add_document(&document).unwrap();
    writer.close().unwrap();
    let searcher = IndexSearcher::new(directory_reader::open(dir).unwrap()).unwrap();

    let mut lines = Vec::new();
    for boost in [
        1.0,
        2.0,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        -1.0,
        -0.0,
        0.0,
    ] {
        let mut builder = BlendedTermQueryBuilder::new();
        builder
            .add_boosted(Term::from_text("f", "a"), boost)
            .unwrap()
            .add_term(Term::from_text("f", "b"))
            .unwrap();
        let query = builder.build();
        let boost = float_to_string(boost);
        let text = catch_unwind(AssertUnwindSafe(|| query.to_query_string("f")))
            .unwrap_or_else(|thrown| *thrown.downcast::<String>().expect("a Java exception"));
        lines.push(format!("{boost} text: {text}"));
        let rewritten = query.rewrite(&searcher);
        lines.push(format!(
            "{boost} rewrite: {}",
            outcome(rewritten.map(|query| query.expect("a new query").to_query_string("f")))
        ));
    }
    assert_eq!(lines, oracle("blended", None));
}
