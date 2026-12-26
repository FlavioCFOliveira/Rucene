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

//! What an [`IndexWriter`] does after one of its callbacks panicked (rmp #878,
//! #879), compared with Lucene 10.6.1
//! (`tests/fixtures/sprint25-oracle/WriterAfterFailuresOracle.java`, which
//! prints the same lines).
//!
//! A panic is this crate's form of an unchecked exception: one that names
//! `java.lang.RuntimeException` stands for that class, and any other text for
//! an `AssertionError`, which is a tragedy for the writer. Each point of
//! [`POINTS`] panics once with each of them; the writer then goes on being
//! used. What every operation ends with, whether the writer is open, its
//! tragedy, its write lock, the files it leaves, the documents they hold and what
//! `CheckIndex` says of them are those of Lucene. The wait for a scenario is bounded, so a segment left
//! locked fails the test instead of hanging it.

mod jvm_fixture;

use std::any::{Any, TypeId};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt::{Display, Formatter};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::process::Command;
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

use rucene::analysis::tokenattributes::{
    CharTermAttribute, PackedTokenAttributeImpl, PayloadAttribute, TermToBytesRefAttribute,
};
use rucene::analysis::{default_token_attribute_factory, Analyzer, TokenStream};
use rucene::document::column::{
    Column, ColumnBatch, ColumnValues, Density, DictionaryColumn, OrdinalsCursor,
    OrdinalsTupleCursor, TypedColumn,
};
use rucene::document::{
    Document, Field, FieldType, InvertableType, KnnFloatVectorField, LongPoint,
    NumericDocValuesField, NumericValue, SharedReader, Store, StoredField, StoredValue,
    StringField, TextField,
};
use rucene::error::{LuceneError, LuceneErrorKind, Result};
use rucene::index::check_index::CheckIndex;
use rucene::index::index_file_deleter::WRITE_LOCK_NAME;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::{LeafComparator, MergedSegmentWarmer};
use rucene::index::merge_policy::{
    CodecReaderSupplier, FilterMergePolicy, LogMergePolicy, MergeContext, MergePolicy,
    MergeSpecification, MergeTrigger, NoMergePolicy,
};
use rucene::index::merge_scheduler::SerialMergeScheduler;
use rucene::index::segment_info::SegmentCommitInfo;
use rucene::index::{
    directory_reader, CacheKey, ClosedListener, CodecReader, DirectoryReader, DocValuesType,
    DocumentsIterable, DocumentsIterator, FieldInvertState, IndexOptions, IndexReader,
    IndexWriterConfig, IndexableField, IndexableFieldIterable, IndexableFieldType, LeafReader,
    SegmentInfos, Term,
};
use rucene::search::doc_id_set_iterator::NO_MORE_DOCS;
use rucene::search::similarities::{
    compute_default_norm, BM25Similarity, CollectionStatistics, SimScorer, Similarity,
    TermStatistics,
};
use rucene::search::sort::{Sort, SortField, SortFieldType};
use rucene::search::TermQuery;
use rucene::store::{
    ByteBuffersDirectory, DataInput, Directory, IOContext, IndexInput, IndexOutput, Lock,
};
use rucene::util::atomic_ref_cell::AtomicRefCell;
use rucene::util::attribute::{Attribute, AttributeImpl, AttributeReflector};
use rucene::util::concurrent::panic_to_error;
use rucene::util::{AttributeSource, BytesRef, IOUtils, InfoStream};
use rucene_test_framework::util::java_exceptions::java_throwable;

/// The components of the info stream; `TP` is the one of the test points.
const COMPONENTS: [&str; 6] = ["BD", "DW", "DWPT", "IFD", "IW", "TP"];

/// A `RuntimeException` here comes before `perThreadPool.unlockNewWriters()`
/// (`DocumentsWriter.java:282-290`), so the next `addDocument` of Lucene waits
/// forever for a new per-thread writer.
const HANGS: &str = "DW|unlockAllAbortedThread";

/// Where a scenario panics, `source|text the call contains`, and how it ends.
///
/// Every point is one Lucene reaches before the scenario ends, except that of
/// [`HANGS`].
const POINTS: &[(&str, End)] = &[
    ("stream|reset", End::Close),
    ("stream|token 1", End::Close),
    ("stream|end", End::Close),
    ("stream|close", End::Close),
    ("documents|next 1", End::Close),
    ("columns|columns", End::Close),
    ("TP|addBatch start", End::Close),
    ("policy|findMerges", End::Close),
    ("policy|readers", End::Close),
    ("policy|findForcedMerges", End::Close),
    ("policy|useCompoundFile", End::Close),
    ("policy|keepFullyDeletedSegment", End::Close),
    ("policy|numDeletesToMerge", End::Close),
    ("warmer|warm", End::Close),
    ("sorter|compare", End::Close),
    ("create|.cfs", End::Close),
    ("create|.si", End::Close),
    ("create|.liv", End::Close),
    ("create|.fnm", End::Close),
    ("create|.dvd", End::Close),
    ("create|pending_segments", End::Close),
    ("open|.cfs", End::Close),
    ("open|.fnm", End::Close),
    ("remove|", End::Close),
    ("remove|segments", End::Close),
    ("sync|files", End::Close),
    ("sync|metadata", End::Close),
    ("rename|segments", End::Close),
    ("TP|startDoFlush", End::Close),
    ("TP|startStartCommit", End::Close),
    ("TP|midStartCommit", End::Close),
    ("TP|midStartCommit2", End::Close),
    ("TP|midStartCommitSuccess", End::Close),
    ("TP|finishStartCommit", End::Close),
    ("TP|startMergeInit", End::Close),
    ("TP|startCommitMerge", End::Close),
    ("TP|startCommitMergeDeletes", End::Close),
    ("TP|mergeMiddleStart", End::Close),
    ("TP|addDocuments start", End::Close),
    ("IW|flush at getReader", End::Close),
    ("IW|return reader version", End::Close),
    ("IW|getReader took", End::Close),
    ("IW|now flush at close", End::Close),
    ("IW|forceMerge: index now", End::Close),
    ("IW|now flush at forceMerge", End::Close),
    ("IW|waitForMerges", End::Close),
    ("IW|waitForMerges done", End::Close),
    ("IW|publishFlushedSegment", End::Close),
    ("IW|publish sets newSegment", End::Close),
    ("IW|publishFlushedSegment seg-private", End::Close),
    ("IW|flush: push buffered updates", End::Close),
    ("IW|flush: push buffered seg private", End::Close),
    ("IW|flush at addIndexes(Directory", End::Close),
    ("IW|addIndexes: process segment", End::Close),
    ("IW|flush at addIndexes(CodecReader", End::Close),
    ("IW|merged new segment", End::Close),
    ("IW|prepareCommit: flush", End::Close),
    ("IW|commit: start", End::Close),
    ("IW|commit: enter lock", End::Close),
    ("IW|commit: now prepare", End::Close),
    ("IW|commit: already prepared", End::Close),
    ("IW|commit: pendingCommit != null", End::Close),
    ("IW|commit: done writing", End::Close),
    ("IW|commit: took", End::Close),
    ("IW|commit: done", End::Close),
    ("IW|start flush:", End::Close),
    ("IW|now apply all deletes", End::Close),
    ("IW|commitMergeDeletes", End::Close),
    ("IW|commitMerge: ", End::Close),
    ("IW|after commitMerge", End::Close),
    ("IW|now merge", End::Close),
    ("IW|merge time", End::Close),
    ("IW|add merge to pendingMerges", End::Close),
    ("IW|registerMerge info", End::Close),
    ("IW|now apply deletes for", End::Close),
    ("IW|merge seg=", End::Close),
    ("IW|merging ", End::Close),
    ("IW|merged segment size", End::Close),
    ("IW|startCommit(): start", End::Close),
    ("IW|startCommit index=", End::Close),
    ("IW|startCommit: wrote pending", End::Close),
    ("IW|done all syncs", End::Close),
    ("IW|create compound file", End::Close),
    ("IW|incRefDeleter", End::Close),
    ("IW|decRefDeleter", End::Close),
    ("IW|drop 100% deleted", End::Close),
    ("DW|startFlushOneDWPT", End::Close),
    ("DW|lockAndAbortAll", End::Close),
    ("DW|finished lockAndAbortAll", End::Close),
    ("DW|anyChanges?", End::Close),
    ("DW|startFullFlush", End::Close),
    ("DW|flush naked frozen", End::Close),
    ("DW|finishFullFlush", End::Close),
    ("DWPT|flush postings as segment", End::Close),
    ("DWPT|new segment has", End::Close),
    ("DWPT|flushedFiles=", End::Close),
    ("DWPT|flushed: segment=", End::Close),
    ("DWPT|flush time", End::Close),
    ("DWPT|flush: write", End::Close),
    ("IFD|now checkpoint", End::Close),
    ("IFD|ms to checkpoint", End::Close),
    ("IFD|now revisitPolicy", End::Close),
    ("IFD|deleteCommits", End::Close),
    ("IFD|file ", End::Close),
    ("BD|push new packet", End::Close),
    ("BD|waitApply", End::Close),
    ("BD|applyTermDeletes", End::Close),
    ("BD|applyQueryDeletes", End::Close),
    ("BD|applyDocValuesUpdates", End::Close),
    ("BD|closeSegmentStates", End::Close),
    ("BD|finished packet", End::Close),
    ("BD|now write", End::Close),
    ("BD|done write field updates", End::Close),
    (HANGS, End::Close),
    ("create|.fdt", End::Fields),
    ("create|.fdm", End::Fields),
    ("create|.fdx", End::Fields),
    ("create|.tvd", End::Fields),
    ("create|.tvm", End::Fields),
    ("create|.tvx", End::Fields),
    ("create|.vec", End::Fields),
    ("create|.vemf", End::Fields),
    ("create|.vex", End::Fields),
    ("create|.vem", End::Fields),
    ("create|.kdd", End::Fields),
    ("create|.nvd", End::Fields),
    ("create|.tim", End::Fields),
    ("create|.dvd", End::Fields),
    ("temp|FieldsIndex-doc_ids", End::Fields),
    ("temp|FieldsIndexfile_pointers", End::Fields),
    ("temp|VectorsIndex-doc_ids", End::Fields),
    ("temp|VectorsIndexfile_pointers", End::Fields),
    ("temp|", End::Fields),
    ("stored|value", End::Fields),
    ("input|read", End::Fields),
    ("term|bytes", End::Fields),
    ("term|payload", End::Fields),
    ("similarity|norm", End::Fields),
    ("keywords|tuple 0", End::Fields),
    ("keywords|tuple 1", End::Fields),
    ("keywords|value 1", End::Fields),
    ("stream|reset", End::Fields),
    ("stream|token 1", End::Fields),
    ("stream|end", End::Fields),
    ("stream|close", End::Fields),
    ("open|.fdt", End::Fields),
    ("open|.nvd", End::Fields),
    ("remove|.tmp", End::Fields),
    ("create|.fdt", End::Sorted),
    ("create|.tvd", End::Sorted),
    ("temp|.fdt", End::Sorted),
    ("temp|.fdm", End::Sorted),
    ("temp|.tvd", End::Sorted),
    ("temp|.tvm", End::Sorted),
    ("temp|-doc_ids", End::Sorted),
    ("open|.fdt", End::Sorted),
    ("open|.tvd", End::Sorted),
    ("remove|.fdt", End::Sorted),
    ("remove|.tvd", End::Sorted),
    ("remove|.tmp", End::Sorted),
    ("input|read", End::Sorted),
    ("stored|value", End::Sorted),
    ("similarity|norm", End::Sorted),
    ("term|bytes", End::Sorted),
    ("stream|token 1", End::Sorted),
    ("create|.vec", End::Sorted),
    ("create|.dvd", End::Sorted),
    ("documents|next 1", End::Sorted),
    ("keywords|tuple 1", End::Sorted),
    ("IW|rollback", End::Rollback),
    ("IW|rollback: done finish merges", End::Rollback),
    ("IW|rollback: infos=", End::Rollback),
    ("TP|rollback before checkpoint", End::Rollback),
    ("DW|abort", End::Rollback),
    ("DW|done abort", End::Rollback),
    ("DWPT|now abort", End::Rollback),
    ("DWPT|done abort", End::Rollback),
    ("IFD|refresh", End::Rollback),
    ("remove|", End::Rollback),
    ("IW|init: create=", End::Open),
    ("IW|dir=", End::Open),
    ("IFD|init: load commit", End::Open),
    ("IFD|now checkpoint", End::Open),
    ("open|segments", End::Open),
    ("open|.si", End::Open),
];

/// How a scenario ends.
#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    Close,
    /// As `Close`, the documents holding a field of every kind the indexing
    /// chain writes.
    Fields,
    /// As `Fields`, in an index with an index sort.
    Sorted,
    Rollback,
    /// It panics in the constructor of the writer.
    Open,
}

impl End {
    fn name(self) -> &'static str {
        match self {
            End::Close => "close",
            End::Fields => "fields",
            End::Sorted => "sorted",
            End::Rollback => "rollback",
            End::Open => "open",
        }
    }
}

// ---------------------------------------------------------------------------
// The log
// ---------------------------------------------------------------------------

/// The lines a scenario prints.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<String>>>);

impl Log {
    fn line(&self, line: impl Into<String>) {
        self.0.lock().unwrap().push(line.into());
    }

    fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    /// Runs `action` and logs how it ended.
    fn attempt<T>(&self, name: &str, action: impl FnOnce() -> Result<T>) {
        match thrown(action) {
            None => self.line(format!("{name} completed")),
            Some(e) => self.line(format!("{name} threw {}", describe(&e))),
        }
    }
}

/// What `action` throws, as a returned error or as a panic.
fn thrown<T>(action: impl FnOnce() -> Result<T>) -> Option<LuceneError> {
    match catch_unwind(AssertUnwindSafe(action)) {
        Ok(Ok(_)) => None,
        Ok(Err(e)) => Some(e),
        Err(payload) => Some(panic_to_error(payload.as_ref())),
    }
}

/// The throwable, without the message of the assertions of Lucene and of the
/// `NullPointerException`s of the JVM, whose texts are not Lucene's.
fn describe(error: &LuceneError) -> String {
    if matches!(error.kind(), LuceneErrorKind::AssertionError(text) if text != "fault") {
        return "java.lang.AssertionError".to_string();
    }
    let text = java_throwable(error).to_string();
    if text.starts_with("java.lang.NullPointerException") {
        return "java.lang.NullPointerException".to_string();
    }
    text
}

fn tragedy(writer: &IndexWriter) -> String {
    writer
        .get_tragic_exception()
        .map_or_else(|| "null".to_string(), |e| describe(&e))
}

// ---------------------------------------------------------------------------
// The points
// ---------------------------------------------------------------------------

/// Panics once, at the first call that matches the point.
struct Faults {
    panic: &'static str,
    end: End,
    point: Mutex<Option<&'static str>>,
}

impl Faults {
    fn new(panic: &'static str, end: End) -> Arc<Self> {
        Arc::new(Self {
            panic,
            end,
            point: Mutex::new(None),
        })
    }

    fn all_fields(&self) -> bool {
        matches!(self.end, End::Fields | End::Sorted)
    }

    fn arm(&self, point: &'static str) {
        *self.point.lock().unwrap() = Some(point);
    }

    fn reached(&self) -> bool {
        self.point.lock().unwrap().is_none()
    }

    fn hit(&self, source: &str, text: &str) {
        let matched = {
            let mut point = self.point.lock().unwrap();
            let matched = point
                .and_then(|point| point.split_once('|'))
                .is_some_and(|(s, t)| s == source && text.contains(t));
            if matched {
                *point = None;
            }
            matched
        };
        if matched {
            panic!("{}", self.panic);
        }
    }
}

struct FaultyInfoStream(Arc<Faults>);

impl InfoStream for FaultyInfoStream {
    fn java_class_name(&self) -> &'static str {
        "WriterAfterFailuresOracle$FaultyInfoStream"
    }

    fn message(&self, component: &str, message: &str) {
        self.0.hit(component, message);
    }

    fn is_enabled(&self, component: &str) -> bool {
        COMPONENTS.contains(&component)
    }

    fn close(&self) {}
}

struct FaultyStream {
    attributes: AttributeSource,
    faults: Arc<Faults>,
    next: usize,
}

impl FaultyStream {
    fn new(faults: &Arc<Faults>) -> Self {
        let mut attributes = AttributeSource::new_with_factory(default_token_attribute_factory());
        attributes
            .add_attribute::<PackedTokenAttributeImpl>()
            .unwrap();
        Self {
            attributes,
            faults: Arc::clone(faults),
            next: 0,
        }
    }
}

impl std::fmt::Debug for FaultyStream {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("FaultyStream")
    }
}

impl TokenStream for FaultyStream {
    fn reset(&mut self) -> Result<()> {
        self.faults.hit("stream", "reset");
        self.next = 0;
        Ok(())
    }

    fn increment_token(&mut self) -> Result<bool> {
        self.attributes.clear_attributes();
        self.faults.hit("stream", &format!("token {}", self.next));
        if self.next == 2 {
            return Ok(false);
        }
        let mut term = self
            .attributes
            .get_attribute_mut::<PackedTokenAttributeImpl>()
            .unwrap();
        term.append_string(Some(&format!("t{}", self.next)));
        drop(term);
        self.next += 1;
        Ok(true)
    }

    fn end(&mut self) -> Result<()> {
        self.faults.hit("stream", "end");
        self.attributes.end_attributes();
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.faults.hit("stream", "close");
        Ok(())
    }

    fn attribute_source(&self) -> &AttributeSource {
        &self.attributes
    }

    fn attribute_source_mut(&mut self) -> &mut AttributeSource {
        &mut self.attributes
    }
}

/// The documents of a batch, whose iterator is a point too.
struct Documents {
    documents: Vec<Document>,
    faults: Arc<Faults>,
}

struct DocumentsIter<'a> {
    documents: &'a Documents,
    next: usize,
}

impl DocumentsIterable for Documents {
    fn iterator(&self) -> Box<dyn DocumentsIterator<'_> + '_> {
        Box::new(DocumentsIter {
            documents: self,
            next: 0,
        })
    }
}

impl<'a> DocumentsIterator<'a> for DocumentsIter<'a> {
    fn has_next(&mut self) -> Result<bool> {
        Ok(self.next < self.documents.documents.len())
    }

    fn next(&mut self) -> Result<Option<&'a dyn IndexableFieldIterable>> {
        let documents = self.documents;
        documents
            .faults
            .hit("documents", &format!("next {}", self.next));
        self.next += 1;
        Ok(Some(&documents.documents[self.next - 1]))
    }
}

/// One token whose term and payload are points.
#[derive(Debug)]
struct FaultyTermStream {
    attributes: AttributeSource,
    done: bool,
}

impl FaultyTermStream {
    fn new(faults: &Arc<Faults>) -> Self {
        let mut attributes = AttributeSource::new_with_factory(default_token_attribute_factory());
        attributes.add_attribute_impl_instance(Box::new(FaultyTerm {
            faults: Arc::clone(faults),
            bytes: BytesRef::new(b"term".to_vec()),
        }));
        Self {
            attributes,
            done: false,
        }
    }
}

impl TokenStream for FaultyTermStream {
    fn reset(&mut self) -> Result<()> {
        self.done = false;
        Ok(())
    }

    fn increment_token(&mut self) -> Result<bool> {
        Ok(!std::mem::replace(&mut self.done, true))
    }

    fn end(&mut self) -> Result<()> {
        self.attributes.end_attributes();
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        Ok(())
    }

    fn attribute_source(&self) -> &AttributeSource {
        &self.attributes
    }

    fn attribute_source_mut(&mut self) -> &mut AttributeSource {
        &mut self.attributes
    }
}

struct FaultyTerm {
    faults: Arc<Faults>,
    bytes: BytesRef,
}

impl std::fmt::Debug for FaultyTerm {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("FaultyTerm")
    }
}

impl Attribute for FaultyTerm {}

impl TermToBytesRefAttribute for FaultyTerm {
    fn get_bytes_ref(&self) -> BytesRef {
        self.faults.hit("term", "bytes");
        self.bytes.clone()
    }
}

impl PayloadAttribute for FaultyTerm {
    fn get_payload(&self) -> Option<&BytesRef> {
        self.faults.hit("term", "payload");
        Some(&self.bytes)
    }

    fn set_payload(&mut self, _payload: Option<BytesRef>) {}
}

impl AttributeImpl for FaultyTerm {
    fn as_term_to_bytes_ref_attribute(&self) -> Option<&dyn TermToBytesRefAttribute> {
        Some(self)
    }

    fn as_term_to_bytes_ref_attribute_mut(&mut self) -> Option<&mut dyn TermToBytesRefAttribute> {
        Some(self)
    }

    fn as_payload_attribute(&self) -> Option<&dyn PayloadAttribute> {
        Some(self)
    }

    fn as_payload_attribute_mut(&mut self) -> Option<&mut dyn PayloadAttribute> {
        Some(self)
    }

    fn clear(&mut self) {}

    fn copy_to(&self, _target: &mut dyn AttributeImpl) {}

    fn reflect_with(&self, _reflector: &mut dyn AttributeReflector) {}

    fn clone_box(&self) -> Box<dyn AttributeImpl> {
        Box::new(Self {
            faults: Arc::clone(&self.faults),
            bytes: self.bytes.clone(),
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn attribute_interfaces(&self) -> &'static [TypeId] {
        static IDS: OnceLock<[TypeId; 2]> = OnceLock::new();
        IDS.get_or_init(|| {
            [
                TypeId::of::<dyn TermToBytesRefAttribute>(),
                TypeId::of::<dyn PayloadAttribute>(),
            ]
        })
    }
}

/// A stored field whose value is a point.
struct FaultyStoredField {
    field: StoredField,
    faults: Arc<Faults>,
}

impl std::fmt::Debug for FaultyStoredField {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("FaultyStoredField")
    }
}

impl Display for FaultyStoredField {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("FaultyStoredField")
    }
}

impl IndexableField for FaultyStoredField {
    fn name(&self) -> &str {
        self.field.name()
    }

    fn field_type(&self) -> &dyn IndexableFieldType {
        self.field.field_type()
    }

    fn token_stream(
        &self,
        analyzer: Option<&dyn Analyzer>,
        reuse: &mut Option<Box<dyn TokenStream>>,
    ) -> Result<Box<dyn TokenStream>> {
        self.field.token_stream(analyzer, reuse)
    }

    fn binary_value(&self) -> Option<BytesRef> {
        self.field.binary_value()
    }

    fn string_value(&self) -> Option<String> {
        self.field.string_value()
    }

    fn reader_value(&self) -> Option<SharedReader> {
        self.field.reader_value()
    }

    fn numeric_value(&self) -> Option<NumericValue> {
        self.field.numeric_value()
    }

    fn stored_value(&self) -> Result<Option<StoredValue>> {
        self.faults.hit("stored", "value");
        self.field.stored_value()
    }

    fn invertable_type(&self) -> Option<InvertableType> {
        self.field.invertable_type()
    }
}

struct FaultyDataInput(Arc<Faults>);

impl DataInput for FaultyDataInput {
    fn read_byte(&mut self) -> Result<u8> {
        self.0.hit("input", "read");
        Ok(1)
    }

    fn to_java_string(&self) -> Cow<'_, str> {
        Cow::Borrowed("FaultyDataInput")
    }

    fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
        self.0.hit("input", "read");
        b.expect("a buffer")[offset..offset + len].fill(1);
        Ok(())
    }

    fn skip_bytes(&mut self, _num_bytes: i64) -> Result<()> {
        Ok(())
    }
}

struct FaultySimilarity {
    inner: BM25Similarity,
    faults: Arc<Faults>,
}

impl std::fmt::Debug for FaultySimilarity {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("FaultySimilarity")
    }
}

impl Similarity for FaultySimilarity {
    fn java_class_name(&self) -> &'static str {
        "WriterAfterFailuresOracle$FaultySimilarity"
    }

    fn compute_norm(&self, state: &FieldInvertState) -> Result<i64> {
        self.faults.hit("similarity", "norm");
        compute_default_norm(state, self.discount_overlaps())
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

/// One keyword for each of the two documents of [`FaultyColumns`].
struct FaultyKeywords {
    column: Column,
    dictionary: Vec<BytesRef>,
    faults: Arc<Faults>,
}

impl FaultyKeywords {
    fn new(faults: &Arc<Faults>) -> Self {
        let keyword = FieldType::new();
        keyword.set_stored(true).unwrap();
        keyword.set_tokenized(false).unwrap();
        keyword.set_omit_norms(true).unwrap();
        keyword.set_index_options(IndexOptions::DOCS).unwrap();
        keyword.set_doc_values_type(DocValuesType::SORTED).unwrap();
        keyword.freeze();
        Self {
            column: Column::new("kind", Arc::new(keyword), Density::Dense).unwrap(),
            dictionary: vec![BytesRef::new(b"a".to_vec()), BytesRef::new(b"b".to_vec())],
            faults: Arc::clone(faults),
        }
    }
}

impl ColumnValues for FaultyKeywords {
    fn column(&self) -> &Column {
        &self.column
    }
}

impl DictionaryColumn for FaultyKeywords {
    fn dictionary(&self) -> &[BytesRef] {
        &self.dictionary
    }

    fn tuples(&self) -> Result<Box<dyn OrdinalsTupleCursor + '_>> {
        Ok(Box::new(KeywordTuples {
            faults: Arc::clone(&self.faults),
            doc: -1,
        }))
    }

    fn values(&self) -> Result<Box<dyn OrdinalsCursor + '_>> {
        Ok(Box::new(KeywordValues {
            faults: Arc::clone(&self.faults),
            next: 0,
        }))
    }
}

struct KeywordTuples {
    faults: Arc<Faults>,
    doc: i32,
}

impl OrdinalsTupleCursor for KeywordTuples {
    fn next_doc(&mut self) -> Result<i32> {
        self.doc += 1;
        self.faults.hit("keywords", &format!("tuple {}", self.doc));
        Ok(if self.doc < 2 { self.doc } else { NO_MORE_DOCS })
    }

    fn ord_value(&self) -> i32 {
        self.doc
    }
}

struct KeywordValues {
    faults: Arc<Faults>,
    next: i32,
}

impl OrdinalsCursor for KeywordValues {
    fn size(&self) -> i32 {
        2
    }

    fn next_ord(&mut self) -> Result<i32> {
        self.faults.hit("keywords", &format!("value {}", self.next));
        self.next += 1;
        Ok(self.next - 1)
    }
}

/// Two documents, without a field or with a keyword, whose columns are a point.
struct FaultyColumns {
    keywords: Option<FaultyKeywords>,
    faults: Arc<Faults>,
}

impl FaultyColumns {
    fn new(faults: &Arc<Faults>) -> Self {
        Self {
            keywords: faults.all_fields().then(|| FaultyKeywords::new(faults)),
            faults: Arc::clone(faults),
        }
    }
}

impl ColumnBatch for FaultyColumns {
    fn num_docs(&self) -> i32 {
        2
    }

    fn columns(&self) -> Vec<TypedColumn<'_>> {
        self.faults.hit("columns", "columns");
        self.keywords
            .iter()
            .map(|keywords| TypedColumn::Dictionary(keywords))
            .collect()
    }
}

struct FaultyDirectory {
    inner: Arc<dyn Directory>,
    faults: Arc<Faults>,
}

impl Directory for FaultyDirectory {
    fn list_all(&self) -> Result<Vec<String>> {
        self.inner.list_all()
    }

    fn delete_file(&self, name: &str) -> Result<()> {
        self.faults.hit("remove", name);
        self.inner.delete_file(name)
    }

    fn file_length(&self, name: &str) -> Result<i64> {
        self.inner.file_length(name)
    }

    fn create_output(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        self.faults.hit("create", name);
        self.inner.create_output(name, context)
    }

    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        self.faults.hit("temp", &format!("{prefix} {suffix}"));
        self.inner.create_temp_output(prefix, suffix, context)
    }

    fn sync(&self, names: &[&str]) -> Result<()> {
        self.faults.hit("sync", "files");
        self.inner.sync(names)
    }

    fn sync_metadata(&self) -> Result<()> {
        self.faults.hit("sync", "metadata");
        self.inner.sync_metadata()
    }

    fn rename(&self, source: &str, dest: &str) -> Result<()> {
        self.faults.hit("rename", dest);
        self.inner.rename(source, dest)
    }

    fn open_input(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
        self.faults.hit("open", name);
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

struct FaultyMergePolicy {
    filter: FilterMergePolicy,
    faults: Arc<Faults>,
}

impl Display for FaultyMergePolicy {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "FaultyMergePolicy({})", self.filter.get_delegate())
    }
}

impl MergePolicy for FaultyMergePolicy {
    fn find_merges(
        &self,
        merge_trigger: MergeTrigger,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        self.faults.hit("policy", "findMerges");
        self.filter
            .find_merges(merge_trigger, segment_infos, merge_context)
    }

    fn find_merges_for_readers(
        &self,
        readers: &[Arc<dyn CodecReader>],
    ) -> Result<Option<MergeSpecification>> {
        self.faults.hit("policy", "readers");
        self.filter.find_merges_for_readers(readers)
    }

    fn find_forced_merges(
        &self,
        segment_infos: &SegmentInfos,
        max_num_segments: i32,
        segments_to_merge: &HashMap<String, bool>,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        self.faults.hit("policy", "findForcedMerges");
        self.filter.find_forced_merges(
            segment_infos,
            max_num_segments,
            segments_to_merge,
            merge_context,
        )
    }

    fn find_forced_deletes_merges(
        &self,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        self.filter
            .find_forced_deletes_merges(segment_infos, merge_context)
    }

    fn find_full_flush_merges(
        &self,
        merge_trigger: MergeTrigger,
        segment_infos: &SegmentInfos,
        merge_context: &dyn MergeContext,
    ) -> Result<Option<MergeSpecification>> {
        self.filter
            .find_full_flush_merges(merge_trigger, segment_infos, merge_context)
    }

    fn use_compound_file(
        &self,
        infos: &SegmentInfos,
        merged_info: &SegmentCommitInfo,
        merge_context: &dyn MergeContext,
    ) -> Result<bool> {
        self.faults.hit("policy", "useCompoundFile");
        self.filter
            .use_compound_file(infos, merged_info, merge_context)
    }

    fn get_no_cfs_ratio(&self) -> f64 {
        self.filter.get_no_cfs_ratio()
    }

    fn get_max_cfs_segment_size(&self) -> i64 {
        self.filter.get_max_cfs_segment_size()
    }

    fn get_max_cfs_segment_size_mb(&self) -> f64 {
        self.filter.get_max_cfs_segment_size_mb()
    }

    fn set_no_cfs_ratio(&self, no_cfs_ratio: f64) -> Result<()> {
        self.filter.set_no_cfs_ratio(no_cfs_ratio)
    }

    fn set_max_cfs_segment_size_mb(&self, v: f64) -> Result<()> {
        self.filter.set_max_cfs_segment_size_mb(v)
    }

    fn size(&self, info: &SegmentCommitInfo, merge_context: &dyn MergeContext) -> Result<i64> {
        self.filter.size(info, merge_context)
    }

    fn keep_fully_deleted_segment(
        &self,
        reader_supplier: &mut CodecReaderSupplier<'_>,
    ) -> Result<bool> {
        self.faults.hit("policy", "keepFullyDeletedSegment");
        self.filter.keep_fully_deleted_segment(reader_supplier)
    }

    fn num_deletes_to_merge_default(&self, info: &SegmentCommitInfo, del_count: i32) -> i32 {
        self.filter.num_deletes_to_merge_default(info, del_count)
    }

    fn num_deletes_to_merge_with_reader(
        &self,
        info: &SegmentCommitInfo,
        del_count: i32,
        reader_supplier: &mut dyn FnMut() -> Result<Arc<dyn CodecReader>>,
    ) -> Result<i32> {
        self.faults.hit("policy", "numDeletesToMerge");
        self.filter
            .num_deletes_to_merge_with_reader(info, del_count, reader_supplier)
    }

    fn max_full_flush_merge_size(&self) -> i64 {
        self.filter.max_full_flush_merge_size()
    }
}

/// The leaf sorter and the warmer of merged segments.
struct FaultyHooks(Arc<Faults>);

impl std::fmt::Debug for FaultyHooks {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("FaultyHooks")
    }
}

impl Display for FaultyHooks {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("FaultyHooks")
    }
}

impl LeafComparator for FaultyHooks {
    fn compare(&self, _a: &dyn LeafReader, _b: &dyn LeafReader) -> Ordering {
        self.0.hit("sorter", "compare");
        Ordering::Equal
    }
}

impl MergedSegmentWarmer for FaultyHooks {
    fn warm(&self, _reader: &Arc<dyn LeafReader>) -> Result<()> {
        self.0.hit("warmer", "warm");
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Documents and configuration
// ---------------------------------------------------------------------------

fn id(id: i32) -> Term {
    Term::from_text("id", &id.to_string())
}

fn document(faults: &Arc<Faults>, id: i32) -> Document {
    let stream: Arc<AtomicRefCell<dyn TokenStream>> =
        Arc::new(AtomicRefCell::new(FaultyStream::new(faults)));
    let mut document = Document::new();
    document.add(StringField::new("id", id.to_string(), Store::YES).unwrap());
    document.add(TextField::new_with_token_stream("text", stream).unwrap());
    document.add(NumericDocValuesField::new("price", i64::from(id)));
    if faults.all_fields() {
        document.add(NumericDocValuesField::new("order", -i64::from(id)));
        document.add(FaultyStoredField {
            field: StoredField::new_string("value", "value".to_string()).unwrap(),
            faults: Arc::clone(faults),
        });
        let input = Box::new(FaultyDataInput(Arc::clone(faults)));
        document.add(StoredField::new_stored_input("input", Some(input), 3).unwrap());
        let stream: Arc<AtomicRefCell<dyn TokenStream>> =
            Arc::new(AtomicRefCell::new(FaultyTermStream::new(faults)));
        document.add(Field::new_with_token_stream("vectors", stream, vectors()).unwrap());
        document.add(LongPoint::new("point", &[i64::from(id)]).unwrap());
        document.add(KnnFloatVectorField::with_euclidean("vector", vec![id as f32, 1.0]).unwrap());
    }
    document
}

/// A field with positions, payloads and term vectors of both.
fn vectors() -> FieldType {
    let vectors = FieldType::new();
    vectors.set_tokenized(true).unwrap();
    vectors
        .set_index_options(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS)
        .unwrap();
    vectors.set_store_term_vectors(true).unwrap();
    vectors.set_store_term_vector_positions(true).unwrap();
    vectors.set_store_term_vector_payloads(true).unwrap();
    vectors.freeze();
    vectors
}

fn config(faults: &Arc<Faults>) -> IndexWriterConfig {
    let policy = LogMergePolicy::by_doc_count();
    policy.set_merge_factor(3).unwrap();
    policy.set_no_cfs_ratio(1.0).unwrap();
    let config = IndexWriterConfig::new();
    config
        .set_info_stream(Arc::new(FaultyInfoStream(Arc::clone(faults))))
        .unwrap();
    config
        .set_merge_policy(Some(Arc::new(FaultyMergePolicy {
            filter: FilterMergePolicy::new(Arc::new(policy)),
            faults: Arc::clone(faults),
        })))
        .unwrap();
    config
        .set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))
        .unwrap();
    config.set_leaf_sorter(Some(Arc::new(FaultyHooks(Arc::clone(faults)))));
    config
        .set_merged_segment_warmer(Some(Arc::new(FaultyHooks(Arc::clone(faults)))))
        .unwrap();
    if faults.all_fields() {
        config
            .set_similarity(Some(Arc::new(FaultySimilarity {
                inner: BM25Similarity::new(),
                faults: Arc::clone(faults),
            })))
            .unwrap();
    }
    if faults.end == End::Sorted {
        config.set_parent_field(Some("parent".to_string()));
        let order = SortField::new(Some("order".to_string()), SortFieldType::Long).unwrap();
        config
            .set_index_sort(Sort::new_fields(vec![order]).unwrap())
            .unwrap();
    }
    config
}

/// The index `addIndexes` adds: one segment of two documents.
fn other() -> Arc<dyn Directory> {
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let config = IndexWriterConfig::new();
    config
        .set_merge_policy(Some(NoMergePolicy::instance()))
        .unwrap();
    config
        .set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))
        .unwrap();
    let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
    let faults = Faults::new("", End::Close);
    for id in [40, 41] {
        writer.add_document(&document(&faults, id)).unwrap();
    }
    writer.close().unwrap();
    dir
}

/// Runs `body` on `reader`, then closes it, as a try-with-resources does.
fn with_reader<T>(
    reader: Arc<dyn DirectoryReader>,
    body: impl FnOnce(&Arc<dyn DirectoryReader>) -> Result<T>,
) -> Result<T> {
    IOUtils::try_with_resource(
        &mut (),
        |()| body(&reader),
        |()| IndexReader::close(reader.as_ref()),
    )
}

fn reopen(writer: &Arc<IndexWriter>) -> Result<()> {
    with_reader(directory_reader::open_with_writer(writer.as_ref())?, |_| {
        Ok(())
    })
}

fn add_readers(writer: &IndexWriter, other: &Arc<dyn Directory>) -> Result<i64> {
    with_reader(directory_reader::open(Arc::clone(other))?, |reader| {
        let leaves: Vec<Arc<dyn CodecReader>> = Arc::clone(reader)
            .leaves()?
            .iter()
            .map(|leaf| {
                leaf.leaf_reader()
                    .as_codec_reader()
                    .expect("a SegmentReader")
            })
            .collect();
        writer.add_indexes_codec_readers(&leaves)
    })
}

// ---------------------------------------------------------------------------
// The scenario
// ---------------------------------------------------------------------------

fn scenario(log: &Log, point: &'static str, end: End, panic: &'static str) {
    let other = other();
    let faults = Faults::new(panic, end);
    let memory: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let dir: Arc<dyn Directory> = Arc::new(FaultyDirectory {
        inner: Arc::clone(&memory),
        faults: Arc::clone(&faults),
    });
    let writer = IndexWriter::new_with_test_points(Arc::clone(&dir), config(&faults)).unwrap();
    for id in 0..4 {
        writer.add_document(&document(&faults, id)).unwrap();
        if id % 2 == 1 {
            writer.commit().unwrap();
        }
    }

    let add = |id: i32| {
        log.attempt("add", || writer.add_document(&document(&faults, id)));
    };
    faults.arm(point);
    add(10);
    log.attempt("batch", || {
        writer.add_documents(&Documents {
            documents: (11..14).map(|id| document(&faults, id)).collect(),
            faults: Arc::clone(&faults),
        })
    });
    log.attempt("columns", || writer.add_batch(&FaultyColumns::new(&faults)));
    log.attempt("update", || {
        writer.update_document(id(10), &document(&faults, 10))
    });
    log.attempt("delete", || {
        writer.delete_documents_by_terms(vec![id(1), id(11)])
    });
    log.attempt("deleteQuery", || {
        writer.delete_documents_by_queries(vec![Arc::new(TermQuery::new(id(12)))])
    });
    log.attempt("updateValue", || {
        writer.update_numeric_doc_value(id(2), "price", 20)
    });
    log.attempt("flush", || writer.flush());
    log.attempt("updateValue", || {
        writer.update_numeric_doc_value(id(13), "price", 130)
    });
    add(15);
    log.attempt("flush", || writer.flush());
    log.attempt("delete", || writer.delete_documents_by_terms(vec![id(15)]));
    log.attempt("reader", || reopen(&writer));
    add(16);
    log.attempt("reader", || reopen(&writer));
    log.attempt("commit", || writer.commit());
    if end != End::Rollback {
        add(20);
        log.attempt("flushNextBuffer", || writer.flush_next_buffer());
        log.attempt("forceMerge", || writer.force_merge(1));
        log.attempt("addIndexes", || {
            writer.add_indexes_dirs(&[Arc::clone(&other)])
        });
        log.attempt("addReaders", || add_readers(&writer, &other));
        add(21);
        log.attempt("prepareCommit", || writer.prepare_commit());
        log.attempt("commit", || writer.commit());
        add(22);
        log.attempt("deleteAll", || writer.delete_all());
        log.attempt("deleteUnusedFiles", || writer.delete_unused_files());
    }
    add(30);
    log.attempt("update", || {
        writer.update_document(id(0), &document(&faults, 31))
    });
    log.line(format!(
        "open {}, tragedy {}",
        writer.is_open(),
        tragedy(&writer)
    ));
    match end {
        End::Rollback => log.attempt("rollback", || writer.rollback()),
        End::Close | End::Fields | End::Sorted | End::Open => {
            log.attempt("close", || writer.close())
        }
    }
    log.line(format!(
        "reached {}, open {}, tragedy {}",
        faults.reached(),
        writer.is_open(),
        tragedy(&writer)
    ));
    left(log, dir.as_ref(), &memory);
}

/// The constructor of the writer panics; another writer is then opened.
fn opening(log: &Log, point: &'static str, panic: &'static str) {
    let faults = Faults::new(panic, End::Open);
    let memory: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let dir: Arc<dyn Directory> = Arc::new(FaultyDirectory {
        inner: Arc::clone(&memory),
        faults: Arc::clone(&faults),
    });
    let open = || IndexWriter::new_with_test_points(Arc::clone(&dir), config(&faults));
    let writer = open().unwrap();
    writer.add_document(&document(&faults, 0)).unwrap();
    writer.close().unwrap();
    faults.arm(point);
    log.attempt("open", || open()?.close());
    log.line(format!("reached {}", faults.reached()));
    left(log, dir.as_ref(), &memory);
    log.attempt("reopen", || {
        let writer = open()?;
        writer.add_document(&document(&faults, 1))?;
        writer.close()
    });
    left(log, dir.as_ref(), &memory);
}

/// What is left of the directory.
fn left(log: &Log, dir: &dyn Directory, memory: &Arc<dyn Directory>) {
    let lock = match dir.obtain_lock(WRITE_LOCK_NAME) {
        Ok(lock) => {
            lock.close().unwrap();
            "free"
        }
        Err(_) => "held",
    };
    log.line(format!("write lock {lock}"));
    log.line(format!("files {}", memory.list_all().unwrap().join(" ")));
    log.attempt("count", || {
        with_reader(directory_reader::open(Arc::clone(memory))?, |reader| {
            log.line(format!(
                "docs {} of {}",
                reader.num_docs(),
                reader.max_doc()
            ));
            Ok(())
        })
    });
    if lock == "held" {
        // `CheckIndex` takes the lock too.
        return;
    }
    log.attempt("check", || {
        IOUtils::try_with_resource(
            &mut CheckIndex::new(Arc::clone(memory))?,
            |check| {
                log.line(format!("clean {}", check.check_index()?.clean));
                Ok(())
            },
            CheckIndex::close,
        )
    });
}

/// The lines of one scenario, run on a thread of its own and waited for at
/// most 20 seconds.
fn run(point: &'static str, end: End, error: bool) -> Vec<String> {
    let (kind, panic) = if error {
        ("error", "fault")
    } else {
        ("exception", "java.lang.RuntimeException: fault")
    };
    let log = Log::default();
    log.line(format!("scenario {point} {kind} {}", end.name()));
    let (done, finished) = mpsc::channel();
    let thread_log = log.clone();
    std::thread::spawn(move || {
        let failed = thrown(|| {
            match end {
                End::Open => opening(&thread_log, point, panic),
                End::Close | End::Fields | End::Sorted | End::Rollback => {
                    scenario(&thread_log, point, end, panic)
                }
            }
            Ok(())
        });
        if let Some(e) = failed {
            thread_log.line(format!("scenario threw {}", java_throwable(&e)));
        }
        let _ = done.send(());
    });
    if finished.recv_timeout(Duration::from_secs(20)).is_err() {
        log.line("hangs");
    }
    log.lines()
}

/// The lines the oracle prints, its assertions enabled when this test's are.
fn oracle() -> Vec<String> {
    let mut command = Command::new("java");
    if cfg!(debug_assertions) {
        command.arg("-ea");
    }
    let output = jvm_fixture::launch(
        command
            .arg("-cp")
            .arg(jvm_fixture::jar(jvm_fixture::LUCENE_10_6_1, "lucene-core"))
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/sprint25-oracle/WriterAfterFailuresOracle.java"),
            )
            .args(POINTS.iter().flat_map(|(point, end)| [*point, end.name()])),
    )
    .output()
    .expect("a JDK 25 is required to run the oracle");
    assert!(
        output.status.success(),
        "WriterAfterFailuresOracle failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("UTF-8")
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn the_writer_goes_on_as_lucene_after_a_callback_panicked() {
    let java = oracle();
    let java: Vec<&[String]> = java
        .chunk_by(|_, line| !line.starts_with("scenario "))
        .collect();
    assert_eq!(java.len(), 2 * POINTS.len());
    let scenarios = POINTS
        .iter()
        .flat_map(|&(point, end)| [(point, end, false), (point, end, true)]);
    let mut differences = Vec::new();
    for ((point, end, error), java) in scenarios.zip(java) {
        // Every point is one Lucene reaches, or the scenario shows nothing.
        assert!(
            java.iter().any(|line| line.starts_with("reached true"))
                || (point == HANGS && java.iter().any(|line| line == "hangs")),
            "Lucene does not reach {point}"
        );
        let rust = run(point, end, error);
        if rust != java {
            differences.push(format!(
                "Rucene:\n{}\nLucene:\n{}\n",
                rust.join("\n"),
                java.join("\n")
            ));
        }
    }
    assert!(
        differences.is_empty(),
        "{} of {} scenarios differ\n{}",
        differences.len(),
        2 * POINTS.len(),
        differences.join("\n")
    );
}

/// A leaf sorter that adds a listener to both readers, then panics.
#[derive(Default)]
struct PanickingSorter(Arc<std::sync::atomic::AtomicUsize>);

impl std::fmt::Debug for PanickingSorter {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("PanickingSorter")
    }
}

impl Display for PanickingSorter {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("PanickingSorter")
    }
}

impl ClosedListener for PanickingSorter {
    fn on_close(&self, _key: CacheKey) -> Result<()> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

impl LeafComparator for PanickingSorter {
    fn compare(&self, a: &dyn LeafReader, b: &dyn LeafReader) -> Ordering {
        for reader in [a, b] {
            reader
                .get_reader_cache_helper()
                .expect("a segment reader has a cache helper")
                .add_closed_listener(Arc::new(Self(Arc::clone(&self.0))));
        }
        panic!("java.lang.RuntimeException: compare")
    }
}

/// `StandardDirectoryReader.open(Directory, ...)` closes the segment readers
/// when the constructor of the directory reader throws anything
/// (`StandardDirectoryReader.java:98-106`).
#[test]
fn a_panicking_leaf_sorter_leaves_no_segment_reader_open() {
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let config = IndexWriterConfig::new();
    config
        .set_merge_policy(Some(NoMergePolicy::instance()))
        .unwrap();
    let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
    for _ in 0..2 {
        writer.add_document(&Document::new()).unwrap();
        writer.commit().unwrap();
    }
    writer.close().unwrap();

    let sorter = PanickingSorter::default();
    let closed = Arc::clone(&sorter.0);
    let error = thrown(|| {
        directory_reader::open_with_leaf_sorter(Arc::clone(&dir), Some(Arc::new(sorter)))
    })
    .expect("the sorter panics");
    assert_eq!(
        java_throwable(&error).to_string(),
        "java.lang.RuntimeException: compare"
    );
    assert_eq!(closed.load(std::sync::atomic::Ordering::SeqCst), 2);
}
