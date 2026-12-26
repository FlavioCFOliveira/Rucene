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

//! Every file a codec opens is closed as often as Lucene 10.6.1 closes it when a
//! read or a write of a file fails, with an error or with a panic that stands for
//! a `RuntimeException`: Java closes in a `finally` or a try-with-resources.
//!
//! Each run writes and merges a small index, or opens and reads one, over a
//! directory that fails one operation on one file. The files and their bytes come
//! from a first run without a failure; every file then fails at its first, middle
//! and last byte, a `.si` at the first two.
//!
//! Lucene closes some files twice, and leaves a few open when a constructor
//! fails, so `tests/fixtures/sprint25-oracle/FileClosesOracle.java` runs the same
//! operations and the closes must be the same. The operations at the end of this
//! file close every file once.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once, PoisonError};

use rucene::codecs::codec_util;
use rucene::codecs::lucene104::scalar_quantized_vectors::Lucene104HnswScalarQuantizedVectorsFormat;
use rucene::codecs::{
    Codec, FilterCodec, Lucene104Codec, PerFieldKnnVectorsFormat, PerFieldPostingsFormat,
    PostingsFormat,
};
use rucene::document::{
    Document, FieldType, KnnByteVectorField, KnnFloatVectorField, LongPoint, NumericDocValuesField,
    SortedDocValuesField, SortedSetDocValuesField, Store, StoredField, StringField, TextField,
};
use rucene::error::Result;
use rucene::index::directory_reader;
use rucene::index::index_deletion_policy::{
    KeepOnlyLastCommitDeletionPolicy, PersistentSnapshotDeletionPolicy,
};
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::LogMergePolicy;
use rucene::index::merge_scheduler::SerialMergeScheduler;
use rucene::index::Term;
use rucene::store::{
    BufferedChecksumIndexInput, ByteBuffersDirectory, DataInput, DataOutput, Directory, IOContext,
    IndexInput, IndexOutput, Lock, DEFAULT_IO_CONTEXT,
};
use rucene::util::bkd::{BKDConfig, BKDWriter};
use rucene::util::offline_sorter::{
    BufferSize, ByteSequencesWriter, OfflineSorter, OfflineSorterComparator,
    ABSOLUTE_MIN_SORT_BUFFER_SIZE,
};
use rucene::util::{BytesRef, IOUtils};
use rucene_codecs::blocktreeords::block_tree_ords_postings_format::BlockTreeOrdsPostingsFormat;
use rucene_codecs::bloom::BloomFilteringPostingsFormat;
use rucene_codecs::memory::direct_postings_format::DirectPostingsFormat;
use rucene_codecs::memory::fst_postings_format::FSTPostingsFormat;
use rucene_codecs::simpletext::bkd_writer::SimpleTextBKDWriter;
use rucene_codecs::simpletext::SimpleTextCodec;
use rucene_codecs::uniformsplit::sharedterms::STUniformSplitPostingsFormat;
use rucene_codecs::uniformsplit::uniform_split_postings_format::UniformSplitPostingsFormat;
use rucene_test_framework::codecs::blockterms::lucene_fixed_gap::LuceneFixedGap;
use rucene_test_framework::codecs::blockterms::lucene_var_gap_doc_freq_interval::LuceneVarGapDocFreqInterval;
use rucene_test_framework::codecs::blockterms::lucene_var_gap_fixed_interval::LuceneVarGapFixedInterval;

#[path = "../../../tests/jvm_fixture/mod.rs"]
mod jvm_fixture;

/// One opening of a file.
#[derive(Clone, Debug)]
struct Handle {
    name: String,
    bytes: usize,
    closed: usize,
}

/// Which operation fails: the one that reads or writes byte `at` of the
/// `handle`-th file opened.
#[derive(Clone, Copy, Debug)]
struct Fault {
    handle: usize,
    at: usize,
    panics: bool,
}

/// What the directory, its inputs and its outputs share.
#[derive(Default)]
struct Trace {
    handles: Mutex<Vec<Handle>>,
    fault: Option<Fault>,
    raised: AtomicBool,
}

impl Trace {
    fn handles(&self) -> MutexGuard<'_, Vec<Handle>> {
        self.handles.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn open(&self, name: &str) -> usize {
        let mut handles = self.handles();
        handles.push(Handle {
            name: name.to_string(),
            bytes: 0,
            closed: 0,
        });
        handles.len() - 1
    }

    /// Counts `length` bytes of `handle` and raises the fault, once, at its
    /// byte.
    fn operation(&self, handle: usize, length: usize) -> Result<()> {
        let bytes = {
            let mut handles = self.handles();
            let start = handles[handle].bytes;
            handles[handle].bytes += length;
            start..handles[handle].bytes
        };
        match self.fault {
            Some(fault)
                if fault.handle == handle
                    && bytes.contains(&fault.at)
                    && !self.raised.swap(true, Ordering::SeqCst) =>
            {
                if fault.panics {
                    panic!("java.lang.RuntimeException: failing file");
                }
                Err(std::io::Error::other("failing file").into())
            }
            _ => Ok(()),
        }
    }

    fn close(&self, handle: usize) {
        self.handles()[handle].closed += 1;
    }
}

/// An input whose reads, those of its clones and slices included, may fail.
struct TracedInput {
    inner: Box<dyn IndexInput>,
    trace: Arc<Trace>,
    handle: usize,
    /// Whether this is the input that was opened, not a clone or a slice.
    opened: bool,
}

impl TracedInput {
    fn part(&self, inner: Box<dyn IndexInput>) -> Box<dyn IndexInput> {
        Box::new(Self {
            inner,
            trace: Arc::clone(&self.trace),
            handle: self.handle,
            opened: false,
        })
    }
}

impl DataInput for TracedInput {
    fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
        self.inner.to_java_string()
    }

    fn read_byte(&mut self) -> Result<u8> {
        self.trace.operation(self.handle, 1)?;
        self.inner.read_byte()
    }

    fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
        self.trace.operation(self.handle, len)?;
        self.inner.read_bytes(b, offset, len)
    }

    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
        self.inner.skip_bytes(num_bytes)
    }
}

impl IndexInput for TracedInput {
    fn close(&mut self) -> Result<()> {
        if self.opened {
            self.trace.close(self.handle);
        }
        self.inner.close()
    }

    fn file_pointer(&self) -> Result<i64> {
        self.inner.file_pointer()
    }

    fn length(&self) -> i64 {
        self.inner.length()
    }

    fn seek(&mut self, pos: i64) -> Result<()> {
        self.inner.seek(pos)
    }

    fn slice(&self, description: &str, offset: i64, length: i64) -> Result<Box<dyn IndexInput>> {
        Ok(self.part(self.inner.slice(description, offset, length)?))
    }

    fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
        Ok(self.part(self.inner.clone_input()?))
    }

    fn resource_description(&self) -> &str {
        self.inner.resource_description()
    }
}

/// An output whose writes may fail.
struct TracedOutput {
    inner: Box<dyn IndexOutput>,
    trace: Arc<Trace>,
    handle: usize,
}

impl DataOutput for TracedOutput {
    fn write_byte(&mut self, b: u8) -> Result<()> {
        self.trace.operation(self.handle, 1)?;
        self.inner.write_byte(b)
    }

    fn write_bytes(&mut self, b: &[u8], offset: usize, len: usize) -> Result<()> {
        self.trace.operation(self.handle, len)?;
        self.inner.write_bytes(b, offset, len)
    }
}

impl IndexOutput for TracedOutput {
    fn close(&mut self) -> Result<()> {
        self.trace.close(self.handle);
        self.inner.close()
    }

    fn file_pointer(&self) -> i64 {
        self.inner.file_pointer()
    }

    fn checksum(&self) -> Result<i64> {
        self.inner.checksum()
    }

    fn resource_description(&self) -> &str {
        self.inner.resource_description()
    }

    fn name(&self) -> &str {
        self.inner.name()
    }
}

/// A directory that hands out [`TracedInput`]s and [`TracedOutput`]s.
struct TracedDirectory {
    inner: Arc<dyn Directory>,
    trace: Arc<Trace>,
}

impl TracedDirectory {
    fn output(&self, inner: Box<dyn IndexOutput>) -> Box<dyn IndexOutput> {
        let handle = self.trace.open(inner.name());
        Box::new(TracedOutput {
            inner,
            trace: Arc::clone(&self.trace),
            handle,
        })
    }
}

impl Directory for TracedDirectory {
    fn list_all(&self) -> Result<Vec<String>> {
        self.inner.list_all()
    }

    fn delete_file(&self, name: &str) -> Result<()> {
        self.inner.delete_file(name)
    }

    fn file_length(&self, name: &str) -> Result<i64> {
        self.inner.file_length(name)
    }

    fn create_output(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        Ok(self.output(self.inner.create_output(name, context)?))
    }

    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        Ok(self.output(self.inner.create_temp_output(prefix, suffix, context)?))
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
        let inner = self.inner.open_input(name, context)?;
        Ok(Box::new(TracedInput {
            inner,
            trace: Arc::clone(&self.trace),
            handle: self.trace.open(name),
            opened: true,
        }))
    }

    fn open_checksum_input(&self, name: &str) -> Result<Box<BufferedChecksumIndexInput>> {
        let input = self.open_input(name, &*DEFAULT_IO_CONTEXT)?;
        Ok(Box::new(BufferedChecksumIndexInput::new(input)))
    }

    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
        self.inner.obtain_lock(name)
    }

    fn close(&self) -> Result<()> {
        self.inner.close()
    }

    fn get_pending_deletions(&self) -> Result<std::collections::HashSet<String>> {
        self.inner.get_pending_deletions()
    }
}

/// Makes the formats of `lucene-codecs` and `lucene-test-framework` known by
/// name, as their service files do.
fn register_formats() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let loader = rucene_test_framework::class_loader();
        rucene::codecs::reload_codecs(loader).unwrap();
        rucene::codecs::postings::reload_postings_formats(loader).unwrap();
        rucene::codecs::knn_vectors::reload_knn_vectors_format(loader).unwrap();
    });
}

fn document(i: i32) -> Result<Document> {
    let f = i as f32;
    let with_vectors = FieldType::new_from(TextField::type_stored());
    with_vectors.set_store_term_vectors(true)?;
    with_vectors.freeze();
    let mut doc = Document::new();
    doc.add(StringField::new("id", i.to_string(), Store::YES)?);
    doc.add(rucene::document::Field::new(
        "text",
        format!("common term{i} word{}", i % 2),
        with_vectors,
    )?);
    doc.add(StoredField::new_string("stored", format!("value {i}"))?);
    doc.add(NumericDocValuesField::new("numeric", i64::from(i)));
    doc.add(SortedDocValuesField::new(
        "sorted",
        BytesRef::new(vec![b'a' + i as u8]),
    ));
    doc.add(SortedSetDocValuesField::new(
        "sorted_set",
        BytesRef::new(vec![b'a' + i as u8]),
    ));
    doc.add(LongPoint::new("point", &[i64::from(i)])?);
    doc.add(KnnFloatVectorField::with_euclidean("floats", [f, 1.0 - f])?);
    doc.add(KnnByteVectorField::with_euclidean("bytes", [i as u8, 1])?);
    Ok(doc)
}

/// Writes two segments, deletes a document of the first, updates a doc value
/// and merges them.
fn write_index(dir: &Arc<dyn Directory>, codec: &Arc<dyn Codec>, compound: bool) -> Result<()> {
    let config = IndexWriterConfig::new();
    config.set_codec(Arc::clone(codec))?;
    config.set_use_compound_file(compound)?;
    config.set_merge_policy(Some(Arc::new(LogMergePolicy::by_doc_count())))?;
    config.set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))?;
    let writer = IndexWriter::new(Arc::clone(dir), config)?;
    // A failure is followed by the `rollback()` of Java's callers.
    IOUtils::try_or_close(
        &mut (),
        |()| {
            for segment in 0..2 {
                for i in 0..3 {
                    writer.add_document(&document(segment * 3 + i)?)?;
                }
                writer.commit()?;
            }
            writer
                .delete_documents_by_terms(vec![Term::new("id", BytesRef::new(b"1".to_vec()))])?;
            writer.update_numeric_doc_value(
                Term::new("id", BytesRef::new(b"2".to_vec())),
                "numeric",
                7,
            )?;
            writer.commit()?;
            writer.force_merge(1)?;
            writer.close()
        },
        |()| writer.rollback(),
    )
}

/// Opens the index and reads every file of it.
fn read_index(dir: &Arc<dyn Directory>) -> Result<()> {
    let reader = directory_reader::open(Arc::clone(dir))?;
    IOUtils::try_with_resource(
        &mut (),
        |()| {
            for leaf in Arc::clone(&reader).leaves()? {
                leaf.leaf_reader().check_integrity()?;
            }
            Ok(())
        },
        |()| reader.close(),
    )
}

/// Runs `body` over `inner` with `fault`, and returns the files it opened and
/// whether the fault was raised.
fn run(
    inner: Arc<dyn Directory>,
    fault: Option<Fault>,
    body: &dyn Fn(&Arc<dyn Directory>) -> Result<()>,
) -> (Vec<Handle>, bool) {
    let trace = Arc::new(Trace {
        fault,
        ..Trace::default()
    });
    let dir: Arc<dyn Directory> = Arc::new(TracedDirectory {
        inner,
        trace: Arc::clone(&trace),
    });
    let outcome = catch_unwind(AssertUnwindSafe(|| body(&dir)));
    if fault.is_none() {
        outcome
            .expect("no panic without a fault")
            .expect("no error without a fault");
    }
    let handles = trace.handles().clone();
    (handles, trace.raised.load(Ordering::SeqCst))
}

/// Runs `body` without a fault, then with an error and with a panic at the
/// first, the middle and the last byte of every file it opened. Hands `visit`
/// the fault, its description, the files opened and whether it was raised.
fn sweep(
    directory: &dyn Fn() -> Arc<dyn Directory>,
    body: &dyn Fn(&Arc<dyn Directory>) -> Result<()>,
    visit: &mut dyn FnMut(&str, &[Handle], bool),
) {
    let (files, _) = run(directory(), None, body);
    visit("no fault", &files, true);
    for (handle, file) in files.iter().enumerate() {
        if file.bytes == 0 {
            continue;
        }
        let mut bytes = vec![0, file.bytes / 2, file.bytes - 1];
        if file.name.ends_with(".si") {
            // The text of its random id has another length in every run.
            bytes.pop();
        }
        bytes.dedup();
        for at in bytes {
            let position = match at {
                0 => "first",
                at if at == file.bytes - 1 => "last",
                _ => "middle",
            };
            for (panics, kind) in [(false, "error"), (true, "unchecked")] {
                let fault = Fault { handle, at, panics };
                let (files, raised) = run(directory(), Some(fault), body);
                let fault = format!(
                    "{handle} {}, {position} byte, {kind}, raised: {raised}",
                    file.name
                );
                visit(&fault, &files, raised);
            }
        }
    }
}

/// [`sweep`]s `body` and checks that every file is closed exactly once.
fn check(
    what: &str,
    directory: &dyn Fn() -> Arc<dyn Directory>,
    body: &dyn Fn(&Arc<dyn Directory>) -> Result<()>,
) {
    let mut runs = 0;
    sweep(directory, body, &mut |fault, files, raised| {
        runs += 1;
        assert!(raised, "{what}, {fault}");
        for file in files {
            assert_eq!(file.closed, 1, "{what}, {fault}: closes of {}", file.name);
        }
    });
    assert!(runs > 1, "{what}: no fault");
}

/// [`sweep`]s `body` and returns the lines the oracle prints for it.
fn closes(
    what: &str,
    directory: &dyn Fn() -> Arc<dyn Directory>,
    body: &dyn Fn(&Arc<dyn Directory>) -> Result<()>,
) -> Vec<String> {
    let mut lines = Vec::new();
    sweep(directory, body, &mut |fault, files, _| {
        let mut line = format!("{what} | {fault} | {}", files.len());
        for (i, file) in files.iter().enumerate() {
            if file.closed != 1 {
                line.push_str(&format!(" | {i} {} closed {}", file.name, file.closed));
            }
        }
        lines.push(line);
    });
    lines
}

/// Checks `rust` against the lines Lucene 10.6.1 prints for `what`.
fn assert_closes_as_lucene(what: &str, rust: &[String]) {
    let classpath = [
        "lucene-core",
        "lucene-codecs",
        "lucene-test-framework",
        "randomizedtesting-runner",
        "junit",
        "hamcrest",
    ]
    .map(|artifact| {
        jvm_fixture::jar(jvm_fixture::LUCENE_10_6_1, artifact)
            .display()
            .to_string()
    })
    .join(":");
    let mut command = Command::new("java");
    if cfg!(debug_assertions) {
        command.arg("-ea");
    }
    let output = jvm_fixture::launch(
        command
            .arg("-cp")
            .arg(classpath)
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../tests/fixtures/sprint25-oracle/FileClosesOracle.java"),
            )
            .arg(what),
    )
    .output()
    .expect("a JDK 25 is required to run the oracle");
    assert!(
        output.status.success(),
        "FileClosesOracle failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let java = String::from_utf8(output.stdout).expect("UTF-8");
    let java: Vec<&str> = java.lines().collect();
    let differences: Vec<String> = java
        .iter()
        .zip(rust)
        .filter(|(java, rust)| java != rust)
        .map(|(java, rust)| format!("Lucene: {java}\nRucene: {rust}"))
        .collect();
    assert!(
        differences.is_empty() && java.len() == rust.len(),
        "{what}: {} of {} runs differ, Rucene has {}\n{}",
        differences.len(),
        java.len(),
        rust.len(),
        differences[..differences.len().min(40)].join("\n")
    );
}

fn empty_directory() -> Arc<dyn Directory> {
    Arc::new(ByteBuffersDirectory::new())
}

/// Compares the writing, the merging and the reading of an index of `codec`,
/// with and without compound files, with Lucene's `what`.
fn check_codec(what: &str, codec: Arc<dyn Codec>) {
    register_formats();
    let mut lines = Vec::new();
    for compound in [false, true] {
        let write = |dir: &Arc<dyn Directory>| write_index(dir, &codec, compound);
        lines.extend(closes(
            &format!("{what}, write, compound: {compound}"),
            &empty_directory,
            &write,
        ));

        let written = empty_directory();
        write(&written).expect("a written index");
        lines.extend(closes(
            &format!("{what}, read, compound: {compound}"),
            &|| Arc::clone(&written),
            &read_index,
        ));
    }
    assert_closes_as_lucene(what, &lines);
}

/// `Lucene104Codec` whose postings format is `format` for every field.
fn check_postings_format(what: &str, format: impl PostingsFormat + 'static) {
    let format: Arc<dyn PostingsFormat> = Arc::new(format);
    let codec = FilterCodec::new("Lucene104", Arc::new(Lucene104Codec::new()))
        .with_postings_format(PerFieldPostingsFormat::new(move |_| Arc::clone(&format)));
    check_codec(what, Arc::new(codec));
}

#[test]
fn the_default_codec() {
    check_codec("Lucene104", Arc::new(Lucene104Codec::new()));
}

#[test]
fn the_quantized_vectors_format() {
    let codec = FilterCodec::new("Lucene104", Arc::new(Lucene104Codec::new()))
        .with_knn_vectors_format(PerFieldKnnVectorsFormat::new(|_| {
            Arc::new(Lucene104HnswScalarQuantizedVectorsFormat::new())
        }));
    check_codec("Lucene104HnswScalarQuantizedVectorsFormat", Arc::new(codec));
}

#[test]
fn the_simple_text_codec() {
    check_codec("SimpleText", Arc::new(SimpleTextCodec::new()));
}

#[test]
fn the_block_tree_ords_format() {
    check_postings_format("BlockTreeOrds", BlockTreeOrdsPostingsFormat::new());
}

#[test]
fn the_direct_format() {
    check_postings_format("Direct", DirectPostingsFormat::new());
}

#[test]
fn the_fst_format() {
    check_postings_format("FST50", FSTPostingsFormat::new());
}

#[test]
fn the_bloom_filter_format() {
    check_postings_format(
        "BloomFilter",
        BloomFilteringPostingsFormat::new(Arc::new(rucene::codecs::Lucene104PostingsFormat::new())),
    );
}

#[test]
fn the_uniform_split_format() {
    check_postings_format("UniformSplit", UniformSplitPostingsFormat::new());
}

#[test]
fn the_shared_terms_uniform_split_format() {
    check_postings_format(
        "SharedTermsUniformSplit",
        STUniformSplitPostingsFormat::new(),
    );
}

#[test]
fn the_block_terms_formats() {
    check_postings_format("LuceneFixedGap", LuceneFixedGap::new());
    check_postings_format(
        "LuceneVarGapDocFreqInterval",
        LuceneVarGapDocFreqInterval::new(),
    );
    check_postings_format(
        "LuceneVarGapFixedInterval",
        LuceneVarGapFixedInterval::new(),
    );
}

/// The points of a two-dimensional index, more than are sorted in the heap.
fn points() -> impl Iterator<Item = (Vec<u8>, i32)> {
    (0..200i32).map(|doc| {
        let mut packed = (doc * 37 % 101).to_be_bytes().to_vec();
        packed.extend((doc * 53 % 97).to_be_bytes());
        (packed, doc)
    })
}

const POINTS_IN_HEAP_MB: f64 = 0.0003;

/// `BKDWriter` with its spill files, its radix selector and its split.
#[test]
fn the_offline_bkd_writer() {
    let lines = closes("BKDWriter", &empty_directory, &|dir| {
        let mut writer = BKDWriter::new_default(
            200,
            Arc::clone(dir),
            "bkd",
            BKDConfig::new(2, 2, 4, 4)?,
            POINTS_IN_HEAP_MB,
            200,
        )?;
        IOUtils::try_with_resource(
            &mut writer,
            |writer| {
                for (packed, doc) in points() {
                    writer.add(&packed, doc)?;
                }
                let mut out = dir.create_output("data", &*DEFAULT_IO_CONTEXT)?;
                IOUtils::try_with_resource(
                    out.as_mut(),
                    |out| writer.finish(out).map(drop),
                    |out| out.close(),
                )
            },
            |writer| writer.close(),
        )
    });
    assert_closes_as_lucene("BKDWriter", &lines);
}

/// `SimpleTextBKDWriter`, the same way.
#[test]
fn the_offline_simple_text_bkd_writer() {
    check("SimpleTextBKDWriter", &empty_directory, &|dir| {
        let mut writer = SimpleTextBKDWriter::new(
            200,
            Arc::clone(dir),
            "bkd",
            BKDConfig::new(2, 2, 4, 4)?,
            POINTS_IN_HEAP_MB,
            200,
        )?;
        IOUtils::try_with_resource(
            &mut writer,
            |writer| {
                for (packed, doc) in points() {
                    writer.add(&packed, doc)?;
                }
                let mut out = dir.create_output("data", &*DEFAULT_IO_CONTEXT)?;
                IOUtils::try_with_resource(
                    out.as_mut(),
                    |out| writer.finish(out).map(drop),
                    |out| out.close(),
                )
            },
            |writer| writer.close(),
        )
    });
}

/// `OfflineSorter`, with several partitions and merges of two.
#[test]
fn the_offline_sorter() {
    let unsorted = empty_directory();
    let mut writer = ByteSequencesWriter::new(
        unsorted
            .create_output("unsorted", &*DEFAULT_IO_CONTEXT)
            .unwrap(),
    );
    for i in 0..40_000u32 {
        let value = i.wrapping_mul(2_654_435_761) % 1_000_003;
        writer
            .write(format!("{value:08}-{}", "x".repeat(40)).as_bytes())
            .unwrap();
    }
    codec_util::write_footer(writer.out()).unwrap();
    writer.close().unwrap();

    check("OfflineSorter", &|| Arc::clone(&unsorted), &|dir| {
        let mut sorter = OfflineSorter::with_options(
            Arc::clone(dir),
            "sort",
            OfflineSorterComparator::Natural,
            BufferSize {
                bytes: ABSOLUTE_MIN_SORT_BUFFER_SIZE as usize,
            },
            2,
            -1,
        )?;
        let sorted = sorter.sort("unsorted")?;
        dir.delete_file(&sorted)
    });
}

/// `PersistentSnapshotDeletionPolicy` writes its snapshots and reads them
/// back.
#[test]
fn the_persistent_snapshots() {
    register_formats();
    check(
        "PersistentSnapshotDeletionPolicy",
        &empty_directory,
        &|dir| {
            let policy = || {
                PersistentSnapshotDeletionPolicy::new(
                    Arc::new(KeepOnlyLastCommitDeletionPolicy::new()),
                    Arc::clone(dir),
                )
                .map(Arc::new)
            };
            let snapshots = policy()?;
            let config = IndexWriterConfig::new();
            config.set_index_deletion_policy(Some(Arc::clone(&snapshots) as _))?;
            let writer = IndexWriter::new(empty_directory(), config)?;
            writer.commit()?;
            snapshots.snapshot()?;
            writer.close()?;
            policy().map(drop)
        },
    );
}

/// `IndexWriter::add_indexes_dirs` closes the files it copies and releases the
/// write locks of its sources (`IndexWriter.java:3138-3211`).
#[test]
fn the_added_indexes() {
    register_formats();
    let codec: Arc<dyn Codec> = Arc::new(Lucene104Codec::new());
    let source = empty_directory();
    write_index(&source, &codec, false).expect("a written index");
    let locked = AtomicBool::new(false);
    check("add_indexes_dirs", &empty_directory, &|dir| {
        let config = IndexWriterConfig::new();
        config.set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))?;
        let writer = IndexWriter::new(Arc::clone(dir), config)?;
        IOUtils::try_or_close(
            &mut (),
            |()| {
                IOUtils::try_finally(
                    &mut (),
                    |()| writer.add_indexes_dirs(&[Arc::clone(&source)]),
                    |()| {
                        match source.obtain_lock("write.lock") {
                            Ok(lock) => lock.close()?,
                            Err(_) => locked.store(true, Ordering::SeqCst),
                        }
                        Ok(())
                    },
                )?;
                writer.close()
            },
            |()| writer.rollback(),
        )
    });
    assert!(
        !locked.load(Ordering::SeqCst),
        "a write lock of the source index was kept"
    );
}

/// A near-real-time reader opened from a writer, and reopened after a change.
#[test]
fn the_near_real_time_readers() {
    register_formats();
    let what = "near-real-time readers";
    let lines = closes(what, &empty_directory, &|dir| {
        let config = IndexWriterConfig::new();
        config.set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))?;
        let writer = IndexWriter::new(Arc::clone(dir), config)?;
        IOUtils::try_or_close(
            &mut (),
            |()| {
                for i in 0..2 {
                    writer.add_document(&document(i)?)?;
                    let reader = directory_reader::open_with_writer(writer.as_ref())?;
                    reader.close()?;
                }
                writer.close()
            },
            |()| writer.rollback(),
        )
    });
    assert_closes_as_lucene(what, &lines);
}
