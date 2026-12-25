//! The JDK behaviours the benchmark module relies on, reproduced where
//! their observable output (iteration order, tokenisation, messages) is part
//! of the module's behaviour.
//!
//! | Rust | JDK 25 |
//! | --- | --- |
//! | [`properties::Properties`] | `java.util.Properties` (its `ConcurrentHashMap` iteration order) |
//! | [`sax::SaxParser`] | the `SAXParser` of `SAXParserFactory.newDefaultInstance()` (streaming, not namespace aware) |
//! | [`stream_tokenizer::StreamTokenizer`] | `java.io.StreamTokenizer` |
//! | the functions below | `System`, `Thread`, `String`, `Integer`, `Double` and `Boolean` members |
//! | [`run_main`] | the `java` launcher running a class's `main(String[])` |

use std::cell::Cell;
use std::sync::atomic::{AtomicIsize, AtomicU64, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rucene::error::{LuceneError, Result};

pub mod properties;
pub mod sax;
pub mod stream_tokenizer;

/// The `java` launcher running `main(String[] args)` of a class: the
/// command-line arguments after the program name are passed to `main`; an
/// exception thrown out of `main` is reported by the default uncaught
/// exception handler of thread `main` ([`uncaught_in_main_text`] on
/// `System.err`, [`system::err`]) and the JVM exits with status 1. A
/// `System.exit(n)` inside `main` ends the process with its own status, as in
/// Java. An argument that is not valid UTF-8 is decoded with replacement
/// characters, as the launcher decodes it with the UTF-8 platform encoding.
pub fn run_main(main: impl FnOnce(&[String]) -> Result<()>) -> std::process::ExitCode {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    match main(&args) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            use std::io::Write;
            let _ = system::out().flush();
            let mut err = system::err();
            let _ = err.write_all(uncaught_in_main_text(&e).as_bytes());
            let _ = err.flush();
            std::process::ExitCode::from(1)
        }
    }
}

/// What `ThreadGroup.uncaughtException` prints for an exception thrown out
/// of `main`: `Exception in thread "main" ` followed by the
/// `printStackTrace()` text of `error` — its `toString()`, one `\tat` line
/// per stack frame, its suppressed exceptions (`\tSuppressed: `) and its
/// causes (`Caused by: `).
///
/// The frames are those of [`LuceneError::get_stack_trace`] (Rust paths in
/// place of Java classes), captured only when `RUST_BACKTRACE` or
/// `RUST_LIB_BACKTRACE` enables backtraces; without them no `\tat` line is
/// printed, as a Rust error carries no JVM frames.
pub fn uncaught_in_main_text(error: &LuceneError) -> String {
    let mut out = String::from("Exception in thread \"main\" ");
    write_stack_trace(&mut out, error, "");
    out
}

/// `Throwable.printStackTrace` of `error` into `out`, each line prefixed
/// with `indent` (the enclosing trace's indentation for a suppressed
/// exception).
fn write_stack_trace(out: &mut String, error: &LuceneError, indent: &str) {
    out.push_str(&rucene::util::concurrent::throwable_to_string(error));
    out.push('\n');
    write_frames(out, error, indent);
    for suppressed in error.get_suppressed() {
        out.push_str(indent);
        out.push_str("\tSuppressed: ");
        write_stack_trace(out, suppressed, &format!("{indent}\t"));
    }
    let mut cause = std::error::Error::source(error);
    while let Some(current) = cause {
        out.push_str(indent);
        out.push_str("Caused by: ");
        match current.downcast_ref::<LuceneError>() {
            Some(lucene) => {
                out.push_str(&rucene::util::concurrent::throwable_to_string(lucene));
                out.push('\n');
                write_frames(out, lucene, indent);
            }
            None => {
                out.push_str(&current.to_string());
                out.push('\n');
            }
        }
        cause = current.source();
    }
}

/// The `\tat` lines of the frames of `error`.
fn write_frames(out: &mut String, error: &LuceneError, indent: &str) {
    for frame in error.get_stack_trace() {
        let location = match (&frame.file, frame.line) {
            (Some(file), line) if line >= 0 => format!("{file}:{line}"),
            (Some(file), _) => file.clone(),
            (None, _) => "Unknown Source".to_string(),
        };
        out.push_str(&format!(
            "{indent}\tat {}::{}({location})\n",
            frame.path, frame.function
        ));
    }
}

/// `System.getProperty("line.separator")`.
pub const NEW_LINE: &str = if cfg!(windows) { "\r\n" } else { "\n" };

/// `System.currentTimeMillis()`.
pub fn current_time_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// The `threadInitNumber` of `java.lang.Thread`: the `N` of the default
/// name `"Thread-N"` of a thread created without a name.
static THREAD_INIT_NUMBER: AtomicU64 = AtomicU64::new(0);

/// `"Thread-" + nextThreadNum()`: the name Java gives a thread created
/// without one.
pub fn next_thread_name() -> String {
    format!(
        "Thread-{}",
        THREAD_INIT_NUMBER.fetch_add(1, Ordering::Relaxed)
    )
}

/// `Thread.currentThread().getName()`.
pub fn current_thread_name() -> String {
    std::thread::current().name().unwrap_or("").to_string()
}

/// `String.length()`: the number of UTF-16 code units.
pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `String.trim()`: removes the leading and trailing code units `<= ' '`.
pub fn java_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c <= ' ')
}

/// `s.replaceAll("[ab]", "c")` for ASCII characters `a`, `b` and `c`.
///
/// PERF: one ASCII byte replaces another, so the bytes are mapped in one
/// vector loop; `str::replace` decodes every character, in a loop whose cost
/// followed the address the linker gave it (rmp #786: 35 G to 52 G cycles of
/// `createLineFile` at the same instructions).
pub fn replace_ascii(s: &str, from: [u8; 2], to: u8) -> String {
    assert!(from.is_ascii() && to.is_ascii());
    let bytes: Vec<u8> = s
        .bytes()
        .map(|b| if b == from[0] || b == from[1] { to } else { b })
        .collect();
    String::from_utf8(bytes).expect("INVARIANT: ASCII replaced ASCII in valid UTF-8")
}

/// `String.trim()` of a Java String held as UTF-16 code units: removes the
/// leading and trailing code units `<= ' '`.
pub fn java_trim_utf16(s: &[u16]) -> &[u16] {
    let start = s.iter().position(|&c| c > 0x20).unwrap_or(s.len());
    let end = s.iter().rposition(|&c| c > 0x20).map_or(start, |i| i + 1);
    &s[start..end]
}

/// The UTF-8 text Lucene indexes for a Java String held as UTF-16 code
/// units: `UnicodeUtil.UTF16toUTF8`, which writes U+FFFD for every unpaired
/// surrogate (core [`UnicodeUtil::utf16_to_utf8`](rucene::util::unicode_util::UnicodeUtil::utf16_to_utf8)).
pub fn utf16_to_string(s: &[u16]) -> String {
    use rucene::util::unicode_util::{UnicodeUtil, MAX_UTF8_BYTES_PER_CHAR};
    // PERF: an all-ASCII text (a unit below 0x80 is its own UTF-8 byte and
    // never a surrogate) is narrowed directly, without the 3x scratch buffer
    // and the general encoder: the same bytes (rmp #679, sample.alg bodies).
    if s.iter().all(|&u| u < 0x80) {
        let bytes: Vec<u8> = s.iter().map(|&u| u as u8).collect();
        return String::from_utf8(bytes).expect("INVARIANT: ASCII bytes are UTF-8");
    }
    let mut out = vec![0u8; s.len() * MAX_UTF8_BYTES_PER_CHAR];
    let n = UnicodeUtil::utf16_to_utf8(s, 0, s.len(), &mut out);
    out.truncate(n);
    // `utf16_to_utf8` only writes well-formed UTF-8 (unpaired surrogates
    // become U+FFFD), so the conversion cannot fail.
    String::from_utf8(out).expect("UnicodeUtil.UTF16toUTF8 writes well-formed UTF-8")
}

/// `String.getBytes(StandardCharsets.UTF_8)` of a Java String held as UTF-16
/// code units: a valid surrogate pair becomes its 4-byte sequence, an
/// unpaired surrogate becomes `'?'` (JDK 25 `String.encodeUTF8_UTF16`).
pub fn string_get_bytes_utf8(s: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for c in char::decode_utf16(s.iter().copied()) {
        match c {
            Ok(c) => {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
            Err(_) => out.push(b'?'),
        }
    }
    out
}

/// `Integer.parseInt(s)`.
///
/// # Errors
///
/// `NumberFormatException` where Java throws it.
pub fn parse_int(s: &str) -> Result<i32> {
    rucene::util::extra::java_parse_int(s)
        .ok_or_else(|| LuceneError::number_format_for_input_string(s, 10))
}

/// `Double.parseDouble(s)` (which first trims `s`).
///
/// # Errors
///
/// `NumberFormatException` where Java throws it.
pub fn parse_double(s: &str) -> Result<f64> {
    rucene::util::java_fmt::parse_double(java_trim(s)).ok_or_else(|| {
        let message = if java_trim(s).is_empty() {
            "empty String".to_string()
        } else {
            format!("For input string: \"{s}\"")
        };
        LuceneError::number_format(message)
    })
}

/// `Float.parseFloat(s)` (which first trims `s`).
///
/// # Errors
///
/// `NumberFormatException` where Java throws it.
pub fn parse_float(s: &str) -> Result<f32> {
    rucene::util::java_fmt::parse_float(java_trim(s)).ok_or_else(|| {
        let message = if java_trim(s).is_empty() {
            "empty String".to_string()
        } else {
            format!("For input string: \"{s}\"")
        };
        LuceneError::number_format(message)
    })
}

/// `Boolean.valueOf(s).booleanValue()` (`Boolean.parseBoolean`): `true`
/// only for `"true"`, ignoring case.
pub fn parse_boolean(s: Option<&str>) -> bool {
    s.is_some_and(|s| s.eq_ignore_ascii_case("true"))
}

/// `Double.toString(d)` (also `"" + d`).
pub fn double_to_string(d: f64) -> String {
    rucene::util::java_fmt::double_to_string(d)
}

/// `Float.toString(f)` (also `"" + f`).
pub fn float_to_string(f: f32) -> String {
    rucene::util::java_fmt::float_to_string(f)
}

/// `new Exception(message)`: a checked `java.lang.Exception`.
pub fn exception(message: impl Into<String>) -> LuceneError {
    LuceneError::unchecked("java.lang.Exception", message)
}

/// `new RuntimeException(message)`.
pub fn runtime_exception(message: impl Into<String>) -> LuceneError {
    LuceneError::unchecked("java.lang.RuntimeException", message)
}

/// `new RuntimeException(cause)`: its message is the cause's `toString()`.
pub fn runtime_exception_from(cause: LuceneError) -> LuceneError {
    use std::sync::Arc;
    LuceneError::from(rucene::error::LuceneErrorKind::Unchecked {
        class: "java.lang.RuntimeException",
        message: Some(cause.to_string()),
        cause: Some(Arc::new(cause)),
    })
}

/// `Class.getSimpleName()` of the class whose binary name is `binary_name`:
/// the part after the last `.` and `$`, empty for an anonymous class.
pub fn simple_name(binary_name: &str) -> &str {
    let after_dot = binary_name.rsplit('.').next().unwrap_or(binary_name);
    let simple = after_dot.rsplit('$').next().unwrap_or(after_dot);
    if !simple.is_empty() && simple.chars().all(|c| c.is_ascii_digit()) {
        ""
    } else {
        simple
    }
}

/// `Object.toString()` of an object of class `binary_name`:
/// `getClass().getName() + "@" + Integer.toHexString(hashCode())`, with the
/// port's identity stand-in for the identity hash.
pub fn object_to_string<T: ?Sized>(binary_name: &str, identity: &T) -> String {
    rucene::index::index_reader::java_object_to_string(binary_name, identity)
}

/// A `java.lang.ThreadLocal`: one value per thread, per instance.
///
/// PERF: as Java's `ThreadLocalMap`, the current thread's own map holds the
/// values, keyed by a per-instance code hashed cheaply, so that a read takes
/// no lock (rmp #786: a lock and a map shared by every thread cost two locked
/// instructions per read, five reads per document of a doc maker).
pub struct ThreadLocal<T> {
    /// `threadLocalHashCode`: the key of this instance in every thread's map.
    id: u64,
    _value: std::marker::PhantomData<fn() -> T>,
}

/// A thread's `ThreadLocalMap`.
type ThreadLocalMap = std::collections::HashMap<
    u64,
    Box<dyn std::any::Any>,
    std::hash::BuildHasherDefault<ThreadLocalHasher>,
>;

thread_local! {
    /// `Thread.threadLocals`.
    static THREAD_LOCALS: std::cell::RefCell<ThreadLocalMap> =
        std::cell::RefCell::new(ThreadLocalMap::default());
}

/// The hasher of a [`ThreadLocalMap`]: an instance's id is a unique `u64`,
/// spread by a Fibonacci multiplication; other input is folded byte-wise.
#[derive(Debug, Default)]
struct ThreadLocalHasher(u64);

impl std::hash::Hasher for ThreadLocalHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(8) ^ u64::from(b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0 ^ n).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

impl<T> std::fmt::Debug for ThreadLocal<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThreadLocal").field("id", &self.id).finish()
    }
}

impl<T> Default for ThreadLocal<T> {
    fn default() -> Self {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        ThreadLocal {
            id: NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            _value: std::marker::PhantomData,
        }
    }
}

/// The current thread's value goes with the instance; the value of another
/// thread goes when that thread ends, or stays unreachable until then, as the
/// stale entry of a Java `ThreadLocalMap` does.
impl<T> Drop for ThreadLocal<T> {
    fn drop(&mut self) {
        // The value is dropped after the borrow of the map: its own drop may
        // reach another `ThreadLocal`. A thread that is ending has no map.
        let _value = THREAD_LOCALS.try_with(|map| {
            map.try_borrow_mut()
                .ok()
                .and_then(|mut m| m.remove(&self.id))
        });
    }
}

impl<T: 'static> ThreadLocal<T> {
    /// `new ThreadLocal<>()`.
    pub fn new() -> Self {
        Self::default()
    }

    /// `get()`: the current thread's value, `None` for `null`.
    pub fn get(&self) -> Option<std::sync::Arc<std::sync::Mutex<T>>> {
        THREAD_LOCALS.with(|map| {
            map.borrow()
                .get(&self.id)
                .and_then(|v| v.downcast_ref::<std::sync::Arc<std::sync::Mutex<T>>>())
                .cloned()
        })
    }

    /// `set(value)`; `None` is `set(null)`.
    pub fn set(&self, value: Option<T>) -> Option<std::sync::Arc<std::sync::Mutex<T>>> {
        let cell = value.map(|value| std::sync::Arc::new(std::sync::Mutex::new(value)));
        // The previous value is dropped after the borrow of the map.
        let _previous = THREAD_LOCALS.with(|map| {
            let mut map = map.borrow_mut();
            match &cell {
                Some(cell) => map.insert(self.id, Box::new(std::sync::Arc::clone(cell))),
                None => map.remove(&self.id),
            }
        });
        cell
    }

    /// `get()`, setting `init()` first when the thread has no value.
    pub fn get_or_init(&self, init: impl FnOnce() -> T) -> std::sync::Arc<std::sync::Mutex<T>> {
        match self.get() {
            Some(v) => v,
            None => self.set(Some(init())).expect("just set"),
        }
    }
}

/// Locks `mutex`, ignoring poisoning (a Java monitor has none).
pub fn lock<T: ?Sized>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// `java.lang.Runtime`'s memory figures.
///
/// **Divergence.** Java reports the JVM heap (`Runtime.totalMemory()`, the
/// committed heap, and `freeMemory()`, its unused part), which the
/// benchmark's `TaskStats` records (`TaskStats.java:73-74`, `:79-87`). A
/// Rust process has no managed heap: `total_memory` is the number of heap
/// bytes currently allocated through [`CountingAllocator`], and
/// `free_memory` is 0, so "used" equals "total". Like Java's, the figure is a
/// field read. It is 0 in a process whose global allocator is not
/// [`CountingAllocator`]; the `benchmark` executable installs it.
pub struct Runtime;

/// Number of per-thread counters of [`CountingAllocator`]; threads past
/// this many share [`SHARED_HEAP_BYTES`].
const HEAP_SLOTS: usize = 32;

/// One thread's share of the live heap bytes, alone on its cache line so
/// that the owning thread's writes do not invalidate another's.
#[repr(align(64))]
struct HeapSlot(AtomicIsize);

/// The live heap bytes of [`CountingAllocator`], one counter per thread:
/// slot `i` is written only by the thread that was handed index `i`, so its
/// update is a plain load and store; the total is the sum of all slots and
/// [`SHARED_HEAP_BYTES`]. A slot may go negative when its thread frees what
/// another allocated; the sum stays exact.
static HEAP_SLOTS_BYTES: [HeapSlot; HEAP_SLOTS] =
    [const { HeapSlot(AtomicIsize::new(0)) }; HEAP_SLOTS];

/// Slot indices handed out so far (slot `i` is in use when `i < NEXT_HEAP_SLOT`).
static NEXT_HEAP_SLOT: AtomicUsize = AtomicUsize::new(0);

/// The live heap bytes of the threads that found no free slot, updated
/// atomically.
static SHARED_HEAP_BYTES: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    /// This thread's slot index, `usize::MAX` until its first allocation.
    /// `const`-initialised and without a destructor, so the allocator can
    /// read it without allocating.
    static HEAP_SLOT: Cell<usize> = const { Cell::new(usize::MAX) };
}

/// Adds `delta` to the calling thread's live-heap counter.
#[inline]
fn add_heap_bytes(delta: isize) {
    let slot = HEAP_SLOT.with(|slot| {
        let mut index = slot.get();
        if index == usize::MAX {
            index = NEXT_HEAP_SLOT.fetch_add(1, Ordering::Relaxed);
            slot.set(index);
        }
        index
    });
    match HEAP_SLOTS_BYTES.get(slot) {
        // Single writer: a load and a store, no locked instruction.
        Some(HeapSlot(bytes)) => {
            bytes.store(
                bytes.load(Ordering::Relaxed).wrapping_add(delta),
                Ordering::Relaxed,
            );
        }
        None => {
            SHARED_HEAP_BYTES.fetch_add(delta, Ordering::Relaxed);
        }
    }
}

/// A global allocator that forwards to [`System`](std::alloc::System) and
/// keeps the number of live heap bytes for [`Runtime::total_memory`].
///
/// PERF: `TaskStats` reads `totalMemory()` twice per task run, i.e. twice per
/// `AddDoc`; reading `/proc` for the process RSS was a syscall per read
/// (27 % of an indexing run with a held `statm` file, 77 % with
/// `/proc/self/status`; rmp #679). A single shared atomic counter then cost a
/// locked read-modify-write per allocation and per release (about 32 per
/// indexed document, rmp #689 round 5), where Java's `totalMemory()` costs
/// the allocations nothing; the counters are per thread instead (see
/// `HEAP_SLOTS_BYTES`), so an allocation pays a plain add.
#[derive(Debug, Default, Clone, Copy)]
pub struct CountingAllocator;

// SAFETY: every method forwards to `System` with the caller's arguments
// unchanged, so `System`'s guarantees hold; the counter updates only read
// `layout.size()` / `new_size` and never touch the memory.
unsafe impl std::alloc::GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        // SAFETY: forwarded unchanged; the caller upholds `alloc`'s contract.
        let ptr = unsafe { std::alloc::System.alloc(layout) };
        if !ptr.is_null() {
            add_heap_bytes(layout.size() as isize);
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        // SAFETY: forwarded unchanged; the caller upholds `alloc_zeroed`'s contract.
        let ptr = unsafe { std::alloc::System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            add_heap_bytes(layout.size() as isize);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        // SAFETY: forwarded unchanged; `ptr` was allocated by this allocator,
        // i.e. by `System`, with `layout`.
        unsafe { std::alloc::System.dealloc(ptr, layout) };
        add_heap_bytes(-(layout.size() as isize));
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwarded unchanged; the caller upholds `realloc`'s contract.
        let new_ptr = unsafe { std::alloc::System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            // On failure the old block stays allocated with its old size.
            add_heap_bytes((new_size as isize).wrapping_sub(layout.size() as isize));
        }
        new_ptr
    }
}

impl Runtime {
    /// `Runtime.getRuntime().totalMemory()`.
    pub fn total_memory() -> i64 {
        let used = NEXT_HEAP_SLOT.load(Ordering::Relaxed).min(HEAP_SLOTS);
        let slots = HEAP_SLOTS_BYTES[..used]
            .iter()
            .fold(0isize, |sum, HeapSlot(bytes)| {
                sum.wrapping_add(bytes.load(Ordering::Relaxed))
            });
        slots.wrapping_add(SHARED_HEAP_BYTES.load(Ordering::Relaxed)) as i64
    }

    /// `Runtime.getRuntime().freeMemory()`.
    pub fn free_memory() -> i64 {
        0
    }
}

/// `String.split(sep)` for a literal separator (no regex metacharacters):
/// the pieces between separators, trailing empty strings removed (an empty
/// input yields `[""]`).
pub fn split(s: &str, sep: &str) -> Vec<String> {
    if s.is_empty() {
        return vec![String::new()];
    }
    let mut parts: Vec<String> = s.split(sep).map(str::to_string).collect();
    while parts.len() > 1 && parts.last().is_some_and(String::is_empty) {
        parts.pop();
    }
    if parts.len() == 1 && parts[0].is_empty() {
        // "," splits to an empty array in Java.
        return Vec::new();
    }
    parts
}

/// `Throwable.getMessage()` of `error`: the message of an unchecked Java
/// exception or a throwable class, else the error's display text.
pub fn get_message(error: &LuceneError) -> Option<String> {
    use rucene::error::LuceneErrorKind;
    match error.kind() {
        LuceneErrorKind::Unchecked { message, .. } => message.clone(),
        LuceneErrorKind::Throwable(t) => t.get_message().map(str::to_string),
        LuceneErrorKind::IllegalArgument { message, .. }
        | LuceneErrorKind::IllegalState { message, .. } => Some(message.clone()),
        _ => Some(error.to_string()),
    }
}

/// `new RuntimeException(message, cause)`.
pub fn runtime_exception_with_cause(message: impl Into<String>, cause: LuceneError) -> LuceneError {
    LuceneError::from(rucene::error::LuceneErrorKind::Unchecked {
        class: "java.lang.RuntimeException",
        message: Some(message.into()),
        cause: Some(std::sync::Arc::new(cause)),
    })
}

/// `new IOException(message)`.
pub fn io_exception(message: impl Into<String>) -> LuceneError {
    LuceneError::from(std::io::Error::other(message.into()))
}

/// The reader `Files.newBufferedReader(path, UTF_8)` returns: UTF-8 with
/// `CodingErrorAction.REPORT`.
pub type FileReader = rucene_analysis_common::jdk::io::BufferedReader<
    rucene_analysis_common::jdk::io::InputStreamReader<std::fs::File>,
>;

/// `Files.newBufferedReader(path, StandardCharsets.UTF_8)`.
///
/// # Errors
///
/// The `IOException` of opening the file.
pub fn new_buffered_reader_utf8(path: &std::path::Path) -> Result<FileReader> {
    use rucene_analysis_common::jdk::io::{BufferedReader, CodingErrorAction, InputStreamReader};
    let file = std::fs::File::open(path)?;
    Ok(BufferedReader::new(InputStreamReader::with_action(
        file,
        CodingErrorAction::Report,
    )))
}

/// `reader.readLine()` as a `String`.
///
/// # Errors
///
/// The `IOException` (or `MalformedInputException`) of reading.
pub fn read_line<S: rucene_analysis_common::jdk::io::ReadChars>(
    reader: &mut rucene_analysis_common::jdk::io::BufferedReader<S>,
) -> Result<Option<String>> {
    Ok(reader.read_line()?.map(|l| String::from_utf16_lossy(&l)))
}

/// `Path.toRealPath()` as a string.
///
/// # Errors
///
/// The `IOException` of resolving the path.
pub fn real_path_string(path: &std::path::Path) -> Result<String> {
    Ok(std::fs::canonicalize(path)?.to_string_lossy().into_owned())
}

/// A `java.io.PrintWriter` over a byte sink, writing UTF-8: like Java's, it
/// never throws (a write failure is swallowed), and with `auto_flush` it
/// flushes on every `println`.
pub struct PrintWriter {
    out: std::sync::Mutex<Box<dyn std::io::Write + Send>>,
    auto_flush: bool,
}

impl std::fmt::Debug for PrintWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PrintWriter")
    }
}

impl PrintWriter {
    /// `new PrintWriter(out)`.
    pub fn new(out: Box<dyn std::io::Write + Send>) -> Self {
        PrintWriter {
            out: std::sync::Mutex::new(out),
            auto_flush: false,
        }
    }

    /// `new PrintWriter(out, true)`.
    pub fn with_auto_flush(out: Box<dyn std::io::Write + Send>) -> Self {
        PrintWriter {
            out: std::sync::Mutex::new(out),
            auto_flush: true,
        }
    }

    /// `println(String)`.
    pub fn println(&self, s: &str) {
        let mut out = lock(&self.out);
        let _ = out.write_all(s.as_bytes());
        let _ = out.write_all(NEW_LINE.as_bytes());
        if self.auto_flush {
            let _ = out.flush();
        }
    }

    /// `println()`.
    pub fn println_empty(&self) {
        self.println("");
    }

    /// `flush()`.
    pub fn flush(&self) {
        let _ = lock(&self.out).flush();
    }
}

/// The tokens of `new StringTokenizer(s)`: runs between the default
/// delimiters `" \t\n\r\f"`.
pub fn string_tokens(s: &str) -> impl Iterator<Item = &str> {
    s.split([' ', '\t', '\n', '\r', '\u{c}'])
        .filter(|t| !t.is_empty())
}

/// `StringTokenizer.nextToken()` past the last token:
/// `NoSuchElementException`.
pub fn no_such_element() -> LuceneError {
    LuceneError::unchecked_with_message("java.util.NoSuchElementException", None)
}

/// `System.out` and `System.err` as the benchmark's tasks write to them
/// (`writer.info.stream=SystemOut|SystemErr` of `CreateIndexTask`): a
/// replaceable sink, as `System.setOut`/`System.setErr` replace the JVM's
/// streams; `None` writes to the process's own stream.
pub mod system {
    use std::io::{self, Write};
    use std::sync::{Arc, RwLock};

    /// A replacement of `System.out`/`System.err`: receives every write.
    pub type PrintSink = Arc<dyn Fn(&[u8]) + Send + Sync>;

    static OUT: RwLock<Option<PrintSink>> = RwLock::new(None);
    static ERR: RwLock<Option<PrintSink>> = RwLock::new(None);

    /// `System.setOut(stream)`; returns the previous sink.
    pub fn set_out(sink: Option<PrintSink>) -> Option<PrintSink> {
        std::mem::replace(&mut *OUT.write().unwrap_or_else(|e| e.into_inner()), sink)
    }

    /// `System.setErr(stream)`; returns the previous sink.
    pub fn set_err(sink: Option<PrintSink>) -> Option<PrintSink> {
        std::mem::replace(&mut *ERR.write().unwrap_or_else(|e| e.into_inner()), sink)
    }

    /// The stream `System.out` is when this is called (Java captures the
    /// `PrintStream` object, not the field).
    pub fn out() -> Box<dyn Write + Send> {
        match OUT.read().unwrap_or_else(|e| e.into_inner()).clone() {
            Some(sink) => Box::new(SinkWriter(sink)),
            None => Box::new(io::stdout()),
        }
    }

    /// The stream `System.err` is when this is called.
    pub fn err() -> Box<dyn Write + Send> {
        match ERR.read().unwrap_or_else(|e| e.into_inner()).clone() {
            Some(sink) => Box::new(SinkWriter(sink)),
            None => Box::new(io::stderr()),
        }
    }

    struct SinkWriter(PrintSink);

    impl Write for SinkWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            (self.0)(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {

    /// Each thread sees its own value of a `ThreadLocal`, `set(null)`
    /// removes only the current thread's value.
    #[test]
    fn thread_local_values_are_per_thread() {
        use super::ThreadLocal;
        use std::sync::Arc;
        let tl = Arc::new(ThreadLocal::<i32>::new());
        assert!(tl.get().is_none());
        tl.set(Some(1));
        let other = Arc::clone(&tl);
        std::thread::spawn(move || {
            assert!(other.get().is_none());
            other.set(Some(2));
            assert_eq!(*super::lock(&other.get().unwrap()), 2);
            other.set(None);
            assert!(other.get().is_none());
        })
        .join()
        .unwrap();
        assert_eq!(*super::lock(&tl.get().unwrap()), 1);
        assert_eq!(*super::lock(&tl.get_or_init(|| 3)), 1);
        tl.set(None);
        assert_eq!(*super::lock(&tl.get_or_init(|| 3)), 3);
    }

    /// `replace_ascii` gives the text `str::replace` gives.
    #[test]
    fn replace_ascii_equals_replace() {
        let text = "a\tb\n\u{e9}\u{2028}\u{1f600}\t\t\r end\n".repeat(9);
        for end in (0..=text.len()).filter(|&i| text.is_char_boundary(i)) {
            assert_eq!(
                super::replace_ascii(&text[..end], *b"\t\n", b' '),
                text[..end].replace(['\t', '\n'], " ")
            );
        }
    }

    /// Two instances hold their own values on one thread, and an instance's
    /// value goes with it, also when dropping the value reaches another
    /// `ThreadLocal`.
    #[test]
    fn thread_local_values_are_per_instance() {
        use super::ThreadLocal;
        use std::sync::Arc;
        struct Reads(Arc<ThreadLocal<i32>>, Arc<std::sync::atomic::AtomicI32>);
        impl Drop for Reads {
            fn drop(&mut self) {
                let seen = self.0.get().map_or(-1, |v| *super::lock(&v));
                self.1.store(seen, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let a = Arc::new(ThreadLocal::<i32>::new());
        let b = ThreadLocal::<Reads>::new();
        let seen = Arc::new(std::sync::atomic::AtomicI32::new(0));
        a.set(Some(7));
        assert!(b.get().is_none());
        b.set(Some(Reads(Arc::clone(&a), Arc::clone(&seen))));
        drop(b);
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 7);
        assert_eq!(*super::lock(&a.get().unwrap()), 7);
    }

    /// The ASCII fast path of `utf16_to_string` gives the general encoder's
    /// text, and a non-ASCII text (an unpaired surrogate included) still
    /// takes the encoder.
    #[test]
    fn utf16_to_string_ascii_fast_path_matches_the_encoder() {
        use super::utf16_to_string;
        use rucene::util::unicode_util::{UnicodeUtil, MAX_UTF8_BYTES_PER_CHAR};
        let general = |s: &[u16]| {
            let mut out = vec![0u8; s.len() * MAX_UTF8_BYTES_PER_CHAR];
            let n = UnicodeUtil::utf16_to_utf8(s, 0, s.len(), &mut out);
            out.truncate(n);
            String::from_utf8(out).unwrap()
        };
        let ascii: Vec<u16> = (0u16..0x80)
            .chain("Well, this is text. ".encode_utf16())
            .collect();
        assert_eq!(utf16_to_string(&ascii), general(&ascii));
        let mixed: Vec<u16> = "a\u{e7}\u{10000}z"
            .encode_utf16()
            .chain([0xD800, 0x41])
            .collect();
        assert_eq!(utf16_to_string(&mixed), general(&mixed));
        assert_eq!(utf16_to_string(&[]), "");
    }
    use super::Runtime;

    /// The lib's test binary runs on [`super::CountingAllocator`] (see
    /// `lib.rs`): `total_memory` grows by an allocation's size while it is
    /// live and falls back when it is released. Other test threads allocate
    /// too, so the check retries until one window is undisturbed.
    #[test]
    fn total_memory_counts_live_heap_bytes() {
        const SIZE: usize = 64 << 20;
        let mut exact = 0;
        for _ in 0..50 {
            let before = Runtime::total_memory();
            let block = std::hint::black_box(Vec::<u8>::with_capacity(SIZE));
            let during = Runtime::total_memory();
            drop(block);
            let after = Runtime::total_memory();
            assert!(before > 0, "the counting allocator is not installed");
            assert!(
                during - before >= SIZE as i64 / 2,
                "a live 64 MiB block is not counted"
            );
            if during - before == SIZE as i64 && after == before {
                exact += 1;
            }
        }
        assert!(exact > 0, "no undisturbed window in 50 attempts");
    }
}
