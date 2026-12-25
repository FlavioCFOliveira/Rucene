//! The parts of the JDK the replicator relies on, as far as their behaviour
//! can be observed: `java.lang.Throwable`'s texts, `try`/`catch`/`finally`
//! over a [`Result`], the thread name, `String.format` padding, the text of a
//! collection, and `java.util.concurrent.ConcurrentHashMap`'s iteration order.

use std::cell::RefCell;
use std::fmt::Display;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, PoisonError};

use rucene::error::{LuceneError, LuceneErrorKind, Result};
use rucene::store::java_nio_file;
use rucene::util::concurrent::panic_to_error;
use rucene::util::java_collections::java_string_hash_code;
use rucene::util::print_stream::{self, PrintStream};

/// Java's `assert cond` and `assert cond : message`, checked in builds with
/// `debug_assertions` as Java checks them under `-ea`: a failed one returns
/// Java's `AssertionError`.
macro_rules! java_assert {
    ($cond:expr) => {
        if cfg!(debug_assertions) && !($cond) {
            return Err($crate::jdk::assertion_error(String::new()));
        }
    };
    ($cond:expr, $($message:tt)+) => {
        if cfg!(debug_assertions) && !($cond) {
            return Err($crate::jdk::assertion_error(format!($($message)+)));
        }
    };
}
pub(crate) use java_assert;

// ---------------------------------------------------------------------------
// Fields
// ---------------------------------------------------------------------------

/// A Java field: any thread reads and assigns it through a shared reference.
///
/// Which monitor protects a field, if any, is the class's rule, as in Java;
/// this cell only makes each access atomic. Its lock is held for one access,
/// so it takes no part in any lock order.
#[derive(Debug, Default)]
pub struct Field<T>(Mutex<T>);

impl<T> Field<T> {
    /// A field with its initial value.
    pub const fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }

    /// Assigns the field.
    pub fn set(&self, value: T) {
        // The old value is dropped after the lock is released: its drop may
        // run code of its own.
        let _old = self.replace(value);
    }

    /// Assigns the field and returns its old value.
    pub fn replace(&self, value: T) -> T {
        self.with(|field| std::mem::replace(field, value))
    }

    /// Runs `access` on the field. `access` must not reach the field again,
    /// nor call out of the class.
    pub fn with<R>(&self, access: impl FnOnce(&mut T) -> R) -> R {
        access(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl<T: Clone> Field<T> {
    /// Reads the field; for an object, the reference to it.
    pub fn get(&self) -> T {
        self.with(|field| field.clone())
    }
}

// ---------------------------------------------------------------------------
// Throwables
// ---------------------------------------------------------------------------

/// `new AssertionError(message)`; an empty `message` is `new
/// AssertionError()`.
pub fn assertion_error(message: impl Into<String>) -> LuceneError {
    LuceneErrorKind::AssertionError(message.into()).into()
}

/// `new RuntimeException(cause)`, whose message is `cause.toString()`.
pub fn runtime_exception(cause: Arc<LuceneError>) -> LuceneError {
    LuceneErrorKind::Unchecked {
        class: "java.lang.RuntimeException",
        message: Some(java_to_string(&cause)),
        cause: Some(cause),
    }
    .into()
}

/// `new Throwable()`.
pub fn throwable() -> Arc<LuceneError> {
    Arc::new(LuceneError::unchecked_with_message(
        "java.lang.Throwable",
        None,
    ))
}

/// The exception behind a shared reference, to be thrown: Java throws the
/// object others keep a reference to, and a [`LuceneError`] is thrown by
/// value. It is the object itself when no other reference is left.
pub fn throw_shared(t: Arc<LuceneError>) -> LuceneError {
    Arc::try_unwrap(t).unwrap_or_else(|t| t.duplicate())
}

/// The exception `throw IOUtils.rethrowAlways(t)` throws (`IOUtils.java:446`):
/// `t` when it is an `IOException`, a `RuntimeException` or an `Error`, and
/// `new RuntimeException(t)` for any other, checked, throwable.
pub fn rethrow_always(t: Arc<LuceneError>) -> LuceneError {
    /// The checked classes of the JDK that are not an `IOException`. The kinds
    /// that carry no class name stand for exceptions of the first three sorts.
    const CHECKED: &[&str] = &[
        "java.lang.Exception",
        "java.lang.Throwable",
        "java.lang.InterruptedException",
        "java.lang.CloneNotSupportedException",
        "java.lang.ReflectiveOperationException",
        "java.lang.ClassNotFoundException",
        "java.lang.IllegalAccessException",
        "java.lang.InstantiationException",
        "java.lang.NoSuchFieldException",
        "java.lang.NoSuchMethodException",
        "java.lang.reflect.InvocationTargetException",
        "java.net.URISyntaxException",
        "java.text.ParseException",
        "java.util.concurrent.BrokenBarrierException",
        "java.util.concurrent.ExecutionException",
        "java.util.concurrent.TimeoutException",
        "java.util.zip.DataFormatException",
    ];
    let checked = match t.kind() {
        LuceneErrorKind::Unchecked { class, .. } => CHECKED.contains(class),
        LuceneErrorKind::Throwable(throwable) => CHECKED.contains(&throwable.java_class()),
        _ => false,
    };
    if checked {
        runtime_exception(t)
    } else {
        throw_shared(t)
    }
}

/// The `ClassCastException` the JVM raises when an object of class `from` is
/// cast to `to`, both binary names. Its text places them in the unnamed module
/// of the application class loader, where a class path puts Lucene.
pub fn class_cast_exception(from: &str, to: &str) -> LuceneError {
    LuceneError::unchecked(
        "java.lang.ClassCastException",
        format!(
            "class {from} cannot be cast to class {to} \
             ({from} and {to} are in unnamed module of loader 'app')"
        ),
    )
}

/// `getClass().getName()` of the object that prints as `text`, for
/// [`class_cast_exception`]: `Object.toString()` prints the class before an
/// `@`.
///
/// **Divergence from Lucene 10.6.1.** Rust has no run-time class to name: an
/// object whose `toString()` does not show its class gives that text in the
/// class's place.
pub fn class_name_in(text: &str) -> &str {
    match text.rsplit_once('@') {
        Some((class, hash)) if u64::from_str_radix(hash, 16).is_ok() => class,
        _ => text,
    }
}

/// The hash code of an object that inherits `Object.hashCode()`, for which the
/// port substitutes the object's address.
pub fn identity_hash_code<T: ?Sized>(object: &Arc<T>) -> i32 {
    Arc::as_ptr(object).cast::<()>() as usize as i32
}

/// Runs `body`; a panic that leaves it becomes the error it stands for.
///
/// Equivalent to the `try` of `try { … } catch (Throwable t)`: a panic
/// carries what Java throws as an unchecked exception or an `Error`.
///
/// # Errors
///
/// What `body` raises.
pub fn catch_throwable<T>(body: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(body)).unwrap_or_else(|panic| Err(panic_to_error(&*panic)))
}

/// Runs `body`, then `finally` whatever `body` did.
///
/// Equivalent to `try { body } finally { finally }`.
///
/// # Errors
///
/// What `finally` raises, which replaces what `body` raised; otherwise what
/// `body` raised.
pub fn try_finally<T>(
    body: impl FnOnce() -> Result<T>,
    finally: impl FnOnce() -> Result<()>,
) -> Result<T> {
    let outcome = catch_unwind(AssertUnwindSafe(body));
    finally()?;
    outcome.unwrap_or_else(|panic| resume_unwind(panic))
}

/// `t.printStackTrace(printStream)`.
///
/// # Errors
///
/// Java's `NullPointerException` when `print_stream` is `null`.
pub fn print_stack_trace(
    print_stream: Option<&Arc<dyn PrintStream>>,
    error: &LuceneError,
) -> Result<()> {
    let stream = print_stream.ok_or_else(LuceneError::null_pointer)?;
    print_stream::print_stack_trace(&**stream, error);
    Ok(())
}

/// `Throwable.toString()`: the class name, then `": "` and the message unless
/// it is `null`.
pub fn java_to_string(error: &LuceneError) -> String {
    if let LuceneErrorKind::Throwable(throwable) = error.kind() {
        if let Some(text) = throwable.to_java_string() {
            return text;
        }
    }
    let class = java_class_name(error);
    match java_message(error) {
        Some(message) => format!("{class}: {message}"),
        None => class,
    }
}

/// `Throwable.getMessage()`, `None` for `null`.
pub fn java_message(error: &LuceneError) -> Option<String> {
    Some(match error.kind() {
        LuceneErrorKind::Io(io) => return java_nio_file::java_message_of(io),
        LuceneErrorKind::Unchecked { message, .. } => return message.clone(),
        LuceneErrorKind::Throwable(throwable) => {
            return throwable.get_message().map(str::to_string)
        }
        LuceneErrorKind::AssertionError(message) if message.is_empty() => return None,
        LuceneErrorKind::CorruptIndex { message, .. }
        | LuceneErrorKind::IllegalArgument { message, .. }
        | LuceneErrorKind::IllegalState { message, .. }
        | LuceneErrorKind::CheckIndex { message, .. }
        | LuceneErrorKind::LockObtainFailed { message, .. }
        | LuceneErrorKind::LockReleaseFailed { message, .. }
        | LuceneErrorKind::AlreadyClosed { message, .. }
        | LuceneErrorKind::UnsupportedOperation { message, .. }
        | LuceneErrorKind::AssertionError(message)
        | LuceneErrorKind::IndexFormatNotSupported(message)
        | LuceneErrorKind::IndexNotFound(message)
        | LuceneErrorKind::NotFound(message)
        | LuceneErrorKind::ExitingReader(message)
        | LuceneErrorKind::MaxBytesLengthExceeded(message)
        | LuceneErrorKind::ResourceLimit(message)
        | LuceneErrorKind::StringIndexOutOfBounds(message)
        | LuceneErrorKind::NoSuchMethod(message)
        | LuceneErrorKind::Arithmetic(message)
        | LuceneErrorKind::MergeAborted(message)
        | LuceneErrorKind::Merge(message)
        | LuceneErrorKind::Other(message) => message.clone(),
        // These kinds display exactly their Java message.
        LuceneErrorKind::IndexFormatTooOld { .. }
        | LuceneErrorKind::IndexFormatTooNew { .. }
        | LuceneErrorKind::TooManyClauses(_)
        | LuceneErrorKind::TooManyNestedClauses(_)
        | LuceneErrorKind::TooComplexToDeterminize(_)
        | LuceneErrorKind::ThreadInterrupted(_)
        | LuceneErrorKind::Cancelled => error.kind().to_string(),
    })
}

/// `getClass().getName()` of the exception `error` stands for.
pub fn java_class_name(error: &LuceneError) -> String {
    let package = match error.kind() {
        LuceneErrorKind::Io(io) => return java_nio_file::java_class_of(io).to_string(),
        LuceneErrorKind::Unchecked { class, .. } => return (*class).to_string(),
        LuceneErrorKind::Throwable(throwable) => return throwable.java_class().to_string(),
        LuceneErrorKind::CorruptIndex { .. }
        | LuceneErrorKind::IndexFormatTooOld { .. }
        | LuceneErrorKind::IndexFormatTooNew { .. }
        | LuceneErrorKind::IndexNotFound(_) => "org.apache.lucene.index.",
        LuceneErrorKind::ExitingReader(_) => "org.apache.lucene.index.ExitableDirectoryReader$",
        LuceneErrorKind::CheckIndex { .. } => "org.apache.lucene.index.CheckIndex$",
        LuceneErrorKind::Merge(_) | LuceneErrorKind::MergeAborted(_) => {
            "org.apache.lucene.index.MergePolicy$"
        }
        LuceneErrorKind::LockObtainFailed { .. }
        | LuceneErrorKind::LockReleaseFailed { .. }
        | LuceneErrorKind::AlreadyClosed { .. } => "org.apache.lucene.store.",
        LuceneErrorKind::TooManyClauses(_) | LuceneErrorKind::TooManyNestedClauses(_) => {
            "org.apache.lucene.search.IndexSearcher$"
        }
        LuceneErrorKind::TooComplexToDeterminize(_) => "org.apache.lucene.util.automaton.",
        LuceneErrorKind::MaxBytesLengthExceeded(_) => "org.apache.lucene.util.BytesRefHash$",
        LuceneErrorKind::ThreadInterrupted(_) => "org.apache.lucene.util.",
        LuceneErrorKind::NotFound(_) => "java.io.",
        LuceneErrorKind::IllegalArgument { .. }
        | LuceneErrorKind::IllegalState { .. }
        | LuceneErrorKind::UnsupportedOperation { .. }
        | LuceneErrorKind::StringIndexOutOfBounds(_)
        | LuceneErrorKind::NoSuchMethod(_)
        | LuceneErrorKind::Arithmetic(_)
        | LuceneErrorKind::AssertionError(_) => "java.lang.",
        // Kinds of the port with no Java class of their own.
        LuceneErrorKind::IndexFormatNotSupported(_)
        | LuceneErrorKind::ResourceLimit(_)
        | LuceneErrorKind::Cancelled
        | LuceneErrorKind::Other(_) => "",
    };
    format!("{package}{}", error.java_simple_name())
}

// ---------------------------------------------------------------------------
// Texts
// ---------------------------------------------------------------------------

/// `AbstractCollection.toString()` and `Arrays.toString(Object[])`:
/// `[a, b, c]`.
pub fn collection_to_string<T: Display>(elements: impl IntoIterator<Item = T>) -> String {
    let mut text = String::from("[");
    for (i, element) in elements.into_iter().enumerate() {
        if i > 0 {
            text.push_str(", ");
        }
        text.push_str(&element.to_string());
    }
    text.push(']');
    text
}

/// `String.format("%<width>s", text)`: `text` padded on the left with spaces
/// to `width` UTF-16 units.
pub fn pad_left(text: &str, width: usize) -> String {
    let units = text.encode_utf16().count();
    format!("{}{text}", " ".repeat(width.saturating_sub(units)))
}

thread_local! {
    /// The name [`set_current_thread_name`] gave the current thread.
    static THREAD_NAME: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// `Thread.currentThread().setName(name)`, as the messages of the nodes read
/// it: a Rust thread keeps the name it was spawned with.
pub fn set_current_thread_name(name: impl Into<String>) {
    THREAD_NAME.with(|slot| *slot.borrow_mut() = Some(name.into()));
}

/// `Thread.currentThread().getName()`: the name
/// [`set_current_thread_name`] gave, else the one the thread was spawned
/// with.
///
/// **Divergence from Lucene 10.6.1 (the JDK).** Java names an unnamed thread
/// `Thread-<n>`; a Rust thread spawned without a name has none, and its
/// [`ThreadId`](std::thread::ThreadId) is printed instead.
pub fn current_thread_name() -> String {
    THREAD_NAME
        .with(|slot| slot.borrow().clone())
        .unwrap_or_else(|| {
            let thread = std::thread::current();
            match thread.name() {
                Some(name) => name.to_string(),
                None => format!("{:?}", thread.id()),
            }
        })
}

// ---------------------------------------------------------------------------
// ConcurrentHashMap
// ---------------------------------------------------------------------------

/// `ConcurrentHashMap.TREEIFY_THRESHOLD`.
const TREEIFY_THRESHOLD: usize = 8;
/// `ConcurrentHashMap.UNTREEIFY_THRESHOLD`.
const UNTREEIFY_THRESHOLD: usize = 6;
/// `ConcurrentHashMap.MIN_TREEIFY_CAPACITY`.
const MIN_TREEIFY_CAPACITY: usize = 64;
/// `ConcurrentHashMap.DEFAULT_CAPACITY`.
const DEFAULT_CAPACITY: usize = 16;

/// One mapping, with its spread hash.
#[derive(Clone, Debug)]
struct Entry<V> {
    hash: usize,
    key: String,
    value: V,
}

/// One bin in iteration order: a list, or a `TreeBin`'s `first` list.
#[derive(Clone, Debug)]
struct Bin<V> {
    entries: Vec<Entry<V>>,
    tree: bool,
}

impl<V> Bin<V> {
    fn list(entries: Vec<Entry<V>>) -> Self {
        Self {
            entries,
            tree: false,
        }
    }
}

/// `new ConcurrentHashMap<String, V>()`, with the iteration order of JDK 25.
///
/// The order is observable: `CopyJob` renames, deletes and prints its copied
/// files in it. It follows the class for operations that do not overlap: the
/// table of 16 built at the first insertion, the hash spreading, tail
/// insertion in a list bin and head insertion in a tree bin, the pre-sizing
/// of `treeifyBin` below 64 bins, the resize threshold, and `transfer`'s
/// split of each bin (the `lastRun` tail kept, the nodes before it prepended).
///
/// It is a plain map: a caller shares it behind a lock, which makes every
/// call atomic as Java's are.
#[derive(Clone, Debug)]
pub struct ConcurrentHashMap<V> {
    table: Vec<Bin<V>>,
    /// The size at which the table grows.
    size_ctl: usize,
    count: usize,
}

impl<V> Default for ConcurrentHashMap<V> {
    fn default() -> Self {
        Self {
            table: Vec::new(),
            size_ctl: 0,
            count: 0,
        }
    }
}

/// `ConcurrentHashMap.spread(key.hashCode())`.
fn spread(key: &str) -> usize {
    let h = java_string_hash_code(key) as u32;
    ((h ^ (h >> 16)) & 0x7fff_ffff) as usize
}

impl<V> ConcurrentHashMap<V> {
    /// `new ConcurrentHashMap<>()`.
    pub fn new() -> Self {
        Self::default()
    }

    /// `size()`.
    pub fn len(&self) -> usize {
        self.count
    }

    /// `isEmpty()`.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The bin and the position in it of `key`.
    fn find(&self, key: &str) -> Option<(usize, usize)> {
        if self.table.is_empty() {
            return None;
        }
        let hash = spread(key);
        let bin = hash & (self.table.len() - 1);
        let position = self.table[bin]
            .entries
            .iter()
            .position(|entry| entry.hash == hash && entry.key == key)?;
        Some((bin, position))
    }

    /// `get(key)`.
    pub fn get(&self, key: &str) -> Option<&V> {
        let (bin, position) = self.find(key)?;
        Some(&self.table[bin].entries[position].value)
    }

    /// `put(key, value)`: the previous value, if any
    /// (`ConcurrentHashMap.putVal`).
    pub fn put(&mut self, key: String, value: V) -> Option<V> {
        if self.table.is_empty() {
            self.table = (0..DEFAULT_CAPACITY).map(|_| Bin::list(vec![])).collect();
            self.size_ctl = DEFAULT_CAPACITY - (DEFAULT_CAPACITY >> 2);
        }
        let hash = spread(&key);
        let index = hash & (self.table.len() - 1);
        let bin = &mut self.table[index];
        let old = bin
            .entries
            .iter()
            .position(|entry| entry.hash == hash && entry.key == key);
        let bin_count = match old {
            _ if bin.tree => 2,
            Some(position) => position + 1,
            None => bin.entries.len(),
        };
        let old = match old {
            Some(position) => Some(std::mem::replace(&mut bin.entries[position].value, value)),
            None => {
                let at = if bin.tree { 0 } else { bin.entries.len() };
                bin.entries.insert(at, Entry { hash, key, value });
                None
            }
        };
        if bin_count >= TREEIFY_THRESHOLD {
            self.treeify_bin(index);
        }
        if old.is_none() {
            // `addCount(1L, binCount)`.
            self.count += 1;
            while self.count >= self.size_ctl {
                self.transfer();
            }
        }
        old
    }

    /// `remove(key)`: the removed value, if any
    /// (`ConcurrentHashMap.replaceNode`).
    pub fn remove(&mut self, key: &str) -> Option<V> {
        let (bin, position) = self.find(key)?;
        self.count -= 1;
        Some(self.table[bin].entries.remove(position).value)
    }

    /// `clear()`: the table keeps its length.
    pub fn clear(&mut self) {
        for bin in &mut self.table {
            *bin = Bin::list(vec![]);
        }
        self.count = 0;
    }

    /// `treeifyBin(tab, index)`.
    fn treeify_bin(&mut self, index: usize) {
        let n = self.table.len();
        if n < MIN_TREEIFY_CAPACITY {
            // `tryPresize(n << 1)`.
            let size = n << 1;
            let target = (size + (size >> 1) + 1).next_power_of_two();
            while target > self.size_ctl {
                self.transfer();
            }
        } else {
            self.table[index].tree = true;
        }
    }

    /// `transfer(tab, null)`: doubles the table.
    fn transfer(&mut self) {
        let n = self.table.len();
        let mut low = Vec::with_capacity(n << 1);
        let mut high = Vec::with_capacity(n);
        for bin in std::mem::take(&mut self.table) {
            let (l, h) = if bin.tree {
                let (l, h): (Vec<_>, Vec<_>) =
                    bin.entries.into_iter().partition(|e| e.hash & n == 0);
                let as_bin = |entries: Vec<Entry<V>>| Bin {
                    tree: entries.len() > UNTREEIFY_THRESHOLD,
                    entries,
                };
                (as_bin(l), as_bin(h))
            } else {
                Self::split_list(bin.entries, n)
            };
            low.push(l);
            high.push(h);
        }
        low.append(&mut high);
        self.table = low;
        self.size_ctl = (n << 1) - (n >> 1);
    }

    /// Splits a list bin: the longest tail that goes to one side keeps its
    /// order, and each entry before it is put at the head of its side.
    fn split_list(mut entries: Vec<Entry<V>>, n: usize) -> (Bin<V>, Bin<V>) {
        let side = |entry: &Entry<V>| entry.hash & n;
        let last_run = (1..entries.len())
            .rev()
            .find(|&p| side(&entries[p]) != side(&entries[p - 1]))
            .unwrap_or(0);
        let tail = entries.split_off(last_run);
        let (mut l, mut h) = match tail.first() {
            Some(first) if side(first) != 0 => (vec![], tail),
            _ => (tail, vec![]),
        };
        for entry in entries {
            if side(&entry) == 0 {
                l.insert(0, entry);
            } else {
                h.insert(0, entry);
            }
        }
        (Bin::list(l), Bin::list(h))
    }

    /// `entrySet()` in iteration order.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &V)> {
        self.table
            .iter()
            .flat_map(|bin| &bin.entries)
            .map(|entry| (&entry.key, &entry.value))
    }

    /// `keySet()` in iteration order.
    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.iter().map(|(key, _)| key)
    }

    /// `values()` in iteration order.
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, value)| value)
    }
}
