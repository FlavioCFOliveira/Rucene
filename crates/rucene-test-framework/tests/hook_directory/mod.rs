//! The anonymous `FilterDirectory` and `FilterIndexInput` subclasses that
//! `TestLucene90CompoundFormat`, `TestStoredFieldsMergeReadAdvice` and
//! `TestVectorAccessHints` declare: directories that record the context of
//! every open, or fail one, and whose inputs answer
//! [`IndexInput::is_efficient_for`] like a memory-mapped input advised by
//! `MMapDirectory.ADVISE_BY_CONTEXT`.
//!
//! A test implements the overridden methods on [`DirectoryHooks`] and
//! [`InputHooks`]; every other method forwards to `in`, as the Java base
//! classes do.

#![allow(dead_code)]

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rucene::error::{LuceneError, Result};
use rucene::store::mmap::MMapDirectory;
use rucene::store::{
    BufferedChecksumIndexInput, DataInput, Directory, FileOpenHint, IOContext, IndexInput,
    IndexOutput, Lock, ReadAdvice, READONCE_IO_CONTEXT,
};

/// The methods of `FilterDirectory` a test overrides.
pub trait DirectoryHooks: Send + Sync {
    /// `openInput(name, context)`.
    fn open_input(
        &self,
        r#in: &dyn Directory,
        name: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexInput>> {
        r#in.open_input(name, context)
    }

    /// `createOutput(name, context)`.
    fn create_output(
        &self,
        r#in: &dyn Directory,
        name: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        r#in.create_output(name, context)
    }

    /// `createTempOutput(prefix, suffix, context)`.
    fn create_temp_output(
        &self,
        r#in: &dyn Directory,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        r#in.create_temp_output(prefix, suffix, context)
    }
}

/// An anonymous `FilterDirectory` over `in`. Closing it leaves `in` open: the
/// test closes the directory it created.
pub struct HookDirectory<H> {
    r#in: Arc<dyn Directory>,
    hooks: Arc<H>,
}

impl<H: DirectoryHooks> HookDirectory<H> {
    pub fn new(r#in: Arc<dyn Directory>, hooks: Arc<H>) -> Self {
        Self { r#in, hooks }
    }
}

impl<H: DirectoryHooks> Directory for HookDirectory<H> {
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
        self.hooks.create_output(&*self.r#in, name, context)
    }
    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        self.hooks
            .create_temp_output(&*self.r#in, prefix, suffix, context)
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
        self.hooks.open_input(&*self.r#in, name, context)
    }
    fn open_checksum_input(&self, name: &str) -> Result<Box<BufferedChecksumIndexInput>> {
        Ok(Box::new(BufferedChecksumIndexInput::new(
            self.open_input(name, &*READONCE_IO_CONTEXT)?,
        )))
    }
    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
        self.r#in.obtain_lock(name)
    }
    fn close(&self) -> Result<()> {
        Ok(())
    }
    fn get_pending_deletions(&self) -> Result<HashSet<String>> {
        self.r#in.get_pending_deletions()
    }
    fn as_filter_directory(&self) -> Option<&dyn Directory> {
        Some(self.r#in.as_ref())
    }
}

/// The methods of `FilterIndexInput` a test overrides.
pub trait InputHooks: Send + Sync + 'static {
    /// Runs before `in.close()`.
    fn on_close(&self) {}

    /// `isEfficientFor(context)`.
    fn is_efficient_for(&self, _context: &dyn IOContext) -> bool {
        true
    }

    /// `clone()`, over `in.clone()`.
    fn wrap_clone(self: Arc<Self>, input: Box<dyn IndexInput>) -> Box<dyn IndexInput>;

    /// `slice(description, offset, length)`, over the slice of `in`.
    fn wrap_slice(self: Arc<Self>, input: Box<dyn IndexInput>) -> Box<dyn IndexInput>;

    /// `slice(description, offset, length, context)`, over the slice of `in`
    /// with `context`; `None` is `IndexInput`'s own, which drops the context.
    fn wrap_slice_with_context(
        self: Arc<Self>,
        _slice: &mut dyn FnMut() -> Result<Box<dyn IndexInput>>,
        _context: &dyn IOContext,
    ) -> Option<Result<Box<dyn IndexInput>>> {
        None
    }
}

/// An anonymous `FilterIndexInput` over `in`.
pub struct HookInput<H> {
    description: String,
    r#in: Box<dyn IndexInput>,
    hooks: Arc<H>,
}

impl<H: InputHooks> HookInput<H> {
    pub fn new(description: String, r#in: Box<dyn IndexInput>, hooks: Arc<H>) -> Self {
        Self {
            description,
            r#in,
            hooks,
        }
    }
}

impl<H> std::fmt::Debug for HookInput<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HookInput({})", self.description)
    }
}

impl<H: InputHooks> DataInput for HookInput<H> {
    fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(&self.description)
    }
    fn read_byte(&mut self) -> Result<u8> {
        self.r#in.read_byte()
    }
    fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
        self.r#in.read_bytes(b, offset, len)
    }
    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
        if num_bytes < 0 {
            return Err(LuceneError::illegal_argument(format!(
                "numBytes must be >= 0, got {num_bytes}"
            )));
        }
        let skip_to = self.file_pointer()? + num_bytes;
        self.seek(skip_to)
    }
}

impl<H: InputHooks> IndexInput for HookInput<H> {
    fn close(&mut self) -> Result<()> {
        self.hooks.on_close();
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
        let slice = self.r#in.slice(description, offset, length)?;
        Ok(Arc::clone(&self.hooks).wrap_slice(slice))
    }
    fn slice_with_context(
        &self,
        description: &str,
        offset: i64,
        length: i64,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexInput>> {
        let mut slice = || {
            self.r#in
                .slice_with_context(description, offset, length, context)
        };
        match Arc::clone(&self.hooks).wrap_slice_with_context(&mut slice, context) {
            Some(sliced) => sliced,
            None => self.slice(description, offset, length),
        }
    }
    fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
        let clone = self.r#in.clone_input()?;
        Ok(Arc::clone(&self.hooks).wrap_clone(clone))
    }
    fn resource_description(&self) -> &str {
        &self.description
    }
    fn is_efficient_for(&self, context: &dyn IOContext) -> bool {
        self.hooks.is_efficient_for(context)
    }
    fn as_filter_index_input(&self) -> Option<(std::any::TypeId, &dyn IndexInput)> {
        Some((std::any::TypeId::of::<HookInput<H>>(), self.r#in.as_ref()))
    }
}

/// A context of its own equal to `context`.
pub fn own(context: &dyn IOContext) -> Box<dyn IOContext> {
    context.with_hints(context.hints())
}

/// Whether `context` has `hint` (`context.hints().contains(hint)`).
pub fn has(context: &dyn IOContext, hint: &dyn FileOpenHint) -> bool {
    context.hints().iter().any(|h| h.hint_equals(hint))
}

/// The context and its hints, sorted, for comparisons and messages.
pub fn render(context: &dyn IOContext) -> String {
    let mut hints: Vec<String> = context
        .hints()
        .iter()
        .map(|h| {
            let class = h.java_class_name();
            let simple = class.rsplit('.').next().unwrap_or(class);
            format!("{simple}.{}", h.java_to_string())
        })
        .collect();
    hints.sort();
    format!("{:?}[{}]", context.context(), hints.join(","))
}

/// Whether pages advised for `context` serve reads of `other` well, as the
/// Java tests' `isEfficientFor` computes it from
/// `MMapDirectory.ADVISE_BY_CONTEXT`.
pub fn advice_serves(name: &str, context: &dyn IOContext, other: &dyn IOContext) -> bool {
    let policy = MMapDirectory::advise_by_context();
    let advice = policy(name, context).expect("ADVISE_BY_CONTEXT always answers");
    let other_advice = policy(name, other).expect("ADVISE_BY_CONTEXT always answers");
    advice == ReadAdvice::Normal || other_advice == ReadAdvice::Normal || advice == other_advice
}

/// One `openInput` or `createOutput` call.
#[derive(Debug)]
pub struct Open {
    pub name: String,
    pub context: Box<dyn IOContext>,
    closed: AtomicBool,
}

impl Open {
    pub fn new(name: &str, context: &dyn IOContext) -> Self {
        Self {
            name: name.to_string(),
            context: own(context),
            closed: AtomicBool::new(false),
        }
    }

    /// Whether the input this call opened was closed.
    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn has(&self, hint: &dyn FileOpenHint) -> bool {
        has(&*self.context, hint)
    }
}

impl std::fmt::Display for Open {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.name, render(&*self.context))?;
        if self.closed() {
            f.write_str(" closed")?;
        }
        Ok(())
    }
}

/// The calls a recording directory saw, in order.
#[derive(Debug, Default)]
pub struct Opens(Mutex<Vec<Arc<Open>>>);

impl Opens {
    pub fn record(&self, name: &str, context: &dyn IOContext) -> Arc<Open> {
        let open = Arc::new(Open::new(name, context));
        self.0.lock().unwrap().push(Arc::clone(&open));
        open
    }

    pub fn clear(&self) {
        self.0.lock().unwrap().clear();
    }

    pub fn all(&self) -> Vec<Arc<Open>> {
        self.0.lock().unwrap().clone()
    }

    /// The calls on files whose name ends with `.` and `extension`.
    pub fn ending_with(&self, extension: &str) -> Vec<Arc<Open>> {
        let end = format!(".{extension}");
        self.all()
            .into_iter()
            .filter(|open| open.name.ends_with(&end))
            .collect()
    }
}

impl std::fmt::Display for Opens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let opens: Vec<String> = self.all().iter().map(|o| o.to_string()).collect();
        write!(f, "[{}]", opens.join(", "))
    }
}

/// The inputs of a [`Recorder`] that advises: they mark their [`Open`] closed
/// and are efficient for a context like mapped inputs advised by the context
/// they were opened with.
struct RecordingInput {
    open: Arc<Open>,
    advises: bool,
}

impl RecordingInput {
    fn over(self: Arc<Self>, input: Box<dyn IndexInput>) -> Box<dyn IndexInput> {
        Box::new(HookInput::new(
            format!("Recording({})", self.open.name),
            input,
            self,
        ))
    }
}

impl InputHooks for RecordingInput {
    fn on_close(&self) {
        self.open.closed.store(true, Ordering::Release);
    }
    fn is_efficient_for(&self, context: &dyn IOContext) -> bool {
        !self.advises || advice_serves(&self.open.name, &*self.open.context, context)
    }
    fn wrap_clone(self: Arc<Self>, input: Box<dyn IndexInput>) -> Box<dyn IndexInput> {
        self.over(input)
    }
    fn wrap_slice(self: Arc<Self>, input: Box<dyn IndexInput>) -> Box<dyn IndexInput> {
        self.over(input)
    }
}

/// A check run before each open; an error it returns is what the open raises.
pub type OpenCheck = Box<dyn Fn(&str, &dyn IOContext) -> Result<()> + Send + Sync>;

/// The hooks of a `RecordingDirectory`: records every open and create.
#[derive(Default)]
pub struct Recorder {
    pub opens: Opens,
    pub creates: Opens,
    /// `Some(advises)` wraps the inputs, as `TestStoredFieldsMergeReadAdvice`
    /// does; `None` hands out the inputs of `in`, as `TestVectorAccessHints`
    /// does.
    pub advises: Option<bool>,
    pub check: Option<OpenCheck>,
}

impl DirectoryHooks for Recorder {
    fn open_input(
        &self,
        r#in: &dyn Directory,
        name: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexInput>> {
        if let Some(check) = &self.check {
            check(name, context)?;
        }
        let open = self.opens.record(name, context);
        let input = r#in.open_input(name, context)?;
        Ok(match self.advises {
            Some(advises) => Arc::new(RecordingInput { open, advises }).over(input),
            None => input,
        })
    }

    fn create_output(
        &self,
        r#in: &dyn Directory,
        name: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        self.creates.record(name, context);
        r#in.create_output(name, context)
    }
}
