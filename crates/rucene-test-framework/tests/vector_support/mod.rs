//! The anonymous subclasses the vector ports declare, as types that take
//! their overrides as closures: a `FilterDirectory`, a `FilterIndexInput`, a
//! `FilterIndexOutput`, and a flat vectors format whose writer observes
//! `mergeOneFlatVectorFieldForMergeScorer`. Shared by the test targets that
//! port the merge tests of the vector formats.

#![allow(dead_code)]

use std::collections::HashSet;
use std::sync::Arc;

use rucene::codecs::hnsw::flat_vectors::{
    FlatFieldVectorWriter, FlatVectorsFormat, FlatVectorsReader, FlatVectorsScorer,
    FlatVectorsWriter, MergeScorerData,
};
use rucene::codecs::knn_vectors::{
    FieldVectorWriter, IORunnable, KnnVectorsFormat, KnnVectorsReader, KnnVectorsWriter,
    SorterDocMap,
};
use rucene::codecs::postings::MergeState;
use rucene::codecs::state::{OwnedSegmentWriteState, SegmentReadState};
use rucene::error::Result;
use rucene::index::field_infos::FieldInfo;
use rucene::store::{
    DataInput, DataOutput, Directory, IOContext, IndexInput, IndexOutput, Lock, RandomAccessInput,
};

/// `openInput(name, context)` over the wrapped directory.
type OpenInput =
    Box<dyn Fn(&dyn Directory, &str, &dyn IOContext) -> Result<Box<dyn IndexInput>> + Send + Sync>;
/// `createOutput(name, context)` over the wrapped directory.
type CreateOutput =
    Box<dyn Fn(&dyn Directory, &str, &dyn IOContext) -> Result<Box<dyn IndexOutput>> + Send + Sync>;
/// `createTempOutput(prefix, suffix, context)` over the wrapped directory.
type CreateTempOutput = Box<
    dyn Fn(&dyn Directory, &str, &str, &dyn IOContext) -> Result<Box<dyn IndexOutput>>
        + Send
        + Sync,
>;

/// `new FilterDirectory(in) { ... }` overriding the methods it is given.
pub struct HookDirectory {
    r#in: Arc<dyn Directory>,
    open_input: Option<OpenInput>,
    create_output: Option<CreateOutput>,
    create_temp_output: Option<CreateTempOutput>,
}

impl HookDirectory {
    /// `new FilterDirectory(in) {}`.
    pub fn new(r#in: Arc<dyn Directory>) -> Self {
        HookDirectory {
            r#in,
            open_input: None,
            create_output: None,
            create_temp_output: None,
        }
    }

    /// Overrides `openInput`.
    pub fn on_open_input(
        mut self,
        body: impl Fn(&dyn Directory, &str, &dyn IOContext) -> Result<Box<dyn IndexInput>>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        self.open_input = Some(Box::new(body));
        self
    }

    /// Overrides `createOutput`.
    pub fn on_create_output(
        mut self,
        body: impl Fn(&dyn Directory, &str, &dyn IOContext) -> Result<Box<dyn IndexOutput>>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        self.create_output = Some(Box::new(body));
        self
    }

    /// Overrides `createTempOutput`.
    pub fn on_create_temp_output(
        mut self,
        body: impl Fn(&dyn Directory, &str, &str, &dyn IOContext) -> Result<Box<dyn IndexOutput>>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        self.create_temp_output = Some(Box::new(body));
        self
    }
}

impl Directory for HookDirectory {
    fn list_all(&self) -> Result<Vec<String>> {
        self.r#in.list_all()
    }

    fn delete_file(&self, name: &str) -> Result<()> {
        self.r#in.delete_file(name)
    }

    fn file_length(&self, name: &str) -> Result<i64> {
        self.r#in.file_length(name)
    }

    fn create_output(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        match &self.create_output {
            Some(hook) => hook(&*self.r#in, name, context),
            None => self.r#in.create_output(name, context),
        }
    }

    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        match &self.create_temp_output {
            Some(hook) => hook(&*self.r#in, prefix, suffix, context),
            None => self.r#in.create_temp_output(prefix, suffix, context),
        }
    }

    fn sync(&self, names: &[&str]) -> Result<()> {
        self.r#in.sync(names)
    }

    fn sync_metadata(&self) -> Result<()> {
        self.r#in.sync_metadata()
    }

    fn rename(&self, source: &str, dest: &str) -> Result<()> {
        self.r#in.rename(source, dest)
    }

    fn open_input(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
        match &self.open_input {
            Some(hook) => hook(&*self.r#in, name, context),
            None => self.r#in.open_input(name, context),
        }
    }

    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
        self.r#in.obtain_lock(name)
    }

    fn close(&self) -> Result<()> {
        self.r#in.close()
    }

    fn get_pending_deletions(&self) -> Result<HashSet<String>> {
        self.r#in.get_pending_deletions()
    }

    fn ensure_open(&self) -> Result<()> {
        self.r#in.ensure_open()
    }

    fn directory_to_string(&self) -> String {
        format!("({})", self.r#in.directory_to_string())
    }

    fn as_filter_directory(&self) -> Option<&dyn Directory> {
        Some(&*self.r#in)
    }
}

/// What an [`ObservedInput`] reports, for itself and for everything cloned or
/// sliced off it.
pub trait InputObserver: Send + Sync {
    /// `len` bytes were read.
    fn read(&self, _len: usize) {}
    /// `updateIOContext(context)` was called.
    fn io_context_updated(&self, _context: &dyn IOContext) {}
    /// A clone of the input was taken.
    fn cloned(&self) {}
    /// A slice of the input was taken.
    fn sliced(&self) {}
    /// The observer of the slice `slice(description, offset, length, context)`
    /// returns; `None` for this one.
    fn of_slice(&self, _context: &dyn IOContext) -> Option<Arc<dyn InputObserver>> {
        None
    }
    /// The input, a clone or a slice of it was closed.
    fn closed(&self) {}
    /// `isEfficientFor(context)`, which `in` answers by default.
    fn is_efficient_for(&self, r#in: &dyn IndexInput, context: &dyn IOContext) -> bool {
        r#in.is_efficient_for(context)
    }
}

/// A `FilterIndexInput` that reports to its [`InputObserver`].
///
/// Like Java's `FilterIndexInput`, it is no `MemorySegmentAccessInput`, so its
/// readers go through `readBytes`, where the observer sees them.
pub struct ObservedInput {
    r#in: Box<dyn IndexInput>,
    observer: Arc<dyn InputObserver>,
}

impl ObservedInput {
    /// `new FilterIndexInput(in.toString(), in) { ... }`.
    pub fn new(r#in: Box<dyn IndexInput>, observer: Arc<dyn InputObserver>) -> Self {
        ObservedInput { r#in, observer }
    }

    fn derived(&self, r#in: Box<dyn IndexInput>) -> Box<dyn IndexInput> {
        Box::new(ObservedInput {
            r#in,
            observer: Arc::clone(&self.observer),
        })
    }
}

impl DataInput for ObservedInput {
    fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
        self.r#in.to_java_string()
    }

    fn read_byte(&mut self) -> Result<u8> {
        self.observer.read(1);
        self.r#in.read_byte()
    }

    fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
        self.observer.read(len);
        self.r#in.read_bytes(b, offset, len)
    }

    fn read_bytes_out_of_range(&mut self, b: &mut [u8], offset: i32, len: i32) -> Result<()> {
        self.r#in.read_bytes_out_of_range(b, offset, len)
    }

    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
        self.r#in.skip_bytes(num_bytes)
    }
}

impl IndexInput for ObservedInput {
    fn close(&mut self) -> Result<()> {
        self.observer.closed();
        self.r#in.close()
    }

    fn file_pointer(&self) -> Result<i64> {
        self.r#in.file_pointer()
    }

    fn length(&self) -> i64 {
        self.r#in.length()
    }

    fn seek(&mut self, pos: i64) -> Result<()> {
        self.r#in.seek(pos)
    }

    fn slice(&self, description: &str, offset: i64, length: i64) -> Result<Box<dyn IndexInput>> {
        self.observer.sliced();
        Ok(self.derived(self.r#in.slice(description, offset, length)?))
    }

    fn slice_with_context(
        &self,
        description: &str,
        offset: i64,
        length: i64,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexInput>> {
        self.observer.sliced();
        Ok(Box::new(ObservedInput {
            r#in: self
                .r#in
                .slice_with_context(description, offset, length, context)?,
            observer: self
                .observer
                .of_slice(context)
                .unwrap_or_else(|| Arc::clone(&self.observer)),
        }))
    }

    fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
        self.observer.cloned();
        Ok(self.derived(self.r#in.clone_input()?))
    }

    fn resource_description(&self) -> &str {
        self.r#in.resource_description()
    }

    fn prefetch(&self, offset: i64, length: i64) -> Result<()> {
        self.r#in.prefetch(offset, length)
    }

    fn update_io_context(&self, context: &dyn IOContext) -> Result<()> {
        self.observer.io_context_updated(context);
        self.r#in.update_io_context(context)
    }

    fn is_efficient_for(&self, context: &dyn IOContext) -> bool {
        self.observer.is_efficient_for(&*self.r#in, context)
    }

    fn is_loaded(&self) -> Option<bool> {
        self.r#in.is_loaded()
    }

    fn random_access_slice(&self, offset: i64, length: i64) -> Result<Box<dyn RandomAccessInput>> {
        self.r#in.random_access_slice(offset, length)
    }

    fn as_filter_index_input(&self) -> Option<(std::any::TypeId, &dyn IndexInput)> {
        Some((std::any::TypeId::of::<Self>(), &*self.r#in))
    }
}

/// A `FilterIndexOutput` that calls `before_write` before every write and
/// fails with what it returns.
pub struct GuardedOutput {
    pub out: Box<dyn IndexOutput>,
    pub before_write: Box<dyn Fn() -> Result<()> + Send + Sync>,
}

impl DataOutput for GuardedOutput {
    fn to_java_string(&self) -> String {
        self.out.to_java_string()
    }

    fn write_byte(&mut self, b: u8) -> Result<()> {
        (self.before_write)()?;
        self.out.write_byte(b)
    }

    fn write_bytes(&mut self, b: &[u8], offset: usize, len: usize) -> Result<()> {
        (self.before_write)()?;
        self.out.write_bytes(b, offset, len)
    }
}

impl IndexOutput for GuardedOutput {
    fn close(&mut self) -> Result<()> {
        self.out.close()
    }

    fn file_pointer(&self) -> i64 {
        self.out.file_pointer()
    }

    fn checksum(&self) -> Result<i64> {
        self.out.checksum()
    }

    fn resource_description(&self) -> &str {
        self.out.resource_description()
    }

    fn name(&self) -> &str {
        self.out.name()
    }

    fn as_filter_index_output(&self) -> Option<&dyn IndexOutput> {
        Some(&*self.out)
    }
}

/// The body of an overridden `mergeOneFlatVectorFieldForMergeScorer`: the
/// wrapped writer (`super`), the field, the merge state and the predicate.
pub type MergeForScorer = Arc<
    dyn Fn(
            &mut dyn FlatVectorsWriter,
            &FieldInfo,
            &MergeState,
            &dyn Fn(i32) -> bool,
        ) -> Result<Option<Box<dyn MergeScorerData>>>
        + Send
        + Sync,
>;

/// The body of an overridden `fieldsReader`: wraps the format's own reader.
pub type WrapReader =
    Arc<dyn Fn(Box<dyn FlatVectorsReader>) -> Box<dyn FlatVectorsReader> + Send + Sync>;

/// A flat format whose writer overrides
/// `mergeOneFlatVectorFieldForMergeScorer` with `merge`, and whose reader is
/// passed through `wrap_reader`.
#[derive(Clone)]
pub struct HookFlatFormat {
    pub r#in: Arc<dyn FlatVectorsFormat>,
    pub merge: MergeForScorer,
    pub wrap_reader: Option<WrapReader>,
}

impl std::fmt::Debug for HookFlatFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HookFlatFormat({:?})", self.r#in)
    }
}

impl KnnVectorsFormat for HookFlatFormat {
    fn name(&self) -> &str {
        self.r#in.name()
    }

    fn fields_writer(&self, state: &OwnedSegmentWriteState) -> Result<Box<dyn KnnVectorsWriter>> {
        Ok(Box::new(HookFlatWriter {
            r#in: self.r#in.fields_writer_flat(state)?,
            merge: Arc::clone(&self.merge),
        }))
    }

    fn fields_reader<'a>(&self, state: &SegmentReadState<'a>) -> Result<Box<dyn KnnVectorsReader>> {
        self.r#in.fields_reader(state)
    }

    fn get_max_dimensions(&self, field_name: &str) -> i32 {
        self.r#in.get_max_dimensions(field_name)
    }
}

impl FlatVectorsFormat for HookFlatFormat {
    fn fields_writer_flat(
        &self,
        state: &OwnedSegmentWriteState,
    ) -> Result<Box<dyn FlatVectorsWriter>> {
        Ok(Box::new(HookFlatWriter {
            r#in: self.r#in.fields_writer_flat(state)?,
            merge: Arc::clone(&self.merge),
        }))
    }

    fn fields_reader_flat(
        &self,
        state: &SegmentReadState<'_>,
    ) -> Result<Box<dyn FlatVectorsReader>> {
        let reader = self.r#in.fields_reader_flat(state)?;
        Ok(match &self.wrap_reader {
            Some(wrap) => wrap(reader),
            None => reader,
        })
    }
}

/// The writer of a [`HookFlatFormat`].
struct HookFlatWriter {
    r#in: Box<dyn FlatVectorsWriter>,
    merge: MergeForScorer,
}

impl std::fmt::Debug for HookFlatWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HookFlatWriter({:?})", self.r#in)
    }
}

impl KnnVectorsWriter for HookFlatWriter {
    fn add_field(&mut self, field_info: &FieldInfo) -> Result<FieldVectorWriter> {
        KnnVectorsWriter::add_field(&mut *self.r#in, field_info)
    }

    fn flush(&mut self, max_doc: i32, sort_map: Option<&SorterDocMap>) -> Result<()> {
        self.r#in.flush(max_doc, sort_map)
    }

    fn finish(&mut self) -> Result<()> {
        self.r#in.finish()
    }

    fn merge_one_field<'m>(
        &mut self,
        field_info: &FieldInfo,
        merge_state: &'m MergeState,
    ) -> Result<Option<Box<dyn IORunnable + 'm>>> {
        self.r#in.merge_one_field(field_info, merge_state)
    }

    fn close(&mut self) -> Result<()> {
        self.r#in.close()
    }

    fn ram_bytes_used(&self) -> i64 {
        self.r#in.ram_bytes_used()
    }
}

impl FlatVectorsWriter for HookFlatWriter {
    fn add_field(&mut self, field_info: &FieldInfo) -> Result<FlatFieldVectorWriter> {
        FlatVectorsWriter::add_field(&mut *self.r#in, field_info)
    }

    fn get_flat_vector_scorer(&self) -> &dyn FlatVectorsScorer {
        self.r#in.get_flat_vector_scorer()
    }

    fn merge_one_flat_vector_field(
        &mut self,
        field_info: &FieldInfo,
        merge_state: &MergeState,
    ) -> Result<()> {
        self.r#in
            .merge_one_flat_vector_field(field_info, merge_state)
    }

    fn merge_one_flat_vector_field_for_merge_scorer(
        &mut self,
        field_info: &FieldInfo,
        merge_state: &MergeState,
        needs_merge_scorer: &dyn Fn(i32) -> bool,
    ) -> Result<Option<Box<dyn MergeScorerData>>> {
        (self.merge)(&mut *self.r#in, field_info, merge_state, needs_merge_scorer)
    }
}

/// An HNSW format backed by a caller-supplied flat format, which reads with
/// `read` and reuses its name, so that segments reopen through SPI with the
/// shipped format.
#[derive(Debug)]
pub struct HnswOverFlatFormat {
    pub flat: HookFlatFormat,
    pub read: Box<dyn KnnVectorsFormat>,
    pub max_conn: i32,
    pub beam_width: i32,
    pub tiny_segments_threshold: i32,
}

impl KnnVectorsFormat for HnswOverFlatFormat {
    fn name(&self) -> &str {
        self.read.name()
    }

    fn fields_writer(&self, state: &OwnedSegmentWriteState) -> Result<Box<dyn KnnVectorsWriter>> {
        use rucene::codecs::lucene99::hnsw_vectors_format::{
            Lucene99HnswVectorsWriter, VERSION_CURRENT,
        };
        Ok(Box::new(Lucene99HnswVectorsWriter::with_flat_format(
            state,
            self.max_conn,
            self.beam_width,
            1,
            None,
            self.tiny_segments_threshold,
            VERSION_CURRENT,
            Box::new(self.flat.clone()),
            self.flat.fields_writer_flat(state)?,
        )?))
    }

    fn fields_reader<'a>(&self, state: &SegmentReadState<'a>) -> Result<Box<dyn KnnVectorsReader>> {
        self.read.fields_reader(state)
    }

    fn get_max_dimensions(&self, _field_name: &str) -> i32 {
        1024
    }
}
